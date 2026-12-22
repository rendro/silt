//! A write to stdout that fails (a full disk: `/dev/full`) is the
//! program's failure, also when the print had returned before the write
//! was made (the process's output goes through a writer) and the program
//! then ends by `process.exit(0)`.

#![cfg(target_os = "linux")]

use std::process::{Command, Stdio};

/// Run `source` with stdout on `/dev/full`: (status, stderr).
fn run_into_a_full_disk(name: &str, source: &str) -> (Option<i32>, String) {
    let dir =
        std::env::temp_dir().join(format!("silt_stdout_failure_{}_{name}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("main.silt");
    std::fs::write(&file, source).unwrap();
    let full = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/full")
        .expect("/dev/full");
    let output = Command::new(env!("CARGO_BIN_EXE_silt"))
        .arg("run")
        .arg(&file)
        .stdin(Stdio::null())
        .stdout(full)
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[test]
fn a_failed_print_before_process_exit_is_the_programs_failure() {
    let (code, err) = run_into_a_full_disk(
        "exit",
        "import process\n\nfn main() {\n  println(\"one line\")\n  process.exit(0)\n}\n",
    );
    assert_eq!(code, Some(1), "{err}");
    assert!(
        err.contains("cannot write to stdout: No space left on device"),
        "{err}"
    );
}

#[test]
fn a_failed_print_at_the_end_of_main_is_the_programs_failure() {
    let (code, err) = run_into_a_full_disk("end", "fn main() {\n  println(\"one line\")\n}\n");
    assert_eq!(code, Some(1), "{err}");
    assert!(
        err.contains("cannot write to stdout: No space left on device"),
        "{err}"
    );
}

/// `silt test` with its report on a full disk fails as `silt run` does:
/// the error on stderr, exit 1. FAILS on the base (R16 TL-O1): nothing
/// was said and the run passed.
#[test]
fn a_report_that_cannot_be_written_fails_the_test_run() {
    let dir = std::env::temp_dir().join(format!("silt_stdout_failure_{}_test", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("p_test.silt");
    std::fs::write(
        &file,
        "import test\n\nfn test_one() {\n  test.assert_eq(1, 1)\n}\n",
    )
    .unwrap();
    let full = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/full")
        .expect("/dev/full");
    let output = Command::new(env!("CARGO_BIN_EXE_silt"))
        .arg("test")
        .arg(&file)
        .stdin(Stdio::null())
        .stdout(full)
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    let err = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{err}");
    assert!(
        err.starts_with("error: silt test: cannot write to stdout: "),
        "{err}"
    );
}

/// So it is for what every other command says: the help of each, the
/// version, the JSON of `check`, the lines of `init`, `add` and
/// `remove`, the values of the REPL. (Each ended as a bug in silt, exit
/// 101.)
#[test]
fn a_command_that_cannot_write_to_stdout_says_so() {
    let dir = std::env::temp_dir().join(format!("silt_stdout_failure_{}_all", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("dep/src")).unwrap();
    std::fs::create_dir_all(dir.join("app")).unwrap();
    let dep = "[package]\nname = \"dep\"\nversion = \"0.1.0\"\n";
    std::fs::write(dir.join("dep/silt.toml"), dep).unwrap();
    std::fs::write(dir.join("dep/src/lib.silt"), "pub fn one() -> Int { 1 }\n").unwrap();
    let commands: &[(&[&str], &str)] = &[
        (&["help"], "silt"),
        (&["--help"], "silt"),
        (&["--version"], "silt"),
        (&["help", "fmt"], "silt"),
        (&["run", "--help"], "silt run"),
        (&["check", "--help"], "silt check"),
        (&["test", "--help"], "silt test"),
        (&["update", "--help"], "silt update"),
        (&["init"], "silt init"),
        (&["add", "dep", "--path", "../dep"], "silt add"),
        (&["check", "--format", "json"], "silt check"),
        (&["disasm"], "silt disasm"),
        (&["remove", "dep"], "silt remove"),
        #[cfg(feature = "repl")]
        (&["repl"], "silt repl"),
    ];
    for (args, name) in commands {
        let full = std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/full")
            .expect("/dev/full");
        let output = Command::new(env!("CARGO_BIN_EXE_silt"))
            .args(*args)
            .current_dir(dir.join("app"))
            .stdin(Stdio::null())
            .stdout(full)
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{args:?}: {err}");
        let said = format!("error: {name}: cannot write to stdout: ");
        assert!(err.contains(&said), "{args:?}: {err}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
