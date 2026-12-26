//! Loopback HTTP client for packsetd.
//!
//! Reads `PACKSET_URL` or `INSIDE_MEMORY_URL`. search/get against packsetd; no SQLite.
//! Does not open LMDB.

use packset_core::wire::{
    decode_http_envelope, encode_http_request_json, is_capnp_media, CAPNP_CONTENT_TYPE,
};
use serde::{Deserialize, Serialize};
use std::env;
use std::error::Error as StdError;
use std::io::Read;
use std::path::PathBuf;
use std::time::Duration;

/// Preferred Accept header for `/v1/*` endpoints: binary Cap'n Proto first,
/// JSON fallback for older daemons.
const ACCEPT_HEADER: &str = "application/x-capnp, application/json;q=0.9";

/// Whether this client sends request bodies as Cap'n Proto (`PACKSET_WIRE=json`
/// forces JSON; unset or `capnp` uses Cap'n Proto with transparent fallback).
fn send_capnp_bodies() -> bool {
    !env::var("PACKSET_WIRE")
        .ok()
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("json"))
}

/// How long one request may take: `PACKSET_TIMEOUT_MS`, else thirty seconds.
/// A write that waits behind others on a busy seat is late, not failed. The
/// same budget is sent as `X-Packset-Deadline`, and the writer drops a
/// request that is still waiting when it passes.
fn timeout() -> Duration {
    std::env::var("PACKSET_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|ms| *ms > 0)
        .map_or(Duration::from_secs(30), Duration::from_millis)
}

/// The wait before a down or busy writer is asked again, tripled each time,
/// and never longer than five seconds. The first waits are 50, 150 and 450 ms.
const BUSY_WAIT: Duration = Duration::from_millis(50);
/// Each wait is this many times the last.
const BUSY_GROWTH: u32 = 3;
/// The longest pause between asks.
const BUSY_WAIT_CAP: Duration = Duration::from_secs(5);

/// Whether another ask still ends inside `budget`.
///
/// `waited` is the sum of the waits already taken, not the clock. A round
/// trip that is slow on one host does not spend the next wait, so every
/// host asks the same number of times for one budget.
fn ask_again(waited: Duration, wait: Duration, budget: Duration) -> bool {
    waited.saturating_add(wait) < budget
}

/// How many times [`send`] asks inside `budget` when the writer sends no
/// `Retry-After`. The first ask costs no wait. Each later ask costs the
/// next backoff, and a wait that would pass the budget is not taken.
#[cfg(test)]
fn attempts_in(budget: Duration) -> u32 {
    let mut waited = Duration::ZERO;
    let mut wait = BUSY_WAIT;
    let mut attempts = 1u32;
    while ask_again(waited, wait, budget) {
        waited = waited.saturating_add(wait);
        wait = (wait * BUSY_GROWTH).min(BUSY_WAIT_CAP);
        attempts = attempts.saturating_add(1);
    }
    attempts
}

/// What [`send`] could not turn into a response.
enum Attempt {
    /// The writer is down or still busy after the budget. One sentence.
    Plain(String),
    /// Any other failure, for the caller to read.
    Ureq(Box<ureq::Error>),
}

/// How long to sleep, and how much of the budget that wait spends. The
/// charge is the full wait, so every host stops at the same attempt. The
/// sleep is half of that plus a fraction of the rest, so a herd does not
/// wake together. `Retry-After` raises the wait when it is longer.
struct Pause {
    sleep: Duration,
    charge: Duration,
}

fn planned_wait(backoff: Duration, retry_after: Option<Duration>) -> Duration {
    match retry_after {
        Some(after) if after > backoff => after,
        _ => backoff,
    }
}

/// Half of `wait`, plus up to the other half. `salt` picks the fraction.
fn jittered(wait: Duration, salt: u64) -> Duration {
    let ms = u64::try_from(wait.as_millis()).unwrap_or(u64::MAX).max(1);
    let half = ms / 2;
    let extra = if half == 0 { 0 } else { salt % (half + 1) };
    Duration::from_millis(half + extra)
}

/// The next wait, when it still ends inside `budget`.
fn pause_for(
    backoff: Duration,
    retry_after: Option<Duration>,
    waited: Duration,
    budget: Duration,
    salt: u64,
) -> Option<Pause> {
    let charge = planned_wait(backoff, retry_after);
    if !ask_again(waited, charge, budget) {
        return None;
    }
    let room = budget.saturating_sub(waited).max(Duration::from_millis(1));
    Some(Pause {
        sleep: jittered(charge, salt)
            .min(room)
            .max(Duration::from_millis(1)),
        charge,
    })
}

fn retry_after_of(header: Option<&str>) -> Option<Duration> {
    let raw = header?.trim();
    if raw.is_empty() {
        return None;
    }
    raw.parse::<u64>().ok().map(Duration::from_secs)
}

fn jitter_salt(asked: u32) -> u64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u64::from(elapsed.subsec_nanos()))
        .unwrap_or(0);
    nanos ^ u64::from(asked)
}

/// What a refused connection means for this call.
enum Refused {
    /// Ask again inside the budget when this call started the local writer,
    /// or the refusal was not from loopback. A loopback writer this call
    /// will not start is the answer at once. The sentence names `packset ensure`.
    Retry,
    /// The refusal is the answer. Search uses this: it must not wait out
    /// the budget, and it must not start a writer.
    Once,
}

/// Send `req`, with `body` when there is one, inside `budget`. A 429 or a
/// 503 is asked again for every wait that fits in the budget. When `refused`
/// is [`Refused::Retry`], a refused loopback connection is asked again only
/// when this call started the local writer, and a refusal from any other
/// host is asked again for every wait that fits. [`Refused::Once`] answers
/// a refusal at once and does not start a writer. A 503 or 429 that carries
/// `Retry-After` waits at least that long. The waits that are charged are
/// what the budget spends. A slow round trip does not drop an ask. The
/// writer answers 503 before any of the request runs, so a write sent again
/// is not stored twice. Each ask carries `X-Packset-Deadline` at the end of
/// this budget.
fn dispatch(
    req: ureq::Request,
    body: Option<&serde_json::Value>,
    budget: Duration,
    refused: Refused,
) -> Result<ureq::Response, Attempt> {
    dispatch_with_accept(req, body, budget, refused, false)
}

fn dispatch_api(
    req: ureq::Request,
    body: Option<&serde_json::Value>,
    budget: Duration,
    refused: Refused,
) -> Result<ureq::Response, Attempt> {
    dispatch_with_accept(req, body, budget, refused, true)
}

/// Process-wide HTTP agent with loopback connection pooling for idempotent
/// GET queries so repeated reads reuse sockets without TCP handshakes.
fn http_agent() -> &'static ureq::Agent {
    static AGENT: std::sync::OnceLock<ureq::Agent> = std::sync::OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::AgentBuilder::new()
            .max_idle_connections(32)
            .max_idle_connections_per_host(16)
            .build()
    })
}

/// Non-pooling HTTP agent for mutating requests (POST/PUT/DELETE) so writes
/// never pop a half-closed keep-alive socket left by an earlier GET.
fn http_write_agent() -> &'static ureq::Agent {
    static AGENT: std::sync::OnceLock<ureq::Agent> = std::sync::OnceLock::new();
    AGENT.get_or_init(|| ureq::AgentBuilder::new().max_idle_connections(0).build())
}

fn dispatch_with_accept(
    req: ureq::Request,
    body: Option<&serde_json::Value>,
    budget: Duration,
    refused: Refused,
    negotiate_capnp: bool,
) -> Result<ureq::Response, Attempt> {
    let conn = if req.method().eq_ignore_ascii_case("GET") {
        "keep-alive"
    } else {
        "close"
    };
    let base_req = req.set("Connection", conn);
    let base_req = if negotiate_capnp {
        base_req.set("Accept", ACCEPT_HEADER)
    } else {
        base_req
    };
    let capnp_bytes = if negotiate_capnp && send_capnp_bodies() {
        body.and_then(|json| encode_http_request_json(json).ok())
    } else {
        None
    };
    let mut use_capnp_body = capnp_bytes.is_some();
    let deadline = std::time::SystemTime::now() + budget;
    let deadline_ms = deadline
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis().to_string())
        .unwrap_or_default();
    let mut waited = Duration::ZERO;
    let mut wait = BUSY_WAIT;
    let mut asked = 0u32;
    let mut started_daemon = false;
    loop {
        asked = asked.saturating_add(1);
        let left = budget.saturating_sub(waited).max(Duration::from_millis(1));
        let mut attempt = base_req.clone().timeout(left);
        if !deadline_ms.is_empty() {
            attempt = attempt.set("X-Packset-Deadline", &deadline_ms);
        }
        if started_daemon {
            if let Some(token) = token() {
                attempt = attempt.set("Authorization", &format!("Bearer {token}"));
            }
        }
        let answered = match (body, use_capnp_body, capnp_bytes.as_deref()) {
            (Some(_), true, Some(bytes)) => attempt
                .set("Content-Type", CAPNP_CONTENT_TYPE)
                .send_bytes(bytes),
            (Some(json), _, _) => attempt.send_json(json),
            (None, _, _) => attempt.call(),
        };
        match answered {
            Err(ureq::Error::Status(code, response)) if code == 503 || code == 429 => {
                let after = retry_after_of(response.header("Retry-After"));
                match pause_for(wait, after, waited, budget, jitter_salt(asked)) {
                    Some(pause) => {
                        std::thread::sleep(pause.sleep);
                        waited = waited.saturating_add(pause.charge);
                        wait = (wait * BUSY_GROWTH).min(BUSY_WAIT_CAP);
                    }
                    None => return Err(Attempt::Plain(busy_line(response))),
                }
            }
            // A legacy daemon that only parses JSON rejects an `application/x-capnp`
            // body with 400 and a non-capnp Content-Type; retry once as JSON.
            Err(ureq::Error::Status(400, ref resp))
                if use_capnp_body
                    && body.is_some()
                    && !is_capnp_media(resp.header("Content-Type"))
                    && waited < budget =>
            {
                use_capnp_body = false;
            }
            // A keep-alive socket the writer already closed, or a reset
            // before any status line, fails the first read. The pool drops
            // that socket. One more ask opens a new one. A second death is
            // the answer. Writes are not asked again: the first may have
            // been stored.
            Err(err)
                if pooled_socket_died(&err)
                    && asked == 1
                    && base_req.method().eq_ignore_ascii_case("GET") =>
            {
                continue;
            }
            Err(err) if connect_refused(&err) => {
                if matches!(refused, Refused::Once) {
                    return Err(Attempt::Plain(not_running(base_req.url())));
                }
                if !started_daemon {
                    started_daemon = autostart(base_req.url());
                }
                // Nothing on this port is going to appear. The budget would
                // only hold the sentence back. A writer this call just
                // spawned still gets the waits, and so does a refusal from
                // a host other than loopback.
                if !started_daemon && loopback_port(base_req.url()).is_some() {
                    return Err(Attempt::Plain(not_running(base_req.url())));
                }
                match pause_for(wait, None, waited, budget, jitter_salt(asked)) {
                    Some(pause) => {
                        std::thread::sleep(pause.sleep);
                        waited = waited.saturating_add(pause.charge);
                        wait = (wait * BUSY_GROWTH).min(BUSY_WAIT_CAP);
                    }
                    None => return Err(Attempt::Plain(not_running(base_req.url()))),
                }
            }
            other => return other.map_err(|err| Attempt::Ureq(Box::new(err))),
        }
    }
}

/// Send `req` once, inside `budget`. Every status, a 429 or a 503 too, is
/// the answer, and so is a refused connection: nothing is asked again and
/// no writer is started.
fn probe(req: ureq::Request, budget: Duration) -> Result<ureq::Response, Attempt> {
    let budget = budget.max(Duration::from_millis(1));
    let deadline_ms = (std::time::SystemTime::now() + budget)
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis().to_string())
        .unwrap_or_default();
    let mut ask = req.clone().timeout(budget);
    if !deadline_ms.is_empty() {
        ask = ask.set("X-Packset-Deadline", &deadline_ms);
    }
    match ask.call() {
        Err(err) if connect_refused(&err) => Err(Attempt::Plain(not_running(req.url()))),
        other => other.map_err(|err| Attempt::Ureq(Box::new(err))),
    }
}

/// Decode a Cap'n Proto or JSON HTTP response into a JSON value.
fn decode_response_value(resp: ureq::Response) -> Result<serde_json::Value, Error> {
    if is_capnp_media(resp.header("Content-Type")) {
        let mut bytes = Vec::new();
        resp.into_reader().read_to_end(&mut bytes)?;
        let (_, val) = decode_http_envelope(&bytes).map_err(Error::Bad)?;
        Ok(val)
    } else {
        Ok(resp.into_json()?)
    }
}

/// The writer's own reason, as one sentence.
///
/// The body may already start with `packsetd is busy`. That prefix is
/// kept once. A second copy is the same sentence said twice.
fn busy_line(response: ureq::Response) -> String {
    let reason = if is_capnp_media(response.header("Content-Type")) {
        let mut bytes = Vec::new();
        let _ = response.into_reader().read_to_end(&mut bytes);
        decode_http_envelope(&bytes)
            .ok()
            .and_then(|(_, value)| {
                value
                    .get("error")
                    .and_then(|reason| reason.as_str())
                    .map(str::to_string)
            })
            .unwrap_or_default()
    } else {
        let text = response.into_string().unwrap_or_default();
        serde_json::from_str::<serde_json::Value>(&text)
            .ok()
            .and_then(|value| {
                value
                    .get("error")
                    .and_then(|reason| reason.as_str())
                    .map(str::to_string)
            })
            .unwrap_or(text)
    };
    one_busy_line(reason.trim())
}

/// `packsetd is busy` once, then the writer's reason, as one sentence.
fn one_busy_line(reason: &str) -> String {
    let reason = reason.trim();
    if reason.is_empty() || reason.eq_ignore_ascii_case("busy") {
        return "packsetd is busy.".to_string();
    }
    let body = strip_busy_prefix(reason);
    if body.is_empty() {
        return "packsetd is busy.".to_string();
    }
    if body.ends_with('.') {
        format!("packsetd is busy: {body}")
    } else {
        format!("packsetd is busy: {body}.")
    }
}

/// Drop a leading `packsetd is busy`, however many times it was written.
fn strip_busy_prefix(mut reason: &str) -> &str {
    const PREFIX: &str = "packsetd is busy";
    while let Some(head) = reason.get(..PREFIX.len()) {
        if !head.eq_ignore_ascii_case(PREFIX) {
            break;
        }
        reason = reason[PREFIX.len()..]
            .trim_start_matches([':', ' ', '.'])
            .trim();
    }
    reason
}

/// The writer is down. The same sentence `packset status` prints for the
/// local port, and it names the command that starts one.
fn not_running(url: &str) -> String {
    match loopback_port(url) {
        Some(port) => {
            format!("writer is not running on 127.0.0.1:{port}; packset ensure starts it")
        }
        None => format!("writer at {url} is not running; packset ensure starts it"),
    }
}

/// Whether `err` is a dead socket rather than a refusal or a timeout.
///
/// A pooled keep-alive connection is this error the first time it is used
/// after the writer closed it. A timeout still means the writer is slow,
/// and a refusal means nothing is listening. Those two are not asked again
/// here.
fn pooled_socket_died(err: &ureq::Error) -> bool {
    if connect_refused(err) {
        return false;
    }
    match io_kind(err) {
        Some(std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock) => return false,
        Some(
            std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::BrokenPipe
            | std::io::ErrorKind::UnexpectedEof,
        ) => return true,
        _ => {}
    }
    let lower = err.to_string().to_ascii_lowercase();
    if lower.contains("timed out") || lower.contains("timeout") {
        return false;
    }
    lower.contains("connection reset")
        || lower.contains("broken pipe")
        || lower.contains("unexpected eof")
        || lower.contains("connection closed")
        || lower.contains("early eof")
        || lower.contains("connection aborted")
}

fn io_kind(err: &ureq::Error) -> Option<std::io::ErrorKind> {
    let ureq::Error::Transport(transport) = err else {
        return None;
    };
    let mut source = StdError::source(transport);
    while let Some(err) = source {
        if let Some(io) = err.downcast_ref::<std::io::Error>() {
            return Some(io.kind());
        }
        source = StdError::source(err);
    }
    None
}

/// Whether `err` is a TCP refusal. A reset or a timeout is a different failure.
fn connect_refused(err: &ureq::Error) -> bool {
    let ureq::Error::Transport(transport) = err else {
        return false;
    };
    if transport
        .source()
        .and_then(|source| source.downcast_ref::<std::io::Error>())
        .is_some_and(|io| io.kind() == std::io::ErrorKind::ConnectionRefused)
    {
        return true;
    }
    err.to_string().contains("Connection refused")
}

fn into_error(url: &str, err: Attempt) -> Error {
    match err {
        Attempt::Plain(text) => Error::Unavailable(text),
        Attempt::Ureq(err) => refused(url, err),
    }
}

fn path_seg(id: &str) -> String {
    let mut out = String::with_capacity(id.len());
    for b in id.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// The port a writer listens on when nothing names one. The command line,
/// the server and this client agree on it, so a seat needs no variable set.
pub const DEFAULT_PORT: u16 = 8761;

/// Load `~/.config/ljos/env` (KEY=VALUE) when the process has not set
/// those keys. `ljos`, `packset`, and `packset-mcp` then share one pack.
pub fn load_seat_env() {
    let Some(home) = env::var_os("HOME") else {
        return;
    };
    let path = PathBuf::from(home).join(".config/ljos/env");
    let Ok(text) = std::fs::read_to_string(path) else {
        return;
    };
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let k = k.trim();
        if k.is_empty() || env::var_os(k).is_some() {
            continue;
        }
        env::set_var(k, v.trim());
    }
}

/// The workspace the seat's memory lives in: `PACKSET_WORKSPACE` after
/// loading the seat env file, else `seat`. Not `default`, and not the
/// working directory's git remote: those two are how one harness's
/// remember missed the other's sitting.
#[must_use]
pub fn resolved_workspace() -> String {
    load_seat_env();
    env::var("PACKSET_WORKSPACE")
        .ok()
        .map(|w| w.trim().to_string())
        .filter(|w| !w.is_empty())
        .unwrap_or_else(|| "seat".to_string())
}

/// `PACKSET_PORT` (`LJOS_MEM_PORT` is an alias), else [`DEFAULT_PORT`].
#[must_use]
pub fn default_port() -> u16 {
    env::var("PACKSET_PORT")
        .or_else(|_| env::var("LJOS_MEM_PORT"))
        .ok()
        .and_then(|raw| raw.trim().parse().ok())
        .unwrap_or(DEFAULT_PORT)
}

/// The token file a writer leaves in its pack home: `PACKSET_TOKEN_FILE`,
/// else `token` under `PACKSET_HOME` (`LJOS_HOME`,
/// `LJOS_INSIDE_MEMORY_HOME`), else under the default home
/// ([`packset_core::home::resolve`]). packsetd resolves its home the same
/// way.
#[must_use]
pub fn token_path() -> Option<PathBuf> {
    if let Some(file) = env::var_os("PACKSET_TOKEN_FILE").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(file));
    }
    packset_core::home::resolve().map(|home| home.join(TOKEN_FILE))
}

/// The name of the token file in a pack home.
pub const TOKEN_FILE: &str = "token";

/// The token this seat shows the writer: `PACKSET_TOKEN`, else the first
/// line of [`token_path`]. `None` when there is neither, and the writer then
/// answers 401 to everything but `/health`.
#[must_use]
pub fn token() -> Option<String> {
    if let Ok(t) = env::var("PACKSET_TOKEN") {
        let t = t.trim().to_string();
        if !t.is_empty() {
            return Some(t);
        }
    }
    let text = std::fs::read_to_string(token_path()?).ok()?;
    let t = text.lines().next()?.trim().to_string();
    (!t.is_empty()).then_some(t)
}

/// The `GET /v1/atoms` a status probe sends.
///
/// `token` is the bearer from [`token`]. With nothing else set, that file is
/// `~/.local/share/packset/token`. A probe that omits it is refused, and a
/// count of those refusals is not a count of listings.
#[must_use]
pub fn atoms_listing_request(workspace: &str, token: Option<&str>) -> String {
    let mut out =
        format!("GET /v1/atoms?workspace={workspace}&embedding=omit HTTP/1.1\r\nHost: x\r\n");
    if let Some(token) = token.map(str::trim).filter(|token| !token.is_empty()) {
        out.push_str("Authorization: Bearer ");
        out.push_str(token);
        out.push_str("\r\n");
    }
    out.push_str("Connection: close\r\n\r\n");
    out
}

/// Whether `head` is a listing. A refusal starts `HTTP/1.1 401`.
#[must_use]
pub fn listing_answered(head: &[u8]) -> bool {
    head.starts_with(b"HTTP/1.1 200")
}

/// Start the local writer once. `true` when a process was spawned.
///
/// A home has to be named (`PACKSET_HOME` or an older alias). The binary is
/// `PACKSET_BIN`, else `packsetd` beside this program, else on `PATH`.
fn autostart(url: &str) -> bool {
    use std::sync::atomic::{AtomicBool, Ordering};
    static STARTED: AtomicBool = AtomicBool::new(false);
    if STARTED.load(Ordering::Acquire) {
        return false;
    }
    let Some(port) = loopback_port(url) else {
        return false;
    };
    load_seat_env();
    let Some(home) = packset_core::home::named_home() else {
        return false;
    };
    let Some(bin) = daemon_binary() else {
        return false;
    };
    if STARTED.swap(true, Ordering::AcqRel) {
        return false;
    }
    spawn_daemon(&bin, &home, port)
}

/// `packsetd`, if this seat has one.
fn daemon_binary() -> Option<PathBuf> {
    if let Some(named) = env::var_os("PACKSET_BIN").filter(|value| !value.is_empty()) {
        let path = PathBuf::from(named);
        if path.is_file() {
            return Some(path);
        }
    }
    if let Some(beside) = env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("packsetd")))
        .filter(|path| path.is_file())
    {
        return Some(beside);
    }
    let paths = env::var_os("PATH")?;
    env::split_paths(&paths)
        .map(|dir| dir.join("packsetd"))
        .find(|path| path.is_file())
}

/// Spawn `bin` on `port` for `home`. The child leaves the caller's session
/// on Unix so the client's exit does not take the writer with it.
fn spawn_daemon(bin: &std::path::Path, home: &std::path::Path, port: u16) -> bool {
    use std::process::{Command, Stdio};
    let mut cmd = Command::new(bin);
    cmd.arg("--home")
        .arg(home)
        .arg("--port")
        .arg(port.to_string())
        .stdin(Stdio::null());
    if let Ok(log) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(home.join("packsetd.log"))
    {
        if let Ok(errs) = log.try_clone() {
            cmd.stdout(Stdio::from(log)).stderr(Stdio::from(errs));
        }
    } else {
        cmd.stdout(Stdio::null()).stderr(Stdio::null());
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: `pre_exec` runs in the forked child before exec. `setsid`
        // there detaches the writer from this client's session.
        unsafe {
            cmd.pre_exec(|| {
                extern "C" {
                    fn setsid() -> i32;
                }
                if setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    cmd.spawn().is_ok()
}

/// `request` with this seat's token as a bearer header. A caller that speaks
/// to the writer outside [`PacksetClient`] wraps its request in this.
///
/// The token stays home when another user's process holds the writer's
/// loopback port: anyone can answer `/health` with `packsetd ok`, and a
/// listener that got there first would otherwise collect the token.
pub fn authorize(request: ureq::Request) -> ureq::Request {
    if foreign_listener(request.url()) {
        return request;
    }
    match token() {
        Some(t) => request.set("Authorization", &format!("Bearer {t}")),
        None => request,
    }
}

/// `PACKSET_PORT=<free> packset ensure` for a pack that cannot use `url`'s port.
///
/// `packset stop` is not the command. From this home it stops the writer
/// already listening there.
fn second_port_command(url: &str) -> String {
    let avoid = loopback_port(url).unwrap_or(DEFAULT_PORT);
    format!("PACKSET_PORT={} packset ensure", suggest_port(avoid))
}

/// A port this process can bind, other than `avoid`.
fn suggest_port(avoid: u16) -> u16 {
    let mut candidate = if avoid > 1023 {
        avoid.wrapping_add(1)
    } else {
        DEFAULT_PORT.wrapping_add(1)
    };
    if candidate == 0 {
        candidate = DEFAULT_PORT.wrapping_add(1);
    }
    for _ in 0..64 {
        if candidate != avoid && candidate != 0 && bindable(candidate) {
            return candidate;
        }
        candidate = candidate.wrapping_add(1);
        if candidate == 0 {
            candidate = DEFAULT_PORT.wrapping_add(1);
        }
    }
    std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .ok()
        .and_then(|listener| listener.local_addr().ok())
        .map(|addr| addr.port())
        .filter(|port| *port != 0 && *port != avoid)
        .unwrap_or(DEFAULT_PORT.wrapping_add(1))
}

fn bindable(port: u16) -> bool {
    std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).is_ok()
}

/// The port of a loopback `url`, `None` for any other host.
///
/// The foreign-listener check is Linux only. Starting a local writer uses
/// the same parse on every host.
fn loopback_port(url: &str) -> Option<u16> {
    let rest = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) if !port.contains(']') => (host, port.parse().ok()?),
        _ => (authority, 80),
    };
    matches!(host, "127.0.0.1" | "localhost" | "[::1]").then_some(port)
}

/// The owners of the sockets listening on `port`, from one `/proc/net/tcp`
/// or `tcp6` table: local address is the second column, state the fourth,
/// uid the eighth.
#[cfg(target_os = "linux")]
fn listen_uids(table: &str, port: u16) -> Vec<u32> {
    table
        .lines()
        .skip(1)
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let local = fields.get(1)?;
            if fields.get(3) != Some(&"0A") {
                return None;
            }
            let hex = local.rsplit(':').next()?;
            if u16::from_str_radix(hex, 16).ok()? != port {
                return None;
            }
            fields.get(7)?.parse().ok()
        })
        .collect()
}

/// Whether every socket listening on the loopback port of `url` belongs to
/// a user other than this one. Unknown is not foreign: off Linux, or when
/// the tables cannot be read, the token goes as before.
fn foreign_listener(url: &str) -> bool {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        let Some(port) = loopback_port(url) else {
            return false;
        };
        let Ok(me) = std::fs::metadata("/proc/self").map(|m| m.uid()) else {
            return false;
        };
        let owners: Vec<u32> = ["/proc/net/tcp", "/proc/net/tcp6"]
            .iter()
            .filter_map(|t| std::fs::read_to_string(t).ok())
            .flat_map(|text| listen_uids(&text, port))
            .collect();
        !owners.is_empty() && owners.iter().all(|uid| *uid != me)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = url;
        false
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("packset url missing")]
    NoUrl,
    #[error("http: {0}")]
    Http(#[from] Box<ureq::Error>),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("bad response: {0}")]
    Bad(String),
    /// A sentence the writer already wrote for a person.
    #[error("{0}")]
    Sentence(String),
    /// The writer refused this seat. One sentence, with the next command.
    #[error("{0}")]
    Refused(String),
    /// The writer was down or busy for the whole budget. One sentence.
    #[error("{0}")]
    Unavailable(String),
}

#[derive(Debug, Clone)]
pub struct PacksetClient {
    base: String,
    /// A workspace pinned by the caller; `None` reads the environment and
    /// the working directory.
    workspace: Option<String>,
    /// When set, a refused loopback connection may start the local writer
    /// and is retried inside the budget. A read-only caller turns it off:
    /// a down writer is the answer, not a process to spawn.
    autostart: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Hit {
    pub id: Option<String>,
    pub text: String,
    #[serde(default)]
    pub score: f64,
    #[serde(default)]
    pub kind: String,
    /// When the memory was written, the writer's clock, RFC 3339. Absent
    /// on card paragraphs, which have no clock.
    #[serde(default)]
    pub ts: Option<String>,
    /// How many of the panel's ballots named this hit, and how many ran.
    /// Two of three is agreement; one of three is one scorer's opinion.
    /// The atom's entities: `seat:<name>` names the seat that wrote it,
    /// `persona:<name>` a persona's own claim, `habit:<name>` a reading.
    #[serde(default)]
    pub entities: Vec<String>,
    #[serde(default)]
    pub ballots: Option<u32>,
    #[serde(default)]
    pub of: Option<u32>,
    /// The cross-encoder score when the second stage scored this hit.
    /// Absent, or null, when it did not.
    #[serde(default)]
    pub rerank_score: Option<f64>,
    /// Labels on the claim, `flag:credential-shaped` and the caller's own.
    /// Empty when the hit has none, including a writer that omits the field.
    #[serde(default)]
    pub labels: Vec<String>,
}

/// One search. `rerank` and `rank` are the stage names the writer echoed.
/// Either is absent when an older writer omits the field. `wait_ms`,
/// `wait_reason`, and `command` are set when the query ranked by words
/// after waiting out the encoder, and absent on any other answer.
#[derive(Debug, Clone)]
pub struct SearchAnswer {
    pub hits: Vec<Hit>,
    pub rerank: Option<String>,
    pub rank: Option<String>,
    /// Milliseconds the query waited for the encoder.
    pub wait_ms: Option<u64>,
    /// Why the query ranked by words: a held slot, a load, or a down encoder.
    pub wait_reason: Option<String>,
    /// One command to run, such as `packset status`.
    pub command: Option<String>,
}

/// A status the writer answered, as the error a person reads.
fn from_status(url: &str, code: u16, reason: &str) -> Error {
    let reason = reason.trim();
    if code == 401 {
        return Error::Refused(format!(
            "{url}: 401: this pack's token was refused; the writer on this port belongs to another pack. A second pack needs its own port: {}",
            second_port_command(url)
        ));
    }
    if reason.is_empty() {
        return Error::Bad(format!("{url}: status code {code}"));
    }
    // `no current atom` is already the sentence. The URL and the status
    // code are how the client got it, not something to print.
    if reason.starts_with("no current atom") {
        return Error::Sentence(reason.to_string());
    }
    Error::Bad(format!("{url}: {code}: {reason}"))
}

/// A refusal, carrying the reason the writer gave in its body.
fn refused(url: &str, e: Box<ureq::Error>) -> Error {
    match *e {
        ureq::Error::Status(code, response) => {
            let reason = if is_capnp_media(response.header("Content-Type")) {
                let mut bytes = Vec::new();
                let _ = response.into_reader().read_to_end(&mut bytes);
                decode_http_envelope(&bytes)
                    .ok()
                    .and_then(|(_, v)| v.get("error").and_then(|r| r.as_str()).map(str::to_string))
                    .unwrap_or_default()
            } else {
                let text = response.into_string().unwrap_or_default();
                serde_json::from_str::<serde_json::Value>(&text)
                    .ok()
                    .and_then(|v| v.get("error").and_then(|r| r.as_str()).map(str::to_string))
                    .unwrap_or(text)
            };
            from_status(url, code, &reason)
        }
        other => Error::Http(Box::new(other)),
    }
}

impl PacksetClient {
    pub fn new(base: impl Into<String>) -> Self {
        let mut base = base.into();
        while base.ends_with('/') {
            base.pop();
        }
        Self {
            base,
            workspace: None,
            autostart: true,
        }
    }

    /// Do not start a local writer, and do not retry a refused connection.
    ///
    /// The default client may spawn `packsetd` when `PACKSET_HOME` names a
    /// home. A surface that only reads must not: two tools calling at once
    /// would each try, and a down writer would look like a slow one.
    #[must_use]
    pub fn without_autostart(mut self) -> Self {
        self.autostart = false;
        self
    }

    fn refusal(&self) -> Refused {
        if self.autostart {
            Refused::Retry
        } else {
            Refused::Once
        }
    }

    fn exchange(
        &self,
        req: ureq::Request,
        body: Option<&serde_json::Value>,
        budget: Duration,
    ) -> Result<ureq::Response, Attempt> {
        dispatch(req, body, budget, self.refusal())
    }

    fn exchange_api(
        &self,
        req: ureq::Request,
        body: Option<&serde_json::Value>,
        budget: Duration,
    ) -> Result<ureq::Response, Attempt> {
        dispatch_api(req, body, budget, self.refusal())
    }

    /// Pin the workspace this client speaks for, ahead of `PACKSET_WORKSPACE`
    /// and the working directory. A seat that is one memory across every
    /// repository it works in sets this once.
    #[must_use]
    pub fn with_workspace(mut self, workspace: impl Into<String>) -> Self {
        let workspace = workspace.into();
        self.workspace = (!workspace.is_empty()).then_some(workspace);
        self
    }

    /// The writer the seat talks to, with nothing set: `PACKSET_URL`
    /// (`INSIDE_MEMORY_URL` is an alias), else the loopback port the command
    /// line starts a writer on, `PACKSET_PORT` (`LJOS_MEM_PORT`) or 8761.
    /// `PACKSET_URL=off` is the one way to have no pack.
    pub fn from_env() -> Result<Self, Error> {
        load_seat_env();
        let url = env::var("PACKSET_URL")
            .or_else(|_| env::var("INSIDE_MEMORY_URL"))
            .ok()
            .filter(|url| !url.is_empty());
        match url {
            Some(url) if url == "off" => Err(Error::NoUrl),
            Some(url) => Ok(Self::new(url)),
            None => Ok(Self::new(format!("http://127.0.0.1:{}", default_port()))),
        }
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    pub fn workspace(&self) -> String {
        if let Some(w) = &self.workspace {
            return w.clone();
        }
        if let Ok(w) = env::var("PACKSET_WORKSPACE") {
            if !w.is_empty() {
                return w;
            }
        }
        let cwd = env::var("HOSTSEAT_WORKSPACE")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(std::path::PathBuf::from)
            .or_else(|| env::current_dir().ok())
            .unwrap_or_else(|| std::path::PathBuf::from("."));
        self.workspace_for_cwd(&cwd)
    }

    /// Workspace id from `/v1/identity` for `cwd`, or `dir:<abs>` if that call fails.
    pub fn workspace_for_cwd(&self, cwd: &std::path::Path) -> String {
        let abs = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
        let url = format!("{}/v1/identity", self.base);
        let val = self
            .exchange_api(
                authorize(http_agent().get(&url)).query("cwd", abs.to_string_lossy().as_ref()),
                None,
                timeout(),
            )
            .ok()
            .and_then(|r| decode_response_value(r).ok());
        if let Some(val) = val {
            if let Some(ws) = val.get("workspace").and_then(|v| v.as_str()) {
                if !ws.is_empty() {
                    return ws.to_string();
                }
            }
        }
        format!("dir:{}", abs.display())
    }

    pub fn health(&self) -> Result<String, Error> {
        let url = format!("{}/health", self.base);
        let body = self
            .exchange(authorize(http_agent().get(&url)), None, timeout())
            .map_err(|e| into_error(&url, e))?
            .into_string()?;
        Ok(body)
    }

    /// One `/health` probe. A refused connection is the answer: this does
    /// not retry it and does not start a writer. `packset stop` uses it.
    ///
    /// # Errors
    ///
    /// The request's, including a writer that is not listening.
    pub fn health_once(&self) -> Result<String, Error> {
        self.health_once_within(timeout())
    }

    /// [`Self::health_once`] with the caller's budget.
    ///
    /// `packset ensure` waits a few seconds for a writer that has bound its
    /// port and not yet answered. The process-wide timeout is thirty
    /// seconds, and a probe that uses it holds the startup past its budget
    /// whenever the accept succeeds and the response does not come.
    ///
    /// # Errors
    ///
    /// The request's, including a writer that is not listening and one that
    /// does not answer inside `budget`.
    pub fn health_once_within(&self, budget: Duration) -> Result<String, Error> {
        let url = format!("{}/health", self.base);
        let body = dispatch(
            authorize(http_agent().get(&url)),
            None,
            budget.max(Duration::from_millis(1)),
            Refused::Once,
        )
        .map_err(|e| into_error(&url, e))?
        .into_string()?;
        Ok(body)
    }

    /// One `/health` request inside `budget`. Unlike [`Self::health_once`],
    /// a 429 or a 503 is the answer too: this sends one request and does not
    /// start a writer. `packset health` uses it.
    ///
    /// # Errors
    ///
    /// The request's, including a writer that is not listening, one that
    /// answers with an error status, and one that does not answer inside
    /// `budget`.
    pub fn health_probe(&self, budget: Duration) -> Result<String, Error> {
        let url = format!("{}/health", self.base);
        let body = probe(authorize(http_agent().get(&url)), budget)
            .map_err(|e| into_error(&url, e))?
            .into_string()?;
        Ok(body)
    }

    /// Queue depth, shed counts (`query_encoder_waits_shed`) and the current
    /// limits. `line` is `ok`, or `busy, retrying` when work is waiting.
    ///
    /// # Errors
    ///
    /// The request's, or a body that is not JSON.
    pub fn stats(&self) -> Result<serde_json::Value, Error> {
        let url = format!("{}/stats", self.base);
        let body: serde_json::Value = self
            .exchange(authorize(http_agent().get(&url)), None, timeout())
            .map_err(|e| into_error(&url, e))?
            .into_json()?;
        Ok(body)
    }

    pub fn get_atom(&self, workspace: &str, id: &str) -> Result<serde_json::Value, Error> {
        let encoded = path_seg(id);
        let url = format!("{}/v1/atoms/{encoded}", self.base);
        let resp = match self.exchange_api(
            authorize(http_agent().get(&url)).query("workspace", workspace),
            None,
            timeout(),
        ) {
            Ok(resp) => resp,
            Err(Attempt::Ureq(e)) if matches!(*e, ureq::Error::Status(404, _)) => {
                return Err(Error::Bad(format!("no atom {id}")));
            }
            Err(e) => return Err(into_error(&url, e)),
        };
        decode_response_value(resp)
    }

    pub fn list_atoms(&self, workspace: &str) -> Result<Vec<serde_json::Value>, Error> {
        self.atoms_as_of(workspace, None)
    }

    /// Live-now atoms, or the ones that were live at `as_of`.
    ///
    /// # Errors
    ///
    /// The request's, or a body that is not JSON or Cap'n Proto.
    pub fn atoms_as_of(
        &self,
        workspace: &str,
        as_of: Option<&str>,
    ) -> Result<Vec<serde_json::Value>, Error> {
        let url = format!("{}/v1/atoms", self.base);
        let mut req = authorize(http_agent().get(&url)).query("workspace", workspace);
        if let Some(at) = as_of {
            req = req.query("as_of", at);
        }
        let resp = self
            .exchange_api(req, None, timeout())
            .map_err(|e| into_error(&url, e))?;
        let mut body = decode_response_value(resp)?;
        let atoms = body
            .get_mut("atoms")
            .map(serde_json::Value::take)
            .unwrap_or(serde_json::Value::Array(vec![]));
        Ok(serde_json::from_value(atoms)?)
    }

    /// [`Self::atoms_as_of`] without the dense vectors, for a reader of
    /// texts, review clocks or rules: the vectors are most of the bytes. A
    /// writer older than the `embedding=omit` query sends them anyway.
    ///
    /// # Errors
    ///
    /// The pack not answering, or an answer that is not atoms.
    pub fn atoms_without_vectors(
        &self,
        workspace: &str,
        as_of: Option<&str>,
    ) -> Result<Vec<serde_json::Value>, Error> {
        let url = format!("{}/v1/atoms", self.base);
        let mut req = authorize(http_agent().get(&url))
            .query("workspace", workspace)
            .query("embedding", "omit");
        if let Some(at) = as_of {
            req = req.query("as_of", at);
        }
        let resp = self
            .exchange_api(req, None, timeout())
            .map_err(|e| into_error(&url, e))?;
        let mut body = decode_response_value(resp)?;
        let atoms = body
            .get_mut("atoms")
            .map(serde_json::Value::take)
            .unwrap_or(serde_json::Value::Array(vec![]));
        Ok(serde_json::from_value(atoms)?)
    }

    pub fn search(&self, workspace: &str, q: &str, limit: u32) -> Result<Vec<Hit>, Error> {
        self.search_as_of(workspace, q, limit, None)
    }

    /// Ranked hits, optionally over the atoms that were live at `as_of`.
    ///
    /// # Errors
    ///
    /// The request's, or a body that is not JSON or Cap'n Proto.
    pub fn search_as_of(
        &self,
        workspace: &str,
        q: &str,
        limit: u32,
        as_of: Option<&str>,
    ) -> Result<Vec<Hit>, Error> {
        self.search_opts(workspace, q, limit, as_of, false)
    }

    /// Ranked hits, optionally dated and optionally through the measured
    /// cross-encoder stage.
    ///
    /// Off by default. On, the writer spends a forward pass per candidate and
    /// the request waits for that rather than the usual five-second budget.
    ///
    /// # Errors
    ///
    /// The request's, or a body that is not a hit list.
    pub fn search_opts(
        &self,
        workspace: &str,
        q: &str,
        limit: u32,
        as_of: Option<&str>,
        rerank: bool,
    ) -> Result<Vec<Hit>, Error> {
        Ok(self
            .search_ranked(workspace, q, limit, as_of, rerank, None)?
            .hits)
    }

    /// [`Self::search_opts`] with a rank. `Some("relevance")` asks for the
    /// top k by lexical, BM25 and cosine, with no half-life and no
    /// retrievability. `None` leaves the shipped order. An older writer
    /// ignores the parameter; `GET /v1/status` lists `search.ranks` when
    /// this writer honours it.
    ///
    /// # Errors
    ///
    /// The request's, including a rank the writer refuses, or a body that
    /// is not a hit list.
    pub fn search_ranked(
        &self,
        workspace: &str,
        q: &str,
        limit: u32,
        as_of: Option<&str>,
        rerank: bool,
        rank: Option<&str>,
    ) -> Result<SearchAnswer, Error> {
        let url = format!("{}/v1/search", self.base);
        let budget = if rerank {
            Duration::from_secs(60).max(timeout())
        } else {
            timeout()
        };
        let mut req = authorize(http_agent().get(&url))
            .query("workspace", workspace)
            .query("q", q)
            .query("limit", &limit.to_string());
        if let Some(at) = as_of {
            req = req.query("as_of", at);
        }
        if rerank {
            req = req.query("rerank", "1");
        }
        if let Some(rank) = rank.map(str::trim).filter(|s| !s.is_empty()) {
            req = req.query("rank", rank);
        }
        let resp =
            dispatch_api(req, None, budget, Refused::Once).map_err(|e| into_error(&url, e))?;
        let body = decode_response_value(resp)?;
        let hits = body
            .get("hits")
            .cloned()
            .unwrap_or(serde_json::Value::Array(vec![]));
        let named = |key: &str| {
            body.get(key)
                .and_then(serde_json::Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        };
        Ok(SearchAnswer {
            hits: serde_json::from_value(hits)?,
            rerank: named("rerank"),
            rank: named("rank"),
            wait_ms: body.get("wait_ms").and_then(serde_json::Value::as_u64),
            wait_reason: named("wait_reason"),
            command: named("command"),
        })
    }

    /// Seat home, atom counts by kind, pin, index and embedder.
    ///
    /// While the encoder is loading, `embedder.remaining_ms` is the
    /// estimated milliseconds left. The field is absent once the encoder
    /// is answering or unavailable. While the encoder does not answer,
    /// `embedder.failure` says why.
    ///
    /// # Errors
    ///
    /// The request's, or a body that is not JSON or Cap'n Proto.
    pub fn status(&self, workspace: Option<&str>) -> Result<serde_json::Value, Error> {
        self.status_within(workspace, timeout())
    }

    /// [`Self::status`] with the caller's budget, for a caller that acts on
    /// a writer which may not answer: `packset stop` ends one that hangs.
    ///
    /// # Errors
    ///
    /// The request's, including a writer that does not answer inside
    /// `budget`, or a body that is not JSON or Cap'n Proto.
    pub fn status_within(
        &self,
        workspace: Option<&str>,
        budget: Duration,
    ) -> Result<serde_json::Value, Error> {
        let url = format!("{}/v1/status", self.base);
        let mut req = authorize(http_agent().get(&url));
        if let Some(workspace) = workspace {
            req = req.query("workspace", workspace);
        }
        let resp = self
            .exchange_api(req, None, budget)
            .map_err(|e| into_error(&url, e))?;
        decode_response_value(resp)
    }

    /// The set a workspace is pinned to.
    ///
    /// # Errors
    ///
    /// The request's, or a body that is not JSON or Cap'n Proto.
    pub fn pin(&self, workspace: &str) -> Result<serde_json::Value, Error> {
        let url = format!("{}/v1/pin", self.base);
        let resp = self
            .exchange_api(
                authorize(http_agent().get(&url)).query("workspace", workspace),
                None,
                timeout(),
            )
            .map_err(|e| into_error(&url, e))?;
        decode_response_value(resp)
    }

    /// Pin a workspace to a set.
    ///
    /// # Errors
    ///
    /// The request's, or a body that is not JSON or Cap'n Proto.
    pub fn set_pin(&self, workspace: &str, name: &str) -> Result<serde_json::Value, Error> {
        let url = format!("{}/v1/pin", self.base);
        let resp = self
            .exchange_api(
                authorize(http_write_agent().put(&url)),
                Some(&serde_json::json!({ "workspace": workspace, "set": name, "name": name })),
                timeout(),
            )
            .map_err(|e| into_error(&url, e))?;
        decode_response_value(resp)
    }

    /// The deed accessions a workspace's live atoms cite, sorted.
    ///
    /// The accession is the only identifier crossing the tracker, the pack and
    /// the deed store, so this is what `deedar evidence -` reads.
    ///
    /// # Errors
    ///
    /// The request's, or a body that is not JSON or Cap'n Proto.
    pub fn accessions(&self, workspace: &str) -> Result<Vec<String>, Error> {
        let url = format!("{}/v1/accessions", self.base);
        let resp = self
            .exchange_api(
                authorize(http_agent().get(&url)).query("workspace", workspace),
                None,
                timeout(),
            )
            .map_err(|e| into_error(&url, e))?;
        let body = decode_response_value(resp)?;
        let found = body
            .get("accessions")
            .cloned()
            .unwrap_or(serde_json::Value::Array(vec![]));
        Ok(serde_json::from_value(found)?)
    }
    /// Every live atom in a workspace.
    ///
    /// The bodies, not the join keys: this is what a handover carries when
    /// somebody is given what the seat learned rather than only what it cites.
    ///
    /// # Errors
    ///
    /// The request's, or a body that is not JSON or Cap'n Proto.
    pub fn atoms(&self, workspace: &str) -> Result<Vec<serde_json::Value>, Error> {
        self.atoms_as_of(workspace, None)
    }

    /// The live atoms of one kind in a workspace: personas, trust rows,
    /// habits, without the rest of the pack.
    ///
    /// # Errors
    ///
    /// The request's, or a body that is not JSON or Cap'n Proto.
    pub fn atoms_of_kind(
        &self,
        workspace: &str,
        kind: &str,
    ) -> Result<Vec<serde_json::Value>, Error> {
        let url = format!("{}/v1/atoms", self.base);
        let resp = self
            .exchange_api(
                authorize(http_agent().get(&url))
                    .query("workspace", workspace)
                    .query("kind", kind),
                None,
                timeout(),
            )
            .map_err(|e| into_error(&url, e))?;
        let body = decode_response_value(resp)?;
        Ok(body
            .get("atoms")
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    /// The live atoms in a workspace that cite one deed accession.
    ///
    /// # Errors
    ///
    /// The request's, or a body that is not JSON or Cap'n Proto.
    pub fn citers(
        &self,
        workspace: &str,
        accession: &str,
    ) -> Result<Vec<serde_json::Value>, Error> {
        let url = format!("{}/v1/citers", self.base);
        let resp = self
            .exchange_api(
                authorize(http_agent().get(&url))
                    .query("workspace", workspace)
                    .query("accession", accession),
                None,
                timeout(),
            )
            .map_err(|e| into_error(&url, e))?;
        let body = decode_response_value(resp)?;
        let found = body
            .get("atoms")
            .cloned()
            .unwrap_or(serde_json::Value::Array(vec![]));
        Ok(serde_json::from_value(found)?)
    }

    /// Tombstone one atom. The daemon keeps the record and drops the index
    /// entry, so a forgotten atom stops being recalled without the pack losing
    /// the fact that it once held it.
    ///
    /// `why` is the deed accession that withdrew the claim, or the plain-text
    /// reason when the seat has no accession. An accession is stored as
    /// `retracted_by`. Plain text is stored as `why_text`, and the answer
    /// carries one `warning` line. The retraction and what it retracted read
    /// back together either way.
    ///
    /// # Errors
    ///
    /// [`Error::Bad`] when the workspace does not hold that atom, else the
    /// request's or a body that is not JSON or Cap'n Proto.
    pub fn delete_atom(
        &self,
        workspace: &str,
        id: &str,
        why: Option<&str>,
    ) -> Result<serde_json::Value, Error> {
        let url = format!("{}/v1/atoms/delete", self.base);
        let mut body = serde_json::json!({
            "workspace": workspace,
            "id": id,
        });
        if let Some(accession) = why {
            body["why"] = serde_json::Value::String(accession.to_string());
        }
        let resp = match self.exchange_api(
            authorize(http_write_agent().post(&url)),
            Some(&body),
            timeout(),
        ) {
            Ok(resp) => resp,
            Err(Attempt::Ureq(e)) if matches!(*e, ureq::Error::Status(404, _)) => {
                return Err(Error::Bad(format!("no atom {id}")));
            }
            Err(e) => return Err(into_error(&url, e)),
        };
        decode_response_value(resp)
    }

    /// Move one atom along the review clock: recalled, or lapsed.
    pub fn grade(
        &self,
        workspace: &str,
        id: &str,
        recalled: bool,
    ) -> Result<serde_json::Value, Error> {
        let url = format!("{}/v1/grade", self.base);
        let resp = self
            .exchange_api(
                authorize(http_write_agent().post(&url)),
                Some(&serde_json::json!({
                    "workspace": workspace,
                    "id": id,
                    "recalled": recalled,
                })),
                timeout(),
            )
            .map_err(|e| into_error(&url, e))?;
        decode_response_value(resp)
    }

    /// The link graph's communities, largest first.
    /// The claims the link graph turns on, highest first.
    pub fn hubs(&self, workspace: &str, limit: usize) -> Result<serde_json::Value, Error> {
        let url = format!("{}/v1/hubs", self.base);
        let resp = self
            .exchange_api(
                authorize(http_agent().get(&url))
                    .query("workspace", workspace)
                    .query("limit", &limit.to_string()),
                None,
                timeout(),
            )
            .map_err(|e| into_error(&url, e))?;
        decode_response_value(resp)
    }

    pub fn islands(&self, workspace: &str) -> Result<serde_json::Value, Error> {
        let url = format!("{}/v1/islands", self.base);
        let resp = self
            .exchange_api(
                authorize(http_agent().get(&url)).query("workspace", workspace),
                None,
                timeout(),
            )
            .map_err(|e| into_error(&url, e))?;
        decode_response_value(resp)
    }

    /// Claims that fired together: their links gain weight.
    pub fn fire(&self, workspace: &str, ids: &[String]) -> Result<serde_json::Value, Error> {
        self.fire_as(workspace, ids, None)
    }

    /// [`Self::fire`] through a persona's lens: the weights move under its
    /// name and the seat's stand.
    ///
    /// # Errors
    ///
    /// The request's, or a body that is not JSON or Cap'n Proto.
    pub fn fire_as(
        &self,
        workspace: &str,
        ids: &[String],
        lens: Option<&str>,
    ) -> Result<serde_json::Value, Error> {
        let url = format!("{}/v1/fire", self.base);
        let resp = self.exchange_api(
            authorize(http_write_agent().post(&url)),
            Some(
                &serde_json::json!({"workspace": workspace, "ids": ids, "as": lens.unwrap_or("")}),
            ),
            timeout(),
        )
        .map_err(|e| into_error(&url, e))?;
        decode_response_value(resp)
    }

    /// Consolidate the workspace: every claim that replaces an earlier one
    /// closes it (the write-time rule, run over what is held). `apply`
    /// false reports the pairs and writes nothing.
    pub fn consolidate(&self, workspace: &str, apply: bool) -> Result<serde_json::Value, Error> {
        let url = format!("{}/v1/consolidate", self.base);
        let resp = self
            .exchange_api(
                authorize(http_write_agent().post(&url)),
                Some(&serde_json::json!({"workspace": workspace, "apply": apply})),
                timeout(),
            )
            .map_err(|e| into_error(&url, e))?;
        decode_response_value(resp)
    }

    /// Sweep a workspace for neglect: reviews left due past twice their
    /// interval lapse, and the third miss forgets a never-recalled lesson.
    ///
    /// # Errors
    ///
    /// The request's, or a body that is not JSON or Cap'n Proto.
    pub fn sweep(&self, workspace: &str) -> Result<serde_json::Value, Error> {
        let url = format!("{}/v1/sweep", self.base);
        let resp = self
            .exchange_api(
                authorize(http_write_agent().post(&url)),
                Some(&serde_json::json!({"workspace": workspace})),
                timeout(),
            )
            .map_err(|e| into_error(&url, e))?;
        decode_response_value(resp)
    }

    /// Drop a scratch workspace's live atoms, no deed; its tombstones stay.
    /// Retraction stays [`Self::delete_atom`]; this is what a per-run
    /// scratch workspace calls on its way out.
    ///
    /// # Errors
    ///
    /// The request's, or a body that is not JSON or Cap'n Proto.
    pub fn forget_workspace(&self, workspace: &str) -> Result<serde_json::Value, Error> {
        let url = format!("{}/v1/forget", self.base);
        let resp = self
            .exchange_api(
                authorize(http_write_agent().post(&url)),
                Some(&serde_json::json!({"workspace": workspace})),
                timeout(),
            )
            .map_err(|e| into_error(&url, e))?;
        decode_response_value(resp)
    }

    /// The memories a cue activates, strongest first; with `fire`, the top
    /// of them fire together.
    pub fn activate(
        &self,
        workspace: &str,
        q: &str,
        limit: u32,
        fire: bool,
    ) -> Result<serde_json::Value, Error> {
        self.activate_as(workspace, q, limit, fire, None)
    }

    /// [`Self::activate`] through a persona's lens: the spread follows the
    /// weights that persona wrote, and a fire writes them.
    ///
    /// # Errors
    ///
    /// The request's, or a body that is not JSON or Cap'n Proto.
    pub fn activate_as(
        &self,
        workspace: &str,
        q: &str,
        limit: u32,
        fire: bool,
        lens: Option<&str>,
    ) -> Result<serde_json::Value, Error> {
        self.activate_mode(workspace, q, limit, fire, lens, None)
    }

    /// [`Self::activate_as`] with an explicit activation mode (`"spread"` or
    /// `"ppr"` for Personalized PageRank).
    ///
    /// # Errors
    ///
    /// The request's, or a body that is not JSON or Cap'n Proto.
    pub fn activate_mode(
        &self,
        workspace: &str,
        q: &str,
        limit: u32,
        fire: bool,
        lens: Option<&str>,
        mode: Option<&str>,
    ) -> Result<serde_json::Value, Error> {
        let url = format!("{}/v1/activate", self.base);
        let mut req = authorize(http_agent().get(&url))
            .query("workspace", workspace)
            .query("q", q)
            .query("limit", &limit.to_string())
            .query("fire", if fire { "1" } else { "0" });
        if let Some(name) = lens.filter(|n| !n.trim().is_empty()) {
            req = req.query("as", name);
        }
        if let Some(mode) = mode.filter(|m| !m.trim().is_empty()) {
            req = req.query("mode", mode);
        }
        let resp = self
            .exchange_api(req, None, timeout())
            .map_err(|e| into_error(&url, e))?;
        decode_response_value(resp)
    }

    /// The live atoms of one named set in a workspace: a persona's own
    /// conclusions, a pinned slice.
    ///
    /// # Errors
    ///
    /// The request's, or a body that is not JSON or Cap'n Proto.
    pub fn atoms_in_set(
        &self,
        workspace: &str,
        set: &str,
    ) -> Result<Vec<serde_json::Value>, Error> {
        let url = format!("{}/v1/pack", self.base);
        let resp = self
            .exchange_api(
                authorize(http_agent().get(&url))
                    .query("workspace", workspace)
                    .query("set", set),
                None,
                timeout(),
            )
            .map_err(|e| into_error(&url, e))?;
        let body = decode_response_value(resp)?;
        Ok(body
            .get("atoms")
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    pub fn post_atom(&self, atom: &serde_json::Value) -> Result<serde_json::Value, Error> {
        let url = format!("{}/v1/atoms", self.base);
        let resp = self
            .exchange_api(
                authorize(http_write_agent().post(&url)),
                Some(atom),
                timeout(),
            )
            .map_err(|e| into_error(&url, e))?;
        decode_response_value(resp)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[allow(dead_code)]
    mod support {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../test_support/harness.rs"
        ));
    }

    // Both workspace tests below rewrite process-global environment, so
    // they hold this lock: without it the runner's parallel threads
    // interleave one test's set-and-restore with the other's read, and
    // the suite fails one run in five on a polluted read.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn a_missing_atom_is_a_plain_sentence() {
        let err = from_status(
            "http://127.0.0.1:8761/v1/grade",
            400,
            "no current atom nope",
        );
        assert_eq!(err.to_string(), "no current atom nope");
        assert!(!err.to_string().contains("bad response"), "{err}");
        let other = from_status(
            "http://127.0.0.1:8761/v1/grade",
            400,
            "as_of must be a timestamp",
        );
        assert!(other.to_string().starts_with("bad response:"), "{other}");
        assert!(other.to_string().contains("400"), "{other}");
    }

    #[test]
    fn a_status_probe_sends_the_bearer_and_does_not_count_a_refusal() {
        let req = atoms_listing_request("hammer-1", Some("abcdef"));
        assert!(req.starts_with("GET /v1/atoms?workspace=hammer-1&embedding=omit HTTP/1.1\r\n"));
        assert!(req.contains("Authorization: Bearer abcdef\r\n"), "{req}");
        assert!(req.ends_with("\r\n\r\n"), "{req}");
        let bare = atoms_listing_request("hammer-1", None);
        assert!(!bare.contains("Authorization"), "{bare}");
        let blank = atoms_listing_request("hammer-1", Some("  "));
        assert!(!blank.contains("Authorization"), "{blank}");
        assert!(listing_answered(b"HTTP/1.1 200 OK\r\n"));
        assert!(!listing_answered(
            b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 3\r\n\r\nno\n"
        ));
    }

    #[test]
    fn only_a_loopback_url_has_a_port_to_check() {
        assert_eq!(loopback_port("http://127.0.0.1:8761/health"), Some(8761));
        assert_eq!(loopback_port("http://localhost:18462"), Some(18462));
        assert_eq!(loopback_port("http://[::1]:8761/v1/search?q=a"), Some(8761));
        assert_eq!(loopback_port("http://127.0.0.1/health"), Some(80));
        assert_eq!(loopback_port("http://example.org:8761/"), None);
        assert_eq!(loopback_port("http://[::1]/"), Some(80));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_owner_of_a_listening_port_is_read_off_the_table() {
        let table = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0100007F:223A 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1001        0 4242 1 0 100 0 0 10 0
   1: 0100007F:223A 0100007F:9C40 01 00000000:00000000 00:00000000 00000000  1000        0 4343 1 0 20 4 30 10 -1
   2: 0100007F:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 4444 1 0 100 0 0 10 0
";
        assert_eq!(listen_uids(table, 8762), vec![1001], "only the listener");
        assert_eq!(listen_uids(table, 8080), vec![1000]);
        assert!(listen_uids(table, 9).is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_port_this_user_holds_is_not_foreign() {
        let held = support::bind();
        let port = held.local_addr().unwrap().port();
        assert!(!foreign_listener(&format!(
            "http://127.0.0.1:{port}/health"
        )));
        drop(held);
        assert!(
            !foreign_listener(&format!("http://127.0.0.1:{port}/health")),
            "nobody listening is not foreign"
        );
    }

    #[test]
    fn resolved_workspace_reads_ljos_env_not_default() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("packset-ljos-env-{}", std::process::id()));
        std::fs::create_dir_all(dir.join(".config/ljos")).unwrap();
        std::fs::write(
            dir.join(".config/ljos/env"),
            "PACKSET_WORKSPACE=git:example.com/seat/notes\n",
        )
        .unwrap();
        let old_home = env::var("HOME").ok();
        let old_ws = env::var("PACKSET_WORKSPACE").ok();
        unsafe {
            env::remove_var("PACKSET_WORKSPACE");
            env::set_var("HOME", &dir);
        }
        let got = resolved_workspace();
        unsafe {
            match old_home {
                Some(h) => env::set_var("HOME", h),
                None => env::remove_var("HOME"),
            }
            match old_ws {
                Some(w) => env::set_var("PACKSET_WORKSPACE", w),
                None => env::remove_var("PACKSET_WORKSPACE"),
            }
        }
        assert_eq!(got, "git:example.com/seat/notes");
    }

    #[test]
    fn resolved_workspace_without_env_is_seat_not_default() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("packset-no-ljos-env-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let old_home = env::var("HOME").ok();
        let old_ws = env::var("PACKSET_WORKSPACE").ok();
        unsafe {
            env::remove_var("PACKSET_WORKSPACE");
            env::set_var("HOME", &dir);
        }
        let got = resolved_workspace();
        unsafe {
            match old_home {
                Some(h) => env::set_var("HOME", h),
                None => env::remove_var("HOME"),
            }
            match old_ws {
                Some(w) => env::set_var("PACKSET_WORKSPACE", w),
                None => env::remove_var("PACKSET_WORKSPACE"),
            }
        }
        assert_eq!(got, "seat");
        assert_ne!(got, "default");
    }

    /// A writer that answers busy to its first `busy` requests and counts every
    /// request. `retry_after` is the `Retry-After` value, in seconds, when
    /// the writer sends one.
    fn busy_for(
        busy: usize,
        retry_after: Option<u64>,
    ) -> (
        PacksetClient,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) {
        busy_body(busy, retry_after, r#"{"error":"busy"}"#)
    }

    /// [`busy_for`] with `error` as the 503 body.
    fn busy_body(
        busy: usize,
        retry_after: Option<u64>,
        error: &str,
    ) -> (
        PacksetClient,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::sync::atomic::Ordering;
        let listener = support::bind();
        let client = PacksetClient::new(format!("http://{}", listener.local_addr().unwrap()));
        let seen = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = std::sync::Arc::clone(&seen);
        let error = error.to_string();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(&stream);
                let mut length = 0;
                let mut line = String::new();
                while reader.read_line(&mut line).is_ok_and(|n| n > 2) {
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = v.trim().parse().unwrap_or(0);
                    }
                    line.clear();
                }
                let mut body = vec![0u8; length];
                let _ = reader.read_exact(&mut body);
                let (status, text) = if counted.fetch_add(1, Ordering::SeqCst) < busy {
                    ("503 Service Unavailable", error.as_str())
                } else {
                    ("200 OK", r#"{"ok":true}"#)
                };
                let retry = retry_after
                    .map(|secs| format!("Retry-After: {secs}\r\n"))
                    .unwrap_or_default();
                let _ = (&stream).write_all(
                    format!(
                        "HTTP/1.1 {status}\r\n{retry}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                        text.len()
                    )
                    .as_bytes(),
                );
            }
        });
        (client, seen)
    }

    #[test]
    fn a_busy_writer_is_asked_again_for_a_read_and_a_write() {
        use std::sync::atomic::Ordering;
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (client, seen) = busy_for(2, None);
        assert_eq!(client.status(None).unwrap()["ok"], true);
        assert_eq!(seen.load(Ordering::SeqCst), 3);
        let (client, seen) = busy_for(1, None);
        let stored = client
            .post_atom(&serde_json::json!({"text": "one write", "workspace": "w"}))
            .unwrap();
        assert_eq!(stored["ok"], true);
        assert_eq!(
            seen.load(Ordering::SeqCst),
            2,
            "the write was not sent again"
        );
    }

    #[test]
    fn a_busy_prefix_is_printed_once_and_the_pressure_line_says_what_is_next() {
        let next = "memory pressure; wait, then run the command again";
        let once = one_busy_line(next);
        assert_eq!(once, format!("packsetd is busy: {next}."));
        assert_eq!(once.matches("packsetd is busy").count(), 1, "{once}");
        let doubled = one_busy_line(&format!("packsetd is busy: packsetd is busy: {next}"));
        assert_eq!(doubled, once, "{doubled}");
        let already = one_busy_line(&format!("packsetd is busy: {next}"));
        assert_eq!(already, once, "{already}");
        let large = one_busy_line(
            "packsetd is busy: memory pressure; a large write is shed. Wait, or send a smaller write",
        );
        assert_eq!(
            large,
            "packsetd is busy: memory pressure; a large write is shed. Wait, or send a smaller write."
        );
        assert_eq!(large.matches("packsetd is busy").count(), 1, "{large}");
        assert!(large.contains("send a smaller write"), "{large}");
        assert_eq!(one_busy_line("packsetd is busy."), "packsetd is busy.");
        assert_eq!(one_busy_line("busy"), "packsetd is busy.");
    }

    /// The writer already prefixes the 503. The client must not prefix it again.
    #[test]
    fn a_writer_busy_body_keeps_one_prefix_and_the_next_step() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let old = env::var_os("PACKSET_TIMEOUT_MS");
        unsafe { env::set_var("PACKSET_TIMEOUT_MS", "700") };
        let (client, seen) = busy_body(
            usize::MAX,
            Some(1),
            r#"{"error":"packsetd is busy: packsetd is busy: memory pressure; wait, then run the command again"}"#,
        );
        let err = client.status(None).unwrap_err().to_string();
        unsafe {
            match old {
                Some(value) => env::set_var("PACKSET_TIMEOUT_MS", value),
                None => env::remove_var("PACKSET_TIMEOUT_MS"),
            }
        }
        assert_eq!(
            err,
            "packsetd is busy: memory pressure; wait, then run the command again."
        );
        assert_eq!(err.matches("packsetd is busy").count(), 1, "{err}");
        assert!(err.contains("wait, then run the command again"), "{err}");
        assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 1, "{err}");
    }

    #[test]
    fn a_writer_that_stays_busy_fails_in_one_sentence() {
        use std::sync::atomic::Ordering;
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let old = env::var_os("PACKSET_TIMEOUT_MS");
        unsafe { env::set_var("PACKSET_TIMEOUT_MS", "700") };
        let (client, seen) = busy_for(usize::MAX, None);
        let err = client.status(None).unwrap_err().to_string();
        unsafe {
            match old {
                Some(value) => env::set_var("PACKSET_TIMEOUT_MS", value),
                None => env::remove_var("PACKSET_TIMEOUT_MS"),
            }
        }
        assert_eq!(err, "packsetd is busy.", "{err}");
        assert!(
            !err.contains("os error") && !err.contains("status code"),
            "{err}"
        );
        // The count is the waits that fit in 700 ms, not how long this host
        // took to read each 503.
        assert_eq!(
            seen.load(Ordering::SeqCst),
            usize::try_from(attempts_in(Duration::from_millis(700))).unwrap(),
            "{err}"
        );
    }

    #[test]
    fn a_refused_local_writer_that_will_not_start_is_one_sentence_at_once() {
        use std::time::Instant;
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("packset-down-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let saved = save_env(&[
            "HOME",
            "PACKSET_HOME",
            "LJOS_HOME",
            "LJOS_INSIDE_MEMORY_HOME",
            "PACKSET_BIN",
            "PACKSET_TIMEOUT_MS",
        ]);
        unsafe {
            env::set_var("HOME", &dir);
            env::remove_var("PACKSET_HOME");
            env::remove_var("LJOS_HOME");
            env::remove_var("LJOS_INSIDE_MEMORY_HOME");
            env::remove_var("PACKSET_BIN");
            env::set_var("PACKSET_TIMEOUT_MS", "30000");
        }
        let port = support::free_port();
        let client = PacksetClient::new(format!("http://127.0.0.1:{port}"));
        let started = Instant::now();
        let err = client.status(None).unwrap_err().to_string();
        let took = started.elapsed();
        restore_env(saved);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            err,
            format!("writer is not running on 127.0.0.1:{port}; packset ensure starts it"),
            "{err}"
        );
        assert!(
            took < Duration::from_secs(2),
            "a local writer that will not start waited out the budget: {took:?}"
        );
    }

    #[test]
    fn a_search_answers_a_refused_connection_at_once() {
        use std::time::Instant;
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let saved = save_env(&["PACKSET_TIMEOUT_MS", "PACKSET_HOME", "PACKSET_BIN"]);
        unsafe {
            env::set_var("PACKSET_TIMEOUT_MS", "30000");
            env::remove_var("PACKSET_HOME");
            env::remove_var("PACKSET_BIN");
        }
        let port = support::free_port();
        let client = PacksetClient::new(format!("http://127.0.0.1:{port}"));
        let started = Instant::now();
        let err = client
            .search_ranked("demo", "ballots", 10, None, false, None)
            .unwrap_err()
            .to_string();
        let took = started.elapsed();
        restore_env(saved);
        assert_eq!(
            err,
            format!("writer is not running on 127.0.0.1:{port}; packset ensure starts it"),
            "{err}"
        );
        assert!(
            took < Duration::from_secs(5),
            "a refusal waited out the budget: {took:?} {err}"
        );
    }

    /// A read-only client must not spawn a writer when the home is set.
    /// The default client does, and two callers would each try.
    #[test]
    fn a_read_only_client_does_not_start_a_writer() {
        use std::time::Instant;
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!(
            "packset-no-start-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let home = dir.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let log = dir.join("starts");
        let stub = dir.join("packsetd-stub");
        support::write_executable(
            &stub,
            format!("#!/bin/sh\necho start >> \"{}\"\n", log.display()),
        );
        let saved = save_env(&[
            "HOME",
            "PACKSET_HOME",
            "LJOS_HOME",
            "LJOS_INSIDE_MEMORY_HOME",
            "PACKSET_BIN",
            "PACKSET_TIMEOUT_MS",
            "PACKSET_TOKEN",
        ]);
        unsafe {
            env::set_var("HOME", &dir);
            env::set_var("PACKSET_HOME", &home);
            env::remove_var("LJOS_HOME");
            env::remove_var("LJOS_INSIDE_MEMORY_HOME");
            env::remove_var("PACKSET_TOKEN");
            env::set_var("PACKSET_BIN", &stub);
            env::set_var("PACKSET_TIMEOUT_MS", "30000");
        }
        let port = support::free_port();
        let client = PacksetClient::new(format!("http://127.0.0.1:{port}")).without_autostart();
        let started = Instant::now();
        let err = client.status(None).unwrap_err().to_string();
        let took = started.elapsed();
        restore_env(saved);
        let wrote = std::fs::read_to_string(&log).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            err,
            format!("writer is not running on 127.0.0.1:{port}; packset ensure starts it"),
            "{err}"
        );
        assert!(
            wrote.is_empty(),
            "a read-only client started a writer: {wrote}"
        );
        assert!(
            took < Duration::from_secs(2),
            "a read-only refusal waited: {took:?}"
        );
    }

    /// The first read dies because the socket closes with no status line.
    /// A GET is asked once more. The second answer is the one returned.
    #[test]
    fn a_reset_get_is_asked_once_more() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::Shutdown;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let saved = save_env(&["PACKSET_TIMEOUT_MS", "PACKSET_HOME", "PACKSET_BIN"]);
        unsafe {
            env::set_var("PACKSET_TIMEOUT_MS", "2000");
            env::remove_var("PACKSET_HOME");
            env::remove_var("PACKSET_BIN");
        }
        let listener = support::bind();
        let client = PacksetClient::new(format!("http://{}", listener.local_addr().unwrap()));
        let seen = std::sync::Arc::new(AtomicUsize::new(0));
        let counted = std::sync::Arc::clone(&seen);
        listener.set_nonblocking(true).unwrap();
        std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while std::time::Instant::now() < deadline && counted.load(Ordering::SeqCst) < 2 {
                let stream = match listener.accept() {
                    Ok((stream, _)) => stream,
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(_) => break,
                };
                let n = counted.fetch_add(1, Ordering::SeqCst);
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
                let mut reader = BufReader::new(&stream);
                let mut line = String::new();
                while reader.read_line(&mut line).is_ok_and(|n| n > 2) {
                    line.clear();
                }
                if n == 0 {
                    let _ = stream.shutdown(Shutdown::Both);
                    continue;
                }
                let text = r#"{"ok":true}"#;
                let _ = (&stream).write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                        text.len()
                    )
                    .as_bytes(),
                );
            }
        });
        let body = client.status(None).expect("the second ask should answer");
        restore_env(saved);
        assert_eq!(body["ok"], true, "{body}");
        assert_eq!(
            seen.load(Ordering::SeqCst),
            2,
            "the reset was not asked again"
        );
    }

    /// A listener that accepts and never answers must not spend the
    /// process-wide timeout. The caller passes the budget.
    #[test]
    fn a_silent_accept_stops_at_the_probe_budget() {
        use std::time::Instant;
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let saved = save_env(&["PACKSET_TIMEOUT_MS"]);
        unsafe { env::set_var("PACKSET_TIMEOUT_MS", "30000") };
        let listener = support::bind();
        let client = PacksetClient::new(format!("http://{}", listener.local_addr().unwrap()));
        let started = Instant::now();
        let err = client
            .health_once_within(Duration::from_millis(200))
            .unwrap_err();
        let took = started.elapsed();
        restore_env(saved);
        drop(listener);
        assert!(
            took < Duration::from_secs(2),
            "probe used the long budget: {took:?} {err}"
        );
        assert!(!err.to_string().contains("not running"), "{err}");
    }

    #[test]
    fn a_down_local_writer_is_started_once() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!(
            "packset-autostart-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let home = dir.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let log = dir.join("starts");
        let stub = dir.join("packsetd-stub");
        support::write_executable(
            &stub,
            format!(
                "#!/bin/sh\necho start >> \"{}\"\necho pid $$ >> \"{}\"\nexec python3 - \"$@\" << 'PY'\nimport sys\nargs = sys.argv[1:]\nport = int(args[args.index('--port') + 1])\nhome = args[args.index('--home') + 1]\nfrom http.server import BaseHTTPRequestHandler, HTTPServer\nclass Handler(BaseHTTPRequestHandler):\n    def do_GET(self):\n        body = b'{{\"ok\":true}}'\n        self.send_response(200)\n        self.send_header('Content-Type', 'application/json')\n        self.send_header('Content-Length', str(len(body)))\n        self.end_headers()\n        self.wfile.write(body)\n    def log_message(self, *args):\n        pass\nHTTPServer(('127.0.0.1', port), Handler).serve_forever()\nPY\n",
                log.display(),
                log.display(),
            ),
        );
        let saved = save_env(&[
            "HOME",
            "PACKSET_HOME",
            "LJOS_HOME",
            "LJOS_INSIDE_MEMORY_HOME",
            "PACKSET_BIN",
            "PACKSET_TIMEOUT_MS",
            "PACKSET_TOKEN",
        ]);
        unsafe {
            env::set_var("HOME", &dir);
            env::set_var("PACKSET_HOME", &home);
            env::remove_var("LJOS_HOME");
            env::remove_var("LJOS_INSIDE_MEMORY_HOME");
            env::remove_var("PACKSET_TOKEN");
            env::set_var("PACKSET_BIN", &stub);
            env::set_var("PACKSET_TIMEOUT_MS", "5000");
        }
        let reap = Reap(log.clone());
        let port = support::free_port();
        let client = PacksetClient::new(format!("http://127.0.0.1:{port}"));
        let body = client.status(None).expect("the stub should answer");
        let text = std::fs::read_to_string(&log).unwrap_or_default();
        drop(reap);
        restore_env(saved);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(body["ok"], true, "{body}");
        assert_eq!(
            text.lines().filter(|line| *line == "start").count(),
            1,
            "{text}"
        );
    }

    fn save_env(keys: &[&str]) -> Vec<(String, Option<std::ffi::OsString>)> {
        keys.iter()
            .map(|key| ((*key).to_string(), env::var_os(key)))
            .collect()
    }

    fn restore_env(saved: Vec<(String, Option<std::ffi::OsString>)>) {
        for (key, value) in saved {
            unsafe {
                match value {
                    Some(value) => env::set_var(key, value),
                    None => env::remove_var(key),
                }
            }
        }
    }

    /// Kills every pid the autostart stub wrote, including when the test fails.
    struct Reap(std::path::PathBuf);

    impl Drop for Reap {
        fn drop(&mut self) {
            let Ok(text) = std::fs::read_to_string(&self.0) else {
                return;
            };
            for line in text.lines() {
                let Some(pid) = line.strip_prefix("pid ") else {
                    continue;
                };
                let _ = std::process::Command::new("kill")
                    .args(["-9", pid.trim()])
                    .status();
            }
        }
    }

    /// Room for the first wait and not the second: 50 ms fits in 100 ms,
    /// and 50 + 150 ms does not.
    const BUDGET: Duration = Duration::from_millis(100);

    /// A 100 ms budget leaves no room for the 150 ms wait. The time handed
    /// in is the waits already taken. A round trip does not move it.
    #[test]
    fn the_retries_stop_where_the_budget_does() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let old = env::var_os("PACKSET_TIMEOUT_MS");
        unsafe { env::set_var("PACKSET_TIMEOUT_MS", BUDGET.as_millis().to_string()) };
        let budget = timeout();
        unsafe {
            match old {
                Some(v) => env::set_var("PACKSET_TIMEOUT_MS", v),
                None => env::remove_var("PACKSET_TIMEOUT_MS"),
            }
        }
        assert_eq!(budget, BUDGET);
        let second = BUSY_WAIT * BUSY_GROWTH;
        assert!(
            ask_again(Duration::ZERO, BUSY_WAIT, budget),
            "the first wait did not fit"
        );
        assert!(!ask_again(BUSY_WAIT, second, budget), "the second wait fit");
        assert!(
            !ask_again(budget - BUSY_WAIT, BUSY_WAIT, budget),
            "a first round trip that spent the room was followed by a wait"
        );
    }

    /// 50 ms fits in 51 and not in 50. 50 + 150 + 450 fits in 700, and the
    /// next wait, 1350 ms, does not. The same numbers on every host.
    #[test]
    fn the_attempt_count_is_the_waits_that_fit_the_budget() {
        assert_eq!(attempts_in(Duration::from_millis(50)), 1);
        assert_eq!(attempts_in(Duration::from_millis(51)), 2);
        assert_eq!(attempts_in(Duration::from_millis(100)), 2);
        assert_eq!(attempts_in(Duration::from_millis(700)), 4);
        assert_eq!(attempts_in(Duration::from_secs(30)), 10);
    }

    /// `Retry-After` longer than the budget is not waited. The shorter
    /// backoff is not used in its place.
    #[test]
    fn a_retry_after_past_the_budget_is_not_waited() {
        let budget = Duration::from_millis(700);
        assert!(pause_for(
            BUSY_WAIT,
            Some(Duration::from_secs(1)),
            Duration::ZERO,
            budget,
            0
        )
        .is_none());
        let inside = pause_for(BUSY_WAIT, None, Duration::ZERO, budget, 0).unwrap();
        assert_eq!(inside.charge, BUSY_WAIT);
        assert!(inside.sleep >= BUSY_WAIT / 2 && inside.sleep <= BUSY_WAIT);
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let old = env::var_os("PACKSET_TIMEOUT_MS");
        unsafe { env::set_var("PACKSET_TIMEOUT_MS", "700") };
        let (client, seen) = busy_for(usize::MAX, Some(1));
        let err = client.status(None).unwrap_err().to_string();
        unsafe {
            match old {
                Some(value) => env::set_var("PACKSET_TIMEOUT_MS", value),
                None => env::remove_var("PACKSET_TIMEOUT_MS"),
            }
        }
        assert_eq!(err, "packsetd is busy.", "{err}");
        assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 1, "{err}");
    }

    /// One second fits in a three-second budget, so the second ask waits
    /// for it. Jitter keeps the wait under that second and over half of it.
    #[test]
    fn a_retry_after_inside_the_budget_is_waited() {
        use std::time::Instant;
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let old = env::var_os("PACKSET_TIMEOUT_MS");
        unsafe { env::set_var("PACKSET_TIMEOUT_MS", "3000") };
        let (client, seen) = busy_for(1, Some(1));
        let started = Instant::now();
        let body = client.status(None).unwrap();
        let took = started.elapsed();
        unsafe {
            match old {
                Some(value) => env::set_var("PACKSET_TIMEOUT_MS", value),
                None => env::remove_var("PACKSET_TIMEOUT_MS"),
            }
        }
        assert_eq!(body["ok"], true, "{body}");
        assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert!(
            took >= Duration::from_millis(400),
            "Retry-After was not waited: {took:?}"
        );
        assert!(took < Duration::from_secs(3), "{took:?}");
    }

    #[test]
    fn a_reset_keep_alive_is_asked_again_for_a_get() {
        use std::io::{BufRead, BufReader, Write};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let _env = ENV_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let listener = support::bind();
        let client = PacksetClient::new(format!("http://{}", listener.local_addr().unwrap()));
        let seen = std::sync::Arc::new(AtomicUsize::new(0));
        let count = std::sync::Arc::clone(&seen);
        std::thread::spawn(move || {
            for _ in 0..2 {
                let Ok((stream, _)) = listener.accept() else {
                    return;
                };
                let n = count.fetch_add(1, Ordering::SeqCst);
                let mut reader = BufReader::new(&stream);
                let mut line = String::new();
                while reader.read_line(&mut line).is_ok_and(|got| got > 2) {
                    line.clear();
                }
                if n == 0 {
                    drop(reader);
                    drop(stream);
                    continue;
                }
                let text = r#"{"live":1}"#;
                let _ = (&stream).write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                        text.len()
                    )
                    .as_bytes(),
                );
            }
        });
        let body = client
            .status(None)
            .expect("a reset GET was not asked again");
        assert_eq!(body["live"], 1);
        assert!(
            seen.load(Ordering::SeqCst) >= 2,
            "the reset socket was reused instead of opened again"
        );
    }

    #[test]
    fn a_request_carries_the_end_of_its_budget() {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::Shutdown;
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let listener = support::bind();
        let client = PacksetClient::new(format!("http://{}", listener.local_addr().unwrap()));
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut reader = BufReader::new(&stream);
            let mut deadline = String::new();
            let mut length = 0usize;
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) if line.trim().is_empty() => break,
                    Ok(_) => {
                        let lower = line.to_ascii_lowercase();
                        if let Some(value) = lower.strip_prefix("x-packset-deadline:") {
                            deadline = value.trim().to_string();
                        } else if let Some(value) = lower.strip_prefix("content-length:") {
                            length = value.trim().parse().unwrap_or(0);
                        }
                    }
                }
            }
            // The body is read before the reply. Closing with it unread
            // resets the connection, and the client reports a header error.
            let mut body = vec![0u8; length];
            let read = reader.read_exact(&mut body);
            drop(reader);
            let _ = tx.send(deadline);
            if read.is_err() {
                return;
            }
            let text = r#"{"ok":true}"#;
            let _ = (&stream).write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                    text.len()
                )
                .as_bytes(),
            );
            let _ = (&stream).flush();
            let _ = stream.shutdown(Shutdown::Write);
            let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
            let mut discard = [0u8; 256];
            loop {
                match (&stream).read(&mut discard) {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
        });
        let before = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis();
        let body = client.status(None).unwrap();
        let header = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let stamp: u128 = header.parse().unwrap();
        assert_eq!(body["ok"], true, "{body}");
        assert!(stamp > before, "{stamp} <= {before}");
        assert!(stamp < before + 60_000, "{stamp} is not this budget");
    }

    #[test]
    fn set_pin_sends_set_field_and_decodes_capnp_response() {
        use packset_core::wire::{decode_http_request_map, encode_http_envelope};
        use std::io::{BufRead, BufReader, Read, Write};
        let _env = ENV_LOCK.lock().unwrap();
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let client = PacksetClient::new(format!("http://{}", listener.local_addr().unwrap()));
        let handle = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(&stream);
            let mut length = 0usize;
            let mut content_type = String::new();
            let mut accept = String::new();
            let mut line = String::new();
            while reader.read_line(&mut line).is_ok_and(|n| n > 2) {
                let lower = line.to_ascii_lowercase();
                if let Some(v) = lower.strip_prefix("content-length:") {
                    length = v.trim().parse().unwrap_or(0);
                } else if let Some(v) = lower.strip_prefix("content-type:") {
                    content_type = v.trim().to_string();
                } else if let Some(v) = lower.strip_prefix("accept:") {
                    accept = v.trim().to_string();
                }
                line.clear();
            }
            let mut body = vec![0u8; length];
            reader.read_exact(&mut body).unwrap();
            assert!(is_capnp_media(Some(&content_type)), "{content_type}");
            assert!(is_capnp_media(Some(&accept)), "{accept}");
            let map = decode_http_request_map(&body).unwrap();
            assert_eq!(map.get("workspace").and_then(|v| v.as_str()), Some("seat"));
            assert_eq!(map.get("set").and_then(|v| v.as_str()), Some("review"));
            let reply = encode_http_envelope(
                200,
                "/v1/pin",
                &serde_json::json!({"workspace": "seat", "set": "review"}),
            )
            .unwrap();
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {CAPNP_CONTENT_TYPE}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                reply.len()
            );
            (&stream).write_all(head.as_bytes()).unwrap();
            (&stream).write_all(&reply).unwrap();
        });
        let got = client.set_pin("seat", "review").unwrap();
        handle.join().unwrap();
        assert_eq!(got["set"], "review");
    }

    #[test]
    fn capnp_error_and_legacy_json_fallback_work() {
        use packset_core::wire::encode_http_envelope;
        use std::io::{BufRead, BufReader, Read, Write};
        let _env = ENV_LOCK.lock().unwrap();

        // 1. Cap'n Proto error envelope is decoded cleanly by refused().
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let client = PacksetClient::new(format!("http://{}", listener.local_addr().unwrap()));
        let handle = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(&stream);
            let mut line = String::new();
            while reader.read_line(&mut line).is_ok_and(|n| n > 2) {
                line.clear();
            }
            let reply =
                encode_http_envelope(400, "/v1/search", &serde_json::json!({"error": "bad rank"}))
                    .unwrap();
            let head = format!(
                "HTTP/1.1 400 Bad Request\r\nContent-Type: {CAPNP_CONTENT_TYPE}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                reply.len()
            );
            (&stream).write_all(head.as_bytes()).unwrap();
            (&stream).write_all(&reply).unwrap();
        });
        let err = client.search("seat", "q", 5).unwrap_err().to_string();
        handle.join().unwrap();
        assert!(err.contains("400") && err.contains("bad rank"), "{err}");

        // 2. Legacy JSON-only server returning 400 on capnp body gets retried as JSON.
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let client = PacksetClient::new(format!("http://{}", listener.local_addr().unwrap()));
        let handle = std::thread::spawn(move || {
            for attempt in 0..2 {
                let (stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(&stream);
                let mut length = 0usize;
                let mut content_type = String::new();
                let mut line = String::new();
                while reader.read_line(&mut line).is_ok_and(|n| n > 2) {
                    let lower = line.to_ascii_lowercase();
                    if let Some(v) = lower.strip_prefix("content-length:") {
                        length = v.trim().parse().unwrap_or(0);
                    } else if let Some(v) = lower.strip_prefix("content-type:") {
                        content_type = v.trim().to_string();
                    }
                    line.clear();
                }
                let mut body = vec![0u8; length];
                reader.read_exact(&mut body).unwrap();
                if attempt == 0 {
                    assert!(is_capnp_media(Some(&content_type)));
                    let err_body = r#"{"error":"invalid json"}"#;
                    let resp = format!(
                        "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{err_body}",
                        err_body.len()
                    );
                    (&stream).write_all(resp.as_bytes()).unwrap();
                } else {
                    assert!(
                        content_type.starts_with("application/json"),
                        "{content_type}"
                    );
                    let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    assert_eq!(parsed["set"], "ops");
                    let ok_body = r#"{"workspace":"seat","set":"ops"}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{ok_body}",
                        ok_body.len()
                    );
                    (&stream).write_all(resp.as_bytes()).unwrap();
                }
            }
        });
        let got = client.set_pin("seat", "ops").unwrap();
        handle.join().unwrap();
        assert_eq!(got["set"], "ops");
    }
}
