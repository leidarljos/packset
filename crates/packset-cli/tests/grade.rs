//! `packset grade` hands any id to the writer and names the order on a miss.
//!
//! A writer on a port of its own, over a temporary home. An atom posted
//! with an id of its own grades like a minted one, a miss carries the
//! writer's sentence and the argument order, and a swapped pair names the
//! command to try.

use std::path::Path;
use std::process::{Child, Command, Output, Stdio};

mod common;
use std::time::{Duration, Instant};

struct Writer {
    child: Child,
    url: String,
    home: tempfile::TempDir,
}

impl Drop for Writer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn writer() -> Writer {
    let home = tempfile::tempdir().unwrap();
    let pack = home.path().join("pack");
    let port = common::free_port();
    let mut child = Command::new(env!("CARGO_BIN_EXE_packsetd"))
        .args(["--port", &port.to_string(), "--no-embed", "--home"])
        .arg(&pack)
        .env("HOME", home.path())
        .env_remove("PACKSET_EMBED")
        .env_remove("PACKSET_MILLI")
        .env_remove("INSIDE_MILLI")
        .env_remove("LJOS_INSIDE_MILLI")
        .env_remove("PACKSET_URL")
        .env_remove("INSIDE_MEMORY_URL")
        .env_remove("PACKSET_HOME")
        .env_remove("PACKSET_PORT")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let url = format!("http://127.0.0.1:{port}");
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if ureq::get(&format!("{url}/health")).call().is_ok() && pack.join("token").exists() {
            return Writer { child, url, home };
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
    let _ = child.wait();
    panic!("packsetd did not answer on {url}");
}

fn packset(writer: &Writer, args: &[&str]) -> Output {
    let port = writer.url.rsplit(':').next().unwrap();
    Command::new(env!("CARGO_BIN_EXE_packset"))
        .args(args)
        .env("HOME", writer.home.path())
        .env("PACKSET_URL", &writer.url)
        .env("PACKSET_PORT", port)
        .env("PACKSET_HOME", writer.home.path().join("pack"))
        .env_remove("PACKSET_WORKSPACE")
        .env_remove("INSIDE_MEMORY_URL")
        .current_dir(Path::new(writer.home.path()))
        .output()
        .unwrap()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).to_string()
}

#[test]
fn grade_takes_any_stored_id_and_names_the_order_on_a_miss() {
    let writer = writer();
    let token = std::fs::read_to_string(writer.home.path().join("pack").join("token")).unwrap();
    ureq::post(&format!("{}/v1/atoms", writer.url))
        .set("Authorization", &format!("Bearer {}", token.trim()))
        .send_json(serde_json::json!({
            "workspace": "demo", "id": "one", "kind": "lesson",
            "origin": "user-declared", "level": "explicit",
            "text": "Berth nine holds the night crane.",
        }))
        .unwrap();
    let remembered = packset(
        &writer,
        &[
            "remember",
            "--workspace",
            "demo",
            "The lexical default is BM25+.",
        ],
    );
    assert!(remembered.status.success(), "{}", stderr(&remembered));
    let minted = String::from_utf8_lossy(&remembered.stdout)
        .split("  ")
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    assert_eq!(minted.len(), 32, "{minted}");

    let graded = packset(&writer, &["grade", "one", "demo"]);
    assert!(graded.status.success(), "{}", stderr(&graded));
    let graded = packset(&writer, &["grade", &minted, "--lapsed", "demo"]);
    assert!(graded.status.success(), "{}", stderr(&graded));

    let missed = packset(&writer, &["grade", "nope", "demo"]);
    assert!(!missed.status.success());
    let line = stderr(&missed);
    assert!(line.contains("no current atom nope in demo"), "{line}");
    assert!(
        line.contains("grade takes an atom id first, then an optional workspace"),
        "{line}"
    );
    assert!(
        line.contains("packset search --workspace demo QUERY"),
        "{line}"
    );
    assert!(!line.contains("is a workspace name"), "{line}");
    assert!(!line.contains("bad response"), "{line}");

    let swapped = packset(&writer, &["grade", "demo", &minted]);
    assert!(!swapped.status.success());
    let line = stderr(&swapped);
    assert!(
        line.contains(&format!("try packset grade {minted} demo")),
        "{line}"
    );
}
