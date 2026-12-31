//! `packset`: start, stop and inspect the pack writer.
//!
//! The daemon owns the store and every client speaks HTTP to it, so a seat
//! needs one command that answers "is it up, and at what URL". Everything here
//! is either that question or a thin read of `/v1`.
//!
//! ```console
//! packset ensure [--owned] | start [--owned] | stop | health | status | port | url | which
//! packset remember [--workspace WS] TEXT...
//! packset prefer [--workspace WS] TEXT...
//! packset search [--workspace WS] [--as-of TS] [--rerank] [--rank MODE] [--json] QUERY...
//! packset due [--json] [WORKSPACE]
//! packset islands [--json] [WORKSPACE]
//! packset island [--workspace WS] [--fire] CUE
//! packset fire [--workspace WS] ID ID...
//! packset grade ID [--lapsed] [WORKSPACE]
//! packset forget WORKSPACE
//! packset retract ID [--workspace WS] [--why ACCESSION]
//! packset pin [NAME]
//! packset accessions [--json] [WORKSPACE]
//! packset atoms [--as-of TS] [WORKSPACE]
//! packset citers ACCESSION [WORKSPACE]
//! ```
//!
//! Clients export `PACKSET_URL`; `INSIDE_MEMORY_URL` is an alias.

mod procfs;

use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use packset_client::PacksetClient;

/// How long `start` waits for the daemon to bind.
const STARTUP: Duration = Duration::from_secs(5);
/// How long `health` waits for its one `/health` answer.
const HEALTH: Duration = Duration::from_secs(3);

/// What `/health` says when the answer came from our own writer.
const OURS: &[&str] = &["packsetd", "inside-memd"];

/// Two spaces between the fields a command prints. The pages use the same gap.
const FIELD: &str = "  ";

fn main() -> std::process::ExitCode {
    // A closed pipe ends the run quietly, so `packset status | head` is not a panic.
    ignore_broken_pipe();
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(err) => {
            // `--json` and `--capnp` name two forms. That refusal is exit 2.
            // Every other error stays exit 1.
            let code = if err.downcast_ref::<BothForms>().is_some() {
                std::process::ExitCode::from(2)
            } else {
                std::process::ExitCode::FAILURE
            };
            eprintln!("packset: {err}");
            code
        }
    }
}

fn run() -> anyhow::Result<()> {
    load_seat_env();
    let args: Vec<String> = env::args().skip(1).collect();
    let (verb, rest) = args
        .split_first()
        .map_or(("ensure", &[][..]), |(head, tail)| (head.as_str(), tail));
    let port = port();

    match verb {
        "-h" | "--help" | "help" => {
            match rest.first().map(String::as_str) {
                Some(named) if spec(named).is_some() => println!("{}", verb_usage(named)),
                _ => println!("{}", usage()),
            }
            return Ok(());
        }
        "-V" | "--version" => {
            println!(
                "packset {} ({})",
                env!("CARGO_PKG_VERSION"),
                env!("PACKSET_COMMIT")
            );
            return Ok(());
        }
        _ => {}
    }
    let Some(takes) = spec(verb) else {
        let hint = instead_of(verb)
            .map(|line| format!("\npackset: {line}"))
            .unwrap_or_default();
        anyhow::bail!("unknown command: {verb}{hint}\n\n{}", usage());
    };
    // Every verb's arguments go through one parser before anything runs, so
    // `packset forget --help` prints help rather than forgetting a workspace
    // called `--help`, and a flag a verb does not know is refused.
    let args = match parse(verb, &takes, rest)? {
        Parsed::Help => {
            println!("{}", verb_usage(verb));
            return Ok(());
        }
        Parsed::Run(args) => args,
    };

    match verb {
        "ensure" => {
            let owned = args.switch("--owned");
            let home = pack_home();
            // Taken before start: the writer creates the database, and a
            // later ensure on that home is not the first one.
            let fresh = home_is_fresh(&home);
            let already = procfs::listening(port);
            if already && !is_ours(port) {
                anyhow::bail!("{}", held_by(port));
            }
            let held = if already {
                if owned {
                    eprintln!(
                        "packset: a writer is already listening on 127.0.0.1:{port}; --owned leaves it running"
                    );
                } else {
                    eprintln!("packset: already listening on 127.0.0.1:{port}");
                }
                None
            } else {
                start(port, owned)?
            };
            wait_healthy(port)?;
            // A writer this call just started is the binary and the home
            // this process passed it. Asking it for status would scan the
            // pack, and an upgrade open has to answer inside the startup
            // budget. A writer that was already up can be another home or
            // another build, and that question is one status.
            if already {
                if let Some(line) = writer_problem(port) {
                    anyhow::bail!("{line}");
                }
            }
            if !already && fresh {
                eprintln!("{}", first_run_line(&home, embed_present()));
            }
            print_url(port);
            if let Some(held) = held {
                wait_for_owned(held)?;
            }
            Ok(())
        }
        "start" => {
            if let Some(held) = start(port, args.switch("--owned"))? {
                wait_for_owned(held)?;
            }
            Ok(())
        }
        "stop" => stop(port),
        "health" => health(),
        "status" => status(
            port,
            args.switch("--all"),
            args.switch("--capnp"),
            args.switch("--json"),
            args.first(),
        ),
        "port" => {
            println!("{port}");
            Ok(())
        }
        "url" => {
            print_url(port);
            Ok(())
        }
        "migrate-home" => migrate_home(port),
        "which" => {
            let daemon = resolve_daemon().ok_or_else(missing_daemon)?;
            println!("{}", daemon.display());
            Ok(())
        }
        "remember" => write("lesson", &args),
        "prefer" => write("preference", &args),
        "search" => search(&args),
        "due" => due(args.first(), args.switch("--json")),
        "sweep" => sweep(args.first()),
        "forget" => forget(args.first()),
        "retract" => retract(&args),
        "islands" => islands(args.first(), args.switch("--json")),
        "hubs" => hubs(args.first(), args.switch("--json")),
        "island" => island(&args),
        "fire" => fire(&args),
        "grade" => grade(&args),
        "pin" => pin(args.first()),
        "accessions" => accessions(args.first(), args.switch("--capnp"), args.switch("--json")),
        "atoms" => atoms(&args),
        "export" => export(&args),
        "citers" => citers(args.first(), args.second()),
        other => unreachable!("{other} has a spec and no arm"),
    }
}

/// What one verb takes besides its name.
#[derive(Debug, Clone, Copy)]
struct Spec {
    /// Flags that take the next argument as their value.
    values: &'static [&'static str],
    /// Flags that stand alone.
    switches: &'static [&'static str],
    /// The most positionals the verb reads; `None` when they are free text
    /// or a list.
    most: Option<usize>,
    /// The positionals are the words of a text, so once a plain word has
    /// been read, a later word that starts with a dash is a word too.
    text: bool,
}

const NOTHING: Spec = Spec {
    values: &[],
    switches: &[],
    most: Some(0),
    text: false,
};

const ONE_WORKSPACE: Spec = Spec {
    values: &[],
    switches: &[],
    most: Some(1),
    text: false,
};

/// What to run for a verb another tool or the HTTP API has.
fn instead_of(verb: &str) -> Option<&'static str> {
    match verb {
        "doctor" => Some("ljos doctor checks the seat; packset status checks the writer"),
        "consolidate" => Some("consolidate is POST /v1/consolidate on the writer"),
        _ => None,
    }
}

/// The arguments each verb takes, or `None` for a verb packset does not have.
fn spec(verb: &str) -> Option<Spec> {
    Some(match verb {
        "ensure" | "start" => Spec {
            switches: &["--owned"],
            ..NOTHING
        },
        "stop" | "health" | "port" | "url" | "which" | "migrate-home" => NOTHING,
        "status" => Spec {
            switches: &["--all", "--capnp", "--json"],
            ..ONE_WORKSPACE
        },
        "due" | "islands" | "hubs" => Spec {
            switches: &["--json"],
            ..ONE_WORKSPACE
        },
        "sweep" | "forget" | "pin" => ONE_WORKSPACE,
        "accessions" => Spec {
            switches: &["--capnp", "--json"],
            ..ONE_WORKSPACE
        },
        "retract" => Spec {
            values: &["--workspace", "--why"],
            switches: &[],
            most: Some(1),
            text: false,
        },
        "remember" | "prefer" => Spec {
            values: &["--workspace"],
            switches: &[],
            most: None,
            text: true,
        },
        "search" => Spec {
            values: &["--workspace", "--as-of", "--rank"],
            switches: &["--rerank", "--capnp", "--json"],
            most: None,
            text: true,
        },
        "island" => Spec {
            values: &["--workspace"],
            switches: &["--fire", "--ppr"],
            most: None,
            text: true,
        },
        "fire" => Spec {
            values: &["--workspace"],
            switches: &[],
            most: None,
            text: false,
        },
        "grade" => Spec {
            values: &[],
            switches: &["--lapsed"],
            most: Some(2),
            text: false,
        },
        "atoms" => Spec {
            values: &["--as-of"],
            switches: &["--capnp"],
            ..ONE_WORKSPACE
        },
        "export" => Spec {
            values: &["--into"],
            ..ONE_WORKSPACE
        },
        "citers" => Spec {
            most: Some(2),
            ..ONE_WORKSPACE
        },
        _ => return None,
    })
}

/// A verb's arguments, sorted into flags and positionals.
#[derive(Debug, Default)]
struct Args {
    values: Vec<(&'static str, String)>,
    switches: Vec<&'static str>,
    positional: Vec<String>,
}

impl Args {
    /// The value a flag was given; the last one when it was given twice.
    fn value(&self, flag: &str) -> Option<&str> {
        self.values
            .iter()
            .rev()
            .find(|(name, _)| *name == flag)
            .map(|(_, value)| value.as_str())
    }

    fn switch(&self, flag: &str) -> bool {
        self.switches.contains(&flag)
    }

    fn first(&self) -> Option<&str> {
        self.positional.first().map(String::as_str)
    }

    fn second(&self) -> Option<&str> {
        self.positional.get(1).map(String::as_str)
    }
}

#[derive(Debug)]
enum Parsed {
    /// `-h` or `--help` came before any `--`: print the verb's usage and do
    /// nothing else.
    Help,
    Run(Args),
}

/// Whether an argument looks like a flag. A lone `-` is a positional.
fn dashed(arg: &str) -> bool {
    arg.len() > 1 && arg.starts_with('-')
}

/// Sort `args` into what `takes` says the verb takes.
///
/// `-h` or `--help` anywhere before `--` asks for help, even in a text, so
/// help never runs the verb. A flag the verb does not take is refused rather
/// than read as a workspace, an id or the first word of a text. `--` ends the
/// flags: everything after it is a positional, dash or not.
fn parse(verb: &str, takes: &Spec, args: &[String]) -> anyhow::Result<Parsed> {
    let mut out = Args::default();
    let mut at = 0;
    let mut ended = false;
    while at < args.len() {
        let arg = args[at].as_str();
        at += 1;
        if ended || !dashed(arg) {
            out.positional.push(arg.to_string());
            continue;
        }
        if arg == "--" {
            ended = true;
            continue;
        }
        if arg == "-h" || arg == "--help" {
            return Ok(Parsed::Help);
        }
        let (name, inline) = match arg.split_once('=') {
            Some((name, value)) if name.starts_with("--") => (name, Some(value)),
            _ => (arg, None),
        };
        if let Some(flag) = takes.values.iter().copied().find(|f| *f == name) {
            let value = match inline {
                Some(value) => value.to_string(),
                None => {
                    let next = args.get(at).ok_or_else(|| {
                        anyhow::anyhow!("{verb}: {flag} needs a value\n\n{}", verb_usage(verb))
                    })?;
                    if dashed(next) {
                        anyhow::bail!(
                            "{verb}: {flag} needs a value, not {next}\n\n{}",
                            verb_usage(verb)
                        );
                    }
                    at += 1;
                    next.clone()
                }
            };
            if value.trim().is_empty() {
                anyhow::bail!("{verb}: {flag} needs a value\n\n{}", verb_usage(verb));
            }
            // A timestamp or a rank the writer would refuse is refused here.
            // The call is not made, so a typo does not wait out the timeout
            // and does not look like a writer that is down.
            if flag == "--as-of" && packset_core::clock::canonicalize(&value).is_none() {
                anyhow::bail!("{verb}: as_of must be a timestamp\n\n{}", verb_usage(verb));
            }
            if flag == "--rank" && packset_core::search::Rank::parse(Some(&value)).is_err() {
                anyhow::bail!(
                    "{verb}: rank must be fused or relevance\n\n{}",
                    verb_usage(verb)
                );
            }
            out.values.push((flag, value));
            continue;
        }
        if inline.is_none() {
            if let Some(flag) = takes.switches.iter().copied().find(|f| *f == name) {
                out.switches.push(flag);
                continue;
            }
        }
        if takes.text && !out.positional.is_empty() {
            out.positional.push(arg.to_string());
            continue;
        }
        anyhow::bail!(
            "{verb}: unknown flag {arg}; put -- before an argument that starts with a dash\n\n{}",
            verb_usage(verb)
        );
    }
    if let Some(most) = takes.most {
        if out.positional.len() > most {
            let extra = out.positional[most..].join(" ");
            anyhow::bail!(
                "{verb}: takes at most {most} argument{}, and {extra} is one too many\n\n{}",
                if most == 1 { "" } else { "s" },
                verb_usage(verb)
            );
        }
    }
    if out.switch("--json") && out.switch("--capnp") {
        return Err(anyhow::Error::new(BothForms {
            verb: verb.to_string(),
        }));
    }
    Ok(Parsed::Run(out))
}

/// `--json` and `--capnp` were both set. The process exits 2.
#[derive(Debug)]
struct BothForms {
    verb: String,
}

impl std::fmt::Display for BothForms {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: --json and --capnp together are refused", self.verb)
    }
}

impl std::error::Error for BothForms {}

/// The verbs one usage line names: `forget WS ...` names `forget`, and
/// `start | stop` names both.
fn line_names(line: &str) -> Vec<&str> {
    let mut names = Vec::new();
    let mut words = line.split_whitespace();
    while let Some(word) = words.next() {
        names.push(word);
        if words.next() != Some("|") {
            break;
        }
    }
    names
}

/// One verb's lines of [`usage`], or the whole of it for a verb it does not
/// name.
fn verb_usage(verb: &str) -> String {
    let all = usage();
    let lines: Vec<&str> = all
        .lines()
        .skip(1)
        .filter(|line| line_names(line).contains(&verb))
        .map(str::trim)
        .collect();
    if lines.is_empty() {
        return all;
    }
    let mut out = String::from("usage: packset ");
    out.push_str(&lines.join("\n       packset "));
    out.push_str("\n\n-h, --help prints this and runs nothing; -- ends the flags");
    out
}

fn usage() -> String {
    "packset: start, stop and inspect the pack writer\n\
     \n\
         ensure [--owned]       start if down, then print the URL. With --owned this process stays, and the writer exits when it does\n\
         sweep [WS]             lapse the reviews left due past twice their interval; the third miss forgets a never-recalled lesson\n\
         forget WS              drop a scratch workspace's live atoms, keep its tombstones; smoke and herd runs call this on the way out\n\
         retract ID [--workspace WS] [--why ACCESSION]  withdraw one claim; the deed that showed it wrong, or none\n\
         start [--owned]        the writer alone. With --owned this process stays, and the writer exits when it does\n\
         stop                   stop the writer\n\
         health                 one GET /health to the writer; no retry, and no writer started\n\
         status [--all | WORKSPACE] [--capnp] [--json]  \
         counts by kind, pin, index; --all over every workspace\n\
         port | url | which\n\
         migrate-home           move ~/.ljos/memory to $XDG_DATA_HOME/packset; the writer must be stopped\n\
         remember [--workspace WS] TEXT   one lesson\n\
         prefer [--workspace WS] TEXT     one standing preference\n\
         search [--workspace WS] [--as-of TS] [--rerank] [--rank MODE] \
         [--capnp] [--json] QUERY  ranked claims live now, or at TS\n\
         due [--json] [WORKSPACE]        claims whose review clock has run out\n\
         islands [--json] [WORKSPACE]    the link graph's clusters, largest first\n\
         hubs [--json] [WORKSPACE]       the claims the link graph turns on, highest first\n\
         island [--workspace WS] [--fire] [--ppr] CUE   the memories a cue activates (or PPR)\n\
         fire [--workspace WS] ID ID...   these claims fired together; their links gain weight\n\
         grade ID [--lapsed] [WS]  mark a review recalled, or lapsed\n\
         pin [NAME]             read, or set, the pinned set\n\
         accessions [--capnp] [--json] [WORKSPACE] deed accessions live atoms cite\n\
         atoms [--as-of TS] [--capnp] [WS] live-now atoms, or those live at TS\n\
         citers ACCESSION [WS]  the live atoms citing one accession\n\
         export --into DIR [WS] atoms to a satchel; the count on stderr; cited accessions on stdout"
        .to_string()
}

/// The port this seat uses.
fn port() -> u16 {
    packset_client::default_port()
}

/// Where the daemon's own output goes.
fn log_path() -> PathBuf {
    if let Some(named) = env::var_os("PACKSET_LOG") {
        return PathBuf::from(named);
    }
    let state = env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".local").join("state")))
        .unwrap_or_else(|| PathBuf::from("."));
    // One log a port, so two writers on one host do not interleave and
    // a failure's tail is the failing writer's.
    state.join(format!("packsetd-{}.log", port()))
}

fn client() -> anyhow::Result<PacksetClient> {
    // A named PACKSET_URL (INSIDE_MEMORY_URL is its alias) wins; the
    // loopback port is only the fallback when no URL is set at all.
    // `off` is the one way to have no pack, and the seat honors it as
    // "no pack on purpose" -- so data commands refuse rather than
    // writing to a loopback writer the seat turned off.
    match packset_client::PacksetClient::from_env() {
        Ok(named) => Ok(named),
        Err(packset_client::Error::NoUrl) => {
            anyhow::bail!("PACKSET_URL=off: no pack on purpose")
        }
        Err(other) => Err(other.into()),
    }
}

/// Whether the writer on this port is one of ours. Port-pinned on
/// purpose: writer management answers about the port even when a named
/// PACKSET_URL points the data commands elsewhere.
fn is_ours(port: u16) -> bool {
    // One probe, inside the startup budget. `health_once` would wait out
    // the client timeout, thirty seconds unless the seat set a shorter one,
    // on a port that accepts and then says nothing.
    ours_within(port, STARTUP)
}

fn ours_within(port: u16, budget: Duration) -> bool {
    PacksetClient::new(format!("http://127.0.0.1:{port}"))
        .health_once_within(budget)
        .is_ok_and(|body| OURS.iter().any(|name| body.trim_start().starts_with(name)))
}

/// KEY=VALUE pairs from a seat env file. Comments and blank lines stay out.
fn env_pairs(text: &str) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let k = k.trim();
        if k.is_empty() {
            continue;
        }
        pairs.push((k.to_string(), v.trim().to_string()));
    }
    pairs
}

/// Load `~/.config/ljos/env` when the process has not set those keys, so
/// bare `packset search` speaks the same workspace `ljos doctor` prints.
fn load_seat_env() {
    let Some(home) = env::var_os("HOME") else {
        return;
    };
    let path = PathBuf::from(home).join(".config/ljos/env");
    let Ok(text) = fs::read_to_string(path) else {
        return;
    };
    for (k, v) in env_pairs(&text) {
        if env::var_os(&k).is_none() {
            env::set_var(k, v);
        }
    }
}

/// The workspace a command was given, or the one the environment names.
/// The workspace a verb acts on: the argument, else `PACKSET_WORKSPACE`, else
/// the normalized origin remote (`git:host/owner/repo`), else `dir:` and the
/// absolute path. The same answer every other client gives.
fn workspace(given: Option<&str>) -> anyhow::Result<String> {
    if let Some(w) = given
        .map(str::to_string)
        .or_else(|| env::var("PACKSET_WORKSPACE").ok())
        .filter(|w| !w.is_empty())
    {
        return Ok(w);
    }
    Ok(client()?.workspace())
}

/// The daemon this seat would run.
///
/// Next to this binary first, because `cargo build` puts the pair in one
/// directory and a checkout should not consult `PATH` to find its own build.
fn resolve_daemon() -> Option<PathBuf> {
    if let Some(named) = env::var_os("PACKSET_BIN") {
        let path = PathBuf::from(named);
        if procfs::executable(&path) {
            return Some(path);
        }
    }
    if let Some(beside) = env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("packsetd")))
        .filter(|path| procfs::executable(path))
    {
        return Some(beside);
    }
    env::var_os("PATH")
        .map(|paths| env::split_paths(&paths).collect::<Vec<_>>())
        .unwrap_or_default()
        .into_iter()
        .map(|dir| dir.join("packsetd"))
        .find(|path| procfs::executable(path))
}

/// The write end of an owned writer's pipe, held for this process's life.
///
/// The writer has the read end as its stdin. This end is close-on-exec, so
/// the writer does not inherit it. When this process dies, including by a
/// signal it cannot catch, the kernel closes the end and the writer sees
/// EOF.
struct OwnedHold {
    child: Child,
    pipe: std::io::PipeWriter,
}

/// The build that produces `packset` and `packsetd` together.
const BUILD_HINT: &str = "cargo build --release -p packset";

/// `packsetd` is not beside this binary and not on `PATH`.
fn missing_daemon() -> anyhow::Error {
    anyhow::anyhow!("no packsetd binary beside packset; {BUILD_HINT}")
}

/// Who holds `port`, and what to run instead.
fn held_by(port: u16) -> String {
    match procfs::pid_on_port(port) {
        Some(pid) => {
            let name = procfs::process_name(pid)
                .map(|name| format!(" ({name})"))
                .unwrap_or_default();
            format!(
                "port {port} is held by pid {pid}{name}; stop that process, or set PACKSET_PORT to a free port and run packset ensure"
            )
        }
        None => format!(
            "port {port} is held by another process; stop that process, or set PACKSET_PORT to a free port and run packset ensure"
        ),
    }
}

/// Whether `a` and `b` are the same directory, following links when both exist.
fn same_path(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

/// The running writer's build against this binary. `None` when they match,
/// or when the writer did not name a build.
fn build_mismatch(
    ours_version: &str,
    ours_commit: &str,
    status: &serde_json::Value,
) -> Option<String> {
    let theirs_v = status
        .get("version")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let theirs_c = status
        .get("commit")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    if theirs_v.is_empty() && theirs_c.is_empty() {
        return None;
    }
    if theirs_v == ours_version && (theirs_c.is_empty() || theirs_c == ours_commit) {
        return None;
    }
    let shown = if theirs_c.is_empty() {
        "no commit"
    } else {
        theirs_c
    };
    Some(format!(
        "writer is packsetd {theirs_v} ({shown}); this client is {ours_version} ({ours_commit}); packset stop && packset ensure replaces the writer"
    ))
}

/// Who is listening on `port`, for an error a person can act on.
fn holder_on(port: u16) -> String {
    match procfs::pid_on_port(port) {
        Some(pid) => {
            let name = procfs::process_name(pid)
                .map(|name| format!(" ({name})"))
                .unwrap_or_default();
            format!("pid {pid}{name}")
        }
        None => "another process".to_string(),
    }
}

/// The command that starts this pack on a port `avoid` is not using.
fn second_port_command(avoid: u16) -> String {
    format!(
        "PACKSET_PORT={} packset ensure",
        procfs::suggest_port(avoid)
    )
}

/// The running writer's home against the one this client would open.
fn home_mismatch_line(port: u16, theirs: &str, ours: &Path) -> Option<String> {
    if theirs.is_empty() || same_path(Path::new(theirs), ours) {
        return None;
    }
    Some(format!(
        "writer on 127.0.0.1:{port} is {} for home {theirs}; this client uses {}. A second pack needs its own port: {}",
        holder_on(port),
        ours.display(),
        second_port_command(port)
    ))
}

/// The token on this home was refused by the writer already on `port`.
///
/// `packset stop` is not the next command: that writer is the other pack's,
/// and `stop` leaves it running.
fn refused_token(port: u16) -> String {
    let home = packset_core::home::resolve()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "the default pack home".to_string());
    format!(
        "port {port} is held by {} for another pack; this client uses {home}, and the writer refused its token (401). A second pack needs its own port: {}",
        holder_on(port),
        second_port_command(port)
    )
}

/// Why this client should not keep the writer already on `port`.
///
/// A transport error is not one of those reasons: `/health` already
/// answered, and a status that failed for another cause leaves ensure
/// to print the URL.
fn writer_problem(port: u16) -> Option<String> {
    let client = PacksetClient::new(format!("http://127.0.0.1:{port}"));
    match client.status(None) {
        Ok(status) => {
            let mut lines = Vec::new();
            if let Some(theirs) = status.get("home").and_then(serde_json::Value::as_str) {
                if let Some(ours) = packset_core::home::resolve() {
                    if let Some(line) = home_mismatch_line(port, theirs, &ours) {
                        lines.push(line);
                    }
                }
            }
            if let Some(line) =
                build_mismatch(env!("CARGO_PKG_VERSION"), env!("PACKSET_COMMIT"), &status)
            {
                lines.push(line);
            }
            if lines.is_empty() {
                None
            } else {
                Some(lines.join("\n"))
            }
        }
        Err(err) if err.to_string().contains("401") => Some(refused_token(port)),
        Err(_) => None,
    }
}

/// Start the daemon and wait for it to bind.
///
/// `owned` keeps the returned pipe open in this process and passes the read
/// end as the writer's stdin. The caller waits on the child, so the pipe
/// stays open until this process dies. A shared start returns `None` and
/// detaches, as before.
fn start(port: u16, owned: bool) -> anyhow::Result<Option<OwnedHold>> {
    if procfs::listening(port) {
        if is_ours(port) {
            eprintln!("packset: already listening on 127.0.0.1:{port}");
            return Ok(None);
        }
        anyhow::bail!("{}", held_by(port));
    }
    let daemon = resolve_daemon().ok_or_else(missing_daemon)?;
    let log = log_path();
    if let Some(dir) = log.parent() {
        fs::create_dir_all(dir).map_err(|err| {
            anyhow::anyhow!(
                "cannot write the log directory {} ({err}); set PACKSET_LOG or XDG_STATE_HOME to a directory this user can write",
                dir.display()
            )
        })?;
    }
    let out = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log)
        .map_err(|err| {
            anyhow::anyhow!(
                "cannot write the log {} ({err}); set PACKSET_LOG to a file this user can write",
                log.display()
            )
        })?;
    let errs = out.try_clone()?;

    let mut command = Command::new(&daemon);
    command
        .arg("--port")
        .arg(port.to_string())
        .stdout(Stdio::from(out))
        .stderr(Stdio::from(errs));
    // The read end becomes the writer's stdin. The write end stays here.
    // `std::io::pipe` marks both ends close-on-exec, and only the read end
    // is handed to the child, so the writer's own copy of the write end
    // cannot keep the pipe open after we die.
    let pipe = if owned {
        let (reader, writer) = std::io::pipe()?;
        command.arg("--owned").stdin(Stdio::from(reader));
        Some(writer)
    } else {
        command.stdin(Stdio::null());
        None
    };
    // A new session, so a hangup reaches this process and not the writer.
    // A shared writer then stays up. An owned writer still exits: this
    // process holds its pipe, the hangup or any other signal kills us, the
    // kernel closes the pipe, and the writer flushes.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn()?;

    let deadline = Instant::now() + STARTUP;
    while Instant::now() < deadline {
        if procfs::listening(port) {
            eprintln!("packset: listening on 127.0.0.1:{port}");
            return match pipe {
                Some(pipe) => Ok(Some(OwnedHold { child, pipe })),
                None => Ok(None),
            };
        }
        if let Ok(Some(code)) = child.try_wait() {
            // The home is already open by a writer on some other port.
            // That writer will not bind this one, so the startup wait
            // would only hold the error back.
            if packset_core::home::resolve()
                .is_some_and(|home| home_open_on_another_port(&home, port, &log))
            {
                anyhow::bail!(
                    "packsetd exited {code}; see {}{}",
                    log.display(),
                    tail(&log)
                );
            }
            // Many seats run `ensure` at once when a herd starts; the losers
            // exit on the port or the store lock while the winner is coming
            // up. A writer listening on our port is the outcome asked for,
            // whichever process it is. It is not owned by us.
            let sibling = Instant::now() + STARTUP;
            while Instant::now() < sibling {
                if procfs::listening(port) {
                    eprintln!("packset: another seat's writer came up on 127.0.0.1:{port}");
                    return Ok(None);
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            anyhow::bail!(
                "packsetd exited {code}; see {}{}",
                log.display(),
                tail(&log)
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    anyhow::bail!("did not come up; see {}{}", log.display(), tail(&log))
}

/// Block until the owned writer exits. The pipe in `held` stays open until
/// then, which is what keeps the writer alive.
fn wait_for_owned(mut held: OwnedHold) -> anyhow::Result<()> {
    // The URL was just printed. On a pipe, stdout is block-buffered, and
    // the next line waits until this process dies, so the seat would never
    // see the URL it is waiting on.
    let _ = std::io::stdout().flush();
    let status = held.child.wait()?;
    drop(held.pipe);
    if status.success() {
        return Ok(());
    }
    let log = log_path();
    anyhow::bail!(
        "packsetd exited {status}; see {}{}",
        log.display(),
        tail(&log)
    )
}

/// A bound port is not yet an answering writer: the store opens after the
/// listener, so a seat that asks the moment `ensure` returns can still be
/// refused. Wait for `/health` to say it is ours, within the startup budget.
fn wait_healthy(port: u16) -> anyhow::Result<()> {
    wait_healthy_for(port, STARTUP)
}

/// Wait until `/health` names our writer, and no longer than `budget`.
///
/// A probe uses the time still left, not the client's thirty-second
/// timeout. A port that accepts and stays silent spends the budget once.
fn wait_healthy_for(port: u16, budget: Duration) -> anyhow::Result<()> {
    let deadline = Instant::now() + budget;
    while Instant::now() < deadline {
        let left = deadline.saturating_duration_since(Instant::now());
        if left < Duration::from_millis(1) {
            break;
        }
        if ours_within(port, left) {
            return Ok(());
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left < Duration::from_millis(1) {
            break;
        }
        std::thread::sleep(Duration::from_millis(50).min(left));
    }
    anyhow::bail!("127.0.0.1:{port} is bound but /health does not answer as packsetd")
}

/// The child lost the home lock, and the writer that holds the home is
/// listening on a port other than `port`.
fn home_open_on_another_port(home: &Path, port: u16, log: &Path) -> bool {
    let Ok(text) = fs::read_to_string(log) else {
        return false;
    };
    if !text.contains("already open") {
        return false;
    }
    port_of(home).is_some_and(|other| other != port && procfs::listening(other))
}

/// The port the writer of `home` last bound, from the file it keeps there.
fn port_of(home: &Path) -> Option<u16> {
    let raw = fs::read_to_string(home.join("port")).ok()?;
    raw.trim().parse().ok()
}

/// The last few log lines, for an error that would otherwise say only a path.
fn tail(log: &Path) -> String {
    let Ok(text) = fs::read_to_string(log) else {
        return String::new();
    };
    let lines: Vec<&str> = text.lines().rev().take(3).collect();
    if lines.is_empty() {
        return String::new();
    }
    let mut out = String::from("\n");
    for line in lines.into_iter().rev() {
        out.push_str("  ");
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Why `stop` leaves the writer on `port` running: it serves another pack.
///
/// A writer names its home to a client that holds its token. One that
/// refuses the token has another home, unless this home's own writer is the
/// one on `port`: its token file was replaced while it ran. One that does
/// not answer cannot be asked, and `stop` is how a writer that hangs ends.
fn another_pack(port: u16) -> Option<String> {
    let ours = packset_core::home::resolve()?;
    let asked = PacksetClient::new(format!("http://127.0.0.1:{port}"))
        .without_autostart()
        .status_within(None, STARTUP);
    let pack = match asked {
        Ok(status) => {
            let theirs = status.get("home").and_then(serde_json::Value::as_str)?;
            if theirs.is_empty() || same_path(Path::new(theirs), &ours) {
                return None;
            }
            format!("the pack {theirs}")
        }
        Err(err) if err.to_string().contains("401") => {
            if port_of(&ours) == Some(port) && home_is_held(&ours) {
                return None;
            }
            "another pack".to_string()
        }
        Err(_) => return None,
    };
    Some(format!(
        "port {port} is held by {} for {pack}; this client uses {}, so nothing was stopped. PACKSET_HOME names the pack whose writer to stop, and PACKSET_PORT its port",
        holder_on(port),
        ours.display()
    ))
}

fn stop(port: u16) -> anyhow::Result<()> {
    // Nothing is listening. Ask nothing: a health probe would retry the
    // refusal for the whole budget, and with PACKSET_HOME set it would
    // start a writer and then this command would kill it.
    if !procfs::listening(port) {
        eprintln!("packset: nothing of ours to stop on {port}");
        return Ok(());
    }
    if !is_ours(port) {
        anyhow::bail!("{}", held_by(port));
    }
    if let Some(why) = another_pack(port) {
        anyhow::bail!("{why}");
    }
    let Some(pid) = procfs::pid_on_port(port) else {
        anyhow::bail!(
            "listening on {port} but the holder is not visible; the port stays taken until that process exits"
        );
    };
    procfs::terminate(pid)?;
    // A writer flushes on the signal before it lets the port go; `stop`
    // returns once the port is free, so an `ensure` after it starts one.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while procfs::listening(port) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    if procfs::listening(port) {
        anyhow::bail!("packset: signalled {pid}, and {port} is still held after 10s");
    }
    eprintln!("packset: stopped {pid}");
    Ok(())
}

/// Move the old pack home to the XDG one. The writer holds the database
/// open, so this refuses while one of ours listens.
fn migrate_home(port: u16) -> anyhow::Result<()> {
    if let Some(named) = packset_core::home::named_home() {
        anyhow::bail!(
            "PACKSET_HOME (or an older name) is set to {}; that home stays where it is",
            named.display()
        );
    }
    let old =
        packset_core::home::legacy_home().ok_or_else(|| anyhow::anyhow!("HOME is not set"))?;
    let new =
        packset_core::home::current_home().ok_or_else(|| anyhow::anyhow!("HOME is not set"))?;
    if is_ours(port) {
        anyhow::bail!("a writer is listening on {port}; `packset stop` first");
    }
    // A writer on another port holds the same database open. Its lock says
    // so whatever port it took.
    if home_is_held(&old) {
        anyhow::bail!(
            "a writer has {} open; stop it first",
            old.join("packsetd.lock").display()
        );
    }
    packset_core::home::migrate(&old, &new).map_err(|e| anyhow::anyhow!(e))?;
    println!(
        "packset: moved {} to {}; the old name links to it",
        old.display(),
        new.display()
    );
    Ok(())
}

/// Whether a running packsetd holds the lock in `home`. A home with no lock
/// file has never had a writer, so it is free.
fn home_is_held(home: &std::path::Path) -> bool {
    use std::os::fd::AsRawFd;
    let Ok(file) = fs::OpenOptions::new()
        .append(true)
        .open(home.join("packsetd.lock"))
    else {
        return false;
    };
    // SAFETY: flock on a descriptor this function owns; closing it on return
    // drops the lock again.
    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) != 0 }
}

/// What `status` and `search` say when the local writer is not listening.
fn writer_down(port: u16) -> String {
    format!("writer is not running on 127.0.0.1:{port}; packset ensure starts it")
}

/// Whether `base` is this seat's loopback writer and that port is closed.
fn local_writer_down(base: &str, port: u16, listening: bool) -> Option<String> {
    if base == format!("http://127.0.0.1:{port}") && !listening {
        Some(writer_down(port))
    } else {
        None
    }
}

/// A read of the local writer fails at once when nothing is listening.
///
/// The client's read retries a refusal and, when `PACKSET_HOME` is set,
/// starts a writer. Search already refused that wait. The other read verbs
/// take the same path, so `packset due` on a stopped writer is one sentence
/// and does not spawn `packsetd`.
fn require_local_writer(held: &PacksetClient) -> anyhow::Result<()> {
    if let Some(line) = local_writer_down(held.base(), port(), procfs::listening(port())) {
        anyhow::bail!("{line}");
    }
    Ok(())
}

/// `true` when `text` is the panic from a closed stdout.
fn broken_pipe_message(text: &str) -> bool {
    text.contains("Broken pipe")
}

fn broken_pipe_io(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::BrokenPipe
}

/// Restore the Unix default for `SIGPIPE`, and if a print still panics
/// because something put the signal back to ignore, leave without a
/// backtrace. `packset status | head` is a closed pipe, not a bug.
fn ignore_broken_pipe() {
    // SAFETY: the disposition is set before any other thread is spawned.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if broken_pipe_message(&info.to_string()) {
            std::process::exit(0);
        }
        previous(info);
    }));
}

fn print_url(port: u16) {
    println!("PACKSET_URL=http://127.0.0.1:{port}");
    println!("INSIDE_MEMORY_URL=http://127.0.0.1:{port}");
}

fn write_stdout(bytes: &[u8]) -> anyhow::Result<()> {
    let mut out = std::io::stdout().lock();
    if let Err(err) = out.write_all(bytes).and_then(|()| out.flush()) {
        // The signal handler usually ends the process inside the write.
        // When it does not, a closed pipe is still a finished run.
        if broken_pipe_io(&err) {
            return Ok(());
        }
        return Err(err.into());
    }
    Ok(())
}

fn write_capnp_stdout(path: &str, value: &serde_json::Value) -> anyhow::Result<()> {
    let bytes = packset_core::wire::encode_http_envelope(200, path, value)
        .map_err(|e| anyhow::anyhow!(e))?;
    write_stdout(&bytes)
}

/// One JSON object and a newline. Stdout carries nothing else.
fn write_json_stdout(value: &serde_json::Value) -> anyhow::Result<()> {
    let mut line = serde_json::to_string(value)?;
    line.push('\n');
    write_stdout(line.as_bytes())
}

/// The directory this ensure will open. The same resolution the writer uses.
fn pack_home() -> PathBuf {
    packset_core::home::resolve().unwrap_or_else(|| PathBuf::from(".").join("packset"))
}

/// A home that has never held a pack. The writer creates `data.mdb` on start.
fn home_is_fresh(home: &Path) -> bool {
    !home.join("memory.lmdb").join("data.mdb").is_file()
}

/// What the first ensure on a new home says.
///
/// The directory is where the pack lives. Search stays lexical until the
/// embed component is present: `packset-embed` beside this binary, named by
/// `PACKSET_EMBED`, or on `PATH`, and not switched off.
fn first_run_line(home: &Path, embed: bool) -> String {
    if embed {
        format!("packset: home is {}", home.display())
    } else {
        format!(
            "packset: home is {}; search is lexical (no embeddings)",
            home.display()
        )
    }
}

/// Whether this seat has an encoder to run.
///
/// The same places the writer looks: an explicit path, beside this binary,
/// the checkout's build, then `PATH`. `INSIDE_EMBED` set off means the
/// component is not in use, and search stays lexical.
fn embed_present() -> bool {
    embed_present_from(
        env::var("INSIDE_EMBED").ok().as_deref(),
        env::var_os("PACKSET_EMBED").as_deref(),
        env::current_exe().ok().as_deref(),
        env::var_os("PATH").as_deref(),
    )
}

fn embed_present_from(
    inside_embed: Option<&str>,
    named: Option<&std::ffi::OsStr>,
    exe: Option<&Path>,
    path: Option<&std::ffi::OsStr>,
) -> bool {
    if inside_embed.is_some_and(embed_switched_off) {
        return false;
    }
    if named.is_some_and(|raw| procfs::executable(Path::new(raw))) {
        return true;
    }
    if let Some(exe) = exe {
        if exe
            .parent()
            .is_some_and(|dir| procfs::executable(&dir.join("packset-embed")))
        {
            return true;
        }
        if let Some(root) = exe.parent().and_then(Path::parent).and_then(Path::parent) {
            for candidate in [
                root.join("bin/packset-embed"),
                root.join("crates/packset-embed/target/release/packset-embed"),
            ] {
                if procfs::executable(&candidate) {
                    return true;
                }
            }
        }
    }
    path.is_some_and(|path| {
        env::split_paths(path).any(|dir| procfs::executable(&dir.join("packset-embed")))
    })
}

/// `INSIDE_EMBED=off` and the other spellings the writer already accepts.
fn embed_switched_off(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "0" | "off" | "none" | "false" | "no"
    )
}

/// Print the one `/health` answer of the writer this client dials.
fn health() -> anyhow::Result<()> {
    let client = client()?;
    let body = client
        .health_probe(HEALTH)
        .map_err(|err| anyhow::anyhow!("writer is not answering at {}: {err}", client.base()))?;
    let body = body.trim();
    if body.is_empty() {
        anyhow::bail!(
            "writer is not answering at {}: /health was empty",
            client.base()
        );
    }
    println!("{body}");
    Ok(())
}

fn status(
    port: u16,
    all: bool,
    capnp: bool,
    json: bool,
    given: Option<&str>,
) -> anyhow::Result<()> {
    let client = client()?;
    // A named PACKSET_URL points the read at that writer; the loopback
    // port gates only when the URL did not name one.
    if client.base() == format!("http://127.0.0.1:{port}") {
        if !procfs::listening(port) {
            anyhow::bail!("{}", writer_down(port));
        }
        if !is_ours(port) {
            anyhow::bail!("{}", held_by(port));
        }
    }
    let health = match client.health() {
        Ok(health) if !health.trim().is_empty() => health,
        Ok(_) => anyhow::bail!(
            "writer at {} did not answer /health; check PACKSET_URL, or packset ensure when it is the local writer",
            client.base()
        ),
        Err(err) => anyhow::bail!(
            "writer at {} did not answer ({err}); check PACKSET_URL, or packset ensure when it is the local writer",
            client.base()
        ),
    };
    if all && given.is_some() {
        anyhow::bail!("status: --all counts every workspace; drop the workspace or the flag");
    }
    let scope = if all { None } else { Some(workspace(given)?) };
    // Print the up line only once this client can read the pack. A writer
    // for another home answers /health and then refuses the token; saying
    // up before that refusal looks like the pack opened.
    let detail = client.status(scope.as_deref())?;
    if capnp {
        return write_capnp_stdout("/v1/status", &detail);
    }
    // The up line is for a person. Stdout stays the object, so
    // `packset status seat | jq .embedder` reads it.
    eprintln!("packset: up on {} ({})", client.base(), health.trim());
    if json {
        return write_json_stdout(&detail);
    }
    println!("{}", serde_json::to_string_pretty(&detail)?);
    Ok(())
}

fn pin(name: Option<&str>) -> anyhow::Result<()> {
    let client = client()?;
    // Setting a pin may start the writer the seat named. Reading one must
    // not: a stopped writer is one sentence.
    if name.is_none() {
        require_local_writer(&client)?;
    }
    let workspace = workspace(None)?;
    let answer = match name {
        Some(name) => client.set_pin(&workspace, name)?,
        None => client.pin(&workspace)?,
    };
    println!("{}", serde_json::to_string(&answer)?);
    Ok(())
}

/// Every deed accession cited by a live atom, one per line.
///
/// The line-per-accession shape is the point: `deedar evidence -` and `deedar
/// current -` read a list on stdin, so a pack answers the staleness question
/// the same way a tracker does.
/// The live atoms citing one accession, one per line: id, then the claim.
///
/// The other direction of `accessions`, and the pack's half of the backwards
/// walk. A tracker answers which issues cite a product; this answers which
/// remembered claims do.
fn citers(accession: Option<&str>, given: Option<&str>) -> anyhow::Result<()> {
    let accession =
        accession.ok_or_else(|| anyhow::anyhow!("name an accession: packset citers ACCESSION"))?;
    let held = client()?;
    require_local_writer(&held)?;
    let workspace = workspace(given)?;
    let found = held.citers(&workspace, accession)?;
    if found.is_empty() {
        let live = held
            .status(Some(&workspace))?
            .get("live")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        if live == 0 {
            eprintln!("{}", empty_pack_line(&workspace));
        }
        return Ok(());
    }
    for atom in found {
        let id = atom
            .get("id")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let text = atom
            .get("text")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        println!("{id}{FIELD}{text}");
    }
    Ok(())
}

/// Write a workspace's live atoms into a satchel, and name what they cite.
///
/// What a seat learned is the third thing a handover carries, beside the work
/// and what the work produced. The atoms go in as one JSON object a line,
/// which is what every other export in this stack is. The count
/// (`N atoms to PATH`) goes to stderr. The accessions they cite go to
/// stdout, one a line, so a deed store can be handed them on a pipe and the
/// count does not join that list:
///
///   packset export --into bag/data/atoms | deedar export --into bag/data/deeds -
///
/// A pack that cites nothing leaves stdout empty. The summary stays on
/// stderr either way. Writing the accessions into the satchel would make
/// this the thing that decides what a satchel needs, and that is the
/// tracker's call: the pack only knows what its own atoms mention.
fn export(args: &Args) -> anyhow::Result<()> {
    let into = args
        .value("--into")
        .map(std::path::PathBuf::from)
        .ok_or_else(|| anyhow::anyhow!("export needs --into DIR"))?;
    let held = client()?;
    require_local_writer(&held)?;
    let workspace = workspace(args.first())?;
    let atoms = held.atoms(&workspace)?;
    // The accessions come from the endpoint that already answers this, rather
    // than from a copy of the rule for what an accession looks like. Two
    // places deciding that is two places to change it.
    let cited = held.accessions(&workspace)?;

    std::fs::create_dir_all(&into)?;
    let mut lines = String::new();
    for atom in &atoms {
        lines.push_str(&serde_json::to_string(atom)?);
        lines.push('\n');
    }
    let path = into.join(export_file_name(&workspace));
    std::fs::write(&path, lines)?;
    eprintln!("{} atoms to {}", atoms.len(), path.display());
    for accession in cited {
        println!("{accession}");
    }
    Ok(())
}

/// The writer's warning lines, `warning` then `prose.warning`.
fn warning_lines(stored: &serde_json::Value) -> Vec<&str> {
    [stored.get("warning"), stored.pointer("/prose/warning")]
        .into_iter()
        .filter_map(|line| line.and_then(serde_json::Value::as_str))
        .filter(|line| !line.is_empty())
        .collect()
}

/// POST one explicit claim of `kind`; the text is stored as given.
/// A warning on the answer goes to stderr. Stdout stays the one id line.
fn write(kind: &str, args: &Args) -> anyhow::Result<()> {
    let text = args.positional.join(" ").trim().to_string();
    if text.is_empty() {
        anyhow::bail!("{kind}: the text is the claim; pass it");
    }
    let workspace = workspace(args.value("--workspace"))?;
    let atom = serde_json::json!({
        "schema": "inside.atom/v1",
        "kind": kind,
        "level": "explicit",
        "text": text,
        "workspace": workspace,
    });
    let stored = client()?.post_atom(&atom)?;
    println!(
        "{}{FIELD}{}{FIELD}due {}",
        stored["id"].as_str().unwrap_or("-"),
        kind,
        stored["due_at"].as_str().unwrap_or("-")
    );
    for line in warning_lines(&stored) {
        eprintln!("packset: warning: {line}");
    }
    Ok(())
}

/// One stderr line when the writer ranked by words after waiting for the encoder.
fn encoder_wait_line(wait_ms: u64, reason: &str, command: &str) -> String {
    format!("packset: ranked by words after {wait_ms} ms ({reason}); run {command}")
}

/// Ranked claims for a question: score, kind, id, text.
/// `--as-of TS` ranks the claims whose window contained TS.
/// `--rerank` runs the measured cross-encoder second stage.
/// `--rank relevance` chooses the top k by lexical, BM25 and cosine,
/// with no half-life and no retrievability. The default is unchanged.
fn search(args: &Args) -> anyhow::Result<()> {
    let query = args.positional.join(" ").trim().to_string();
    if query.is_empty() {
        anyhow::bail!("search: pass a question");
    }
    let held = client()?;
    // Before the workspace lookup. That lookup asks the writer, and a
    // refused connection there would wait out the budget.
    require_local_writer(&held)?;
    let workspace = workspace(args.value("--workspace"))?;
    eprintln!("packset: workspace {workspace}");
    let found = held.search_ranked(
        &workspace,
        &query,
        10,
        args.value("--as-of"),
        args.switch("--rerank"),
        args.value("--rank"),
    )?;
    if let (Some(wait_ms), Some(reason), Some(command)) = (
        found.wait_ms,
        found.wait_reason.as_deref(),
        found.command.as_deref(),
    ) {
        eprintln!("{}", encoder_wait_line(wait_ms, reason, command));
    }
    if args.switch("--capnp") {
        return write_capnp_stdout("/v1/search", &serde_json::json!({ "hits": found.hits }));
    }
    // The stage is what the howto says this command reports. A search that
    // did not ask for one keeps the workspace line and the rows.
    if args.switch("--rerank") {
        if let Some(stage) = found.rerank.as_deref().filter(|s| !s.is_empty()) {
            eprintln!("packset: rerank: {stage}");
        }
    }
    if args
        .value("--rank")
        .is_some_and(|rank| !rank.trim().is_empty())
    {
        if let Some(rank) = found.rank.as_deref().filter(|s| !s.is_empty()) {
            eprintln!("packset: rank: {rank}");
        }
    }
    if found.hits.is_empty() {
        eprintln!("packset: no claims matched {query:?} in {workspace}");
    }
    if args.switch("--json") {
        return write_json_stdout(&search_object(&found));
    }
    for hit in found.hits {
        let id = hit.id.as_deref().unwrap_or("-");
        // The fifth column is the cross-encoder score, and only when the
        // stage scored this hit. A search without it keeps the four columns.
        // Labels, when the hit has any, are one more column after that, so
        // an unlabelled line keeps the columns it had. A comma joins the
        // names: they are tokens, and the text stays the fourth field.
        let line = match hit.rerank_score {
            Some(rerank) => format!(
                "{:.4}{FIELD}{}{FIELD}{}{FIELD}{}{FIELD}{:.4}",
                hit.score, hit.kind, id, hit.text, rerank
            ),
            None => format!(
                "{:.4}{FIELD}{}{FIELD}{}{FIELD}{}",
                hit.score, hit.kind, id, hit.text
            ),
        };
        if hit.labels.is_empty() {
            println!("{line}");
        } else {
            println!("{line}{FIELD}{}", hit.labels.join(","));
        }
    }
    Ok(())
}

/// Live claims whose `due_at` has passed, soonest first: due, id, text.
/// Lapse what was left due past twice its interval; the third miss forgets.
fn sweep(given: Option<&str>) -> anyhow::Result<()> {
    let workspace = workspace(given)?;
    let report = client()?.sweep(&workspace)?;
    println!(
        "{} lapsed by neglect, {} forgotten",
        report["lapsed"].as_u64().unwrap_or(0),
        report["forgotten"].as_u64().unwrap_or(0)
    );
    for id in report["forgotten_ids"].as_array().into_iter().flatten() {
        println!("forgotten{FIELD}{}", id.as_str().unwrap_or("-"));
    }
    Ok(())
}

/// Drop a scratch workspace's live atoms, no deed. Its tombstones stay, so a
/// deleted id is not posted again; a live atom's id is free afterwards. This
/// is not retraction -- a retraction names the deed that withdrew the claim.
/// A per-run scratch workspace calls this on its way out, so the long-lived
/// writer does not keep every smoke and herd run's atoms.
fn forget(given: Option<&str>) -> anyhow::Result<()> {
    let workspace = given
        .map(str::to_string)
        .filter(|w| !w.trim().is_empty())
        .ok_or_else(|| anyhow::anyhow!("forget needs a workspace: packset forget WORKSPACE"))?;
    let report = client()?.forget_workspace(&workspace)?;
    println!(
        "{} forgotten from {}",
        report["forgotten"].as_u64().unwrap_or(0),
        report["workspace"].as_str().unwrap_or(&workspace)
    );
    Ok(())
}

/// Withdraw one claim. `--why` is the deed accession that showed it wrong;
/// the daemon refuses one that is not an accession. The line is the id,
/// `retracted`, and that deed, or `-` when the seat named none.
///
/// This is not [`forget`]. Forget drops a scratch workspace and names no
/// deed. A retraction leaves the record, so search from now does not list
/// the claim and a dated read from before the retraction still does.
fn retract(args: &Args) -> anyhow::Result<()> {
    let id = args
        .first()
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(|| anyhow::anyhow!("retract needs an atom id"))?;
    let workspace = workspace(args.value("--workspace"))?;
    let why = args.value("--why").map(str::trim).filter(|w| !w.is_empty());
    client()?.delete_atom(&workspace, id, why)?;
    println!("{id}{FIELD}retracted{FIELD}{}", why.unwrap_or("-"));
    Ok(())
}

fn due(given: Option<&str>, json: bool) -> anyhow::Result<()> {
    let client = client()?;
    require_local_writer(&client)?;
    let workspace = workspace(given)?;
    let now = packset_core::clock::utcnow();
    let held = client.atoms_without_vectors(&workspace, None)?;
    let mut atoms: Vec<serde_json::Value> = held
        .iter()
        .filter(|a| {
            a["due_at"]
                .as_str()
                .is_some_and(|d| !d.is_empty() && d <= now.as_str())
        })
        .cloned()
        .collect();
    if atoms.is_empty() {
        let next = held
            .iter()
            .filter_map(|atom| atom["due_at"].as_str())
            .filter(|due| !due.is_empty())
            .min();
        match next {
            Some(next) => {
                eprintln!("packset: nothing is due in {workspace}; the next review is {next}")
            }
            None => eprintln!("packset: nothing is due in {workspace}"),
        }
        if json {
            write_json_stdout(&due_object(&[]))?;
        }
        return Ok(());
    }
    atoms.sort_by(|a, b| a["due_at"].as_str().cmp(&b["due_at"].as_str()));
    if json {
        return write_json_stdout(&due_object(&atoms));
    }
    for atom in atoms {
        println!(
            "{}{FIELD}{}{FIELD}{}",
            atom["due_at"].as_str().unwrap_or(""),
            atom["id"].as_str().unwrap_or("-"),
            atom["text"].as_str().unwrap_or("")
        );
    }
    Ok(())
}

/// One line per island: size, then the first claim in it.
/// One line per hub: score, links, id, text.
fn hubs(given: Option<&str>, json: bool) -> anyhow::Result<()> {
    let client = client()?;
    require_local_writer(&client)?;
    let workspace = workspace(given)?;
    let body = client.hubs(&workspace, 10)?;
    if json {
        return write_json_stdout(&hub_object(&body));
    }
    for hub in body["hubs"].as_array().into_iter().flatten() {
        println!(
            "{:.4}{FIELD}{}{FIELD}{}{FIELD}{}",
            hub["score"].as_f64().unwrap_or(0.0),
            hub["links"].as_u64().unwrap_or(0),
            hub["id"].as_str().unwrap_or("-"),
            hub["text"].as_str().unwrap_or("")
        );
    }
    Ok(())
}

fn islands(given: Option<&str>, json: bool) -> anyhow::Result<()> {
    let client = client()?;
    require_local_writer(&client)?;
    let workspace = workspace(given)?;
    let body = client.islands(&workspace)?;
    let rows = body
        .get("islands")
        .and_then(serde_json::Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if rows.is_empty() {
        if body
            .get("atoms")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0)
            == 0
        {
            eprintln!("{}", empty_pack_line(&workspace));
        }
        if json {
            write_json_stdout(&serde_json::json!({ "islands": [] }))?;
        }
        return Ok(());
    }
    if json {
        return write_json_stdout(&island_object(rows));
    }
    for island in rows {
        let first = island["atoms"][0]["text"].as_str().unwrap_or("");
        println!("{}{FIELD}{}", island["size"], first);
    }
    Ok(())
}

/// One line when a workspace has no live claim. The same shape as an empty island.
fn empty_pack_line(workspace: &str) -> String {
    format!("packset: nothing to show in {workspace}; the workspace has nothing yet")
}

/// Resolve one fired id the way git resolves a commit: an exact id wins, and
/// otherwise a unique prefix. A trailing `...` is the shortening the pages use.
fn resolve_fired_id<'a>(raw: &str, live: &[&'a str]) -> Result<&'a str, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("fire: an id is empty".to_string());
    }
    if let Some(exact) = live.iter().copied().find(|id| *id == raw) {
        return Ok(exact);
    }
    let key = raw.strip_suffix("...").unwrap_or(raw);
    if key.is_empty() {
        return Err(format!("fire: {raw} matches no claim"));
    }
    if let Some(exact) = live.iter().copied().find(|id| *id == key) {
        return Ok(exact);
    }
    let mut found = live.iter().copied().filter(|id| id.starts_with(key));
    let Some(first) = found.next() else {
        return Err(format!("fire: {raw} matches no claim"));
    };
    if found.next().is_some() {
        return Err(format!("fire: {raw} matches more than one claim"));
    }
    Ok(first)
}

/// Two or more claims fired together.
fn fire(args: &Args) -> anyhow::Result<()> {
    let ids = &args.positional;
    if ids.len() < 2 {
        anyhow::bail!("fire: pass two or more claim ids that fired together");
    }
    let workspace = workspace(args.value("--workspace"))?;
    let held = client()?;
    let live = held.atoms_without_vectors(&workspace, None)?;
    let known: Vec<&str> = live
        .iter()
        .filter_map(|atom| atom.get("id").and_then(serde_json::Value::as_str))
        .collect();
    let mut resolved = Vec::with_capacity(ids.len());
    for id in ids {
        resolved.push(
            resolve_fired_id(id, &known)
                .map_err(anyhow::Error::msg)?
                .to_string(),
        );
    }
    let body = held.fire(&workspace, &resolved)?;
    println!("{} fired, {} changed", body["fired"], body["changed"]);
    Ok(())
}

/// The memories a cue activates: activation, seed mark, id, text.
///
/// An empty island is one line on stderr: nothing to show, and why.
/// Stdout stays the table, so a miss does not look like a row.
fn island(args: &Args) -> anyhow::Result<()> {
    let firing = args.switch("--fire");
    let ppr = args.switch("--ppr");
    let cue = args.positional.join(" ").trim().to_string();
    if cue.is_empty() {
        anyhow::bail!("island: pass the cue, the task or question at hand");
    }
    let client = client()?;
    require_local_writer(&client)?;
    let workspace = workspace(args.value("--workspace"))?;
    let mode = ppr.then_some("ppr");
    let body = client.activate_mode(&workspace, &cue, 24, firing, None, mode)?;
    let rows = body["island"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    if rows.is_empty() {
        eprintln!("{}", island_empty_line(&workspace, &cue, &body));
        return Ok(());
    }
    for atom in rows {
        println!(
            "{:.3}{FIELD}{}{FIELD}{}{FIELD}{}",
            atom["activation"].as_f64().unwrap_or(0.0),
            if atom["seed"].as_bool().unwrap_or(false) {
                "seed"
            } else {
                "    "
            },
            atom["id"].as_str().unwrap_or("-"),
            atom["text"].as_str().unwrap_or("")
        );
    }
    Ok(())
}

/// One line when a cue activates nothing. The clause after the semicolon
/// is why: no claim matched, the seeds were weak, or activation did not spread.
fn island_empty_line(workspace: &str, cue: &str, body: &serde_json::Value) -> String {
    let seeds = body
        .get("seeds")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let why = if seeds == 0 {
        format!("no claim matched {cue:?}")
    } else if body
        .get("weak")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
    {
        "no seed both scorers agreed on".to_string()
    } else {
        "activation did not spread".to_string()
    };
    format!("packset: nothing to show in {workspace}; {why}")
}

/// The shape the writer mints. A posted or imported atom keeps any id it
/// carries, so this only picks the hint; it never refuses an id.
fn minted_id_shape(raw: &str) -> bool {
    raw.len() == 32 && raw.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f'))
}

/// The writer's `no current atom` line, and the argument order to try.
fn grade_miss_line(
    reason: &str,
    id: &str,
    second: Option<&str>,
    workspace: &str,
    lapsed: bool,
) -> String {
    match second {
        Some(second) if second != id && minted_id_shape(second) && !minted_id_shape(id) => {
            let flag = if lapsed { " --lapsed" } else { "" };
            format!(
                "{reason} in {workspace}; grade takes the atom id first, then the workspace: try packset grade {second}{flag} {id}"
            )
        }
        _ => format!(
            "{reason} in {workspace}; grade takes an atom id first, then an optional workspace. List ids with packset search --workspace {workspace} QUERY"
        ),
    }
}

/// Grade one review: recalled unless `--lapsed`.
fn grade(args: &Args) -> anyhow::Result<()> {
    let lapsed = args.switch("--lapsed");
    let id = args
        .first()
        .ok_or_else(|| anyhow::anyhow!("grade needs an atom id"))?;
    let workspace = workspace(args.second())?;
    let graded = match client()?.grade(&workspace, id, !lapsed) {
        Ok(graded) => graded,
        Err(packset_client::Error::Sentence(reason))
            if reason == format!("no current atom {id}") =>
        {
            anyhow::bail!(grade_miss_line(
                &reason,
                id,
                args.second(),
                &workspace,
                lapsed
            ))
        }
        Err(other) => return Err(other.into()),
    };
    println!("{}", graded["due_at"].as_str().unwrap_or("graded"));
    Ok(())
}

/// `<workspace>.jsonl` with the path separators a git-remote workspace name
/// carries folded to `_`.
fn export_file_name(workspace: &str) -> String {
    let flat: String = workspace
        .chars()
        .map(|c| {
            if matches!(c, '/' | '\\' | ':') {
                '_'
            } else {
                c
            }
        })
        .collect();
    format!("{flat}.jsonl")
}

/// One line when `--as-of` finds no claim whose window contained `ts`.
fn nothing_live_line(ts: &str) -> String {
    format!("packset: nothing was live at {ts}")
}

/// Live-now atoms, or those live at `--as-of`, one JSON object a line (or Cap'n Proto with `--capnp`).
fn atoms(args: &Args) -> anyhow::Result<()> {
    let client = client()?;
    require_local_writer(&client)?;
    let workspace = workspace(args.first())?;
    let as_of = args.value("--as-of");
    eprintln!("packset: workspace {workspace}");
    let found = client.atoms_as_of(&workspace, as_of)?;
    if args.switch("--capnp") {
        return write_capnp_stdout("/v1/atoms", &serde_json::json!({ "atoms": found }));
    }
    if found.is_empty() {
        if let Some(ts) = as_of.filter(|ts| !ts.is_empty()) {
            eprintln!("{}", nothing_live_line(ts));
        }
    }
    for atom in found {
        println!("{}", serde_json::to_string(&atom)?);
    }
    Ok(())
}

fn accessions(given: Option<&str>, capnp: bool, json: bool) -> anyhow::Result<()> {
    let client = client()?;
    require_local_writer(&client)?;
    let workspace = workspace(given)?;
    let list = client.accessions(&workspace)?;
    if capnp || json {
        let body = serde_json::json!({ "workspace": workspace, "accessions": list });
        if capnp {
            return write_capnp_stdout("/v1/accessions", &body);
        }
        return write_json_stdout(&body);
    }
    for accession in list {
        println!("{accession}");
    }
    Ok(())
}

/// `search --json`: the hits, plus stage names and encoder-wait metadata when the writer sent them.
///
/// A text search prints `rerank`, `rank`, and any encoder-wait fallback on stderr.
/// The object keeps them on stdout so a reader of the JSON sees the same fields.
fn search_object(answer: &packset_client::SearchAnswer) -> serde_json::Value {
    let mut body = serde_json::json!({ "hits": answer.hits });
    if let Some(stage) = answer.rerank.as_deref().filter(|stage| !stage.is_empty()) {
        body["rerank"] = serde_json::json!(stage);
    }
    if let Some(rank) = answer.rank.as_deref().filter(|rank| !rank.is_empty()) {
        body["rank"] = serde_json::json!(rank);
    }
    if let Some(wait_ms) = answer.wait_ms {
        body["wait_ms"] = serde_json::json!(wait_ms);
    }
    if let Some(reason) = answer
        .wait_reason
        .as_deref()
        .filter(|reason| !reason.is_empty())
    {
        body["wait_reason"] = serde_json::json!(reason);
    }
    if let Some(command) = answer
        .command
        .as_deref()
        .filter(|command| !command.is_empty())
    {
        body["command"] = serde_json::json!(command);
    }
    body
}

/// `due`'s rows: `due_at`, id, text. The same three fields the text line prints.
fn due_object(atoms: &[serde_json::Value]) -> serde_json::Value {
    let rows: Vec<serde_json::Value> = atoms
        .iter()
        .map(|atom| {
            serde_json::json!({
                "due_at": atom["due_at"].as_str().unwrap_or(""),
                "id": atom["id"].as_str().unwrap_or("-"),
                "text": atom["text"].as_str().unwrap_or(""),
            })
        })
        .collect();
    serde_json::json!({ "due": rows })
}

/// `islands`'s rows: size, then the first claim. The same two fields the text prints.
fn island_object(rows: &[serde_json::Value]) -> serde_json::Value {
    let printed: Vec<serde_json::Value> = rows
        .iter()
        .map(|island| {
            let first = island["atoms"][0]["text"].as_str().unwrap_or("");
            serde_json::json!({
                "size": island["size"],
                "text": first,
            })
        })
        .collect();
    serde_json::json!({ "islands": printed })
}

/// `hubs`'s rows: score, links, id, text. The same four fields the text line prints.
fn hub_object(body: &serde_json::Value) -> serde_json::Value {
    let rows: Vec<serde_json::Value> = body["hubs"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|hub| {
            serde_json::json!({
                "score": hub["score"].as_f64().unwrap_or(0.0),
                "links": hub["links"].as_u64().unwrap_or(0),
                "id": hub["id"].as_str().unwrap_or("-"),
                "text": hub["text"].as_str().unwrap_or(""),
            })
        })
        .collect();
    serde_json::json!({ "hubs": rows })
}

#[cfg(test)]
mod tests {
    use super::{parse, search_object, spec, verb_usage, Args, Parsed};

    #[allow(dead_code)]
    mod support {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../test_support/harness.rs"
        ));
    }

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    /// The verb's arguments as it would run them; a panic on help or a refusal.
    fn run_args(verb: &str, args: &[&str]) -> Args {
        match parse(verb, &spec(verb).unwrap(), &strings(args)).unwrap() {
            Parsed::Run(args) => args,
            Parsed::Help => panic!("{verb} {args:?} asked for help"),
        }
    }

    fn refused(verb: &str, args: &[&str]) -> String {
        parse(verb, &spec(verb).unwrap(), &strings(args))
            .map(|parsed| panic!("{verb} {args:?} ran: {parsed:?}"))
            .unwrap_err()
            .to_string()
    }

    /// Every verb `run` dispatches.
    const VERBS: &[&str] = &[
        "ensure",
        "start",
        "stop",
        "health",
        "status",
        "port",
        "url",
        "which",
        "remember",
        "prefer",
        "search",
        "due",
        "sweep",
        "forget",
        "retract",
        "islands",
        "hubs",
        "island",
        "fire",
        "grade",
        "pin",
        "accessions",
        "atoms",
        "export",
        "citers",
    ];

    #[test]
    fn forget_help_is_help_not_a_workspace() {
        for help in ["--help", "-h"] {
            assert!(matches!(
                parse("forget", &spec("forget").unwrap(), &strings(&[help])).unwrap(),
                Parsed::Help
            ));
        }
        assert!(verb_usage("forget").contains("packset forget WS"));
    }

    #[test]
    fn help_runs_no_verb_wherever_it_comes_before_the_end_of_flags() {
        for verb in VERBS {
            let takes = spec(verb).unwrap();
            for args in [
                &["--help"][..],
                &["-h"],
                &["seat", "--help"],
                &["--help", "seat"],
            ] {
                assert!(
                    matches!(parse(verb, &takes, &strings(args)), Ok(Parsed::Help)),
                    "{verb} {args:?} did not ask for help"
                );
            }
        }
    }

    #[test]
    fn every_verb_has_its_own_usage_line() {
        for verb in VERBS {
            let usage = verb_usage(verb);
            assert!(
                usage.starts_with("usage: packset "),
                "{verb} has no usage line: {usage}"
            );
        }
    }

    #[test]
    fn an_unknown_flag_is_refused_not_read_as_a_workspace() {
        for verb in [
            "forget",
            "retract",
            "sweep",
            "pin",
            "status",
            "due",
            "islands",
            "hubs",
            "accessions",
            "atoms",
            "citers",
            "grade",
            "fire",
            "stop",
            "health",
            "start",
            "ensure",
        ] {
            let err = refused(verb, &["--hepl"]);
            assert!(err.contains("unknown flag --hepl"), "{verb}: {err}");
        }
        // A text verb refuses a flag before its first word, too.
        for verb in ["remember", "prefer", "search", "island"] {
            let err = refused(verb, &["--hepl", "the", "claim"]);
            assert!(err.contains("unknown flag --hepl"), "{verb}: {err}");
        }
    }

    #[test]
    fn a_dash_workspace_needs_the_end_of_flags() {
        let args = run_args("forget", &["--", "--odd"]);
        assert_eq!(args.first(), Some("--odd"));
        let args = run_args("forget", &["scratch-1"]);
        assert_eq!(args.first(), Some("scratch-1"));
        // After `--`, even help is a positional.
        let args = run_args("forget", &["--", "--help"]);
        assert_eq!(args.first(), Some("--help"));
        // A lone dash is a positional, not a flag.
        let args = run_args("forget", &["-"]);
        assert_eq!(args.first(), Some("-"));
    }

    #[test]
    fn extra_positionals_are_refused() {
        let err = refused("forget", &["one", "two"]);
        assert!(err.contains("at most 1 argument"), "{err}");
        let err = refused("stop", &["now"]);
        assert!(err.contains("at most 0 arguments"), "{err}");
        let err = refused("citers", &["acc", "seat", "more"]);
        assert!(err.contains("at most 2 arguments"), "{err}");
    }

    #[test]
    fn the_workspace_flag_leaves_the_text() {
        let args = run_args("remember", &["--workspace", "seat", "the", "claim"]);
        assert_eq!(args.value("--workspace"), Some("seat"));
        assert_eq!(args.positional, ["the", "claim"]);
        let args = run_args("remember", &["only"]);
        assert!(args.value("--workspace").is_none());
        assert_eq!(args.positional, ["only"]);
        let args = run_args("remember", &["--workspace=seat", "claim"]);
        assert_eq!(args.value("--workspace"), Some("seat"));
    }

    #[test]
    fn a_dash_word_inside_a_text_is_a_word() {
        let args = run_args("remember", &["pass", "-x", "for", "a", "trace"]);
        assert_eq!(args.positional, ["pass", "-x", "for", "a", "trace"]);
        let args = run_args("remember", &["--", "--force", "is", "never", "safe"]);
        assert_eq!(args.positional, ["--force", "is", "never", "safe"]);
    }

    #[test]
    fn a_value_flag_does_not_take_a_flag_as_its_value() {
        let err = refused("remember", &["--workspace", "--help"]);
        assert!(
            err.contains("--workspace needs a value, not --help"),
            "{err}"
        );
        let err = refused("remember", &["--workspace"]);
        assert!(err.contains("--workspace needs a value"), "{err}");
        let err = refused("export", &["--into="]);
        assert!(err.contains("--into needs a value"), "{err}");
    }

    #[test]
    fn search_json_keeps_the_stage_names() {
        let answer = packset_client::SearchAnswer {
            hits: vec![packset_client::Hit {
                id: Some("a".into()),
                text: "ballots".into(),
                score: 1.0,
                kind: "lesson".into(),
                ts: None,
                entities: vec![],
                ballots: None,
                of: None,
                rerank_score: Some(0.5),
                labels: vec![],
            }],
            rerank: Some("cross-encoder".into()),
            rank: Some("relevance".into()),
            wait_ms: Some(1000),
            wait_reason: Some("encoder busy".into()),
            command: Some("packset status".into()),
        };
        let body = search_object(&answer);
        assert_eq!(body["rerank"], "cross-encoder");
        assert_eq!(body["rank"], "relevance");
        assert_eq!(body["wait_ms"], 1000);
        assert_eq!(body["wait_reason"], "encoder busy");
        assert_eq!(body["command"], "packset status");
        assert_eq!(body["hits"][0]["rerank_score"], 0.5);
        let plain = packset_client::SearchAnswer {
            hits: vec![],
            rerank: None,
            rank: None,
            wait_ms: None,
            wait_reason: None,
            command: None,
        };
        let body = search_object(&plain);
        assert!(body.get("rerank").is_none());
        assert!(body.get("rank").is_none());
        assert!(body.get("wait_ms").is_none());
        assert!(body.get("wait_reason").is_none());
        assert!(body.get("command").is_none());
        assert_eq!(body["hits"].as_array().map(Vec::len), Some(0));
    }

    #[test]
    fn search_as_of_is_not_the_query() {
        let args = run_args("search", &["--as-of", "2024-06-01T00:00:00Z", "Borda"]);
        assert_eq!(args.value("--as-of"), Some("2024-06-01T00:00:00Z"));
        assert_eq!(args.positional, ["Borda"]);
        assert!(args.value("--workspace").is_none());
        let args = run_args(
            "search",
            &[
                "--workspace",
                "acme-cli",
                "--as-of",
                "2024-06-01T00:00:00Z",
                "Borda",
            ],
        );
        assert_eq!(args.value("--workspace"), Some("acme-cli"));
        assert_eq!(args.value("--as-of"), Some("2024-06-01T00:00:00Z"));
        assert_eq!(args.positional, ["Borda"]);
        assert!(!args.switch("--rerank"));
    }

    #[test]
    fn search_rank_is_not_the_query() {
        let args = run_args("search", &["--rank", "relevance", "fusion"]);
        assert_eq!(args.value("--rank"), Some("relevance"));
        assert_eq!(args.positional, ["fusion"]);
        assert!(!args.switch("--rerank"));
    }

    #[test]
    fn an_encoder_wait_is_one_stderr_line() {
        let line = super::encoder_wait_line(80, "encoder still loading", "packset status");
        assert_eq!(
            line,
            "packset: ranked by words after 80 ms (encoder still loading); run packset status"
        );
        assert_eq!(line.lines().count(), 1, "{line}");
    }

    #[test]
    fn search_rerank_is_not_the_query() {
        let args = run_args("search", &["--rerank", "fusion"]);
        assert!(args.switch("--rerank"));
        assert_eq!(args.positional, ["fusion"]);
        assert!(args.value("--as-of").is_none());
        // A known flag after the words is still the flag.
        let args = run_args("island", &["the", "cue", "--fire", "--ppr"]);
        assert!(args.switch("--fire"));
        assert!(args.switch("--ppr"));
        assert_eq!(args.positional, ["the", "cue"]);
    }

    #[test]
    fn search_as_of_needs_a_timestamp() {
        let err = refused("search", &["--as-of"]);
        assert!(err.contains("--as-of needs a value"), "{err}");
    }

    #[test]
    fn retract_keeps_the_id_and_the_deed_apart() {
        let args = run_args("retract", &["abc", "--why", "deed-test-x"]);
        assert_eq!(args.first(), Some("abc"));
        assert_eq!(args.value("--why"), Some("deed-test-x"));
        assert!(args.value("--workspace").is_none());
        let args = run_args(
            "retract",
            &["--workspace", "seat", "--why", "deed-test-x", "abc"],
        );
        assert_eq!(args.value("--workspace"), Some("seat"));
        assert_eq!(args.value("--why"), Some("deed-test-x"));
        assert_eq!(args.first(), Some("abc"));
        let args = run_args("retract", &["abc"]);
        assert!(args.value("--why").is_none());
        assert_eq!(args.first(), Some("abc"));
        let err = refused("retract", &["abc", "extra"]);
        assert!(err.contains("at most 1 argument"), "{err}");
        assert!(verb_usage("retract").contains("packset retract ID"));
    }

    #[test]
    fn grade_and_export_and_atoms_keep_their_shapes() {
        let args = run_args("grade", &["abc", "--lapsed", "seat"]);
        assert!(args.switch("--lapsed"));
        assert_eq!(args.first(), Some("abc"));
        assert_eq!(args.second(), Some("seat"));
        let args = run_args("export", &["--into", "bag/data/atoms", "git:x/y"]);
        assert_eq!(args.value("--into"), Some("bag/data/atoms"));
        assert_eq!(args.first(), Some("git:x/y"));
        let args = run_args("atoms", &["--as-of", "2024-06-01T00:00:00Z", "seat"]);
        assert_eq!(args.value("--as-of"), Some("2024-06-01T00:00:00Z"));
        assert_eq!(args.first(), Some("seat"));
    }

    #[test]
    fn env_text_skips_comments_and_does_not_invent_keys() {
        let pairs = super::env_pairs(
            "# Shared by the seat\nPACKSET_WORKSPACE=git:example.com/seat/notes\n\nPACKSET_URL=http://127.0.0.1:8761\n=novalue\n",
        );
        assert_eq!(
            pairs,
            vec![
                (
                    "PACKSET_WORKSPACE".into(),
                    "git:example.com/seat/notes".into()
                ),
                ("PACKSET_URL".into(), "http://127.0.0.1:8761".into()),
            ]
        );
    }

    #[test]
    fn status_all_is_the_global_count() {
        let args = run_args("status", &["--all"]);
        assert!(args.switch("--all"));
        assert!(!args.switch("--capnp"));
        assert!(args.first().is_none());
        let args = run_args("status", &["--capnp", "seat"]);
        assert!(!args.switch("--all"));
        assert!(args.switch("--capnp"));
        assert_eq!(args.first(), Some("seat"));
    }

    #[test]
    fn capnp_switch_is_accepted_on_read_verbs() {
        assert!(run_args("search", &["--capnp", "fusion"]).switch("--capnp"));
        assert!(run_args("atoms", &["--capnp", "seat"]).switch("--capnp"));
        assert!(run_args("accessions", &["--capnp", "seat"]).switch("--capnp"));
    }

    #[test]
    fn json_switch_is_accepted_on_the_report_verbs() {
        assert!(run_args("search", &["--json", "fusion"]).switch("--json"));
        assert!(!run_args("search", &["--json", "fusion"]).switch("--capnp"));
        assert!(run_args("due", &["--json", "seat"]).switch("--json"));
        assert!(run_args("accessions", &["--json", "seat"]).switch("--json"));
        assert!(run_args("islands", &["--json", "seat"]).switch("--json"));
        assert!(run_args("hubs", &["--json", "seat"]).switch("--json"));
        assert!(run_args("status", &["--json"]).switch("--json"));
        assert!(run_args("status", &["--all", "--json"]).switch("--all"));

        for (verb, args) in [
            ("remember", &["--json", "a claim"][..]),
            ("forget", &["--json", "seat"]),
            ("atoms", &["--json", "seat"]),
        ] {
            let err = refused(verb, args);
            let line = format!("{verb}: unknown flag --json");
            assert!(err.contains(&line), "{verb}: {err}");
        }

        for (verb, args) in [
            ("search", &["--json", "--capnp", "fusion"][..]),
            ("accessions", &["--json", "--capnp", "seat"]),
            ("status", &["--capnp", "--json"]),
        ] {
            let err = refused(verb, args);
            let line = format!("{verb}: --json and --capnp together are refused");
            assert_eq!(err, line);
        }

        // `due` has no Cap'n Proto form, so the pair is an unknown flag.
        let err = refused("due", &["--json", "--capnp", "seat"]);
        assert!(err.contains("unknown flag --capnp"), "{err}");
    }

    #[test]
    fn a_workspace_name_is_one_file_name() {
        assert_eq!(super::export_file_name("seat"), "seat.jsonl");
        assert_eq!(
            super::export_file_name("git:github.com/leidarljos/ljos"),
            "git_github.com_leidarljos_ljos.jsonl"
        );
    }

    #[test]
    fn off_is_no_pack_not_the_loopback_writer() {
        // The seat honors PACKSET_URL=off as "no pack on purpose"; a data
        // command that fell back to loopback would write to a writer the
        // seat turned off. No other test here touches the environment, so
        // this set-and-restore races nothing.
        let url = std::env::var_os("PACKSET_URL");
        let alias = std::env::var_os("INSIDE_MEMORY_URL");
        std::env::set_var("PACKSET_URL", "off");
        std::env::remove_var("INSIDE_MEMORY_URL");
        let err = super::client().unwrap_err();
        assert!(err.to_string().contains("no pack on purpose"), "{err}");
        match url {
            Some(v) => std::env::set_var("PACKSET_URL", v),
            None => std::env::remove_var("PACKSET_URL"),
        }
        match alias {
            Some(v) => std::env::set_var("INSIDE_MEMORY_URL", v),
            None => std::env::remove_var("INSIDE_MEMORY_URL"),
        }
    }

    #[test]
    fn a_different_build_names_the_two_versions_and_the_next_command() {
        let status = serde_json::json!({"version": "0.9.21", "commit": "deadbeef"});
        let line = super::build_mismatch("0.17.10", "84a2b0f0", &status).unwrap();
        assert!(line.contains("0.9.21"), "{line}");
        assert!(line.contains("deadbeef"), "{line}");
        assert!(line.contains("0.17.10"), "{line}");
        assert!(line.contains("84a2b0f0"), "{line}");
        assert!(line.contains("packset stop && packset ensure"), "{line}");
        assert!(super::build_mismatch(
            "0.17.10",
            "84a2b0f0",
            &serde_json::json!({"version": "0.17.10", "commit": "84a2b0f0"})
        )
        .is_none());
    }

    #[test]
    fn an_open_home_on_another_port_is_reported_without_the_sibling_wait() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let log = home.join("log");
        std::fs::write(&log, "the home is already open by pid 4\n").unwrap();
        // Reserve below the ephemeral range so another parallel test's
        // `bind(0)` cannot reclaim `other` right after `drop(listener)`.
        let listener = support::bind();
        let other = listener.local_addr().unwrap().port();
        std::fs::write(home.join("port"), format!("{other}\n")).unwrap();
        let asked = if other == 1 { 2 } else { other - 1 };
        assert!(super::home_open_on_another_port(home, asked, &log));
        assert!(!super::home_open_on_another_port(home, other, &log));
        std::fs::write(&log, "cannot bind\n").unwrap();
        assert!(!super::home_open_on_another_port(home, asked, &log));
        drop(listener);
        std::fs::write(&log, "already open\n").unwrap();
        assert!(!super::home_open_on_another_port(home, asked, &log));
    }

    #[test]
    fn a_different_home_names_both_paths_and_the_next_command() {
        let line = super::home_mismatch_line(
            8761,
            "/tmp/other/pack",
            std::path::Path::new("/tmp/this/pack"),
        )
        .unwrap();
        assert!(line.contains("/tmp/other/pack"), "{line}");
        assert!(line.contains("/tmp/this/pack"), "{line}");
        assert!(line.contains("PACKSET_PORT="), "{line}");
        assert!(line.contains("packset ensure"), "{line}");
        assert!(
            !line.contains("packset stop"),
            "stopping would take the other pack down: {line}"
        );
        assert!(super::home_mismatch_line(
            8761,
            "/tmp/this/pack",
            std::path::Path::new("/tmp/this/pack")
        )
        .is_none());
    }

    #[test]
    fn the_first_run_line_names_the_home_and_lexical_search_without_an_embedder() {
        let home = std::path::Path::new("/tmp/pack");
        let lexical = super::first_run_line(home, false);
        assert_eq!(
            lexical,
            "packset: home is /tmp/pack; search is lexical (no embeddings)"
        );
        assert_eq!(lexical.lines().count(), 1, "{lexical}");
        let present = super::first_run_line(home, true);
        assert_eq!(present, "packset: home is /tmp/pack");
        assert!(
            !present.contains("lexical") && !present.contains("embeddings"),
            "{present}"
        );
        let dir = tempfile::tempdir().unwrap();
        assert!(super::home_is_fresh(dir.path()));
        std::fs::create_dir_all(dir.path().join("memory.lmdb")).unwrap();
        assert!(super::home_is_fresh(dir.path()));
        std::fs::write(dir.path().join("memory.lmdb").join("data.mdb"), b"x").unwrap();
        assert!(!super::home_is_fresh(dir.path()));
    }

    #[test]
    fn an_embedder_is_present_on_path_or_by_name_and_absent_when_switched_off() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("packset-embed");
        std::fs::write(&bin, b"#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&bin).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&bin, perms).unwrap();
        }
        let path = dir.path().as_os_str();
        assert!(super::embed_present_from(None, None, None, Some(path)));
        for off in ["off", "0", "none", "false", "no", "OFF"] {
            assert!(
                !super::embed_present_from(Some(off), None, None, Some(path)),
                "{off}"
            );
        }
        assert!(super::embed_present_from(
            Some("on"),
            None,
            None,
            Some(path)
        ));
        let missing = dir.path().join("missing-embed");
        let nowhere = std::ffi::OsStr::new("/no/such/packset/path");
        assert!(!super::embed_present_from(
            None,
            Some(missing.as_os_str()),
            None,
            Some(nowhere)
        ));
        assert!(super::embed_present_from(
            None,
            Some(bin.as_os_str()),
            None,
            Some(nowhere)
        ));
    }

    #[test]
    fn an_empty_island_is_one_line_that_says_why() {
        let missed = super::island_empty_line(
            "demo",
            "fusing two ballots",
            &serde_json::json!({"seeds": 0, "weak": true, "island": []}),
        );
        assert_eq!(
            missed,
            "packset: nothing to show in demo; no claim matched \"fusing two ballots\""
        );
        assert_eq!(missed.lines().count(), 1, "{missed}");
        let weak = super::island_empty_line(
            "demo",
            "ballots",
            &serde_json::json!({"seeds": 1, "weak": true, "island": []}),
        );
        assert_eq!(
            weak,
            "packset: nothing to show in demo; no seed both scorers agreed on"
        );
        let quiet = super::island_empty_line(
            "demo",
            "ballots",
            &serde_json::json!({"seeds": 2, "weak": false, "island": []}),
        );
        assert_eq!(
            quiet,
            "packset: nothing to show in demo; activation did not spread"
        );
    }

    #[test]
    fn an_empty_workspace_says_it_has_nothing_yet() {
        let line = super::empty_pack_line("demo");
        assert_eq!(
            line,
            "packset: nothing to show in demo; the workspace has nothing yet"
        );
        assert_eq!(line.lines().count(), 1, "{line}");
    }

    #[test]
    fn an_as_of_with_nothing_live_says_so() {
        let line = super::nothing_live_line("2026-08-01T00:00:00Z");
        assert_eq!(line, "packset: nothing was live at 2026-08-01T00:00:00Z");
        assert_eq!(line.lines().count(), 1, "{line}");
    }

    #[test]
    fn printed_fields_are_two_spaces_apart() {
        assert_eq!(super::FIELD, "  ");
        assert!(!super::FIELD.contains('\t'));
    }

    #[test]
    fn a_fired_id_resolves_a_unique_prefix_and_the_page_shortening() {
        let live = [
            "1bd8ee9e370dc5d1b6eb86aca804b15a",
            "e7574b841812abff43b3c83e6a704d5e",
            "abcdef01000000000000000000000000",
            "abcdef02000000000000000000000000",
        ];
        assert_eq!(
            super::resolve_fired_id("1bd8ee9e...", &live).unwrap(),
            live[0]
        );
        assert_eq!(super::resolve_fired_id("e7574b84", &live).unwrap(), live[1]);
        assert_eq!(super::resolve_fired_id(live[0], &live).unwrap(), live[0]);
        let missed = super::resolve_fired_id("ffff...", &live).unwrap_err();
        assert_eq!(missed, "fire: ffff... matches no claim");
        let vague = super::resolve_fired_id("abcdef...", &live).unwrap_err();
        assert_eq!(vague, "fire: abcdef... matches more than one claim");
        assert_eq!(
            super::resolve_fired_id("...", &live).unwrap_err(),
            "fire: ... matches no claim"
        );
        // An exact id wins when it is also a prefix of another.
        let nested = ["abc", "abcd"];
        assert_eq!(super::resolve_fired_id("abc", &nested).unwrap(), "abc");
        assert_eq!(super::resolve_fired_id("abc...", &nested).unwrap(), "abc");
    }

    #[test]
    fn a_missing_daemon_names_the_packset_package() {
        let err = super::missing_daemon().to_string();
        assert!(err.contains("cargo build --release -p packset"), "{err}");
        assert!(!err.contains("packset-daemon"), "{err}");
        assert!(!err.contains("packset-cli"), "{err}");
    }

    #[test]
    fn a_bad_rank_or_timestamp_is_refused_before_a_writer() {
        let err = refused("search", &["--rank", "relevence", "fusion"]);
        assert!(err.contains("rank must be fused or relevance"), "{err}");
        assert!(!err.contains("writer is not running"), "{err}");
        let err = refused("search", &["--as-of", "tomorrow", "fusion"]);
        assert!(err.contains("as_of must be a timestamp"), "{err}");
        let err = refused("atoms", &["--as-of", "tomorrow", "seat"]);
        assert!(err.contains("as_of must be a timestamp"), "{err}");
        let args = run_args(
            "search",
            &[
                "--rank",
                "Relevance",
                "--as-of",
                "2024-06-01T00:00:00Z",
                "fusion",
            ],
        );
        assert_eq!(args.value("--rank"), Some("Relevance"));
        assert_eq!(args.value("--as-of"), Some("2024-06-01T00:00:00Z"));
    }

    #[test]
    fn a_down_local_writer_is_named_before_a_read() {
        assert_eq!(
            super::local_writer_down("http://127.0.0.1:8761", 8761, false).as_deref(),
            Some("writer is not running on 127.0.0.1:8761; packset ensure starts it")
        );
        assert!(super::local_writer_down("http://127.0.0.1:8761", 8761, true).is_none());
        assert!(super::local_writer_down("http://127.0.0.1:9000", 8761, false).is_none());
        assert!(super::local_writer_down("http://example.test:8761", 8761, false).is_none());
    }

    #[test]
    fn a_closed_pipe_is_not_a_panic_message() {
        assert!(super::broken_pipe_message(
            "failed printing to stdout: Broken pipe (os error 32)"
        ));
        assert!(!super::broken_pipe_message("writer is not running"));
        let err = std::io::Error::new(std::io::ErrorKind::BrokenPipe, "pipe");
        assert!(super::broken_pipe_io(&err));
        let other = std::io::Error::new(std::io::ErrorKind::NotFound, "missing");
        assert!(!super::broken_pipe_io(&other));
    }

    #[test]
    fn json_reports_are_one_object_with_the_printed_fields() {
        let due = super::due_object(&[serde_json::json!({
            "due_at": "2024-06-01T00:00:00.000Z",
            "id": "abc",
            "text": "a claim",
            "kind": "lesson",
        })]);
        let islands = super::island_object(&[serde_json::json!({
            "size": 2,
            "atoms": [{"text": "first"}, {"text": "second"}],
        })]);
        let hubs = super::hub_object(&serde_json::json!({
            "hubs": [{"score": 1.5, "links": 3, "id": "abc", "text": "hub", "extra": true}],
        }));
        for (name, value, key) in [
            ("due", &due, "due"),
            ("islands", &islands, "islands"),
            ("hubs", &hubs, "hubs"),
        ] {
            let line = serde_json::to_string(value).unwrap();
            assert!(!line.contains('\n'), "{name} split: {line}");
            assert!(value.get(key).is_some(), "{name}");
            let row = &value[key][0];
            match name {
                "due" => {
                    assert_eq!(row["due_at"], "2024-06-01T00:00:00.000Z");
                    assert_eq!(row["id"], "abc");
                    assert_eq!(row["text"], "a claim");
                    assert!(row.get("kind").is_none(), "{row}");
                }
                "islands" => {
                    assert_eq!(row["size"], 2);
                    assert_eq!(row["text"], "first");
                    assert!(row.get("atoms").is_none(), "{row}");
                }
                "hubs" => {
                    assert_eq!(row["score"], 1.5);
                    assert_eq!(row["links"], 3);
                    assert_eq!(row["id"], "abc");
                    assert_eq!(row["text"], "hub");
                    assert!(row.get("extra").is_none(), "{row}");
                }
                _ => unreachable!(),
            }
        }
    }

    #[test]
    fn a_silent_listener_does_not_spend_the_client_budget() {
        let listener = support::bind();
        let port = listener.local_addr().unwrap().port();
        let started = std::time::Instant::now();
        let err = super::wait_healthy_for(port, std::time::Duration::from_millis(200))
            .expect_err("a silent port answered");
        let took = started.elapsed();
        drop(listener);
        assert!(err.to_string().contains("does not answer"), "{err}");
        assert!(
            took < std::time::Duration::from_secs(2),
            "the probe used the client budget: {took:?}"
        );
    }
}
