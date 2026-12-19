//! A closed stdout is a finished run, not a panic.
//!
//! `packset port | head` closes the pipe. The process must not print
//! "panicked" and must not exit 101.

use std::io;
use std::os::unix::process::ExitStatusExt;
use std::process::{Command, Stdio};

#[test]
fn a_closed_stdout_does_not_panic() {
    let (reader, writer) = io::pipe().unwrap();
    drop(reader);
    let out = Command::new(env!("CARGO_BIN_EXE_packset"))
        .arg("port")
        .stdout(writer)
        .stderr(Stdio::piped())
        .env_remove("PACKSET_URL")
        .env_remove("INSIDE_MEMORY_URL")
        .env_remove("PACKSET_HOME")
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        !err.to_ascii_lowercase().contains("panicked"),
        "status {:?} signal {:?} stderr {err}",
        out.status.code(),
        out.status.signal()
    );
    let quiet =
        out.status.success() || out.status.code() == Some(141) || out.status.signal() == Some(13);
    assert!(
        quiet,
        "status {:?} signal {:?} stderr {err}",
        out.status.code(),
        out.status.signal()
    );
}
