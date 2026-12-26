//! Agents keep hook commands in their own settings, so a newer or older
//! install can be asked for an event this version does not have. Agents treat
//! exit code 2 as "block", which is also what an argument error exits with.
#![cfg(all(feature = "codex", feature = "claude-code"))]

use std::io::Write;
use std::process::{Command, Output, Stdio};

fn run(args: &[&str]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_membrick"))
        .args(args)
        .current_dir(std::env::temp_dir())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Larger than a pipe holds: the agent must be able to finish writing.
    let input = format!("{{\"pad\":\"{}\"}}", "x".repeat(1 << 20));
    let written = child.stdin.take().unwrap().write_all(input.as_bytes());
    let output = child.wait_with_output().unwrap();
    if output.status.success() {
        written.expect("the hook closed its input early");
    }
    output
}

#[test]
fn an_unknown_hook_event_does_nothing_and_succeeds() {
    for args in [
        &["--codex-hook", "permission-request"][..],
        &["--codex-hook=permission-request"],
        &["--codex-hook", "permission-request", "."],
        &["--claude-code-hook", "not-an-event"],
        &["hook", "codex", "permission-request"],
    ] {
        let output = run(args);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(0), "{args:?}: {stderr}");
        assert_eq!(output.stdout, b"{}\n", "{args:?}");
    }
}

#[test]
fn other_argument_mistakes_are_still_errors() {
    for args in [
        &["--codex-hook"][..],
        &["--codex-hoook", "stop"],
        &["--inspect-view", "not-a-view"],
    ] {
        assert_eq!(run(args).status.code(), Some(2), "{args:?}");
    }
}
