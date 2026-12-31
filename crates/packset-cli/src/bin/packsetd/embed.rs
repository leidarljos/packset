//! The dense projection as a kept child process (`packset-embed`), one per
//! direction. An absent encoder is a supported state: every failure falls
//! back to the lexical scorers. `INSIDE_EMBED=off` and `--no-embed` are
//! that state on purpose: no child is started. A vector is derivable from
//! the text, never the store. The writer starts the child when it binds
//! its listener ([`warm_at_listen`]). A search waits [`QUERY_ENCODER_WAIT`]
//! for that load, and for the child a later search starts after an idle stop.

use std::cell::Cell;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::mpsc::sync_channel;
use std::sync::{Condvar, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime};

use packset_core::wire::{
    read_embed_response, write_embed_request, EmbedReq, EmbedReqPayload, EmbedRespPayload,
};
use serde_json::{json, Value};

/// Environment variables naming the encoder.
pub const BIN_VARS: &[&str] = &["PACKSET_EMBED"];

/// Whether this seat runs the encoder.
///
/// On unless the seat turns it off. `INSIDE_EMBED` set to `off`, `0`,
/// `none`, `false` or `no` is the environment form; `packsetd --no-embed`
/// is the flag. Those spellings are the ones the other host switches
/// already take (`PACKSET_STEM` takes `off`, `0`, `no` and `false`; the
/// caps take `off` and `none`), so a seat does not learn a second dialect
/// for this one variable. Unset means on: a pack that has an encoder keeps
/// the dense ballot.
#[must_use]
pub fn enabled() -> bool {
    let raw = std::env::var("INSIDE_EMBED").unwrap_or_else(|_| "on".into());
    !encoder_switched_off(no_embed_flag(), &raw)
}

/// `--no-embed` on this process. The arguments do not change after start.
fn no_embed_flag() -> bool {
    static FLAG: OnceLock<bool> = OnceLock::new();
    *FLAG.get_or_init(|| std::env::args().any(|arg| arg == "--no-embed"))
}

/// The one switch, split so a test can name the flag without the process
/// having been started with it.
fn encoder_switched_off(no_embed_flag: bool, env_raw: &str) -> bool {
    no_embed_flag
        || matches!(
            env_raw.trim().to_ascii_lowercase().as_str(),
            "0" | "off" | "none" | "false" | "no"
        )
}

/// The encoder binary this seat would run: `PACKSET_EMBED`, else beside the
/// writer, else on `PATH`. An explicit variable always wins over the kept
/// discovery below, so a seat or test that names an encoder never sees
/// the cache. A seat that switched the encoder off has nothing to run:
/// this returns before either lookup, so no caller starts a child.
#[must_use]
pub fn binary() -> Option<PathBuf> {
    if !enabled() {
        return None;
    }
    for var in BIN_VARS {
        if let Some(raw) = std::env::var_os(var) {
            let path = PathBuf::from(raw);
            if is_executable(&path) {
                return Some(path);
            }
        }
    }
    found_binary()
}

/// The discovery every call used to repeat: the binary beside this one
/// and the name on `PATH`. A binary found there does not move under a
/// running writer, so it is kept for good and a burst of searches does
/// not walk the filesystem per request. A miss is kept for
/// [`LOOK_AGAIN`]: a binary can be installed after the writer starts.
fn found_binary() -> Option<PathBuf> {
    static FOUND: Kept = Kept::new(LOOK_AGAIN);
    FOUND.get(discover)
}

/// How long a miss is kept before discovery walks again. A burst of
/// searches in one sitting shares one walk of `PATH`. Five seconds covers
/// that burst, and a binary installed during the sitting is found on the
/// next question.
pub const LOOK_AGAIN: Duration = Duration::from_secs(5);

/// The last answer, found or not, and when.
pub struct Kept {
    again: Duration,
    seen: Mutex<Option<(std::time::Instant, Option<PathBuf>)>>,
}

impl Kept {
    pub const fn new(again: Duration) -> Self {
        Self {
            again,
            seen: Mutex::new(None),
        }
    }

    /// The kept answer, or `discover`'s when there is none to keep.
    pub fn get(&self, discover: impl FnOnce() -> Option<PathBuf>) -> Option<PathBuf> {
        let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        match &*seen {
            Some((_, Some(found))) => return Some(found.clone()),
            Some((at, None)) if at.elapsed() < self.again => return None,
            _ => {}
        }
        let found = discover();
        *seen = Some((std::time::Instant::now(), found.clone()));
        found
    }
}

/// The three places a seat puts the encoder when no variable names it.
fn discover() -> Option<PathBuf> {
    discover_on(std::env::var_os("PATH"))
}

/// `discover`'s lookup, with `path_var` in place of the process `PATH`.
fn discover_on(path_var: Option<std::ffi::OsString>) -> Option<PathBuf> {
    let here = std::env::current_exe().ok()?;
    // Beside this binary, which is where a seat that installs the pair puts it.
    if let Some(beside) = here
        .parent()
        .map(|dir| dir.join("packset-embed"))
        .filter(|path| is_executable(path))
    {
        return Some(beside);
    }
    if let Some(root) = here.parent().and_then(Path::parent).and_then(Path::parent) {
        for candidate in [
            root.join("bin/packset-embed"),
            root.join("crates/packset-embed/target/release/packset-embed"),
        ] {
            if is_executable(&candidate) {
                return Some(candidate);
            }
        }
    }
    which_in(path_var, "packset-embed")
}

#[cfg(test)]
fn which(name: &str) -> Option<PathBuf> {
    which_in(std::env::var_os("PATH"), name)
}

/// An executable `name` in one directory of `path_var`.
fn which_in(path_var: Option<std::ffi::OsString>, name: &str) -> Option<PathBuf> {
    let paths = path_var?;
    std::env::split_paths(&paths)
        .map(|dir| dir.join(name))
        .find(|path| is_executable(path))
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

/// Lines of a child's stderr copied into the log when it exits before
/// answering. The dynamic linker writes one line per missing symbol.
/// Eight covers that report. Anything further is drained and dropped.
const ENCODER_STDERR_LINES: usize = 8;

/// Bytes of that stderr copied into the log. The loader's lines are short.
/// The cap stops one endless line from growing the note.
const ENCODER_STDERR_BYTES: usize = 1024;

/// A running encoder: one child, Cap'n Proto binary frames or JSON lines.
struct Encoder {
    path: PathBuf,
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<std::process::ChildStdout>,
    capnp: bool,
    /// First lines of stderr, joined once the child has exited.
    /// `None` for a child this process did not spawn, or after the join.
    stderr_thread: Option<JoinHandle<String>>,
}

type ProbeKey = (PathBuf, Option<SystemTime>, u64);

fn probe_cache() -> &'static Mutex<HashMap<ProbeKey, bool>> {
    static CACHE: OnceLock<Mutex<HashMap<ProbeKey, bool>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// How long `--capnp-probe` is allowed to run before we assume the encoder is
/// an older binary or wrapper that ignores unknown flags and starts loading.
const CAPNP_PROBE_TIMEOUT: Duration = Duration::from_millis(500);

fn run_capnp_probe(binary: &Path) -> bool {
    let mut child = match Command::new(binary)
        .arg("--capnp-probe")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return false,
    };
    let deadline = std::time::Instant::now() + CAPNP_PROBE_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return false;
                }
                let mut buf = String::new();
                if let Some(stdout) = child.stdout.take() {
                    use std::io::Read as _;
                    let _ = stdout.take(64).read_to_string(&mut buf);
                }
                return buf.trim() == "capnp";
            }
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return false;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

/// Whether `binary` speaks binary Cap'n Proto framing (`--capnp`).
///
/// Controlled by `PACKSET_EMBED_WIRE=capnp|json`; otherwise probed once per
/// binary `(path, mtime, len)` via `--capnp-probe` with closed stdin and a
/// short deadline so an older or custom wrapper never stalls startup.
fn supports_capnp(binary: &Path) -> bool {
    if let Ok(raw) = std::env::var("PACKSET_EMBED_WIRE") {
        let mode = raw.trim();
        if mode.eq_ignore_ascii_case("json") {
            return false;
        }
        if mode.eq_ignore_ascii_case("capnp") {
            return true;
        }
    }
    let meta = std::fs::metadata(binary).ok();
    let key: ProbeKey = (
        binary.to_path_buf(),
        meta.as_ref().and_then(|m| m.modified().ok()),
        meta.as_ref().map_or(0, std::fs::Metadata::len),
    );
    if let Ok(cache) = probe_cache().lock() {
        if let Some(&answer) = cache.get(&key) {
            return answer;
        }
    }
    let supported = run_capnp_probe(binary);
    if let Ok(mut cache) = probe_cache().lock() {
        cache.insert(key, supported);
    }
    supported
}

/// First lines of `pipe`, then read the rest so a chatty child cannot fill
/// the pipe and block. Returns when the child closes stderr.
fn collect_stderr(pipe: ChildStderr) -> String {
    let mut reader = BufReader::new(pipe);
    let mut out = String::new();
    let mut kept_lines = 0usize;
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let keep = kept_lines < ENCODER_STDERR_LINES
                    && out.len().saturating_add(n) <= ENCODER_STDERR_BYTES;
                if keep {
                    out.push_str(&line);
                    kept_lines += 1;
                } else {
                    kept_lines = ENCODER_STDERR_LINES;
                }
            }
        }
    }
    out
}

fn spawn(binary: &Path, args: &[&str]) -> Option<Encoder> {
    let capnp = supports_capnp(binary);
    let mut cmd = Command::new(binary);
    cmd.args(args);
    if capnp {
        cmd.arg("--capnp");
    }
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let stdin = child.stdin.take()?;
    let stdout = child.stdout.take()?;
    let stderr = child.stderr.take()?;
    let mut running = Encoder::from_child_io_mode(child, stdin, stdout, capnp);
    running.path = binary.to_path_buf();
    running.stderr_thread = Some(std::thread::spawn(move || collect_stderr(stderr)));
    Some(running)
}

impl Encoder {
    #[cfg(test)]
    fn from_child_io(child: Child, stdin: ChildStdin, stdout: std::process::ChildStdout) -> Self {
        Self::from_child_io_mode(child, stdin, stdout, false)
    }

    fn from_child_io_mode(
        child: Child,
        stdin: ChildStdin,
        stdout: std::process::ChildStdout,
        capnp: bool,
    ) -> Self {
        Self {
            path: PathBuf::new(),
            child,
            stdin,
            stdout: BufReader::new(stdout),
            capnp,
            stderr_thread: None,
        }
    }

    fn ask_capnp(&mut self, req: &EmbedReq) -> Option<EmbedRespPayload> {
        write_embed_request(&mut self.stdin, req).ok()?;
        if !wait_stdout_ready(&self.stdout, embed_io_timeout()) {
            let _ = self.child.kill();
            return None;
        }
        let resp = read_embed_response(&mut self.stdout).ok()??;
        Some(resp.payload)
    }

    fn start(binary: &Path, query: bool) -> Option<Self> {
        // One child encodes both sides. `--query` is still accepted by the
        // binary for old callers; this writer sends `query` per request instead.
        let _ = query;
        spawn(binary, &[])
    }

    fn start_rerank(binary: &Path) -> Option<Self> {
        spawn(binary, &["--rerank"])
    }

    /// One question against many candidates, one score each; the child packs
    /// the batch into one forward pass.
    fn rerank(&mut self, question: &str, candidates: &[String]) -> Option<Vec<f32>> {
        if self.capnp {
            let payload = self.ask_capnp(&EmbedReq {
                id: "q".into(),
                query: true,
                payload: EmbedReqPayload::Rerank {
                    question: question.to_string(),
                    candidates: candidates.to_vec(),
                },
            })?;
            return match payload {
                EmbedRespPayload::Scores(scores) if scores.len() == candidates.len() => {
                    Some(scores)
                }
                _ => None,
            };
        }
        let asked = serde_json::json!({ "id": "q", "q": question, "d": candidates });
        let reply = self.ask_json(&asked.to_string())?;
        let parsed: Value = serde_json::from_str(reply.trim()).ok()?;
        let scores: Vec<f32> = parsed
            .get("s")?
            .as_array()?
            .iter()
            .map(|v| v.as_f64().unwrap_or(0.0) as f32)
            .collect();
        // A short answer is a mismatch between what was asked and what came
        // back, and padding it would silently score the tail as zero.
        (scores.len() == candidates.len()).then_some(scores)
    }

    fn start_sparse(binary: &Path) -> Option<Self> {
        spawn(binary, &["--sparse"])
    }

    /// One text in, the learned term weights out.
    fn encode_sparse(&mut self, text: &str) -> Option<Sparse> {
        if self.capnp {
            let payload = self.ask_capnp(&EmbedReq {
                id: "0".into(),
                query: false,
                payload: EmbedReqPayload::Single(text.to_string()),
            })?;
            return match payload {
                EmbedRespPayload::Sparse(mut pairs) => {
                    pairs.sort_unstable_by_key(|(index, _)| *index);
                    Some(pairs)
                }
                _ => None,
            };
        }
        let reply = self.ask(text)?;
        let parsed: Value = serde_json::from_str(reply.trim()).ok()?;
        let s = parsed.get("s")?;
        let indices = s.get("i")?.as_array()?;
        let weights = s.get("w")?.as_array()?;
        if indices.len() != weights.len() {
            return None;
        }
        let mut pairs: Sparse = indices
            .iter()
            .zip(weights)
            .filter_map(|(i, w)| Some((i.as_u64()? as u32, w.as_f64()? as f32)))
            .collect();
        // Ascending by index, which is what lets two of them intersect in one
        // pass; the model does not promise an order.
        pairs.sort_unstable_by_key(|(index, _)| *index);
        Some(pairs)
    }

    fn start_late(binary: &Path) -> Option<Self> {
        spawn(binary, &["--late"])
    }

    /// One text in, all three forms out.
    fn encode_tokens(&mut self, text: &str) -> Option<(Vec<Vec<f32>>, Vec<f32>, Sparse)> {
        if self.capnp {
            let payload = self.ask_capnp(&EmbedReq {
                id: "0".into(),
                query: false,
                payload: EmbedReqPayload::Single(text.to_string()),
            })?;
            return match payload {
                EmbedRespPayload::Late {
                    tokens,
                    pooled,
                    mut sparse,
                } => {
                    sparse.sort_unstable_by_key(|(index, _)| *index);
                    (!tokens.is_empty()).then_some((tokens, pooled, sparse))
                }
                _ => None,
            };
        }
        let reply = self.ask(text)?;
        let parsed: Value = serde_json::from_str(reply.trim()).ok()?;
        let rows = parsed.get("t")?.as_array()?;
        let tokens: Vec<Vec<f32>> = rows
            .iter()
            .filter_map(|row| {
                let vector: Vec<f32> = row
                    .as_array()?
                    .iter()
                    .filter_map(|v| v.as_f64().map(|f| f as f32))
                    .collect();
                (!vector.is_empty()).then_some(vector)
            })
            .collect();
        let pooled: Vec<f32> = parsed
            .get("v")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|v| v.as_f64().map(|f| f as f32))
                    .collect()
            })
            .unwrap_or_default();
        let sparse = parsed
            .get("s")
            .map(|raw| {
                let indices = raw
                    .get("i")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|value| value.as_u64().map(|index| index as u32));
                let weights = raw
                    .get("w")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|value| value.as_f64().map(|weight| weight as f32));
                indices.zip(weights).collect()
            })
            .unwrap_or_default();
        let mut sparse: Sparse = sparse;
        sparse.sort_unstable_by_key(|(index, _)| *index);
        (!tokens.is_empty()).then_some((tokens, pooled, sparse))
    }

    /// Write one request and read its one-line reply.
    fn ask(&mut self, text: &str) -> Option<String> {
        self.ask_text(text, false)
    }

    fn ask_text(&mut self, text: &str, query: bool) -> Option<String> {
        let line = json!({ "id": "0", "text": text, "query": query });
        self.ask_json(&line.to_string())
    }

    /// One line written, one line read back within [`embed_io_timeout`].
    fn ask_json(&mut self, line: &str) -> Option<String> {
        writeln!(self.stdin, "{line}").ok()?;
        self.stdin.flush().ok()?;
        if !wait_stdout_ready(&self.stdout, embed_io_timeout()) {
            let _ = self.child.kill();
            return None;
        }
        let mut reply = String::new();
        if self.stdout.read_line(&mut reply).ok()? == 0 {
            return None;
        }
        Some(reply)
    }

    fn encode_batch(&mut self, texts: &[String], query: bool) -> Option<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Some(Vec::new());
        }
        if texts.len() == 1 {
            return self.encode_as(&texts[0], query).map(|v| vec![v]);
        }
        if self.capnp {
            let payload = self.ask_capnp(&EmbedReq {
                id: "b".into(),
                query,
                payload: EmbedReqPayload::Batch(texts.to_vec()),
            })?;
            return match payload {
                EmbedRespPayload::Vectors(vs) if vs.len() == texts.len() => Some(vs),
                _ => None,
            };
        }
        let line = json!({ "id": "b", "query": query, "texts": texts });
        let reply = self.ask_json(&line.to_string())?;
        let parsed: Value = serde_json::from_str(reply.trim()).ok()?;
        let rows = parsed.get("vs")?.as_array()?;
        let out: Vec<Vec<f32>> = rows
            .iter()
            .filter_map(|row| {
                Some(
                    row.as_array()?
                        .iter()
                        .filter_map(|x| x.as_f64().map(|f| f as f32))
                        .collect(),
                )
            })
            .collect();
        (out.len() == texts.len()).then_some(out)
    }

    fn encode_as(&mut self, text: &str, query: bool) -> Option<Vec<f32>> {
        if self.capnp {
            let payload = self.ask_capnp(&EmbedReq {
                id: "0".into(),
                query,
                payload: EmbedReqPayload::Single(text.to_string()),
            })?;
            return match payload {
                EmbedRespPayload::Vector(v) if !v.is_empty() => Some(v),
                _ => None,
            };
        }
        let reply = self.ask_text(text, query)?;
        let parsed: Value = serde_json::from_str(reply.trim()).ok()?;
        let vector: Vec<f32> = parsed
            .get("v")?
            .as_array()?
            .iter()
            .filter_map(|v| v.as_f64().map(|f| f as f32))
            .collect();
        (!vector.is_empty()).then_some(vector)
    }

    /// Whether the child is still there to be asked.
    fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    /// Stderr captured so far, once the child has exited.
    /// A live child returns empty: joining the reader would wait until it dies.
    /// When a child just closed stdout/stdin as it exited, `try_wait` can briefly
    /// see `Ok(None)` until the kernel finishes reaping; wait a short bounded
    /// window so the child's own error lines are not lost to that race.
    fn exited_stderr(&mut self) -> String {
        let mut exited = matches!(self.child.try_wait(), Ok(Some(_)));
        if !exited {
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(50);
            let mut wait_us = 100u64;
            while std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_micros(wait_us));
                if matches!(self.child.try_wait(), Ok(Some(_))) {
                    exited = true;
                    break;
                }
                wait_us = (wait_us * 2).min(2_000);
            }
        }
        if !exited {
            return String::new();
        }
        self.stderr_thread
            .take()
            .and_then(|handle| handle.join().ok())
            .unwrap_or_default()
            .trim()
            .to_string()
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        // The reader ends when the child closes stderr. Join it so a test
        // that drops the encoder does not leave the thread running.
        if let Some(handle) = self.stderr_thread.take() {
            let _ = handle.join();
        }
    }
}

/// Learned term weights: which vocabulary entries a text activates, and how
/// much. Ascending by index, so two of them intersect in one pass.
pub type Sparse = Vec<(u32, f32)>;

/// One kept encoder. Query and document share it; the prefix is per line.
type Slot = Mutex<Option<Encoder>>;

/// The one dense child. `PACKSET_EMBED_QUERY_WORKERS` > 1 is extra models
/// in RAM for hosts that asked.
fn dense_slot() -> &'static Slot {
    if query_workers() <= 1 {
        static ONE: OnceLock<Slot> = OnceLock::new();
        return ONE.get_or_init(|| Mutex::new(None));
    }
    query_slot()
}

/// Encode one text, or nothing when this seat has no working encoder. A dead
/// child is replaced once and the text retried.
#[must_use]
/// How many query encoders the writer keeps. One encoder is one model in
/// RAM. `PACKSET_EMBED_QUERY_WORKERS` used to raise it; a pool of two was
/// 4 GB on a laptop that also held a document encoder, and a cold start
/// under pressure spawned one child per search. Concurrent searches wait
/// on this one child. The variable is ignored.
fn query_workers() -> usize {
    1
}

/// The query encoders side by side. Sized once, the first time a pooled
/// host asks, so a later change to the variable does not resize a live
/// pool.
fn pool_slots() -> &'static [Slot] {
    static POOL: OnceLock<Vec<Slot>> = OnceLock::new();
    POOL.get_or_init(|| (0..query_workers()).map(|_| Mutex::new(None)).collect())
}

/// The query encoders: the first one free answers, else the first slot.
/// The encode path itself does not wait here; see `lock_dense`, which
/// takes whichever slot frees first so no slot idles while searches
/// wait.
fn query_slot() -> &'static Slot {
    let pool = pool_slots();
    for s in pool {
        if let Ok(guard) = s.try_lock() {
            drop(guard);
            return s;
        }
    }
    &pool[0]
}

/// One pass over the pool: the first free slot's guard, if any. A
/// poisoned slot is recovered with `into_inner` and `clear_poison`, the
/// same way `wait_for` and `reset_for_test` recover one.
fn poll_slots(slots: &[Slot]) -> Option<std::sync::MutexGuard<'_, Option<Encoder>>> {
    for s in slots {
        match s.try_lock() {
            Ok(guard) => return Some(guard),
            Err(std::sync::TryLockError::Poisoned(p)) => {
                let guard = p.into_inner();
                s.clear_poison();
                return Some(guard);
            }
            Err(std::sync::TryLockError::WouldBlock) => {}
        }
    }
    None
}

/// The dense encoder for a document batch.
///
/// A single-slot host blocks on its one child, as before; a pooled host
/// spins the pool a millisecond at a time and takes whichever slot frees
/// first. A document encode waits until the slot frees: a dense ballot
/// that gave up under load would silently thin the panel. A query waits
/// in [`try_encode_query`] for [`QUERY_ENCODER_WAIT`] plus one 10 ms poll,
/// including while the child is still loading. Past that budget the query
/// ranks by words and the search answer names `rank` `lexical`, inside the
/// caller's socket. A poisoned slot is
/// recovered with `into_inner` and `clear_poison`, the same way
/// `reset_for_test` recovers one, and the caller keeps that guard.
fn lock_dense() -> Option<std::sync::MutexGuard<'static, Option<Encoder>>> {
    if query_workers() <= 1 {
        let slot = dense_slot();
        let guard = match slot.lock() {
            Ok(guard) => guard,
            Err(poisoned) => {
                let guard = poisoned.into_inner();
                slot.clear_poison();
                guard
            }
        };
        return Some(guard);
    }
    loop {
        if let Some(guard) = poll_slots(pool_slots()) {
            return Some(guard);
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Start every query encoder now, side by side, so the first agents to ask
/// at once do not each pay a model load. Each probe holds one slot while it
/// runs, which is what makes the pool spread rather than stack.
pub fn warm_queries() {
    let workers = query_workers();
    let hands: Vec<_> = (0..workers)
        .map(|_| std::thread::spawn(|| encode_query("the pack is open")))
        .collect();
    for hand in hands {
        let _ = hand.join();
    }
}

struct Pending {
    text: String,
    query: bool,
    tx: std::sync::mpsc::SyncSender<Option<Vec<f32>>>,
}

fn pending() -> &'static (Mutex<Vec<Pending>>, Condvar) {
    static Q: OnceLock<(Mutex<Vec<Pending>>, Condvar)> = OnceLock::new();
    Q.get_or_init(|| (Mutex::new(Vec::new()), Condvar::new()))
}

fn ensure_pump() {
    static START: OnceLock<()> = OnceLock::new();
    START.get_or_init(|| {
        let _ = std::thread::Builder::new()
            .name("packset-embed-pump".into())
            .spawn(pump);
    });
}

fn pump() {
    let (lock, cv) = pending();
    loop {
        let mut held = match lock.lock() {
            Ok(g) => g,
            Err(_) => return,
        };
        while held.is_empty() {
            held = match cv.wait(held) {
                Ok(g) => g,
                Err(_) => return,
            };
        }
        drop(held);
        std::thread::sleep(Duration::from_millis(2));
        let batch = match lock.lock() {
            Ok(mut g) => std::mem::take(&mut *g),
            Err(_) => return,
        };
        dispatch(batch);
    }
}

fn dispatch(batch: Vec<Pending>) {
    let mut queries = Vec::new();
    let mut docs = Vec::new();
    for job in batch {
        if job.query {
            queries.push(job);
        } else {
            docs.push(job);
        }
    }
    run_group(queries, true);
    run_group(docs, false);
}

/// Whether a query is waiting on the pump behind the batch now encoding:
/// document batches leave it a slot when one is.
fn queries_pending() -> bool {
    pending()
        .0
        .lock()
        .is_ok_and(|queue| queue.iter().any(|job| job.query))
}

/// How many slots a batch of this side may spread over: one on a
/// single-slot host, so its path stays exactly as it was, else the live
/// pool's size. A document batch leaves one slot free while a query
/// waits, so background writes never head-block an interactive search;
/// with no query waiting it spends the whole pool, and queries always
/// spread. The peek is advisory: a query arriving just after costs one
/// chunk, the same as today.
fn spread_slots(query: bool) -> usize {
    let slots = if query_workers() <= 1 {
        1
    } else {
        pool_slots().len().max(1)
    };
    if !query && slots > 1 && queries_pending() {
        slots - 1
    } else {
        slots
    }
}

/// How a batch spreads over the pool: contiguous index ranges, at most one
/// chunk per slot, covering every text exactly once with no gaps. Fewer
/// texts than slots means fewer chunks; no slot waits on an empty range.
fn plan_chunks(jobs: usize, slots: usize) -> Vec<std::ops::Range<usize>> {
    if jobs == 0 || slots == 0 {
        return Vec::new();
    }
    let parts = jobs.min(slots).max(1);
    let base = jobs / parts;
    let extra = jobs % parts;
    let mut out = Vec::with_capacity(parts);
    let mut start = 0;
    for i in 0..parts {
        let len = base + usize::from(i < extra);
        out.push(start..start + len);
        start += len;
    }
    out
}

/// Encode a batch across the pool: one chunk per free slot at once,
/// reassembled in order. A one-chunk batch encodes exactly as before, so
/// single-slot hosts and lone texts never pay for a thread. A chunk that
/// fails fails the batch, the way one `encode_now` over the whole batch
/// would: a partial answer would silently thin the panel.
fn encode_spread(texts: &[String], query: bool) -> Option<Vec<Vec<f32>>> {
    let ranges = plan_chunks(texts.len(), spread_slots(query));
    if ranges.len() <= 1 {
        return encode_now(texts, query);
    }
    let mut out: Vec<Vec<f32>> = Vec::with_capacity(texts.len());
    out.resize_with(texts.len(), Vec::new);
    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(ranges.len());
        for range in &ranges {
            handles.push(scope.spawn(|| encode_now(&texts[range.clone()], query)));
        }
        for (range, handle) in ranges.iter().zip(handles) {
            match handle.join() {
                Ok(Some(vecs)) if vecs.len() == range.len() => {
                    out[range.clone()].clone_from_slice(&vecs);
                }
                _ => return None,
            }
        }
        Some(out)
    })
}

fn run_group(jobs: Vec<Pending>, query: bool) {
    if jobs.is_empty() {
        return;
    }
    let texts: Vec<String> = jobs.iter().map(|j| j.text.clone()).collect();
    // One chunk per free slot rather than the whole batch behind one: the
    // pump still coalesces arrivals, but a pooled host now spends its
    // extra models instead of warming only the first.
    let vecs = encode_spread(&texts, query);
    let mut answers = vecs.unwrap_or_default().into_iter();
    for job in jobs {
        let _ = job.tx.send(answers.next());
    }
}

/// Maximum wall time to wait for a single embedder IPC reply before killing
/// a stuck child process so HTTP workers never hang indefinitely.
fn embed_io_timeout() -> Duration {
    std::env::var("PACKSET_EMBED_IO_TIMEOUT_MS")
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .filter(|ms| *ms > 0)
        .map_or(Duration::from_secs(20), Duration::from_millis)
}

#[cfg(unix)]
fn wait_stdout_ready(reader: &BufReader<std::process::ChildStdout>, timeout: Duration) -> bool {
    use std::os::unix::io::AsRawFd;
    if !reader.buffer().is_empty() {
        return true;
    }
    let fd = reader.get_ref().as_raw_fd();
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return false;
        }
        let ms = i32::try_from(left.as_millis().min(i32::MAX as u128)).unwrap_or(i32::MAX);
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, ms) };
        if rc > 0 {
            return true;
        }
        if rc == 0 {
            return false;
        }
        if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return false;
        }
    }
}

#[cfg(not(unix))]
fn wait_stdout_ready(_reader: &BufReader<std::process::ChildStdout>, _timeout: Duration) -> bool {
    true
}

/// Bounded in-process query embedding cache keyed by `(binary_path, query)`
/// so repeated or burst queries avoid serializing on `dense_slot`.
const QUERY_CACHE_CAP: usize = 256;

type QueryEmbedCache = Mutex<std::collections::HashMap<(PathBuf, String), Vec<f32>>>;

fn query_cache() -> &'static QueryEmbedCache {
    static CACHE: OnceLock<QueryEmbedCache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

fn query_cache_get(bin: &Path, text: &str) -> Option<Vec<f32>> {
    let cache = query_cache().lock().ok()?;
    cache.get(&(bin.to_path_buf(), text.to_string())).cloned()
}

fn query_cache_put(bin: &Path, text: &str, vec: &[f32]) {
    if let Ok(mut cache) = query_cache().lock() {
        let key = (bin.to_path_buf(), text.to_string());
        if cache.len() >= QUERY_CACHE_CAP && !cache.contains_key(&key) {
            cache.clear();
        }
        cache.insert(key, vec.to_vec());
    }
}

/// How the last dense encode went: 0 none yet, 1 answered, 2 did not. A
/// binary on disk is not an encoder that answers; one killed for memory
/// leaves every search lexical until the cooldown elapses and a half-open
/// restart succeeds.
static LAST_DENSE: AtomicU8 = AtomicU8::new(0);
static LAST_DENSE_FAILED_AT: AtomicU64 = AtomicU64::new(0);
const EMBED_RETRY_COOLDOWN_SECS: u64 = 30;

fn now_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Why the encoder is down, as packsetd prints it when an outage begins.
static LAST_ENCODER_FAILURE: Mutex<String> = Mutex::new(String::new());

/// Record that the encoder did not answer, with what it wrote before it
/// exited. The log gets one line per outage; the next encode that answers
/// ends the outage.
fn note_encoder_down(binary: &Path, stderr: &str) {
    let line = encoder_failure_line(binary, stderr);
    LAST_ENCODER_FAILURE
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .clone_from(&line);
    LAST_DENSE_FAILED_AT.store(now_unix_secs(), Ordering::Relaxed);
    if LAST_DENSE.swap(2, Ordering::Relaxed) != 2 {
        eprintln!("packsetd: {line}");
    }
}

/// Why the encoder is down, while it is.
#[must_use]
pub fn failure() -> Option<String> {
    if last_dense() != Some(false) {
        return None;
    }
    let line = LAST_ENCODER_FAILURE
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .clone();
    (!line.is_empty()).then_some(line)
}

fn dense_circuit_open() -> bool {
    if LAST_DENSE.load(Ordering::Relaxed) != 2 {
        return false;
    }
    let failed_at = LAST_DENSE_FAILED_AT.load(Ordering::Relaxed);
    if failed_at == 0 {
        return true;
    }
    if now_unix_secs().saturating_sub(failed_at) < EMBED_RETRY_COOLDOWN_SECS {
        return true;
    }
    // Half-open: this query may start the encoder again. The time goes only
    // if it is still the one read above. A write that fails in between has
    // stored a newer one, and a failure without a time is never retried.
    if LAST_DENSE_FAILED_AT
        .compare_exchange(failed_at, 0, Ordering::Relaxed, Ordering::Relaxed)
        .is_err()
    {
        return true;
    }
    LAST_DENSE.store(0, Ordering::Relaxed);
    false
}

/// Whether the last dense encode answered; none before the first.
#[must_use]
pub fn last_dense() -> Option<bool> {
    match LAST_DENSE.load(Ordering::Relaxed) {
        1 => Some(true),
        2 => Some(false),
        _ => None,
    }
}

/// Whether the dense encoder circuit breaker is currently open after a
/// recent outage. Returns `false` once the retry cooldown elapses.
#[must_use]
pub fn circuit_open() -> bool {
    dense_circuit_open()
}

/// What packsetd says when the encoder does not answer. Empty stderr keeps
/// the hint to run the binary by hand. A loader that wrote why (a missing
/// symbol, a missing library) is quoted instead.
fn encoder_failure_line(binary: &Path, stderr: &str) -> String {
    let stderr = stderr.trim();
    if stderr.is_empty() {
        format!(
            "the encoder {} did not answer; search is lexical until it does (run it by hand to see why)",
            binary.display()
        )
    } else {
        format!(
            "the encoder {} did not answer; search is lexical until it does\n{stderr}",
            binary.display()
        )
    }
}

fn encode_now(texts: &[String], query: bool) -> Option<Vec<Vec<f32>>> {
    // Same test gate as `try_encode_query`. A thread admitted with
    // `slot_gate::pass` encodes while the owning test's guard stays entered.
    #[cfg(test)]
    let _test_slot = enter_test_slot();
    let binary = binary()?;
    encode_known(&binary, texts, query)
}

/// Encode with a binary path the caller already resolved.
///
/// A query that is waiting out a cold start passes the path in, so the
/// start thread does not read `PACKSET_EMBED` while the caller holds it.
fn encode_known(binary: &Path, texts: &[String], query: bool) -> Option<Vec<Vec<f32>>> {
    touch_embed();
    let mut held = lock_dense()?;
    let mut noted = String::new();
    for _ in 0..2 {
        // A child that is already up is not a load. Only a spawn is timed,
        // and only when it answers: that is the next cold start's budget.
        let cold = held
            .as_mut()
            .is_none_or(|running| running.path.as_path() != binary || !running.alive());
        let started = std::time::Instant::now();
        if cold {
            *held = Encoder::start(binary, query);
        }
        let note = {
            let Some(running) = held.as_mut() else {
                break;
            };
            if let Some(vectors) = running.encode_batch(texts, query) {
                if cold {
                    remember_load(started.elapsed());
                }
                LAST_DENSE_FAILED_AT.store(0, Ordering::Relaxed);
                LAST_DENSE.store(1, Ordering::Relaxed);
                return Some(vectors);
            }
            // Take the child's own words before Drop kills a process that
            // has already exited. The loader writes them and then stops.
            running.exited_stderr()
        };
        if !note.is_empty() {
            noted = note;
        }
        *held = None;
    }
    note_encoder_down(binary, &noted);
    None
}

pub fn encode(text: &str, query: bool) -> Option<Vec<f32>> {
    if text.trim().is_empty() {
        return None;
    }
    // An admitted thread, or the thread that already entered the gate, runs
    // `encode_now` here. `lock_dense` then runs on that thread, with the
    // stub the owning test installed.
    #[cfg(test)]
    if slot_gate::passing() || slot_gate::entered() {
        return encode_now(std::slice::from_ref(&text.to_string()), query)
            .and_then(|mut vectors| vectors.pop());
    }
    binary()?;
    ensure_pump();
    let (tx, rx) = sync_channel(1);
    {
        let (lock, cv) = pending();
        let mut q = lock.lock().ok()?;
        q.push(Pending {
            text: text.to_string(),
            query,
            tx,
        });
        cv.notify_one();
    }
    rx.recv_timeout(embed_io_timeout()).ok()?
}

/// Encode one query.
#[must_use]
pub fn encode_query(text: &str) -> Option<Vec<f32>> {
    if text.trim().is_empty() || !enabled() {
        return None;
    }
    if let Some(bin) = binary() {
        if let Some(hit) = query_cache_get(&bin, text) {
            return Some(hit);
        }
        let vec = encode(text, true)?;
        query_cache_put(&bin, text, &vec);
        return Some(vec);
    }
    encode(text, true)
}

/// How long a query waits for the dense slot or a cold start.
///
/// One second, under a caller's three-second search budget. [`wait_for`]
/// polls every 10 ms, so a busy slot returns after this budget plus one
/// poll. The same budget covers a slot a write holds, a child that is
/// still loading, and the child this query starts after an idle stop.
/// Past this budget the query ranks by words. A document encode
/// waits in [`lock_dense`] until the slot frees.
/// `PACKSET_EMBED_QUERY_WAIT_MS` replaces this default.
pub const QUERY_ENCODER_WAIT: Duration = Duration::from_secs(1);

/// What a person runs when a query ranked by words because the encoder
/// did not answer inside [`QUERY_ENCODER_WAIT`].
pub const QUERY_WAIT_COMMAND: &str = "packset status";

/// Why a query ranked by words after waiting out [`QUERY_ENCODER_WAIT`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum QueryWaitWhy {
    /// A write, or another encode, held the slot for the whole budget.
    SlotHeld,
    /// The encoder was still loading when the budget ran out.
    Loading,
    /// The encoder was down when the budget ran out.
    Down,
}

impl QueryWaitWhy {
    /// The phrase the search body and the log line carry.
    #[must_use]
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::SlotHeld => "slot held by a write",
            Self::Loading => "encoder still loading",
            Self::Down => "encoder down",
        }
    }
}

/// How long a query waited, and why it then ranked by words.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct QueryWait {
    pub waited_ms: u64,
    pub why: QueryWaitWhy,
}

/// The sentence under the `packset` and `packsetd` prefixes.
#[must_use]
pub(crate) fn ranked_by_words_line(waited_ms: u64, why: &str, command: &str) -> String {
    format!("ranked by words after {waited_ms} ms ({why}); run {command}")
}

/// Queries that gave the dense slot up after [`QUERY_ENCODER_WAIT`].
/// `/stats` reports this as `query_encoder_waits_shed`.
static QUERY_ENCODER_WAITS_SHED: AtomicU64 = AtomicU64::new(0);

/// Test budget in milliseconds. Zero uses [`QUERY_ENCODER_WAIT`].
#[cfg(test)]
static QUERY_WAIT_BUDGET_MS: AtomicU64 = AtomicU64::new(0);

/// How many queries have passed the circuit check and asked the slot.
#[cfg(test)]
static QUERY_ATTEMPT: AtomicU64 = AtomicU64::new(0);

thread_local! {
    static QUERY_RANKED_LEXICAL: Cell<bool> = const { Cell::new(false) };
    static QUERY_WAIT: Cell<Option<QueryWait>> = const { Cell::new(None) };
}

fn set_query_ranked_lexical(lexical: bool) {
    QUERY_RANKED_LEXICAL.with(|cell| cell.set(lexical));
}

pub(crate) fn clear_query_ranked_lexical() {
    set_query_ranked_lexical(false);
}

pub(crate) fn clear_query_wait() {
    QUERY_WAIT.with(|cell| cell.set(None));
}

/// The give-up on this thread, if the query waited out its budget.
/// Reading clears it.
#[must_use]
pub(crate) fn take_query_wait() -> Option<QueryWait> {
    QUERY_WAIT.with(|cell| cell.take())
}

fn query_wait_budget() -> Duration {
    #[cfg(test)]
    {
        let ms = QUERY_WAIT_BUDGET_MS.load(Ordering::Relaxed);
        if ms > 0 {
            return Duration::from_millis(ms);
        }
    }
    query_wait_from(std::env::var("PACKSET_EMBED_QUERY_WAIT_MS").ok().as_deref())
}

/// The query wait a `PACKSET_EMBED_QUERY_WAIT_MS` value names.
///
/// Milliseconds. `0`, `off` and `none` do not wait: a query that finds
/// the encoder cold starts it and ranks by words at once. Unset or
/// unreadable is [`QUERY_ENCODER_WAIT`].
fn query_wait_from(raw: Option<&str>) -> Duration {
    match raw.map(str::trim) {
        Some("off" | "none") => Duration::ZERO,
        Some(value) => value
            .parse::<u64>()
            .map_or(QUERY_ENCODER_WAIT, Duration::from_millis),
        None => QUERY_ENCODER_WAIT,
    }
}

fn waited_ms(started: std::time::Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn why_while_waiting() -> QueryWaitWhy {
    if STARTING.load(Ordering::Acquire) || LOAD_STARTED_MS.load(Ordering::Acquire) != 0 {
        QueryWaitWhy::Loading
    } else if LAST_DENSE.load(Ordering::Relaxed) == 2 {
        QueryWaitWhy::Down
    } else {
        QueryWaitWhy::SlotHeld
    }
}

fn note_give_up(started: std::time::Instant, why: QueryWaitWhy) {
    let _ = QUERY_ENCODER_WAITS_SHED.fetch_add(1, Ordering::Relaxed);
    set_query_ranked_lexical(true);
    let waited_ms = waited_ms(started);
    QUERY_WAIT.with(|cell| cell.set(Some(QueryWait { waited_ms, why })));
}

/// Queries that gave the dense slot up after [`QUERY_ENCODER_WAIT`].
#[must_use]
pub fn query_encoder_waits_shed() -> u64 {
    QUERY_ENCODER_WAITS_SHED.load(Ordering::Relaxed)
}

/// Whether the query encode on this thread gave the dense slot up.
/// Reading clears the flag.
#[must_use]
pub fn take_query_ranked_lexical() -> bool {
    QUERY_RANKED_LEXICAL.with(|cell| cell.replace(false))
}

/// A query vector when the encoder can answer inside [`query_wait_budget`].
///
/// A query after a failed encode (`LAST_DENSE` is 2) ranks by words and
/// starts nothing. A query that finds the slot empty starts the child and
/// waits for that load. A query that finds the slot held waits the same
/// budget, whether the holder is a write or a cold start. Past that
/// budget the wait ends, [`query_encoder_waits_shed`] counts the give-up,
/// and the search names `rank` `lexical` plus how long it waited and why.
/// Scoring still uses the asked-for cut. Document encodes wait in
/// [`lock_dense`] until the slot frees.
#[must_use]
pub fn try_encode_query(text: &str) -> Option<Vec<f32>> {
    // The test gate. A neighbour waits here while the owning test has the
    // stub installed. `encode_now` enters the same gate.
    #[cfg(test)]
    let _test_slot = enter_test_slot();
    set_query_ranked_lexical(false);
    clear_query_wait();
    if text.trim().is_empty() || !enabled() {
        return None;
    }
    if dense_circuit_open() {
        return None;
    }
    let bin = binary()?;
    if let Some(hit) = query_cache_get(&bin, text) {
        return Some(hit);
    }
    #[cfg(test)]
    {
        QUERY_ATTEMPT.fetch_add(1, Ordering::SeqCst);
    }
    let started = std::time::Instant::now();
    wait_for_query_vector(&bin, text, started, query_wait_budget())
}

/// Take the slot, encode, or start the child, until `budget` is gone.
fn wait_for_query_vector(
    bin: &Path,
    text: &str,
    started: std::time::Instant,
    budget: Duration,
) -> Option<Vec<f32>> {
    let slot = dense_slot();
    let mut started_load = false;
    loop {
        // The budget is checked where the loop would wait, not here, so a
        // zero budget still starts the child it finds missing.
        let left = budget.saturating_sub(started.elapsed());
        let mut held = match slot.try_lock() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::Poisoned(poisoned)) => {
                let guard = poisoned.into_inner();
                slot.clear_poison();
                guard
            }
            Err(std::sync::TryLockError::WouldBlock) => match wait_for(slot, left) {
                Some(guard) => guard,
                None => {
                    note_give_up(started, why_while_waiting());
                    return None;
                }
            },
        };
        let alive = held.as_mut().is_some_and(|running| running.alive());
        if alive {
            let vec = encode_live_query(bin, &mut held, text)?;
            drop(held);
            query_cache_put(bin, text, &vec);
            return Some(vec);
        }
        let last_words = held.as_mut().map(Encoder::exited_stderr);
        *held = None;
        drop(held);
        if let Some(stderr) = last_words {
            note_encoder_down(bin, &stderr);
            return None;
        }
        if STARTING.load(Ordering::Acquire) {
            if started.elapsed() >= budget {
                note_give_up(started, why_while_waiting());
                return None;
            }
            std::thread::sleep(Duration::from_millis(10).min(left));
            continue;
        }
        if started_load || LAST_DENSE.load(Ordering::Relaxed) == 2 {
            return None;
        }
        start_query_encoder(bin.to_path_buf());
        started_load = true;
    }
}

/// Encode `text` with the live child in `held`.
fn encode_live_query(
    bin: &Path,
    held: &mut std::sync::MutexGuard<'static, Option<Encoder>>,
    text: &str,
) -> Option<Vec<f32>> {
    let owned = text.to_string();
    let encoded = held
        .as_mut()?
        .encode_batch(std::slice::from_ref(&owned), true);
    match encoded {
        Some(mut vectors) => {
            LAST_DENSE_FAILED_AT.store(0, Ordering::Relaxed);
            LAST_DENSE.store(1, Ordering::Relaxed);
            touch_embed();
            vectors.pop()
        }
        None => {
            let stderr = held.as_mut().map(Encoder::exited_stderr);
            **held = None;
            note_encoder_down(bin, stderr.as_deref().unwrap_or_default());
            None
        }
    }
}

/// One warm at a time. Cleared when that warm's thread ends, including
/// when it panics, so a later search can start the encoder again.
static STARTING: AtomicBool = AtomicBool::new(false);
/// Unix milliseconds when the current load began. Zero means it is not
/// loading: not started, already answered, or it failed.
static LOAD_STARTED_MS: AtomicU64 = AtomicU64::new(0);
/// Last cold-start budget, in milliseconds. Zero means it has not been
/// read yet. A positive value is either [`UNMEASURED_LOAD_MS`] or the
/// number in the cache file.
static LOAD_BUDGET_MS: AtomicU64 = AtomicU64::new(0);

/// Budget used until this seat has recorded a cold start.
///
/// One second. It is a ceiling for an encoder that has not been timed
/// here, not a measurement of this load. The first cold start that
/// answers writes its own milliseconds over it.
pub const UNMEASURED_LOAD_MS: u64 = 1_000;

/// Clears the warm flag when the start thread ends.
struct StopWarm;

impl Drop for StopWarm {
    fn drop(&mut self) {
        LOAD_STARTED_MS.store(0, Ordering::Release);
        STARTING.store(false, Ordering::Release);
    }
}

fn mark_loading() {
    LOAD_STARTED_MS.store(unix_ms().max(1), Ordering::Release);
}

/// The embed cache, matching `packset-embed`: `PACKSET_EMBED_CACHE`, else
/// `$XDG_CACHE_HOME/packset/embed`, else `~/.cache/packset/embed`.
fn embed_cache_dir() -> Option<PathBuf> {
    if let Some(named) = std::env::var_os("PACKSET_EMBED_CACHE").filter(|d| !d.is_empty()) {
        return Some(PathBuf::from(named));
    }
    if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME").filter(|d| !d.is_empty()) {
        return Some(PathBuf::from(xdg).join("packset").join("embed"));
    }
    let home = std::env::var_os("HOME").filter(|d| !d.is_empty())?;
    Some(
        PathBuf::from(home)
            .join(".cache")
            .join("packset")
            .join("embed"),
    )
}

fn load_file() -> Option<PathBuf> {
    Some(embed_cache_dir()?.join("load-ms"))
}

/// Milliseconds in `load-ms`, when the file holds a positive integer.
fn read_load_file() -> Option<u64> {
    let text = std::fs::read_to_string(load_file()?).ok()?;
    let ms: u64 = text.trim().parse().ok()?;
    (ms > 0).then_some(ms)
}

fn load_budget_ms() -> u64 {
    let cached = LOAD_BUDGET_MS.load(Ordering::Relaxed);
    if cached != 0 {
        return cached;
    }
    let ms = read_load_file().unwrap_or(UNMEASURED_LOAD_MS);
    match LOAD_BUDGET_MS.compare_exchange(0, ms, Ordering::Relaxed, Ordering::Relaxed) {
        Ok(_) => ms,
        Err(current) => current,
    }
}

/// Remember a cold start that answered. The next load estimates from this.
///
/// The file is one decimal integer and a newline, replaced by rename so a
/// reader never sees a partial write. A unit test that has not named a
/// cache does not write one: the file belongs to a seat.
fn remember_load(elapsed: Duration) {
    let ms = u64::try_from(elapsed.as_millis())
        .unwrap_or(u64::MAX)
        .max(1);
    LOAD_BUDGET_MS.store(ms, Ordering::Relaxed);
    #[cfg(test)]
    if std::env::var_os("PACKSET_EMBED_CACHE").is_none() {
        return;
    }
    let Some(path) = load_file() else {
        return;
    };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, format!("{ms}\n")).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

/// `budget` minus the time already spent, or zero when the budget is used up.
fn estimate_remaining(budget_ms: u64, elapsed_ms: u64) -> u64 {
    budget_ms.saturating_sub(elapsed_ms)
}

/// Estimated milliseconds left in the encoder load, while it is running
/// and has not answered.
///
/// The budget is the last cold start that answered, read from `load-ms`
/// in the embed cache: the milliseconds from spawning the encoder to its
/// first vector. The estimate is that budget minus the time since this
/// load began, and zero when the budget is already spent. With no file
/// yet, the budget is [`UNMEASURED_LOAD_MS`], a ceiling, not a measurement.
///
/// `None` once the encoder has answered, once it has failed, and when no
/// load is running. A missing binary never starts a load.
#[must_use]
pub fn remaining_ms() -> Option<u64> {
    if last_dense().is_some() {
        return None;
    }
    let started = LOAD_STARTED_MS.load(Ordering::Acquire);
    if started == 0 {
        return None;
    }
    let elapsed = unix_ms().saturating_sub(started);
    Some(estimate_remaining(load_budget_ms(), elapsed))
}

/// Start the query encoder now that the listener is bound.
///
/// Returns at once. The model load runs on `packset-embed-start`, so the
/// accept loop and `/health` do not wait. The encoder switched off starts
/// nothing. A missing binary starts nothing and is not logged: search
/// stays lexical. A binary that does not answer is logged once, from the
/// warm, and search stays lexical.
pub fn warm_at_listen() {
    if !enabled() {
        return;
    }
    warm_in_background();
}

/// Start the encoder off the request that asked. One start at a time.
/// A failure stays recorded, so the next search does not spawn again.
fn warm_in_background() {
    if STARTING.swap(true, Ordering::AcqRel) {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("packset-embed-start".into())
        .spawn(|| {
            #[cfg(test)]
            let _embed = {
                // Tests that set `PACKSET_EMBED` hold `EMBED`. This
                // thread reads it, so the test build takes that lock.
                EMBED.lock().unwrap_or_else(|err| err.into_inner())
            };
            let _done = StopWarm;
            if binary().is_none() {
                return;
            }
            mark_loading();
            let _ = encode_now(std::slice::from_ref(&".".to_string()), true);
        });
    if spawned.is_err() {
        STARTING.store(false, Ordering::Release);
    }
}

/// The query start thread, so a test can join it before the next case.
#[cfg(test)]
static QUERY_WARM: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);

/// Start the encoder for a query that found the slot empty.
///
/// The load runs on `packset-embed-start` and holds the slot until the
/// first vector. The query waits [`query_wait_budget`] for that, and the
/// load keeps going when the query gives up. The path is the caller's, so
/// this thread does not read `PACKSET_EMBED`.
fn start_query_encoder(binary: PathBuf) {
    if STARTING.swap(true, Ordering::AcqRel) {
        return;
    }
    mark_loading();
    let spawned = std::thread::Builder::new()
        .name("packset-embed-start".into())
        .spawn(move || {
            #[cfg(test)]
            let _pass = slot_gate::pass();
            let _done = StopWarm;
            let _ = encode_known(&binary, std::slice::from_ref(&".".to_string()), true);
        });
    match spawned {
        Ok(handle) => {
            #[cfg(test)]
            {
                let mut warm = QUERY_WARM.lock().unwrap_or_else(|err| err.into_inner());
                if let Some(previous) = warm.replace(handle) {
                    drop(warm);
                    let _ = previous.join();
                }
            }
            #[cfg(not(test))]
            {
                // The load outlives this call. Dropping the handle detaches it.
                drop(handle);
            }
        }
        Err(_) => {
            LOAD_STARTED_MS.store(0, Ordering::Release);
            STARTING.store(false, Ordering::Release);
        }
    }
}

/// Minutes before an idle encoder child is stopped. `u64::MAX` reads
/// [`PACKSET_EMBED_IDLE_MIN`].
static IDLE_MINUTES: AtomicU64 = AtomicU64::new(u64::MAX);
/// Unix milliseconds of the last encode or rerank. Zero means none yet.
static LAST_EMBED: AtomicU64 = AtomicU64::new(0);

/// `minutes` is how long an encoder may sit unused. Zero leaves it up.
pub fn set_idle_minutes(minutes: u64) {
    IDLE_MINUTES.store(minutes, Ordering::Relaxed);
}

/// How long an encoder child may sit with no call.
///
/// `PACKSET_EMBED_IDLE_MIN` overrides the five minute default. `off` and
/// `none` leave the child up.
#[must_use]
pub fn idle_limit() -> Duration {
    let set = IDLE_MINUTES.load(Ordering::Relaxed);
    if set != u64::MAX {
        return Duration::from_secs(set.saturating_mul(60));
    }
    match std::env::var("PACKSET_EMBED_IDLE_MIN") {
        Ok(raw) => match raw.trim() {
            "off" | "none" => Duration::ZERO,
            other => other
                .parse::<u64>()
                .map(|minutes| Duration::from_secs(minutes.saturating_mul(60)))
                .unwrap_or(Duration::from_secs(5 * 60)),
        },
        Err(_) => Duration::from_secs(5 * 60),
    }
}

fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn touch_embed() {
    LAST_EMBED.store(unix_ms().max(1), Ordering::Relaxed);
    ensure_idle_watch();
}

fn ensure_idle_watch() {
    static START: OnceLock<()> = OnceLock::new();
    START.get_or_init(|| {
        let _ = std::thread::Builder::new()
            .name("packset-embed-idle".into())
            .spawn(|| loop {
                std::thread::sleep(Duration::from_secs(30));
                let _ = reap_if_older_than(idle_limit());
            });
    });
}

/// Stop the encoder children when the last call is older than `limit`.
///
/// The next encode starts a child again. A limit of zero does nothing.
/// The clock is read again after the slot is taken, so a call that arrived
/// while this waited is not stopped.
#[must_use]
pub fn reap_if_older_than(limit: Duration) -> bool {
    if limit.is_zero() {
        return false;
    }
    let limit_ms = u64::try_from(limit.as_millis()).unwrap_or(u64::MAX);
    let last = LAST_EMBED.load(Ordering::Relaxed);
    if last == 0 || unix_ms().saturating_sub(last) < limit_ms {
        return false;
    }
    let slot = dense_slot();
    let mut dense = match slot.lock() {
        Ok(guard) => guard,
        Err(poisoned) => {
            let guard = poisoned.into_inner();
            slot.clear_poison();
            guard
        }
    };
    let last = LAST_EMBED.load(Ordering::Relaxed);
    if last == 0 || unix_ms().saturating_sub(last) < limit_ms {
        return false;
    }
    *dense = None;
    drop(dense);
    for slot in [rerank_slot(), late_slot(), sparse_slot()] {
        match slot.lock() {
            Ok(mut held) => *held = None,
            Err(poisoned) => {
                let mut held = poisoned.into_inner();
                *held = None;
                drop(held);
                slot.clear_poison();
            }
        }
    }
    LAST_DENSE.store(0, Ordering::Relaxed);
    LAST_EMBED.store(0, Ordering::Relaxed);
    true
}

#[cfg(test)]
fn dense_child_alive() -> bool {
    match dense_slot().lock() {
        Ok(mut held) => held.as_mut().is_some_and(|child| child.alive()),
        Err(poisoned) => poisoned
            .into_inner()
            .as_mut()
            .is_some_and(|child| child.alive()),
    }
}

/// Encode one atom's text.
#[must_use]
pub fn encode_document(text: &str) -> Option<Vec<f32>> {
    encode(text, false)
}

/// Encode a batch of document texts in one pass, spreading across free pool
/// slots while reserving a slot for waiting queries. Returns `None` when
/// the encoder is disabled, unavailable, or fails on any chunk.
#[must_use]
pub fn encode_documents(texts: &[String]) -> Option<Vec<Vec<f32>>> {
    if texts.is_empty() {
        return Some(Vec::new());
    }
    if !enabled() || dense_circuit_open() {
        return None;
    }
    #[cfg(test)]
    if slot_gate::passing() || slot_gate::entered() {
        return encode_now(texts, false);
    }
    binary()?;
    encode_spread(texts, false)
}

/// The kept encoder for the per-token form, which is a third child.
fn late_slot() -> &'static Slot {
    static LATE: OnceLock<Slot> = OnceLock::new();
    LATE.get_or_init(|| Mutex::new(None))
}

/// Encode one text three ways from one pass: a vector per token, the pooled
/// vector, and learned term weights. Read by the retrieval benchmark only.
#[must_use]
pub fn encode_late(text: &str) -> Option<(Vec<Vec<f32>>, Vec<f32>, Sparse)> {
    if text.trim().is_empty() {
        return None;
    }
    let binary = binary()?;
    let mut held = late_slot().lock().ok()?;
    for attempt in 0..2 {
        if held
            .as_mut()
            .is_none_or(|running| running.path != binary || !running.alive())
        {
            *held = Encoder::start_late(&binary);
        }
        let running = held.as_mut()?;
        if let Some(both) = running.encode_tokens(text) {
            return Some(both);
        }
        *held = None;
        if attempt == 1 {
            return None;
        }
    }
    None
}

/// The kept learned-sparse encoder, a fifth child.
fn sparse_slot() -> &'static Slot {
    static SPARSE: OnceLock<Slot> = OnceLock::new();
    SPARSE.get_or_init(|| Mutex::new(None))
}

/// Learned term weights from SPLADE (doi:10.1145/3404835.3463098), a model
/// trained for the weights, as opposed to the sparse head [`encode_late`]
/// returns beside a dense vector. Read by the benchmark, not the writer.
#[must_use]
pub fn encode_sparse(text: &str) -> Option<Sparse> {
    if text.trim().is_empty() {
        return None;
    }
    let binary = binary()?;
    let mut held = sparse_slot().lock().ok()?;
    for attempt in 0..2 {
        if held
            .as_mut()
            .is_none_or(|running| running.path != binary || !running.alive())
        {
            *held = Encoder::start_sparse(&binary);
        }
        let running = held.as_mut()?;
        if let Some(weights) = running.encode_sparse(text) {
            return Some(weights);
        }
        *held = None;
        if attempt == 1 {
            return None;
        }
    }
    None
}

/// How deep the second stage reads. LoCoMo's published cut-offs are 1, 5,
/// 10 and 20, and 20 is the last of them (`CUTOFFS` in the locomo example).
/// Each candidate is a forward pass, so the stage stops where that table
/// stops.
pub const RERANK_DEPTH: usize = 20;

/// Whether the live search path runs the second stage by default. Off unless
/// asked; the same spellings `/v1/search?rerank=` accepts.
#[must_use]
pub fn wanted() -> bool {
    flag_on(&std::env::var("PACKSET_RERANK").unwrap_or_default())
}

/// Whether one request runs the stage: the query flag over the host default.
#[must_use]
pub fn requested(query: Option<&str>) -> bool {
    match query.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => flag_on(raw),
        None => wanted(),
    }
}

fn flag_on(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes"
    )
}

/// Reorder the head of a ranking by cross-encoder scores. `scores` must cover
/// `RERANK_DEPTH.min(hits.len())`; the tail keeps its order; ties are stable.
#[must_use]
pub fn apply_rerank(hits: &[Value], scores: &[f32]) -> Option<Vec<Value>> {
    let depth = RERANK_DEPTH.min(hits.len());
    if scores.len() != depth {
        return None;
    }
    let mut head: Vec<(f32, Value)> = scores
        .iter()
        .copied()
        .zip(hits[..depth].iter().cloned())
        .collect();
    head.sort_by(|a, b| b.0.total_cmp(&a.0));
    let mut out: Vec<Value> = head
        .into_iter()
        .map(|(score, mut hit)| {
            if let Some(object) = hit.as_object_mut() {
                object.insert("rerank_score".into(), json!(score));
            }
            hit
        })
        .collect();
    // The tail was not scored. The field is null there, same as a hit
    // from a search that did not run the stage.
    out.extend(hits[depth..].iter().cloned().map(|mut hit| {
        if let Some(object) = hit.as_object_mut() {
            object.insert("rerank_score".into(), Value::Null);
        }
        hit
    }));
    Some(out)
}

/// Reorder the top of a ranking by a cross-encoder; `None` when there is no
/// working reranker, so the caller keeps the ranking and says so.
#[must_use]
pub fn rerank_hits(question: &str, hits: &[Value]) -> Option<Vec<Value>> {
    if hits.is_empty() {
        return Some(Vec::new());
    }
    let depth = RERANK_DEPTH.min(hits.len());
    let candidates: Vec<String> = hits[..depth]
        .iter()
        .map(|hit| {
            hit.get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        })
        .collect();
    let scores = rerank(question, &candidates)?;
    apply_rerank(hits, &scores)
}

/// How long a search waits for a busy cross-encoder before it answers
/// without the second stage. A staged query on loopback was p50 244 ms
/// (`docs/orgmode/explanation.org`, 2026-10-08). 400 ms sits above that, so
/// a pass already running usually returns inside the wait, and the search
/// then answers with the first-stage order. Six prompts at once made the
/// last wait eight seconds for a two-second pass when each stood behind
/// the one before it.
pub const RERANK_WAIT: std::time::Duration = std::time::Duration::from_millis(400);

/// The slot's lock, if it can be had within `wait`.
fn wait_for(
    slot: &Slot,
    wait: std::time::Duration,
) -> Option<std::sync::MutexGuard<'_, Option<Encoder>>> {
    let until = std::time::Instant::now() + wait;
    loop {
        match slot.try_lock() {
            Ok(guard) => return Some(guard),
            Err(std::sync::TryLockError::Poisoned(p)) => {
                let guard = p.into_inner();
                slot.clear_poison();
                return Some(guard);
            }
            Err(std::sync::TryLockError::WouldBlock) => {
                if std::time::Instant::now() >= until {
                    return None;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    }
}

/// The kept cross-encoder, a fourth child.
fn rerank_slot() -> &'static Slot {
    static RERANK: OnceLock<Slot> = OnceLock::new();
    RERANK.get_or_init(|| Mutex::new(None))
}

/// Cross-encoder scores for every candidate against the question
/// (doi:10.48550/arXiv.1901.04085), in the caller's order. Not the panel's
/// `rerank`, which is diversification.
#[must_use]
pub fn rerank(question: &str, candidates: &[String]) -> Option<Vec<f32>> {
    if question.trim().is_empty() {
        return None;
    }
    // Nothing to score is not a failure, and it must not cost a model call.
    if candidates.is_empty() {
        return Some(Vec::new());
    }
    // The cross-encoder is the same child as the dense ballot. The switch
    // that leaves the encoder unstarted leaves this stage unstarted too.
    if !enabled() {
        return None;
    }
    let binary = binary()?;
    touch_embed();
    // One cross-encoder answers one question at a time. A search that finds
    // it busy for longer than a moment keeps its first-stage order and says
    // the stage was absent, rather than queue behind every other search: six
    // prompts at once made the last wait eight seconds for a two-second pass.
    let mut held = wait_for(rerank_slot(), RERANK_WAIT)?;
    for attempt in 0..2 {
        if held
            .as_mut()
            .is_none_or(|running| running.path != binary || !running.alive())
        {
            *held = Encoder::start_rerank(&binary);
        }
        let running = held.as_mut()?;
        if let Some(scores) = running.rerank(question, candidates) {
            return Some(scores);
        }
        *held = None;
        if attempt == 1 {
            return None;
        }
    }
    None
}

#[cfg(test)]
pub fn reset_for_test() {
    // The query start thread holds the dense slot until its load ends.
    // Join it before taking that slot, and do not call this while holding
    // the slot: the join would wait for a lock this thread still owns.
    if let Some(handle) = QUERY_WARM
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .take()
    {
        let _ = handle.join();
    }
    QUERY_WAIT_BUDGET_MS.store(0, Ordering::Relaxed);
    QUERY_ATTEMPT.store(0, Ordering::Relaxed);
    // Drain any queued jobs from before the caller switched env vars, then
    // lock each slot so any in-flight encode completes before LAST_DENSE resets.
    if let Ok(mut queue) = pending().0.lock() {
        for job in queue.drain(..) {
            let _ = job.tx.send(None);
        }
    }
    LOAD_STARTED_MS.store(0, Ordering::Relaxed);
    LOAD_BUDGET_MS.store(0, Ordering::Relaxed);
    STARTING.store(false, Ordering::Relaxed);
    for slot in [dense_slot(), rerank_slot(), late_slot(), sparse_slot()] {
        let mut held = slot.lock().unwrap_or_else(|err| err.into_inner());
        *held = None;
        drop(held);
        slot.clear_poison();
    }
    LAST_DENSE.store(0, Ordering::Relaxed);
    LAST_DENSE_FAILED_AT.store(0, Ordering::Relaxed);
    if let Ok(mut cache) = query_cache().lock() {
        cache.clear();
    }
}

/// A load already underway, for a status test. `budget_ms` of zero means
/// the next read comes from the cache file again.
#[cfg(test)]
pub fn set_load_for_test(started_unix_ms: u64, budget_ms: u64) {
    LOAD_STARTED_MS.store(started_unix_ms, Ordering::Release);
    LOAD_BUDGET_MS.store(budget_ms, Ordering::Relaxed);
}

/// What the last dense call did, for a status test.
#[cfg(test)]
pub fn set_dense_for_test(answered: Option<bool>) {
    let value = match answered {
        Some(true) => 1,
        Some(false) => 2,
        None => 0,
    };
    LAST_DENSE.store(value, Ordering::Relaxed);
}

/// Serialises tests that read or set `PACKSET_EMBED` or `INSIDE_EMBED`,
/// and tests that spawn a stub. Acquire this before `slot_gate`.
#[cfg(test)]
pub(crate) static EMBED: Mutex<()> = Mutex::new(());

/// One test's dense slot and stub encoder stay with that test.
///
/// `encode_now` and `try_encode_query` enter here. The same thread may
/// enter again. Lock order is `EMBED` first, then this gate, everywhere.
/// A test that installs a stub takes `EMBED`, then this gate, and drops
/// the gate after `PACKSET_EMBED`, `INSIDE_EMBED`, the slot child,
/// `LAST_DENSE`, and `LAST_ENCODER_FAILURE` are restored.
///
/// [`pass`] admits each thread that calls it. `PASS` is thread-local, so
/// each caller is admitted on its own and encodes while the owning test's
/// guard stays entered.
#[cfg(test)]
mod slot_gate {
    use std::cell::Cell;
    use std::marker::PhantomData;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Condvar, Mutex};
    use std::thread::ThreadId;

    struct State {
        owner: Option<ThreadId>,
    }

    static STATE: Mutex<State> = Mutex::new(State { owner: None });
    static CV: Condvar = Condvar::new();
    /// Threads sitting in `enter`'s wait for the owner to leave.
    static WAITERS: AtomicUsize = AtomicUsize::new(0);

    /// How many threads are blocked in `enter` on the current owner.
    pub fn waiters() -> usize {
        WAITERS.load(Ordering::SeqCst)
    }

    thread_local! {
        static DEPTH: Cell<u32> = const { Cell::new(0) };
        static PASS: Cell<bool> = const { Cell::new(false) };
    }

    /// `PhantomData<*const ()>` keeps this guard on the thread that entered.
    /// `Drop` reads that thread's `DEPTH`.
    pub struct Guard {
        live: bool,
        _thread: PhantomData<*const ()>,
    }

    /// Admits this thread through the gate while another thread owns it.
    ///
    /// Drop ends the admit. The value stays on this thread.
    pub struct Pass {
        _thread: PhantomData<*const ()>,
    }

    pub fn passing() -> bool {
        PASS.with(Cell::get)
    }

    /// This thread already entered the gate.
    pub fn entered() -> bool {
        DEPTH.with(Cell::get) > 0
    }

    pub fn pass() -> Pass {
        PASS.with(|cell| cell.set(true));
        Pass {
            _thread: PhantomData,
        }
    }

    impl Drop for Pass {
        fn drop(&mut self) {
            PASS.with(|cell| cell.set(false));
        }
    }

    pub fn enter() -> Guard {
        if passing() {
            return Guard {
                live: false,
                _thread: PhantomData,
            };
        }
        let mine = DEPTH.with(Cell::get);
        if mine > 0 {
            DEPTH.with(|depth| depth.set(mine + 1));
            return Guard {
                live: true,
                _thread: PhantomData,
            };
        }
        let id = std::thread::current().id();
        let mut state = STATE.lock().unwrap_or_else(|err| err.into_inner());
        if state.owner.is_some() {
            struct Waiting;
            impl Drop for Waiting {
                fn drop(&mut self) {
                    WAITERS.fetch_sub(1, Ordering::SeqCst);
                }
            }
            WAITERS.fetch_add(1, Ordering::SeqCst);
            let _waiting = Waiting;
            while state.owner.is_some() {
                state = CV.wait(state).unwrap_or_else(|err| err.into_inner());
            }
        }
        state.owner = Some(id);
        DEPTH.with(|depth| depth.set(1));
        Guard {
            live: true,
            _thread: PhantomData,
        }
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            if !self.live {
                return;
            }
            let id = std::thread::current().id();
            let mine = DEPTH.with(Cell::get);
            if mine > 1 {
                DEPTH.with(|depth| depth.set(mine - 1));
                debug_assert_eq!(
                    STATE.lock().unwrap_or_else(|err| err.into_inner()).owner,
                    Some(id)
                );
                return;
            }
            DEPTH.with(|depth| depth.set(0));
            let mut state = STATE.lock().unwrap_or_else(|err| err.into_inner());
            debug_assert_eq!(state.owner, Some(id));
            state.owner = None;
            CV.notify_all();
        }
    }
}

#[cfg(test)]
pub(crate) fn enter_test_slot() -> slot_gate::Guard {
    slot_gate::enter()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_down_encoder_is_not_asked_again() {
        let _held = EMBED.lock().unwrap_or_else(|err| err.into_inner());
        let previous = LAST_DENSE.swap(2, Ordering::Relaxed);
        struct Restore(u8);
        impl Drop for Restore {
            fn drop(&mut self) {
                LAST_DENSE.store(self.0, Ordering::Relaxed);
            }
        }
        let _restore = Restore(previous);
        let started = std::time::Instant::now();
        assert!(try_encode_query("a question the encoder must not see").is_none());
        assert!(
            started.elapsed() < Duration::from_millis(50),
            "a down encoder was waited on: {:?}",
            started.elapsed()
        );
    }

    const ANSWERING_STUB: &str = "#!/usr/bin/env python3
import json, sys
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    try:
        asked = json.loads(line)
    except json.JSONDecodeError:
        asked = {}
    texts = asked.get(\"texts\")
    if isinstance(texts, list):
        print(json.dumps({\"vs\": [[0.25, 0.5] for _ in texts]}), flush=True)
    else:
        print(json.dumps({\"v\": [0.25, 0.5]}), flush=True)
";

    /// `PACKSET_EMBED` pointed at a stub. `EMBED` is taken first, then the
    /// test gate, and the gate drops after the stub's variables are restored.
    struct Embedded {
        old_embed: Option<std::ffi::OsString>,
        old_inside: Option<std::ffi::OsString>,
        dense: u8,
        failure: String,
        dir: tempfile::TempDir,
        gate: Option<super::slot_gate::Guard>,
        _guard: std::sync::MutexGuard<'static, ()>,
    }

    impl Embedded {
        fn answering() -> Self {
            let guard = EMBED.lock().unwrap_or_else(|err| err.into_inner());
            let gate = super::enter_test_slot();
            let dir = tempfile::tempdir().unwrap();
            let stub = dir.path().join("packset-embed");
            crate::test_support::write_executable(&stub, ANSWERING_STUB);
            let old_embed = std::env::var_os("PACKSET_EMBED");
            let old_inside = std::env::var_os("INSIDE_EMBED");
            let failure = LAST_ENCODER_FAILURE
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .clone();
            // SAFETY: `EMBED` is locked, and the test gate is entered before
            // these variables change. `encode_now` and `try_encode_query`
            // enter that gate. This thread acquired `EMBED` before the gate.
            unsafe {
                std::env::set_var("PACKSET_EMBED", &stub);
                std::env::set_var("INSIDE_EMBED", "on");
            }
            reset_for_test();
            let started = Encoder::start(&stub, true).expect("the stub starts");
            {
                let mut slot = dense_slot().lock().unwrap_or_else(|err| err.into_inner());
                *slot = Some(started);
            }
            let dense = LAST_DENSE.swap(1, Ordering::Relaxed);
            Self {
                old_embed,
                old_inside,
                dense,
                failure,
                dir,
                gate: Some(gate),
                _guard: guard,
            }
        }
    }

    impl Drop for Embedded {
        fn drop(&mut self) {
            reset_for_test();
            // The stub directory stays until the child is gone.
            let _ = self.dir.path();
            LAST_DENSE.store(self.dense, Ordering::Relaxed);
            *LAST_ENCODER_FAILURE
                .lock()
                .unwrap_or_else(|err| err.into_inner()) = std::mem::take(&mut self.failure);
            // SAFETY: the test gate is still entered. These variables are
            // restored before that gate drops, and `EMBED` stays locked
            // until after the gate.
            unsafe {
                match self.old_embed.take() {
                    Some(value) => std::env::set_var("PACKSET_EMBED", value),
                    None => std::env::remove_var("PACKSET_EMBED"),
                }
                match self.old_inside.take() {
                    Some(value) => std::env::set_var("INSIDE_EMBED", value),
                    None => std::env::remove_var("INSIDE_EMBED"),
                }
            }
            self.gate.take();
        }
    }

    /// Another thread keeps `dense_slot` until `release`, or for five seconds.
    ///
    /// The gate is entered on this thread before the slot is taken, after
    /// `EMBED`. `Embedded` keeps the outer guard until `PACKSET_EMBED`,
    /// `INSIDE_EMBED`, the slot child, `LAST_DENSE`, and
    /// `LAST_ENCODER_FAILURE` are restored.
    struct SlotHold {
        release: Option<std::sync::mpsc::Sender<()>>,
        handle: Option<std::thread::JoinHandle<()>>,
        gate: Option<super::slot_gate::Guard>,
    }

    impl SlotHold {
        fn until_released() -> Self {
            let gate = super::enter_test_slot();
            let (ready_tx, ready_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let handle = std::thread::spawn(move || {
                let guard = dense_slot().lock().unwrap_or_else(|err| err.into_inner());
                let _ = ready_tx.send(());
                let _ = release_rx.recv_timeout(Duration::from_secs(5));
                drop(guard);
            });
            ready_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("the dense slot was not taken");
            Self {
                release: Some(release_tx),
                handle: Some(handle),
                gate: Some(gate),
            }
        }

        fn for_millis(millis: u64) -> Self {
            let gate = super::enter_test_slot();
            let (ready_tx, ready_rx) = std::sync::mpsc::channel();
            let handle = std::thread::spawn(move || {
                let guard = dense_slot().lock().unwrap_or_else(|err| err.into_inner());
                let _ = ready_tx.send(());
                std::thread::sleep(Duration::from_millis(millis));
                drop(guard);
            });
            ready_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("the dense slot was not taken");
            Self {
                release: None,
                handle: Some(handle),
                gate: Some(gate),
            }
        }
    }

    impl Drop for SlotHold {
        fn drop(&mut self) {
            if let Some(release) = self.release.take() {
                let _ = release.send(());
            }
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
            // The slot is free. The outer gate stays on `Embedded` until
            // the stub's variables are restored.
            self.gate.take();
        }
    }

    fn slot_is_held() {
        assert!(dense_slot().try_lock().is_err(), "the dense slot was free");
        assert_eq!(last_dense(), Some(true));
        assert!(binary().is_some(), "the stub is not the encoder binary");
    }

    /// QUERY_WAIT_BOUNDED: a live encoder (`LAST_DENSE` = 1) held for five
    /// seconds. The query returns nothing inside its budget.
    #[test]
    fn query_wait_bounded() {
        let _embedded = Embedded::answering();
        let _held = SlotHold::until_released();
        slot_is_held();
        let started = std::time::Instant::now();
        let got = try_encode_query("q");
        let took = started.elapsed();
        assert!(
            got.is_none(),
            "a held slot answered after {took:?}: {got:?}"
        );
        assert!(
            took < QUERY_ENCODER_WAIT + Duration::from_millis(250),
            "query wait took {took:?}"
        );
        assert!(
            took >= QUERY_ENCODER_WAIT,
            "the query returned before its budget: {took:?}"
        );
    }

    /// QUERY_WAIT_ANSWERS: the slot frees before the budget, and the query
    /// keeps the vector.
    #[test]
    fn query_wait_answers() {
        let _embedded = Embedded::answering();
        let _held = SlotHold::for_millis(200);
        slot_is_held();
        let started = std::time::Instant::now();
        let got = try_encode_query("q");
        let took = started.elapsed();
        assert_eq!(got, Some(vec![0.25, 0.5]), "took {took:?}");
        assert!(
            took < QUERY_ENCODER_WAIT,
            "the query waited out its budget: {took:?}"
        );
        assert!(
            took >= Duration::from_millis(150),
            "the slot was free for the whole call: {took:?}"
        );
    }

    /// QUERY_WAIT_COUNTED: a bounded give-up shows up on the `/stats` object.
    ///
    /// The slot gate is held, so this give-up is the only one in the
    /// window. The counter is cleared first and `/stats` then reports 1.
    #[test]
    fn query_wait_counted() {
        let _embedded = Embedded::answering();
        let _held = SlotHold::until_released();
        slot_is_held();
        QUERY_ENCODER_WAITS_SHED.store(0, Ordering::Relaxed);
        let started = std::time::Instant::now();
        let got = try_encode_query("q");
        let took = started.elapsed();
        let after = query_encoder_waits_shed();
        assert!(
            got.is_none()
                && took >= QUERY_ENCODER_WAIT
                && took < QUERY_ENCODER_WAIT + Duration::from_millis(250),
            "query wait took {took:?}, answer={got:?}"
        );
        assert_eq!(after, 1, "the give-up was not counted once, took {took:?}");
        let stats = crate::admit::Control::<()>::new(4, 128).snapshot().json();
        assert_eq!(
            stats["query_encoder_waits_shed"],
            json!(1),
            "query wait took {took:?}; stats {stats}"
        );
    }

    /// DOCUMENT_STILL_WAITS: `encode_document` behind a taken slot waits
    /// through [`QUERY_ENCODER_WAIT`] plus 250 ms, then answers once the
    /// slot is released.
    #[test]
    fn document_still_waits() {
        let _embedded = Embedded::answering();
        let held = SlotHold::until_released();
        slot_is_held();
        let started = std::time::Instant::now();
        let worker = std::thread::spawn(|| {
            // This thread is admitted. `encode` runs `encode_now` here, so
            // `lock_dense` runs while the stub is installed.
            let _pass = super::slot_gate::pass();
            encode_document("a document")
        });
        let limit = QUERY_ENCODER_WAIT + Duration::from_millis(250);
        let mut finished_while_held = false;
        while started.elapsed() < limit {
            if worker.is_finished() {
                finished_while_held = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        if worker.is_finished() {
            finished_while_held = true;
        }
        drop(held);
        let got = worker.join().expect("encode_document");
        let took = started.elapsed();
        assert!(
            !finished_while_held,
            "encode_document returned while the slot was taken after {took:?}: {got:?}"
        );
        assert_eq!(got, Some(vec![0.25, 0.5]), "took {took:?}");
        assert!(
            took >= limit,
            "encode_document returned inside the query budget: {took:?}"
        );
    }

    /// A query that gives the slot up names `rank` `lexical`.
    #[test]
    fn query_wait_names_the_rank_stage_lexical() {
        let _embedded = Embedded::answering();
        let dir = tempfile::tempdir().unwrap();
        let svc = crate::service::Service::open(crate::home::Home::new(dir.path())).unwrap();
        let atom = json!({
            "workspace": "w",
            "text": "Reviews open with a check.",
            "kind": "voice",
            "about_peer": "rgoswami",
            "by_peer": "hermes"
        });
        svc.add(atom.as_object().unwrap().clone()).unwrap();
        // `add` encodes on this thread, which already entered the gate, so
        // `LAST_DENSE` afterwards belongs to that encode. The slot is taken
        // next, the flag is set to 1, and the query wait reads that.
        let _held = SlotHold::until_released();
        LAST_DENSE.store(1, Ordering::Relaxed);
        slot_is_held();
        let panel = packset_core::Panel::default();
        let started = std::time::Instant::now();
        let found = svc
            .search("w", "reviews", 8, None, &panel, None, false, None)
            .unwrap();
        let took = started.elapsed();
        assert_eq!(
            found["rank"],
            json!("lexical"),
            "query wait took {took:?}: {found}"
        );
        assert!(
            took >= QUERY_ENCODER_WAIT && took < QUERY_ENCODER_WAIT + Duration::from_millis(250),
            "query wait took {took:?}"
        );
    }

    /// A stub and the globals a query test changes. `EMBED` and the slot
    /// gate are taken by the caller, before this, and stay held until this
    /// drops. The drop restores the variables before that gate drops.
    struct QueryEnv {
        old_embed: Option<std::ffi::OsString>,
        old_inside: Option<std::ffi::OsString>,
        dense: u8,
        failed_at: u64,
        shed: u64,
        last_embed: u64,
        budget_ms: u64,
        failure: String,
        _dir: tempfile::TempDir,
    }

    impl QueryEnv {
        fn install(script: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let stub = dir.path().join("packset-embed");
            crate::test_support::write_executable(&stub, script);
            let old_embed = std::env::var_os("PACKSET_EMBED");
            let old_inside = std::env::var_os("INSIDE_EMBED");
            let dense = LAST_DENSE.load(Ordering::Relaxed);
            let failed_at = LAST_DENSE_FAILED_AT.load(Ordering::Relaxed);
            let shed = QUERY_ENCODER_WAITS_SHED.load(Ordering::Relaxed);
            let last_embed = LAST_EMBED.load(Ordering::Relaxed);
            let budget_ms = QUERY_WAIT_BUDGET_MS.load(Ordering::Relaxed);
            let failure = LAST_ENCODER_FAILURE
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .clone();
            // SAFETY: `EMBED` is locked, and the test gate is entered before
            // these variables change. The start thread for a query encodes
            // with the path captured on this thread.
            unsafe {
                std::env::set_var("PACKSET_EMBED", &stub);
                std::env::set_var("INSIDE_EMBED", "on");
            }
            reset_for_test();
            QUERY_ENCODER_WAITS_SHED.store(0, Ordering::Relaxed);
            Self {
                old_embed,
                old_inside,
                dense,
                failed_at,
                shed,
                last_embed,
                budget_ms,
                failure,
                _dir: dir,
            }
        }
    }

    impl Drop for QueryEnv {
        fn drop(&mut self) {
            reset_for_test();
            LAST_DENSE.store(self.dense, Ordering::Relaxed);
            LAST_DENSE_FAILED_AT.store(self.failed_at, Ordering::Relaxed);
            LAST_EMBED.store(self.last_embed, Ordering::Relaxed);
            QUERY_ENCODER_WAITS_SHED.store(self.shed, Ordering::Relaxed);
            QUERY_WAIT_BUDGET_MS.store(self.budget_ms, Ordering::Relaxed);
            *LAST_ENCODER_FAILURE
                .lock()
                .unwrap_or_else(|err| err.into_inner()) = std::mem::take(&mut self.failure);
            // SAFETY: the test gate is still entered. These variables are
            // restored before that gate drops, and `EMBED` stays locked
            // until after the gate.
            unsafe {
                match self.old_embed.take() {
                    Some(value) => std::env::set_var("PACKSET_EMBED", value),
                    None => std::env::remove_var("PACKSET_EMBED"),
                }
                match self.old_inside.take() {
                    Some(value) => std::env::set_var("INSIDE_EMBED", value),
                    None => std::env::remove_var("INSIDE_EMBED"),
                }
            }
        }
    }

    fn slow_answering_stub(seconds: &str) -> String {
        // A backslash before a newline would drop the Python indentation.
        format!(
            "#!/usr/bin/env python3
import json, sys, time
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    time.sleep({seconds})
    try:
        asked = json.loads(line)
    except json.JSONDecodeError:
        asked = {{}}
    texts = asked.get(\"texts\")
    if isinstance(texts, list):
        print(json.dumps({{\"vs\": [[0.25, 0.5] for _ in texts]}}), flush=True)
    else:
        print(json.dumps({{\"v\": [0.25, 0.5]}}), flush=True)
"
        )
    }

    fn park_answering_child() {
        let path = binary().expect("the stub is the encoder");
        let child = Encoder::start(&path, true).expect("the stub starts");
        let mut slot = dense_slot().lock().unwrap_or_else(|err| err.into_inner());
        *slot = Some(child);
    }

    /// The first query after an idle stop starts the child and waits for it.
    #[test]
    fn an_idle_stop_is_waited_for() {
        let _held = EMBED.lock().unwrap_or_else(|err| err.into_inner());
        let _gate = enter_test_slot();
        let _env = QueryEnv::install(ANSWERING_STUB);
        park_answering_child();
        LAST_DENSE.store(1, Ordering::Relaxed);
        LAST_EMBED.store(1, Ordering::Relaxed);
        assert!(
            reap_if_older_than(Duration::from_secs(60)),
            "the idle encoder stayed up"
        );
        assert!(!dense_child_alive(), "the idle encoder was left up");
        assert_eq!(last_dense(), None);
        let started = std::time::Instant::now();
        let got = try_encode_query("a question after the encoder stopped");
        let took = started.elapsed();
        assert_eq!(got, Some(vec![0.25, 0.5]), "took {took:?}");
        assert!(
            took < QUERY_ENCODER_WAIT,
            "the query waited out its budget: {took:?}"
        );
        assert!(!take_query_ranked_lexical());
        assert!(take_query_wait().is_none());
        assert_eq!(query_encoder_waits_shed(), 0);
    }

    /// A document batch holds the slot before the encoder has answered.
    /// The query waits and keeps the vector.
    #[test]
    fn a_held_slot_is_waited_for_before_the_encoder_has_answered() {
        let _held = EMBED.lock().unwrap_or_else(|err| err.into_inner());
        let _gate = enter_test_slot();
        let _env = QueryEnv::install(ANSWERING_STUB);
        park_answering_child();
        LAST_DENSE.store(0, Ordering::Relaxed);
        let _slot = SlotHold::for_millis(80);
        let started = std::time::Instant::now();
        let got = try_encode_query("a question behind a write");
        let took = started.elapsed();
        assert_eq!(got, Some(vec![0.25, 0.5]), "took {took:?}");
        assert!(
            took >= Duration::from_millis(60),
            "the query did not wait: {took:?}"
        );
        assert!(took < QUERY_ENCODER_WAIT, "{took:?}");
        assert!(!take_query_ranked_lexical());
        assert_eq!(query_encoder_waits_shed(), 0);
    }

    /// A query that arrives while a cold start holds the slot waits for it.
    #[test]
    fn a_query_waits_while_a_cold_start_loads() {
        let _held = EMBED.lock().unwrap_or_else(|err| err.into_inner());
        let _gate = enter_test_slot();
        let _env = QueryEnv::install(&slow_answering_stub("0.12"));
        LAST_DENSE.store(0, Ordering::Relaxed);
        let worker = std::thread::spawn(|| {
            let _pass = super::slot_gate::pass();
            encode_document("a document that loads the encoder")
        });
        let spin = std::time::Instant::now();
        loop {
            if dense_slot().try_lock().is_err() {
                break;
            }
            assert!(
                !worker.is_finished(),
                "the load finished before it held the slot"
            );
            assert!(
                spin.elapsed() < Duration::from_secs(2),
                "the slot was not taken"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let started = std::time::Instant::now();
        let got = try_encode_query("a question while the encoder loads");
        let took = started.elapsed();
        let doc = worker.join().expect("the load thread");
        assert_eq!(doc, Some(vec![0.25, 0.5]), "the load did not answer");
        assert_eq!(got, Some(vec![0.25, 0.5]), "took {took:?}");
        assert!(
            took >= Duration::from_millis(50) && took < QUERY_ENCODER_WAIT,
            "{took:?}"
        );
        assert!(!take_query_ranked_lexical());
        assert_eq!(query_encoder_waits_shed(), 0);
    }

    /// Past the budget the search body names the wait, the reason, and
    /// `packset status`. A later search, with the slot free, stays dense.
    #[test]
    fn a_budget_expiry_names_the_wait_in_the_body() {
        let _held = EMBED.lock().unwrap_or_else(|err| err.into_inner());
        let _gate = enter_test_slot();
        let _env = QueryEnv::install(ANSWERING_STUB);
        let dir = tempfile::tempdir().unwrap();
        let svc = crate::service::Service::open(crate::home::Home::new(dir.path())).unwrap();
        let atom = json!({
            "workspace": "w",
            "text": "Reviews open with a check.",
            "kind": "voice",
            "about_peer": "rgoswami",
            "by_peer": "hermes"
        });
        svc.add(atom.as_object().unwrap().clone()).unwrap();
        LAST_DENSE.store(0, Ordering::Relaxed);
        QUERY_WAIT_BUDGET_MS.store(80, Ordering::Relaxed);
        let hold = SlotHold::until_released();
        let panel = packset_core::Panel::default();
        let started = std::time::Instant::now();
        let found = svc
            .search("w", "reviews", 8, None, &panel, None, false, None)
            .unwrap();
        let took = started.elapsed();
        assert_eq!(found["rank"], json!("lexical"), "took {took:?}: {found}");
        assert!(
            took >= Duration::from_millis(80) && took < Duration::from_millis(330),
            "query wait took {took:?}"
        );
        let wait_ms = found["wait_ms"].as_u64().expect("wait_ms");
        assert!(wait_ms >= 80, "{found}");
        assert_eq!(
            found["wait_reason"],
            json!("slot held by a write"),
            "{found}"
        );
        assert_eq!(found["command"], json!("packset status"), "{found}");
        assert_eq!(query_encoder_waits_shed(), 1, "{found}");
        drop(hold);
        let again = svc
            .search("w", "reviews", 8, None, &panel, None, false, None)
            .unwrap();
        assert_eq!(again["rank"], json!("fused"), "{again}");
        assert!(again.get("wait_ms").is_none(), "{again}");
        assert_eq!(query_encoder_waits_shed(), 1);
    }

    /// A cold start that outlasts the budget ranks by words and says so.
    #[test]
    fn a_load_past_the_budget_names_the_load() {
        let _held = EMBED.lock().unwrap_or_else(|err| err.into_inner());
        let _gate = enter_test_slot();
        let _env = QueryEnv::install(&slow_answering_stub("0.4"));
        QUERY_WAIT_BUDGET_MS.store(80, Ordering::Relaxed);
        LAST_DENSE.store(0, Ordering::Relaxed);
        let started = std::time::Instant::now();
        let got = try_encode_query("a question during a cold start");
        let took = started.elapsed();
        assert!(got.is_none(), "{got:?} took {took:?}");
        assert!(
            took >= Duration::from_millis(80) && took < Duration::from_millis(330),
            "{took:?}"
        );
        assert!(take_query_ranked_lexical());
        let note = take_query_wait().expect("the give-up was recorded");
        assert_eq!(note.why, QueryWaitWhy::Loading);
        assert!(note.waited_ms >= 80, "{}", note.waited_ms);
        assert_eq!(query_encoder_waits_shed(), 1);
        let line = ranked_by_words_line(note.waited_ms, note.why.as_str(), QUERY_WAIT_COMMAND);
        assert_eq!(
            line,
            format!(
                "ranked by words after {} ms (encoder still loading); run packset status",
                note.waited_ms
            )
        );
    }

    /// The budget runs out while the encoder is already down. The query
    /// names that, instead of returning with the counter left at zero.
    #[test]
    fn a_down_encoder_past_the_budget_names_the_outage() {
        let _held = EMBED.lock().unwrap_or_else(|err| err.into_inner());
        let _gate = enter_test_slot();
        let _env = QueryEnv::install(ANSWERING_STUB);
        QUERY_WAIT_BUDGET_MS.store(150, Ordering::Relaxed);
        LAST_DENSE.store(0, Ordering::Relaxed);
        let seen = QUERY_ATTEMPT.load(Ordering::SeqCst);
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let guard = dense_slot().lock().unwrap_or_else(|err| err.into_inner());
            let _ = ready_tx.send(());
            let spin = std::time::Instant::now();
            while QUERY_ATTEMPT.load(Ordering::SeqCst) == seen
                && spin.elapsed() < Duration::from_secs(2)
            {
                std::thread::sleep(Duration::from_millis(1));
            }
            LAST_DENSE.store(2, Ordering::Relaxed);
            std::thread::sleep(Duration::from_millis(500));
            drop(guard);
        });
        ready_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("the slot was not taken");
        let started = std::time::Instant::now();
        let got = try_encode_query("a question while the encoder is down");
        let took = started.elapsed();
        let _ = holder.join();
        assert!(got.is_none(), "{got:?} took {took:?}");
        assert!(
            took >= Duration::from_millis(120) && took < Duration::from_millis(400),
            "{took:?}"
        );
        assert!(take_query_ranked_lexical());
        let note = take_query_wait().expect("the give-up was recorded");
        assert_eq!(note.why, QueryWaitWhy::Down);
        assert_eq!(note.why.as_str(), "encoder down");
        assert!(note.waited_ms >= 120, "{}", note.waited_ms);
        assert_eq!(query_encoder_waits_shed(), 1);
    }

    /// A write that fails while a query decides to try the encoder again
    /// keeps the time of its failure. A failure without one is never retried,
    /// and every later query would rank by words.
    #[test]
    fn a_failure_during_a_retry_keeps_its_time() {
        let _held = EMBED.lock().unwrap_or_else(|err| err.into_inner());
        let _gate = enter_test_slot();
        let _env = QueryEnv::install(ANSWERING_STUB);
        let binary = Path::new("packset-embed");
        for round in 0..2_000 {
            LAST_DENSE_FAILED_AT.store(1, Ordering::Relaxed);
            LAST_DENSE.store(2, Ordering::Relaxed);
            let both = std::sync::Barrier::new(2);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    both.wait();
                    note_encoder_down(binary, "");
                });
                both.wait();
                let _ = dense_circuit_open();
            });
            let down = LAST_DENSE.load(Ordering::Relaxed) == 2;
            let timed = LAST_DENSE_FAILED_AT.load(Ordering::Relaxed) != 0;
            assert!(
                !down || timed,
                "round {round} left a failure without a time"
            );
        }
    }

    /// An encoder that dies on a query is recorded with what it wrote, as
    /// one that never starts is.
    #[test]
    fn an_encoder_that_dies_on_a_query_says_why() {
        let _held = EMBED.lock().unwrap_or_else(|err| err.into_inner());
        let _gate = enter_test_slot();
        let _env = QueryEnv::install(
            "#!/usr/bin/env python3
import json, sys
sys.stdin.readline()
print(json.dumps({\"v\": [0.25, 0.5]}), flush=True)
sys.stdin.readline()
print(\"encoder-out-of-memory\", file=sys.stderr)
sys.exit(1)
",
        );
        QUERY_WAIT_BUDGET_MS.store(20_000, Ordering::Relaxed);
        assert_eq!(failure(), None);
        // The load answers its probe, and the query is the second line.
        assert!(try_encode_query("a question").is_none());
        let why = failure().expect("the outage has a reason");
        assert!(why.contains("encoder-out-of-memory"), "{why}");
        LAST_DENSE.store(1, Ordering::Relaxed);
        assert_eq!(failure(), None, "an encoder that answers has none");
    }

    #[test]
    fn the_query_wait_is_a_setting() {
        assert_eq!(query_wait_from(None), QUERY_ENCODER_WAIT);
        assert_eq!(query_wait_from(Some("250")), Duration::from_millis(250));
        assert_eq!(query_wait_from(Some(" 3000 ")), Duration::from_secs(3));
        assert_eq!(query_wait_from(Some("0")), Duration::ZERO);
        assert_eq!(query_wait_from(Some("off")), Duration::ZERO);
        assert_eq!(query_wait_from(Some("none")), Duration::ZERO);
        assert_eq!(query_wait_from(Some("soon")), QUERY_ENCODER_WAIT);
    }

    /// `PACKSET_EMBED_QUERY_WAIT_MS=0` ranks by words at once and still
    /// starts the encoder, so the next query is dense.
    #[test]
    fn a_zero_query_wait_starts_the_encoder_and_does_not_wait() {
        struct RestoreWait(Option<std::ffi::OsString>);
        impl Drop for RestoreWait {
            fn drop(&mut self) {
                // SAFETY: `EMBED` is locked and the test gate is entered
                // until after this guard drops.
                unsafe {
                    match self.0.take() {
                        Some(value) => std::env::set_var("PACKSET_EMBED_QUERY_WAIT_MS", value),
                        None => std::env::remove_var("PACKSET_EMBED_QUERY_WAIT_MS"),
                    }
                }
            }
        }
        let _held = EMBED.lock().unwrap_or_else(|err| err.into_inner());
        let _gate = enter_test_slot();
        let _env = QueryEnv::install(&slow_answering_stub("0.3"));
        let _wait = RestoreWait(std::env::var_os("PACKSET_EMBED_QUERY_WAIT_MS"));
        // SAFETY: `EMBED` is locked and the test gate is entered.
        unsafe { std::env::set_var("PACKSET_EMBED_QUERY_WAIT_MS", "0") };
        LAST_DENSE.store(0, Ordering::Relaxed);
        let started = std::time::Instant::now();
        let got = try_encode_query("a question that will not wait");
        let took = started.elapsed();
        assert!(got.is_none(), "{got:?} took {took:?}");
        assert!(
            took < Duration::from_millis(200),
            "the query waited: {took:?}"
        );
        assert!(take_query_ranked_lexical());
        let note = take_query_wait().expect("the give-up was recorded");
        assert_eq!(note.why, QueryWaitWhy::Loading);
        assert_eq!(query_encoder_waits_shed(), 1);
        let spin = std::time::Instant::now();
        while STARTING.load(Ordering::Acquire) && spin.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(dense_child_alive(), "the query did not start the encoder");
        let again = try_encode_query("a question once the encoder is up");
        assert_eq!(again, Some(vec![0.25, 0.5]));
        assert!(take_query_wait().is_none());
    }

    /// A free encoder answers without spending the wait budget.
    #[test]
    fn a_free_encoder_is_not_delayed() {
        let _held = EMBED.lock().unwrap_or_else(|err| err.into_inner());
        let _gate = enter_test_slot();
        let _env = QueryEnv::install(ANSWERING_STUB);
        park_answering_child();
        LAST_DENSE.store(1, Ordering::Relaxed);
        let started = std::time::Instant::now();
        let got = try_encode_query("a question the encoder can answer now");
        let took = started.elapsed();
        assert_eq!(got, Some(vec![0.25, 0.5]), "took {took:?}");
        assert!(
            took < Duration::from_millis(200),
            "a free encoder was delayed: {took:?}"
        );
        assert!(!take_query_ranked_lexical());
        assert!(take_query_wait().is_none());
        assert_eq!(query_encoder_waits_shed(), 0);
    }

    /// The child is stopped after it has sat unused, and another can be
    /// started for the next call. The limit is the argument, not the
    /// process default. The stub is handed to the slot directly, so the
    /// test does not retarget `PACKSET_EMBED` for every other test.
    #[test]
    fn an_idle_encoder_stops_and_the_next_call_starts_it() {
        let _held = EMBED.lock().unwrap_or_else(|err| err.into_inner());
        reset_for_test();
        let previous = LAST_DENSE.load(Ordering::Relaxed);
        struct Restore(u8);
        impl Drop for Restore {
            fn drop(&mut self) {
                reset_for_test();
                LAST_EMBED.store(0, Ordering::Relaxed);
                LAST_DENSE.store(self.0, Ordering::Relaxed);
            }
        }
        let _restore = Restore(previous);
        let dir = tempfile::tempdir().unwrap();
        let stub = dir.path().join("packset-embed");
        crate::test_support::write_executable(
            &stub,
            r#"#!/usr/bin/env python3
import json, sys
for line in sys.stdin:
    print(json.dumps({"v": [0.25, 0.5]}), flush=True)
"#,
        );
        let started = Encoder::start(&stub, true).expect("the stub starts");
        {
            let mut slot = dense_slot().lock().unwrap_or_else(|err| err.into_inner());
            *slot = Some(started);
        }
        {
            let mut slot = dense_slot().lock().unwrap_or_else(|err| err.into_inner());
            let vectors = slot
                .as_mut()
                .expect("the encoder was not installed")
                .encode_batch(&["a sentence".into()], true);
            assert_eq!(vectors, Some(vec![vec![0.25, 0.5]]));
        }
        assert!(dense_child_alive(), "the encoder was not started");
        LAST_EMBED.store(1, Ordering::Relaxed);
        assert!(reap_if_older_than(Duration::from_secs(60)));
        assert!(!dense_child_alive(), "the idle encoder was left up");
        let mut again = Encoder::start(&stub, true).expect("the stub starts again");
        let vectors = again.encode_batch(&["a sentence".into()], true);
        assert_eq!(vectors, Some(vec![vec![0.25, 0.5]]));
    }

    #[test]
    fn a_busy_cross_encoder_is_skipped_after_a_short_wait() {
        let slot: Slot = Mutex::new(None);
        let held = slot.lock().unwrap();
        let started = std::time::Instant::now();
        assert!(wait_for(&slot, std::time::Duration::from_millis(50)).is_none());
        assert!(started.elapsed() >= std::time::Duration::from_millis(50));
        drop(held);
        assert!(wait_for(&slot, std::time::Duration::from_millis(50)).is_some());
    }

    /// `wait_for` recovers a poisoned slot and calls `clear_poison`, so the
    /// next `lock` is `Ok`.
    #[test]
    fn a_recovered_wait_clears_the_poison_flag() {
        let slot: Slot = Mutex::new(None);
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = slot.lock().expect("the fresh slot locks");
            panic!("poison the slot");
        }));
        assert!(caught.is_err(), "the slot holder returned");
        assert!(slot.lock().is_err(), "the slot was not poisoned");
        let guard =
            wait_for(&slot, Duration::from_millis(50)).expect("the poisoned slot is recovered");
        drop(guard);
        assert!(slot.lock().is_ok(), "the slot lock stayed poisoned");
    }

    /// A found binary is kept for good; a miss, only until the wait runs out.
    #[test]
    fn a_found_binary_is_kept_and_a_miss_is_looked_for_again() {
        let looked = std::cell::Cell::new(0);
        let missing = || {
            looked.set(looked.get() + 1);
            None
        };
        let slow = Kept::new(Duration::from_secs(60));
        assert_eq!(slow.get(missing), None);
        assert_eq!(slow.get(missing), None);
        assert_eq!(
            looked.get(),
            1,
            "a miss was looked for again inside the wait"
        );

        let quick = Kept::new(Duration::ZERO);
        assert_eq!(quick.get(|| None), None);
        let installed = PathBuf::from("/opt/packset-embed");
        assert_eq!(
            quick.get(|| Some(installed.clone())),
            Some(installed.clone())
        );
        assert_eq!(
            quick.get(|| panic!("a found binary was looked for again")),
            Some(installed)
        );
    }

    /// A waiter takes whichever pool slot is free, not the first: with
    /// the first slot held, the poll answers from the second, and with
    /// both free it prefers the first. No threads, no timing.
    #[test]
    fn waiters_take_whichever_pool_slot_is_free() {
        let slots: [Slot; 2] = [Mutex::new(None), Mutex::new(None)];
        let held = slots[0].lock().unwrap();
        {
            let _guard = poll_slots(&slots).expect("the free slot answers");
            assert!(slots[1].try_lock().is_err(), "the poll took the held slot");
        }
        drop(held);
        {
            let _guard = poll_slots(&slots).expect("a slot answers");
            assert!(
                slots[0].try_lock().is_err(),
                "the poll skipped the free first slot"
            );
        }
        assert!(poll_slots(&[]).is_none());
    }

    /// `poll_slots` recovers a poisoned slot and calls `clear_poison`, so
    /// the next `lock` is `Ok`.
    #[test]
    fn a_recovered_poll_clears_the_poison_flag() {
        let slots: [Slot; 1] = [Mutex::new(None)];
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = slots[0].lock().expect("the fresh slot locks");
            panic!("poison the slot");
        }));
        assert!(caught.is_err(), "the slot holder returned");
        let guard = poll_slots(&slots).expect("the poisoned slot is recovered");
        drop(guard);
        assert!(slots[0].lock().is_ok(), "the slot lock stayed poisoned");
    }

    /// A batch spreads over at most one chunk per slot: contiguous,
    /// gapless ranges covering every text exactly once, never more chunks
    /// than slots and never an empty one. No threads, no model.
    #[test]
    fn a_batch_spreads_over_at_most_one_chunk_per_slot() {
        assert!(plan_chunks(0, 4).is_empty());
        assert!(plan_chunks(5, 0).is_empty());
        assert_eq!(plan_chunks(1, 4), vec![0..1]);
        assert_eq!(plan_chunks(4, 2), vec![0..2, 2..4]);
        assert_eq!(plan_chunks(7, 3), vec![0..3, 3..5, 5..7]);
        let ranges = plan_chunks(10, 4);
        assert_eq!(ranges.len(), 4);
        let mut seen = [false; 10];
        for (i, range) in ranges.iter().enumerate() {
            if i > 0 {
                assert_eq!(range.start, ranges[i - 1].end, "a gap between chunks");
            }
            assert!(!range.is_empty(), "a slot waits on nothing");
            for j in range.clone() {
                assert!(!seen[j], "two chunks share index {j}");
                seen[j] = true;
            }
        }
        assert!(seen.iter().all(|seen| *seen), "a text has no chunk");
    }

    /// One encoder, whatever `PACKSET_EMBED_QUERY_WORKERS` says. Documents
    /// and queries share that child, so a cold start cannot load the model
    /// twice. The queue is borrowed directly without notifying, so the
    /// pump stays asleep.
    #[test]
    fn one_encoder_is_shared_by_documents_and_queries() {
        let _held = EMBED.lock().unwrap_or_else(|e| e.into_inner());
        let old_workers = std::env::var_os("PACKSET_EMBED_QUERY_WORKERS");
        // SAFETY: EMBED is held, so no other test reads this variable.
        unsafe { std::env::set_var("PACKSET_EMBED_QUERY_WORKERS", "4") };
        let slots = pool_slots().len();
        let (tx, _rx) = std::sync::mpsc::sync_channel(1);
        {
            let (lock, _) = pending();
            lock.lock().unwrap().push(Pending {
                text: "a waiting query".to_string(),
                query: true,
                tx,
            });
        }
        let throttled = spread_slots(false);
        {
            let (lock, _) = pending();
            lock.lock().unwrap().clear();
        }
        let free = spread_slots(false);
        let queries = spread_slots(true);
        unsafe {
            match old_workers {
                Some(v) => std::env::set_var("PACKSET_EMBED_QUERY_WORKERS", v),
                None => std::env::remove_var("PACKSET_EMBED_QUERY_WORKERS"),
            }
        }
        drop(_held);
        assert_eq!(slots, 1, "a second encoder was kept");
        assert_eq!(query_workers(), 1);
        assert_eq!(throttled, 1);
        assert_eq!(free, 1);
        assert_eq!(queries, 1);
    }

    /// An explicit encoder beats any kept discovery: even if a burst has
    /// already cached the tree lookup, naming `PACKSET_EMBED` answers
    /// from the variable without touching the cache. `false` never runs
    /// here; `binary` only checks it is executable. It is taken from
    /// `PATH` because macOS keeps it in `/usr/bin` and has no `/bin/false`.
    #[test]
    fn an_explicit_encoder_beats_any_cached_discovery() {
        let _held = EMBED.lock().unwrap_or_else(|e| e.into_inner());
        let gate = enter_test_slot();
        let program = which("false").expect("false is on PATH");
        let old = std::env::var_os("PACKSET_EMBED");
        // SAFETY: `EMBED` is locked, so no other test reads this variable.
        // This thread owns the `enter_test_slot` guard.
        unsafe { std::env::set_var("PACKSET_EMBED", &program) };
        let found = binary();
        unsafe {
            match old {
                Some(v) => std::env::set_var("PACKSET_EMBED", v),
                None => std::env::remove_var("PACKSET_EMBED"),
            }
        }
        drop(gate);
        drop(_held);
        assert_eq!(found, Some(program));
    }

    /// Discovery finds an encoder on the search path. The planted
    /// directory is first on the list `discover_on` receives, and
    /// `discover` calls `discover_on` with the process `PATH`.
    #[test]
    fn discovery_finds_an_encoder_on_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let plant = dir.path().join("packset-embed");
        crate::test_support::write_executable(&plant, "#!/bin/sh\nexit 1\n");
        let found = discover_on(Some(std::env::join_paths([dir.path()]).unwrap()));
        assert_eq!(found, Some(plant));
    }

    /// A scoped thread panics while `rerank_slot` stores a live child.
    /// `reset_for_test` stores `None`, drops the slot guard, then calls
    /// `clear_poison`, so the next `lock` is `Ok` and the slot is empty.
    /// The pid is `Encoder`'s `child` id, read before the value moves into
    /// the slot. After `reset_for_test`, `kill` with signal 0 returns `-1`
    /// and sets `errno` to `ESRCH`.
    #[test]
    fn reset_clears_a_poisoned_slot() {
        let _held = EMBED.lock().unwrap_or_else(|err| err.into_inner());
        let gate = enter_test_slot();
        let dir = tempfile::tempdir().unwrap();
        let stub = dir.path().join("packset-embed");
        crate::test_support::write_executable(
            &stub,
            "#!/usr/bin/env python3\nimport sys\nsys.stdin.read()\n",
        );
        let started = Encoder::start(&stub, true).expect("the stub starts");
        let pid = started.child.id();
        {
            let mut slot = rerank_slot().lock().unwrap_or_else(|err| err.into_inner());
            *slot = Some(started);
        }
        let caught = std::panic::catch_unwind(|| {
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    let _guard = rerank_slot().lock().unwrap_or_else(|err| err.into_inner());
                    panic!("poison the slot");
                });
            });
        });
        assert!(caught.is_err(), "the slot holder returned");
        reset_for_test();
        let locked = rerank_slot().lock();
        assert!(locked.is_ok(), "the slot lock stayed poisoned");
        assert!(locked.expect("rerank slot").is_none());
        // SAFETY: `kill` with signal 0 reports whether `pid` names a process.
        let rc = unsafe { libc::kill(pid.cast_signed(), 0) };
        let errno = std::io::Error::last_os_error().raw_os_error();
        assert!(
            rc == -1 && errno == Some(libc::ESRCH),
            "child {pid} stayed after `reset_for_test` (rc {rc}, errno {errno:?})"
        );
        drop(gate);
    }

    /// `lock_dense` recovers a poisoned dense slot and calls `clear_poison`,
    /// so the next `lock` is `Ok` and the guard sees an empty slot.
    #[test]
    fn lock_dense_recovers_a_poisoned_slot() {
        let _held = EMBED.lock().unwrap_or_else(|err| err.into_inner());
        let gate = enter_test_slot();
        struct Clear;
        impl Drop for Clear {
            fn drop(&mut self) {
                reset_for_test();
            }
        }
        let _clear = Clear;
        reset_for_test();
        let caught = std::panic::catch_unwind(|| {
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    let _guard = dense_slot().lock().unwrap_or_else(|err| err.into_inner());
                    panic!("poison the dense slot");
                });
            });
        });
        assert!(caught.is_err(), "the slot holder returned");
        assert!(
            dense_slot().lock().is_err(),
            "the dense slot was not poisoned"
        );
        let guard = lock_dense().expect("a poisoned dense slot is recovered");
        assert!(guard.is_none());
        drop(guard);
        assert!(dense_slot().lock().is_ok(), "the slot lock stayed poisoned");
        drop(gate);
    }

    /// `reap_if_older_than` recovers both poisoned slots, dense and rerank.
    /// It calls `clear_poison` on each, so the next `lock` is `Ok`.
    #[test]
    fn reap_clears_a_poisoned_slot() {
        let _held = EMBED.lock().unwrap_or_else(|err| err.into_inner());
        let gate = enter_test_slot();
        struct Clear;
        impl Drop for Clear {
            fn drop(&mut self) {
                reset_for_test();
            }
        }
        let _clear = Clear;
        reset_for_test();
        for slot in [dense_slot(), rerank_slot()] {
            let caught = std::panic::catch_unwind(|| {
                std::thread::scope(|scope| {
                    scope.spawn(|| {
                        let _guard = slot.lock().unwrap_or_else(|err| err.into_inner());
                        panic!("poison the slot");
                    });
                });
            });
            assert!(caught.is_err(), "the slot holder returned");
        }
        LAST_EMBED.store(1, Ordering::Relaxed);
        assert!(reap_if_older_than(Duration::from_secs(60)));
        assert!(
            dense_slot().lock().is_ok(),
            "the dense slot lock stayed poisoned"
        );
        assert!(
            rerank_slot().lock().is_ok(),
            "the rerank slot lock stayed poisoned"
        );
        drop(gate);
    }

    /// `try_encode_query` recovers a poisoned slot with a live child in it.
    /// It encodes with that child and calls `clear_poison`, so the next
    /// `lock` is `Ok`.
    #[test]
    fn try_encode_query_recovers_a_poisoned_child() {
        let _embedded = Embedded::answering();
        let caught = std::panic::catch_unwind(|| {
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    let _guard = dense_slot().lock().unwrap_or_else(|err| err.into_inner());
                    panic!("poison the dense slot");
                });
            });
        });
        assert!(caught.is_err(), "the slot holder returned");
        let vector = try_encode_query("a question the encoder can answer")
            .expect("the poisoned slot still encodes");
        assert_eq!(vector, vec![0.25, 0.5]);
        assert!(dense_slot().lock().is_ok(), "the slot lock stayed poisoned");
    }

    /// Concurrent cold starts share one child. Four searches ask at once,
    /// the stub sleeps before it answers, and one pid is written. A second
    /// child would be a second model. The test thread enters the gate before
    /// `PACKSET_EMBED` is set, and each worker calls `slot_gate::pass` before
    /// the barrier, so the four `encode_now` calls meet in `lock_dense`.
    /// A probe calls `enter_test_slot` and, while its guard is live, reads
    /// the pid log and `PACKSET_EMBED`. The pid assert is that log: one id.
    /// The env read is the value saved before the stub assignment.
    #[test]
    fn concurrent_cold_starts_share_one_encoder() {
        let _held = EMBED.lock().unwrap_or_else(|e| e.into_inner());
        let gate = enter_test_slot();
        let old_embed = std::env::var_os("PACKSET_EMBED");
        let dir = tempfile::tempdir().unwrap();
        let pids = dir.path().join("pids");
        let stub = dir.path().join("packset-embed");
        crate::test_support::write_executable(
            &stub,
            format!(
                r#"#!/usr/bin/env python3
import json, os, pathlib, sys, time
log = pathlib.Path(r"{log}")
for line in sys.stdin:
    try:
        asked = json.loads(line)
    except json.JSONDecodeError:
        continue
    text = asked.get("text") or ""
    if text.startswith("spread "):
        with log.open("a") as handle:
            handle.write(str(os.getpid()) + "\n")
        time.sleep(0.2)
    print(json.dumps({{"v": [0.1]}}), flush=True)
"#,
                log = pids.display()
            ),
        );
        // SAFETY: `EMBED` is held, so no other test reads this variable.
        // The probe waits in `enter_test_slot`, then reads the pid log and
        // `PACKSET_EMBED`. It gets past `enter_test_slot` at `drop(gate)`,
        // after this variable is restored.
        unsafe { std::env::set_var("PACKSET_EMBED", &stub) };
        let (phase_tx, phase_rx) = std::sync::mpsc::channel();
        let (probe_tx, probe_rx) = std::sync::mpsc::channel();
        let log = pids.clone();
        let probe = std::thread::spawn(move || {
            let _ = phase_tx.send(());
            let guard = enter_test_slot();
            let seen = std::env::var_os("PACKSET_EMBED");
            let logged = std::fs::read_to_string(&log).unwrap_or_default();
            drop(guard);
            probe_tx
                .send((seen, logged))
                .expect("the probe channel stays open");
        });
        phase_rx
            .recv()
            .expect("the probe thread has sent and its next call is `enter_test_slot`");
        // The probe thread has sent, and its next call is `enter_test_slot`.
        // The `waiters` loop below polls until `waiters()` is non-zero,
        // `probe_rx.try_recv` returns, or 500 ms pass.
        // A non-zero count is a thread waiting inside `enter`.
        // The probe is the waiter this test starts.
        // The pid log is read after `drop(gate)`.
        let started = std::time::Instant::now();
        let mut early = None;
        while super::slot_gate::waiters() == 0 && early.is_none() {
            if let Ok(obs) = probe_rx.try_recv() {
                early = Some(obs);
                break;
            }
            if started.elapsed() > Duration::from_millis(500) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        *dense_slot().lock().unwrap_or_else(|e| e.into_inner()) = None;
        LAST_DENSE.store(0, Ordering::Relaxed);
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(4));
        let mut handles = Vec::new();
        for i in 0..4 {
            let barrier = std::sync::Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                let _pass = super::slot_gate::pass();
                barrier.wait();
                encode_now(&[format!("spread {i}")], true)
            }));
        }
        let mut answered = 0usize;
        for handle in handles {
            if handle.join().unwrap().is_some() {
                answered += 1;
            }
        }
        *dense_slot().lock().unwrap_or_else(|e| e.into_inner()) = None;
        // SAFETY: `EMBED` is held. The probe reads the pid log and
        // `PACKSET_EMBED` after `drop(gate)`, and this restore runs before
        // that drop.
        unsafe {
            match &old_embed {
                Some(v) => std::env::set_var("PACKSET_EMBED", v),
                None => std::env::remove_var("PACKSET_EMBED"),
            }
        }
        drop(gate);
        probe.join().expect("the probe thread returned");
        let (seen, logged) = match early {
            Some(obs) => obs,
            None => probe_rx.recv().expect("the probe sent its read"),
        };
        let mut ids: Vec<_> = logged.lines().filter(|line| !line.is_empty()).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(
            ids.len(),
            1,
            "cold starts left {} encoder pids, one expected: {logged}",
            ids.len()
        );
        assert_eq!(
            seen, old_embed,
            "the probe read the stub path from `PACKSET_EMBED`"
        );
        drop(_held);
        assert_eq!(answered, 4, "a search was not answered");
    }

    /// Parks a thread in `slot_gate::enter` and checks that
    /// `slot_gate::waiters` reads 0 once that thread leaves.
    #[test]
    fn waiters_return_to_zero_after_the_waiter_leaves() {
        let gate = enter_test_slot();
        let spawned = std::thread::spawn(|| {
            let guard = enter_test_slot();
            drop(guard);
        });
        let parked = std::time::Instant::now();
        while super::slot_gate::waiters() < 1 {
            assert!(
                parked.elapsed() < Duration::from_secs(5),
                "the spawned thread never parked in `enter`"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        drop(gate);
        spawned.join().expect("the waiter thread returned");
        let left = std::time::Instant::now();
        while super::slot_gate::waiters() != 0 {
            assert!(
                left.elapsed() < Duration::from_secs(5),
                "the waiter count stayed above 0"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// An encoder that is on disk but does not answer is reported as not
    /// answering, not as available.
    #[test]
    fn an_encoder_that_dies_is_recorded_as_not_answering() {
        let _held = EMBED.lock().unwrap_or_else(|e| e.into_inner());
        let gate = enter_test_slot();
        let program = which("false").expect("false is on PATH");
        let before = std::env::var_os("PACKSET_EMBED");
        // SAFETY: `EMBED` is locked, so no other test reads this variable.
        // This thread owns the `enter_test_slot` guard.
        unsafe { std::env::set_var("PACKSET_EMBED", &program) };
        // The slot may still hold a child from an earlier test. Clear
        // it so that child is dropped before `encode_now` starts
        // `false`.
        *dense_slot().lock().unwrap_or_else(|e| e.into_inner()) = None;
        let named = binary();
        let encoded = encode_now(&["a text".to_string()], false);
        let dense = last_dense();
        *dense_slot().lock().unwrap_or_else(|e| e.into_inner()) = None;
        unsafe {
            match before {
                Some(v) => std::env::set_var("PACKSET_EMBED", v),
                None => std::env::remove_var("PACKSET_EMBED"),
            }
        }
        drop(gate);
        drop(_held);
        assert_eq!(named, Some(program));
        assert!(encoded.is_none());
        assert_eq!(dense, Some(false));
    }

    /// A child that writes its reason and exits is quoted in the log.
    /// The dynamic linker does this for a missing symbol, and that text
    /// used to be thrown away with the child's stderr.
    #[test]
    fn an_encoder_that_exits_at_once_logs_its_stderr() {
        let _held = EMBED.lock().unwrap_or_else(|e| e.into_inner());
        let gate = enter_test_slot();
        let before = std::env::var_os("PACKSET_EMBED");
        let dir = tempfile::tempdir().unwrap();
        let stub = dir.path().join("packset-embed");
        std::fs::write(
            &stub,
            "#!/bin/sh\n\
echo 'version GLIBC_2.43 not found (required by packset-embed)' >&2\n\
echo 'version GLIBCXX_3.4.34 not found (required by packset-embed)' >&2\n\
i=0\n\
while [ \"$i\" -lt 8 ]; do\n\
  i=$((i + 1))\n\
  echo \"encoder-stderr-extra-$i\" >&2\n\
done\n\
echo 'encoder-stderr-dropped' >&2\n\
exit 1\n",
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        let mut perm = std::fs::metadata(&stub).unwrap().permissions();
        perm.set_mode(0o755);
        std::fs::set_permissions(&stub, perm).unwrap();
        // SAFETY: `EMBED` is locked, so no other test reads this variable.
        // This thread owns the `enter_test_slot` guard.
        unsafe { std::env::set_var("PACKSET_EMBED", &stub) };
        *dense_slot().lock().unwrap_or_else(|e| e.into_inner()) = None;
        LAST_DENSE.store(0, Ordering::Relaxed);
        *LAST_ENCODER_FAILURE
            .lock()
            .unwrap_or_else(|err| err.into_inner()) = String::new();
        assert!(encode_now(&["a text".to_string()], false).is_none());
        let line = LAST_ENCODER_FAILURE
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone();
        *dense_slot().lock().unwrap_or_else(|e| e.into_inner()) = None;
        unsafe {
            match before {
                Some(v) => std::env::set_var("PACKSET_EMBED", v),
                None => std::env::remove_var("PACKSET_EMBED"),
            }
        }
        drop(gate);
        assert!(
            line.contains("did not answer"),
            "the outage line was dropped: {line}"
        );
        assert!(
            line.contains("GLIBC_2.43"),
            "the loader line was not logged: {line}"
        );
        assert!(
            line.contains("GLIBCXX_3.4.34"),
            "the second loader line was not logged: {line}"
        );
        assert!(
            line.contains("encoder-stderr-extra-6"),
            "a line inside the cap was dropped: {line}"
        );
        assert!(
            !line.contains("encoder-stderr-extra-7"),
            "a line past the cap was logged: {line}"
        );
        assert!(
            !line.contains("encoder-stderr-dropped"),
            "the tail was logged: {line}"
        );
        assert_eq!(last_dense(), Some(false));
    }

    #[test]
    fn a_path_that_is_not_a_program_is_not_an_encoder() {
        assert!(!is_executable(&PathBuf::from("/nonexistent/packset-embed")));
        assert!(!is_executable(&PathBuf::from("/etc")));
    }

    #[test]
    fn empty_text_is_never_sent_to_a_model() {
        assert!(encode("", false).is_none());
        assert!(encode("   ", true).is_none());
    }

    /// No candidates is an empty ballot, not a missing reranker.
    #[test]
    fn nothing_to_rerank_is_an_empty_ballot_and_not_a_failure() {
        assert_eq!(rerank("which search tool", &[]), Some(Vec::new()));
        // An empty question is refused before any child is started, the same
        // way an empty text is never sent to an encoder.
        assert!(rerank("", &["a candidate".to_string()]).is_none());
        assert!(rerank("   ", &["a candidate".to_string()]).is_none());
    }

    /// A short reply is refused, not padded with zeros.
    #[test]
    fn a_short_reply_is_a_mismatch_rather_than_a_ranking() {
        let Ok(mut child) = Command::new("cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
        else {
            return;
        };
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return;
        };
        // `cat` echoes what it is given, so the reply carries the request's
        // own fields and no `s` at all: a well-formed line that is not an
        // answer.
        let mut echoing = Encoder::from_child_io(child, stdin, stdout);
        let candidates = vec!["one".to_string(), "two".to_string()];
        assert!(echoing.rerank("a question", &candidates).is_none());
    }

    #[test]
    fn a_child_that_exits_is_not_alive() {
        let Ok(mut child) = Command::new("true").stdout(Stdio::piped()).spawn() else {
            return;
        };
        let _ = child.wait();
        assert!(matches!(child.try_wait(), Ok(Some(_))));
    }

    fn hit(id: &str, text: &str) -> Value {
        json!({ "id": id, "text": text })
    }

    /// `INSIDE_EMBED=off` and `--no-embed` are one switch. The off
    /// spellings are the ones the other host switches already take.
    /// An empty value and `on` leave the encoder on, which is the
    /// unset default.
    #[test]
    fn the_encoder_switch_is_the_flag_or_the_off_spellings() {
        assert!(encoder_switched_off(true, "on"));
        assert!(encoder_switched_off(true, "yes"));
        assert!(encoder_switched_off(false, "off"));
        assert!(encoder_switched_off(false, "OFF"));
        assert!(encoder_switched_off(false, " 0 "));
        assert!(encoder_switched_off(false, "none"));
        assert!(encoder_switched_off(false, "false"));
        assert!(encoder_switched_off(false, "no"));
        assert!(!encoder_switched_off(false, "on"));
        assert!(!encoder_switched_off(false, ""));
        assert!(!encoder_switched_off(false, "yes"));
    }

    /// A named encoder that would answer is not started when the switch
    /// is off, and a question with candidates does not start the
    /// cross-encoder either. Status reads the same switch through
    /// `enabled`.
    #[test]
    fn a_switched_off_encoder_is_not_started() {
        let _held = EMBED.lock().unwrap_or_else(|e| e.into_inner());
        let gate = enter_test_slot();
        let old_embed = std::env::var_os("PACKSET_EMBED");
        let old_inside = std::env::var_os("INSIDE_EMBED");
        let dir = tempfile::tempdir().unwrap();
        let sentinel = dir.path().join("started");
        let stub = dir.path().join("stub-embed");
        crate::test_support::write_executable(
            &stub,
            format!(
                "#!/bin/sh\nprintf started > '{}'\nexit 1\n",
                sentinel.display()
            ),
        );
        // SAFETY: `EMBED` is locked, so no other test reads these
        // variables. This thread owns the `enter_test_slot` guard.
        unsafe {
            std::env::set_var("PACKSET_EMBED", &stub);
            std::env::set_var("INSIDE_EMBED", "off");
        }
        reset_for_test();
        let encoded = encode_query("a question the encoder must not see");
        let scored = rerank("a question", &["one claim".to_string()]);
        let on = enabled();
        unsafe {
            match old_embed {
                Some(value) => std::env::set_var("PACKSET_EMBED", value),
                None => std::env::remove_var("PACKSET_EMBED"),
            }
            match old_inside {
                Some(value) => std::env::set_var("INSIDE_EMBED", value),
                None => std::env::remove_var("INSIDE_EMBED"),
            }
        }
        reset_for_test();
        drop(gate);
        drop(_held);
        assert!(!on, "status would read the encoder as on");
        assert!(encoded.is_none());
        assert!(scored.is_none());
        assert!(
            !sentinel.exists(),
            "the encoder child was started with the switch off"
        );
    }

    /// Listening does not start a child the seat switched off, and status
    /// has nothing to count down.
    #[test]
    fn a_switched_off_encoder_is_not_warmed_at_listen() {
        let _held = EMBED.lock().unwrap_or_else(|e| e.into_inner());
        let gate = enter_test_slot();
        let old_embed = std::env::var_os("PACKSET_EMBED");
        let old_inside = std::env::var_os("INSIDE_EMBED");
        let dir = tempfile::tempdir().unwrap();
        let sentinel = dir.path().join("started");
        let stub = dir.path().join("stub-embed");
        crate::test_support::write_executable(
            &stub,
            format!(
                "#!/bin/sh\nprintf started > '{}'\nexit 1\n",
                sentinel.display()
            ),
        );
        // SAFETY: `EMBED` is locked, so no other test reads these
        // variables. This thread owns the `enter_test_slot` guard.
        unsafe {
            std::env::set_var("PACKSET_EMBED", &stub);
            std::env::set_var("INSIDE_EMBED", "off");
        }
        reset_for_test();
        warm_at_listen();
        // `warm_in_background` sets `STARTING` before the spawn. The
        // start thread takes `EMBED` before `mark_loading`, and this
        // test still keeps `EMBED`, so the flag is still set when a
        // warm got past the switch.
        assert!(
            !STARTING.load(Ordering::Acquire),
            "a switched-off encoder started a warm"
        );
        std::thread::sleep(Duration::from_millis(50));
        let left = remaining_ms();
        let started = sentinel.exists();
        unsafe {
            match old_embed {
                Some(value) => std::env::set_var("PACKSET_EMBED", value),
                None => std::env::remove_var("PACKSET_EMBED"),
            }
            match old_inside {
                Some(value) => std::env::set_var("INSIDE_EMBED", value),
                None => std::env::remove_var("INSIDE_EMBED"),
            }
        }
        reset_for_test();
        drop(gate);
        drop(_held);
        assert!(
            left.is_none(),
            "a switched-off encoder was loading: {left:?}"
        );
        assert!(
            !started,
            "the encoder child was started with the switch off"
        );
    }

    /// The countdown is the recorded cold start minus the time already
    /// spent. Zero once that budget is gone. The file is what the next
    /// process reads; with none, the budget is the documented ceiling.
    #[test]
    fn remaining_time_is_the_recorded_cold_start_minus_elapsed() {
        assert_eq!(estimate_remaining(1_000, 400), 600);
        assert_eq!(estimate_remaining(1_000, 1_000), 0);
        assert_eq!(estimate_remaining(1_000, 1_500), 0);

        let _held = EMBED.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let old_cache = std::env::var_os("PACKSET_EMBED_CACHE");
        unsafe { std::env::set_var("PACKSET_EMBED_CACHE", dir.path()) };
        reset_for_test();
        let unmeasured = load_budget_ms();
        std::fs::write(dir.path().join("load-ms"), "400\n").unwrap();
        LOAD_BUDGET_MS.store(0, Ordering::Relaxed);
        let recorded = load_budget_ms();
        std::fs::write(dir.path().join("load-ms"), "nope\n").unwrap();
        LOAD_BUDGET_MS.store(0, Ordering::Relaxed);
        let garbage = load_budget_ms();
        remember_load(Duration::from_millis(250));
        LOAD_BUDGET_MS.store(0, Ordering::Relaxed);
        let written = load_budget_ms();
        let file = std::fs::read_to_string(dir.path().join("load-ms")).unwrap();
        unsafe {
            match old_cache {
                Some(value) => std::env::set_var("PACKSET_EMBED_CACHE", value),
                None => std::env::remove_var("PACKSET_EMBED_CACHE"),
            }
        }
        reset_for_test();
        drop(_held);
        assert_eq!(unmeasured, UNMEASURED_LOAD_MS);
        assert_eq!(recorded, 400);
        assert_eq!(garbage, UNMEASURED_LOAD_MS);
        assert_eq!(written, 250);
        assert_eq!(file.trim(), "250");
    }

    /// The second stage is off unless the host asks. An unset env is the
    /// shipped default; a process that already exported PACKSET_RERANK is a
    /// different seat and this test does not speak for it.
    #[test]
    fn the_second_stage_is_off_unless_asked() {
        if std::env::var_os("PACKSET_RERANK").is_some() {
            return;
        }
        assert!(!wanted());
        assert!(!requested(None));
        assert!(!requested(Some("")));
        assert!(!requested(Some("0")));
        assert!(!requested(Some("on")));
        assert!(requested(Some("1")));
        assert!(requested(Some("true")));
        assert!(requested(Some("yes")));
    }

    #[test]
    fn apply_rerank_promotes_the_higher_score_and_keeps_the_tail() {
        let hits: Vec<Value> = (0..22)
            .map(|i| hit(&format!("h{i}"), &format!("text {i}")))
            .collect();
        let mut scores = vec![0.0f32; RERANK_DEPTH];
        scores[0] = 0.1;
        scores[1] = 0.9;
        let ranked = apply_rerank(&hits, &scores).expect("length matches");
        assert_eq!(ranked[0]["id"], json!("h1"));
        assert_eq!(ranked[1]["id"], json!("h0"));
        assert_eq!(ranked[2]["id"], json!("h2"));
        assert_eq!(ranked[20]["id"], json!("h20"));
        assert_eq!(ranked[21]["id"], json!("h21"));
        assert_eq!(ranked.len(), 22);
        assert!((ranked[0]["rerank_score"].as_f64().unwrap() - 0.9).abs() < 1e-6);
        assert!((ranked[1]["rerank_score"].as_f64().unwrap() - 0.1).abs() < 1e-6);
        assert!(ranked[20]["rerank_score"].is_null());
        assert!(ranked[21]["rerank_score"].is_null());
    }

    #[test]
    fn a_tie_keeps_the_first_stage_order() {
        let hits = vec![hit("first", "a"), hit("second", "b")];
        let ranked = apply_rerank(&hits, &[0.5, 0.5]).expect("length matches");
        assert_eq!(ranked[0]["id"], json!("first"));
        assert_eq!(ranked[1]["id"], json!("second"));
        assert_eq!(ranked[0]["rerank_score"], json!(0.5));
        assert_eq!(ranked[1]["rerank_score"], json!(0.5));
    }

    #[test]
    fn a_short_score_list_is_refused_rather_than_padded() {
        let hits = vec![hit("a", "a"), hit("b", "b")];
        assert!(apply_rerank(&hits, &[0.9]).is_none());
    }

    #[test]
    fn nothing_to_reorder_is_an_empty_ranking() {
        assert_eq!(rerank_hits("which search tool", &[]), Some(Vec::new()));
    }

    /// A stub child that scores later candidates higher, then `apply_rerank`.
    #[test]
    fn a_child_that_scores_the_tail_first_reorders_the_head() {
        let _embed = EMBED.lock().unwrap_or_else(|err| err.into_inner());
        let script =
            std::env::temp_dir().join(format!("packset-rerank-stub-{}.py", std::process::id()));
        let body = concat!(
            "#!/usr/bin/env python3\n",
            "import json, sys\n",
            "for line in sys.stdin:\n",
            "    line = line.strip()\n",
            "    if not line:\n",
            "        continue\n",
            "    req = json.loads(line)\n",
            "    d = req.get('d', [])\n",
            "    print(json.dumps({'id': req.get('id', 'q'), 's': list(range(len(d)))}), flush=True)\n",
        );
        crate::test_support::write_executable(&script, body);
        let mut cmd = Command::new(&script);
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped());
        let Ok(mut child) = crate::test_support::spawn(&mut cmd) else {
            let _ = std::fs::remove_file(&script);
            return;
        };
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = std::fs::remove_file(&script);
            return;
        };
        let mut enc = Encoder::from_child_io(child, stdin, stdout);
        let candidates = vec!["first".into(), "second".into()];
        let scores = enc.rerank("a question", &candidates);
        drop(enc);
        let _ = std::fs::remove_file(&script);
        let scores = scores.expect("stub scored");
        let hits = vec![hit("a", "first"), hit("b", "second")];
        let ranked = apply_rerank(&hits, &scores).expect("length matches");
        assert_eq!(ranked[0]["id"], json!("b"));
        assert_eq!(ranked[1]["id"], json!("a"));
    }

    #[test]
    fn capnp_probe_and_binary_framing_roundtrip_over_pipes() {
        use packset_core::wire::{read_embed_request, write_embed_response, EmbedResp};
        use std::os::unix::fs::PermissionsExt;
        let _embed = EMBED.lock().unwrap_or_else(|err| err.into_inner());

        let dir = tempfile::tempdir().unwrap();
        let req_capture = dir.path().join("req.bin");
        let resp1_fixture = dir.path().join("resp1.bin");
        let resp2_fixture = dir.path().join("resp2.bin");
        let mut r1 = Vec::new();
        write_embed_response(
            &mut r1,
            &EmbedResp {
                id: "0".into(),
                payload: EmbedRespPayload::Vector(vec![0.25, 0.75]),
            },
        )
        .unwrap();
        std::fs::write(&resp1_fixture, &r1).unwrap();
        let mut r2 = Vec::new();
        write_embed_response(
            &mut r2,
            &EmbedResp {
                id: "b".into(),
                payload: EmbedRespPayload::Vectors(vec![vec![1.0, 2.0], vec![3.0, 4.0]]),
            },
        )
        .unwrap();
        std::fs::write(&resp2_fixture, &r2).unwrap();

        let stub = dir.path().join("capnp-embed");
        std::fs::write(
            &stub,
            format!(
                r#"#!/usr/bin/env python3
import pathlib, struct, sys

if "--capnp-probe" in sys.argv[1:]:
    print("capnp")
    sys.exit(0)

def read_exact(stream, n):
    buf = b""
    while len(buf) < n:
        chunk = stream.read(n - len(buf))
        if not chunk:
            return None
        buf += chunk
    return buf

def read_frame(stream):
    hdr = read_exact(stream, 4)
    if hdr is None:
        return None
    (seg_count_m1,) = struct.unpack("<I", hdr)
    seg_count = seg_count_m1 + 1
    lens_bytes = read_exact(stream, seg_count * 4)
    lens = struct.unpack("<" + "I" * seg_count, lens_bytes)
    pad = b"" if (seg_count % 2 == 1) else read_exact(stream, 4)
    body = read_exact(stream, sum(lens) * 8)
    return hdr + lens_bytes + pad + body

resps = [
    pathlib.Path(r"{r1}").read_bytes(),
    pathlib.Path(r"{r2}").read_bytes(),
]
req_path = pathlib.Path(r"{req}")
for reply in resps:
    frame = read_frame(sys.stdin.buffer)
    if frame is None:
        break
    with req_path.open("ab") as fh:
        fh.write(frame)
    sys.stdout.buffer.write(reply)
    sys.stdout.buffer.flush()
"#,
                r1 = resp1_fixture.display(),
                r2 = resp2_fixture.display(),
                req = req_capture.display(),
            ),
        )
        .unwrap();
        let mut perm = std::fs::metadata(&stub).unwrap().permissions();
        perm.set_mode(0o755);
        std::fs::set_permissions(&stub, perm).unwrap();

        assert!(supports_capnp(&stub));
        let mut enc = Encoder::start(&stub, false).expect("spawn capnp stub");
        assert!(enc.capnp);
        let v = enc.encode_as("hello capnp", true).expect("single vector");
        assert_eq!(v, vec![0.25, 0.75]);
        let vs = enc
            .encode_batch(&["one".into(), "two".into()], false)
            .expect("batch vectors");
        assert_eq!(vs, vec![vec![1.0, 2.0], vec![3.0, 4.0]]);
        drop(enc);

        let raw = std::fs::read(&req_capture).unwrap();
        let mut cursor = std::io::Cursor::new(raw);
        let first = read_embed_request(&mut cursor).unwrap().unwrap();
        assert!(first.query);
        assert_eq!(first.payload, EmbedReqPayload::Single("hello capnp".into()));
        let second = read_embed_request(&mut cursor).unwrap().unwrap();
        assert!(!second.query);
        assert_eq!(
            second.payload,
            EmbedReqPayload::Batch(vec!["one".into(), "two".into()])
        );
    }

    #[test]
    fn supports_capnp_times_out_on_hung_probe() {
        use std::os::unix::fs::PermissionsExt;
        let _embed = EMBED.lock().unwrap_or_else(|err| err.into_inner());

        let dir = tempfile::tempdir().unwrap();
        let slow = dir.path().join("slow-embed");
        std::fs::write(&slow, "#!/bin/sh\nsleep 5\necho capnp\n").unwrap();
        let mut perm = std::fs::metadata(&slow).unwrap().permissions();
        perm.set_mode(0o755);
        std::fs::set_permissions(&slow, perm).unwrap();

        let started = std::time::Instant::now();
        assert!(!supports_capnp(&slow));
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "hung probe was not cut off: {:?}",
            started.elapsed()
        );
        // Cached result returns immediately on the second call.
        let cached = std::time::Instant::now();
        assert!(!supports_capnp(&slow));
        assert!(cached.elapsed() < Duration::from_millis(100));
    }
}
