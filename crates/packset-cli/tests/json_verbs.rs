//! `--json` on the six report verbs.
//!
//! Text stays the default. `islands` without the switch is the recorded
//! table from the base. A stopped writer prints nothing on stdout.

use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

mod common;

const LESSON: &str = "The lexical default is BM25+. It scored 0.635 hit@1 against 0.615 for BM25.";
const PREFERENCE: &str = "CombMNZ over RRF for fusing two ballots.";

/// `islands` text for those two claims, recorded from the base.
const ISLANDS_TEXT: &str = "\
1  The lexical default is BM25+. It scored 0.635 hit@1 against 0.615 for BM25.\n\
1  CombMNZ over RRF for fusing two ballots.\n";

struct Writer {
    child: Child,
    url: String,
    port: String,
    home: tempfile::TempDir,
}

impl Drop for Writer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn clear_seat(cmd: &mut Command) {
    for key in [
        "CLAUDE_CODE_SESSION_ID",
        "CODEX_THREAD_ID",
        "CODEX_SESSION_ID",
        "CURSOR_CONVERSATION_ID",
        "LJOS_SEAT",
        "LJOS_HOME",
        "LJOS_INSIDE_MEMORY_HOME",
        "PACKSET_FUSE",
        "PACKSET_DIVERSIFY",
        "PACKSET_DECAY",
        "PACKSET_STEM",
        "PACKSET_MILLI",
        "INSIDE_MILLI",
        "LJOS_INSIDE_MILLI",
        "PACKSET_EMBED",
        "INSIDE_EMBED",
        "PACKSET_RERANK",
        "PACKSET_TOKEN",
        "PACKSET_TOKEN_FILE",
        "PACKSET_WORKSPACE",
    ] {
        cmd.env_remove(key);
    }
}

fn writer() -> Writer {
    let home = tempfile::tempdir().unwrap();
    let port = common::free_port();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_packsetd"));
    cmd.args(["--port", &port.to_string(), "--home"])
        .arg(home.path().join("pack"))
        .arg("--no-embed")
        .env("HOME", home.path())
        .env_remove("PACKSET_URL")
        .env_remove("INSIDE_MEMORY_URL")
        .env_remove("PACKSET_HOME")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    clear_seat(&mut cmd);
    let mut child = cmd.spawn().unwrap();
    let url = format!("http://127.0.0.1:{port}");
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if ureq::get(&format!("{url}/health")).call().is_ok() {
            return Writer {
                child,
                url,
                port: port.to_string(),
                home,
            };
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
    panic!("packsetd did not answer on {url}");
}

fn packset(writer: &Writer, args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_packset"));
    cmd.args(args)
        .env("HOME", writer.home.path())
        .env("PACKSET_URL", &writer.url)
        .env("PACKSET_PORT", &writer.port)
        .env("PACKSET_HOME", writer.home.path().join("pack"))
        .env_remove("INSIDE_MEMORY_URL")
        .current_dir(writer.home.path());
    clear_seat(&mut cmd);
    cmd.output().unwrap()
}

fn bare(args: &[&str]) -> Output {
    let home = tempfile::tempdir().unwrap();
    let port = common::free_port().to_string();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_packset"));
    cmd.args(args)
        .env("HOME", home.path())
        .env("PACKSET_URL", format!("http://127.0.0.1:{port}"))
        .env("PACKSET_PORT", &port)
        .env_remove("INSIDE_MEMORY_URL")
        .env_remove("PACKSET_HOME")
        .current_dir(home.path());
    clear_seat(&mut cmd);
    let out = cmd.output().unwrap();
    drop(home);
    out
}

fn stdout_text(out: &Output) -> String {
    String::from_utf8(out.stdout.clone()).unwrap()
}

fn stderr_text(out: &Output) -> String {
    String::from_utf8(out.stderr.clone()).unwrap()
}

fn json_value(out: &Output) -> serde_json::Value {
    let text = stdout_text(out);
    serde_json::from_str(&text).unwrap_or_else(|err| panic!("{err}: {text}"))
}

fn remember(writer: &Writer) {
    for (verb, text) in [("remember", LESSON), ("prefer", PREFERENCE)] {
        let wrote = packset(writer, &[verb, "--workspace", "demo", text]);
        assert!(wrote.status.success(), "{}", stderr_text(&wrote));
    }
}

#[test]
fn the_six_report_verbs_print_one_json_object() {
    let writer = writer();
    remember(&writer);

    let islands = packset(&writer, &["islands", "demo"]);
    assert!(islands.status.success(), "{}", stderr_text(&islands));
    assert_eq!(stdout_text(&islands), ISLANDS_TEXT);
    assert!(stderr_text(&islands).is_empty());

    let islands_json = packset(&writer, &["islands", "--json", "demo"]);
    assert!(
        islands_json.status.success(),
        "{}",
        stderr_text(&islands_json)
    );
    let rows = json_value(&islands_json)["islands"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(stdout_text(&islands_json).lines().count(), 1);
    let rendered: String = rows
        .iter()
        .map(|row| format!("{}  {}\n", row["size"], row["text"].as_str().unwrap_or("")))
        .collect();
    assert_eq!(rendered, ISLANDS_TEXT);

    let search = packset(
        &writer,
        &["search", "--json", "--workspace", "demo", "ballots", "BM25"],
    );
    assert!(search.status.success(), "{}", stderr_text(&search));
    assert_eq!(stderr_text(&search), "packset: workspace demo\n");
    let hits = json_value(&search)["hits"].as_array().unwrap().clone();
    assert_eq!(hits.len(), 2);
    assert_eq!(stdout_text(&search).lines().count(), 1);
    for hit in &hits {
        for key in ["id", "text", "score", "kind"] {
            assert!(hit.get(key).is_some(), "{key} missing in {hit}");
        }
    }

    let due = packset(&writer, &["due", "--json", "demo"]);
    assert!(due.status.success(), "{}", stderr_text(&due));
    assert!(stderr_text(&due).contains("nothing is due in demo"));
    assert_eq!(json_value(&due)["due"].as_array().unwrap().len(), 0);
    assert_eq!(stdout_text(&due).lines().count(), 1);

    let accessions = packset(&writer, &["accessions", "--json", "demo"]);
    assert!(accessions.status.success(), "{}", stderr_text(&accessions));
    let body = json_value(&accessions);
    assert_eq!(body["workspace"], "demo");
    assert_eq!(body["accessions"].as_array().unwrap().len(), 0);
    let plain = packset(&writer, &["accessions", "demo"]);
    assert!(plain.status.success(), "{}", stderr_text(&plain));
    assert!(stdout_text(&plain).is_empty());

    let hubs = packset(&writer, &["hubs", "--json", "demo"]);
    assert!(hubs.status.success(), "{}", stderr_text(&hubs));
    let hubs_rows = json_value(&hubs)["hubs"].as_array().unwrap().clone();
    assert_eq!(hubs_rows.len(), 2);
    for hub in &hubs_rows {
        for key in ["score", "links", "id", "text"] {
            assert!(hub.get(key).is_some(), "{key} missing in {hub}");
        }
    }

    let status = packset(&writer, &["status", "--json", "demo"]);
    assert!(status.status.success(), "{}", stderr_text(&status));
    assert!(stderr_text(&status).starts_with("packset: up on "));
    let detail = json_value(&status);
    assert_eq!(detail["workspace"], "demo");
    assert_eq!(detail["live"], 2);
    assert!(detail.get("version").is_some());
    assert!(detail.get("home").is_some());
    assert_eq!(stdout_text(&status).lines().count(), 1);
    assert!(!stdout_text(&status).contains("packset:"));
}

#[test]
fn json_and_capnp_together_exit_two() {
    for args in [
        &["search", "--json", "--capnp", "ballots"][..],
        &["accessions", "--json", "--capnp", "demo"],
        &["status", "--capnp", "--json"],
    ] {
        let out = bare(args);
        assert_eq!(
            out.status.code(),
            Some(2),
            "{args:?}: {}",
            stderr_text(&out)
        );
        assert!(out.stdout.is_empty(), "{args:?}");
        let err = stderr_text(&out);
        assert!(err.contains("--json"), "{err}");
        assert!(err.contains("--capnp"), "{err}");
        assert_eq!(err.lines().count(), 1, "{err}");
    }
}

#[test]
fn an_unknown_json_flag_stays_exit_one() {
    let home = tempfile::tempdir().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_packset"))
        .args(["atoms", "--json", "seat"])
        .env("HOME", home.path())
        .env_remove("PACKSET_URL")
        .env_remove("INSIDE_MEMORY_URL")
        .env_remove("PACKSET_HOME")
        .current_dir(Path::new(home.path()))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    assert!(stderr_text(&out).contains("atoms: unknown flag --json"));
}

#[test]
fn a_stopped_writer_prints_nothing_on_stdout() {
    for args in [
        &["status", "--json", "demo"][..],
        &["search", "--json", "--workspace", "demo", "ballots"],
        &["due", "--json", "demo"],
        &["islands", "--json", "demo"],
        &["hubs", "--json", "demo"],
        &["accessions", "--json", "demo"],
    ] {
        let out = bare(args);
        assert!(!out.status.success(), "{args:?}");
        assert!(out.stdout.is_empty(), "{args:?}: {}", stdout_text(&out));
        assert!(!stderr_text(&out).is_empty(), "{args:?}");
    }
}
