//! A ```text fence right after a ```silt fence of the docs shows what that
//! program writes: each source line its report quotes (` 7 |   code`) is
//! the line of that number of the program as the page shows it, its
//! first line (a `-- noexec` marker too) being line 1, and each place
//! it names (`main.silt:7:3`) is a line of the program.

use std::path::{Path, PathBuf};

/// Every `.md` file under `dir`.
fn md_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            md_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "md") {
            out.push(path);
        }
    }
}

/// The fences of `text`: the language, the line of the opening fence
/// (from 1), the body, and the line of the closing fence.
fn fences(text: &str) -> Vec<(String, usize, Vec<&str>, usize)> {
    let lines: Vec<&str> = text.lines().collect();
    let mut found = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i].trim_end();
        if let Some(lang) = line.strip_prefix("```") {
            let start = i + 1;
            let mut end = start;
            while end < lines.len() && lines[end].trim_end() != "```" {
                end += 1;
            }
            found.push((
                lang.to_string(),
                i + 1,
                lines[start..end.min(lines.len())].to_vec(),
                end + 1,
            ));
            i = end + 1;
        } else {
            i += 1;
        }
    }
    found
}

/// What is wrong with the report `text` of the program `silt`, line by
/// line.
fn mismatches(silt: &[&str], text: &[&str]) -> Vec<String> {
    let mut wrong = Vec::new();
    for line in text {
        // ` 7 |   code`
        if let Some((number, code)) = line.trim_start().split_once(" | ")
            && let Ok(number) = number.parse::<usize>()
        {
            let shown = silt.get(number.wrapping_sub(1)).map(|l| l.trim_end());
            if shown != Some(code.trim_end()) {
                wrong.push(format!(
                    "the report quotes line {number} as {code:?}, the program's line {number} is {shown:?}"
                ));
            }
        }
        // `main.silt:7:3`
        let mut rest = *line;
        while let Some(at) = rest.find("main.silt:") {
            rest = &rest[at + "main.silt:".len()..];
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            if let Ok(number) = digits.parse::<usize>()
                && (number == 0 || number > silt.len())
            {
                wrong.push(format!(
                    "the report names main.silt:{number}, the program has {} lines",
                    silt.len()
                ));
            }
        }
    }
    wrong
}

/// FAILS on the base: docs/concurrency.md's deadlock and panic reports
/// quoted the lines of their programs without the `-- noexec` line the
/// page shows (`main.silt:6:3` for the `task.join` of line 7).
#[test]
fn a_report_after_a_program_quotes_its_lines_as_shown() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    md_files(&root.join("docs"), &mut files);
    files.push(root.join("README.md"));
    files.sort();
    let mut wrong = Vec::new();
    for path in files {
        let text = std::fs::read_to_string(&path).unwrap();
        let all: Vec<&str> = text.lines().collect();
        let found = fences(&text);
        for pair in found.windows(2) {
            let [(lang, _, silt, close), (next, open, report, _)] = pair else {
                continue;
            };
            // Only a report right after its program (blank lines between).
            let between = &all[(*close).min(all.len())..(open - 1).min(all.len())];
            if lang != "silt" || next != "text" || between.iter().any(|l| !l.trim().is_empty()) {
                continue;
            }
            let shown = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .display()
                .to_string();
            for problem in mismatches(silt, report) {
                wrong.push(format!("{}:{open}: {problem}", shown.replace('\\', "/")));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn a_quoted_line_is_checked_against_the_program() {
    let silt = ["-- noexec", "fn main() {", "  f()", "}"];
    assert!(mismatches(&silt, &[" --> main.silt:3:3", " 3 |   f()"]).is_empty());
    assert_eq!(
        mismatches(&silt, &[" --> main.silt:2:3", " 2 |   f()"]).len(),
        1
    );
    assert_eq!(mismatches(&silt, &[" --> main.silt:9:3"]).len(), 1);
}
