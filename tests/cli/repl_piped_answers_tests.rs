//! A REPL whose input is a pipe answers each entry as soon as its line
//! has come: a line not written yet does not hold the entry above it. A
//! program that drives `silt repl` over pipes, sending an entry and
//! waiting for its answer before it sends the next, used to wait for
//! ever: the entry was held until the next line came, to see whether
//! that line went on with it (`|>` at its start).

#![cfg(feature = "repl")]

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

/// How long an answer may take: a check and a run of `40 + 2`, on a
/// slow machine.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(30);

#[test]
fn each_entry_is_answered_before_the_next_line_is_written() {
    let dir = std::env::temp_dir().join(format!("silt_repl_piped_answers_{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a directory for the session");
    let mut silt = Command::new(env!("CARGO_BIN_EXE_silt"))
        .arg("repl")
        .current_dir(&dir)
        .env("NO_COLOR", "1")
        .env("SILT_HISTORY_FILE", dir.join("history"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("silt repl starts");
    let mut input = silt.stdin.take().expect("its stdin");
    let output = silt.stdout.take().expect("its stdout");
    let (lines, answers) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(output).lines() {
            let Ok(line) = line else { break };
            if lines.send(line).is_err() {
                break;
            }
        }
    });
    let answer = || answers.recv_timeout(ANSWER_TIMEOUT).ok();
    let mut answered = Vec::new();
    answered.push(answer());
    for (entry, expected) in [("40 + 2", "42"), ("let x = 5", ""), ("x * 2", "10")] {
        writeln!(input, "{entry}").expect("the entry is written");
        input.flush().expect("the entry is sent");
        if !expected.is_empty() {
            answered.push(answer());
        }
    }
    drop(input);
    let status = silt.wait().expect("silt repl ends");
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(
        answered,
        [
            Some("Silt REPL (type :quit to exit, :help for commands)".to_string()),
            Some("42".to_string()),
            Some("10".to_string()),
        ]
    );
    assert!(status.success(), "{status}");
}
