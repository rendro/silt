//! Package/manifest/lockfile helpers shared across the CLI subcommands.
//!
//! Covers project root discovery, the entry point of a package, and the
//! rendering of package diagnostics. The packages of a program are
//! resolved by the session (`crate::session`).

use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::diagnostic::Diagnostic;
use crate::manifest::Manifest;
use crate::package_graph::{LockPolicy, resolve_packages};
use crate::source::SourceMap;

/// Package diagnostics and the source map holding the manifests and
/// lockfile they point into.
pub(crate) struct PackageFailure {
    pub(crate) sources: SourceMap,
    pub(crate) diagnostics: Vec<Diagnostic>,
}

/// Change the silt.toml of the package at `root` for `silt <command>`:
/// `change` edits its document (`toml_edit` keeps the file's formatting
/// and comments), then the package graph is resolved, which rewrites
/// silt.lock. If that fails, silt.toml gets its old text back and each
/// diagnostic says so: a change that does not resolve is never left in
/// it. With `in_restored` the failure is reported in the text silt.toml
/// holds again (its lines are those of the file), else in the text that
/// was written; `failed` makes the command's error of it.
pub(crate) fn edit_manifest<E: From<String>>(
    root: &Path,
    (command, in_restored): (&str, bool),
    change: impl FnOnce(&mut toml_edit::DocumentMut) -> Result<(), String>,
    failed: impl FnOnce(PackageFailure) -> E,
) -> Result<(), E> {
    let path = root.join("silt.toml");
    let shown = crate::source::shown_path(&path);
    let text = std::fs::read_to_string(&path).map_err(|e| {
        let error = crate::diagnostic::io_error_text(&e);
        format!("failed to read {shown}: {error}")
    })?;
    // Reported in the words loading the manifest uses
    // (`text::toml_reason`). The parser's own rendering of the error is
    // not used: it quotes a line of the file.
    let mut doc = (text.parse::<toml_edit::DocumentMut>()).map_err(|e| {
        let start = e.span().map_or(0, |span| span.start);
        let reason = crate::text::toml_reason(e.message(), text.get(start..).unwrap_or(""));
        let reason = crate::git::escape_for_display(&reason);
        format!("invalid manifest {shown}: {reason}")
    })?;
    change(&mut doc)?;
    let edited = keep_line_endings(&text, &doc.to_string());
    let cannot = |what: &str, e: std::io::Error| {
        let why = crate::diagnostic::io_error_text(&e);
        format!("failed to {what} {shown}: {why}")
    };
    std::fs::write(&path, edited).map_err(|e| cannot("write", e))?;
    let mut sources = SourceMap::new();
    let Err(failure) = resolve_packages(root, LockPolicy::Update, &mut sources) else {
        return Ok(());
    };
    std::fs::write(&path, &text).map_err(|e| cannot("restore", e))?;
    // (The graph failed with the change; without it, it fails too, or
    // the first report is all there is.)
    let mut restored = SourceMap::new();
    let (mut diagnostics, sources) = match in_restored {
        true => match resolve_packages(root, LockPolicy::Update, &mut restored) {
            Err(diagnostics) => (diagnostics, restored),
            Ok(_) => (failure, sources),
        },
        false => (failure, sources),
    };
    for d in &mut diagnostics {
        d.notes
            .push(format!("silt {command} left silt.toml as it was"));
    }
    Err(failed(PackageFailure {
        sources,
        diagnostics,
    }))
}

/// `edited`, what `toml_edit` made of `text` (it ends every line in
/// `\n`), with the line endings of `text`: the lines before and after
/// the change keep their bytes as read, and a line of the change ends as
/// the first line of `text` does.
fn keep_line_endings(text: &str, edited: &str) -> String {
    let ending = match text.split_once('\n') {
        Some((first, _)) if first.ends_with('\r') => "\r\n",
        _ => "\n",
    };
    let content = |line: &str| {
        line.trim_end_matches('\n')
            .trim_end_matches('\r')
            .to_string()
    };
    let read: Vec<&str> = text.split_inclusive('\n').collect();
    let made: Vec<&str> = edited.split_inclusive('\n').collect();
    let same = |a: &&str, b: &&str| content(a) == content(b);
    let before = (read.iter().zip(&made))
        .take_while(|(a, b)| same(a, b))
        .count();
    let after = (read[before..].iter().rev().zip(made[before..].iter().rev()))
        .take_while(|(a, b)| same(a, b))
        .count();
    let mut out = String::with_capacity(edited.len());
    for (at, line) in made.iter().enumerate() {
        let kept = match at {
            _ if at < before => Some(read[at]),
            _ if at >= made.len() - after => Some(read[read.len() - (made.len() - at)]),
            _ => None,
        };
        out += &content(line);
        // (A last line read without an ending that is no longer last
        // gets one.)
        match kept {
            Some(read) if read.ends_with('\n') || !line.ends_with('\n') => {
                out += &read[content(read).len()..];
            }
            _ if line.ends_with('\n') => out += ending,
            _ => {}
        }
    }
    out
}

/// The package `silt <command>` (`add`, `remove`, `update`) edits: the
/// one of the working directory, with its manifest. Outside a package, or
/// where its manifest does not load, the error ends the process (exit 1).
pub(crate) fn this_package(command: &str) -> (PathBuf, Manifest) {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    match find_project_root(&cwd) {
        Ok(Some(pair)) => pair,
        Ok(None) => {
            eprintln!(
                "error: silt {command}: must be run inside a silt package (no silt.toml found in \
                 this directory or any parent)"
            );
            process::exit(1);
        }
        Err(failure) => die_on_manifest_error(failure),
    }
}

/// Walk up from `start` looking for the nearest `silt.toml`. Returns the
/// project root directory and the loaded `Manifest` if found, or `None`
/// if no manifest is reachable before the filesystem root.
///
/// Only `silt.toml` marks a project boundary.
pub(crate) fn find_project_root(
    start: &Path,
) -> Result<Option<(PathBuf, Manifest)>, PackageFailure> {
    match Manifest::find(start) {
        Some(dir) => {
            let mut sources = SourceMap::new();
            match Manifest::load(&dir.join("silt.toml"), &mut sources) {
                Ok(manifest) => Ok(Some((dir, manifest))),
                Err(d) => Err(PackageFailure {
                    sources,
                    diagnostics: vec![d],
                }),
            }
        }
        None => Ok(None),
    }
}

/// Print package diagnostics to stderr (or as JSON on stdout, see
/// [`print_manifest_errors_as_json`]) and exit 1. Used by callers that
/// need the manifest or the package graph to proceed.
pub(crate) fn die_on_manifest_error(failure: PackageFailure) -> ! {
    die_on_manifest_error_with(failure, 1)
}

/// [`die_on_manifest_error`] with the exit status `code`.
pub(crate) fn die_on_manifest_error_with(failure: PackageFailure, code: i32) -> ! {
    let PackageFailure {
        sources,
        diagnostics,
    } = failure;
    if MANIFEST_ERRORS_AS_JSON.load(Ordering::Relaxed) {
        let json = serde_json::Value::Array(
            diagnostics
                .iter()
                .map(|d| crate::diagnostic::render_json(&sources, d))
                .collect(),
        );
        println!("{json}");
    } else {
        crate::diagnostic::eprint_all(&sources, &diagnostics);
    }
    process::exit(code);
}

/// Whether package errors are printed as `silt check --format json`
/// prints its diagnostics, on stdout. Set by `silt check --format json`.
static MANIFEST_ERRORS_AS_JSON: AtomicBool = AtomicBool::new(false);

/// Print package errors as JSON on stdout from now on.
pub(crate) fn print_manifest_errors_as_json() {
    MANIFEST_ERRORS_AS_JSON.store(true, Ordering::Relaxed);
}

/// What the caller intends to do with the resolved entry point.
///
/// Lib-only packages — the REQUIRED shape for
/// dependencies (`src/lib.silt`, no `src/main.silt`) — must be
/// checkable with a bare `silt check`, while `silt run` (and
/// `silt disasm`, which disassembles the runnable artifact) still
/// need a `main.silt` to execute.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum EntryPointKind {
    /// Require `src/main.silt`. Used by `silt run` and `silt disasm` —
    /// both need an executable entry point.
    RequireMain,
    /// Prefer `src/main.silt`, fall back to `src/lib.silt` when main is
    /// absent. Used by `silt check`, which only needs something to
    /// typecheck/compile.
    AllowLib,
}

/// Resolve the package entry point of the package of the directory `dir`.
///
/// Returns:
/// - `Ok(Some(path))` — `dir` is in a package and a suitable entry
///   point exists (`src/main.silt`, or `src/lib.silt` under
///   [`EntryPointKind::AllowLib`]).
/// - `Ok(None)` — there is no enclosing package (no `silt.toml` in any parent).
/// - `Err(())` — entry point check failed and we already wrote a diagnostic.
///   The caller should propagate the failure as a non-zero exit.
///
/// When the package is lib-only and the caller requires main, the
/// diagnostic names both ways out (`silt check` works on library-only
/// packages; add a `main.silt` to run). Lock:
/// tests/lang/lib_package_check_tests.rs.
pub(crate) fn resolve_package_entry_point_in(
    dir: &Path,
    kind: EntryPointKind,
) -> Result<Option<PathBuf>, ()> {
    let (root, _manifest) = match find_project_root(dir) {
        Ok(Some(pair)) => pair,
        Ok(None) => return Ok(None),
        Err(e) => die_on_manifest_error(e),
    };
    let entry = package_entry(&root, kind);
    if entry.is_file() {
        return Ok(Some(entry));
    }
    eprintln!(
        "package has no entry point — expected `src/main.silt` at {}",
        crate::source::shown_path(entry)
    );
    if root.join("src").join("lib.silt").is_file() {
        eprintln!("  = note: found `src/lib.silt` — this is a library-only package");
        eprintln!(
            "  = help: `silt check` works on library-only packages; add `src/main.silt` \
             with a `main()` function to make it runnable"
        );
    }
    Err(())
}

/// The entry file of the package at `root`: its `src/main.silt`, or
/// under [`EntryPointKind::AllowLib`] its `src/lib.silt` when it has no
/// main. (It may not be there.)
pub(crate) fn package_entry(root: &Path, kind: EntryPointKind) -> PathBuf {
    let main = root.join("src").join("main.silt");
    let lib = root.join("src").join("lib.silt");
    match kind == EntryPointKind::AllowLib && !main.is_file() && lib.is_file() {
        true => lib,
        false => main,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A silt.toml that is not TOML is said by `edit_manifest` in the
    /// words loading the manifest says it in (`text::toml_reason`), not
    /// in the parser's own (FAILS on the base: "silt.toml is not TOML:
    /// invalid string ...").
    #[test]
    fn a_manifest_that_is_not_toml_is_said_as_loading_says_it() {
        let root = std::env::temp_dir().join(format!("silt_edit_manifest_{}", process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("silt.toml");
        let text = "[package]\nname = \"app\"\nversion = \n";
        std::fs::write(&path, text).unwrap();
        let loaded = Manifest::load(&path, &mut SourceMap::new()).err().unwrap();
        let edited = edit_manifest::<String>(&root, ("add", false), |_| Ok(()), |_| String::new());
        std::fs::remove_dir_all(&root).unwrap();
        let shown = crate::source::shown_path(&path);
        let reason = (loaded.message.strip_prefix("invalid manifest: ")).unwrap();
        assert_eq!(reason, "a value is missing at the end of the line");
        assert_eq!(edited, Err(format!("invalid manifest {shown}: {reason}")));
    }

    /// The lines around a change keep their endings, a line of the change
    /// ends as the first line does, and a last line read without an ending
    /// gets one when a line is put after it.
    #[test]
    fn an_edit_keeps_the_line_endings_of_the_other_lines() {
        let keep = super::keep_line_endings;
        assert_eq!(keep("a\r\nb\nc\r\n", "a\nb\nx\nc\n"), "a\r\nb\nx\r\nc\r\n");
        assert_eq!(keep("a\nb\r\nc\r\n", "a\nc\n"), "a\nc\r\n");
        assert_eq!(keep("a\r\nb", "a\nb\nx\n"), "a\r\nb\r\nx\r\n");
        assert_eq!(keep("a\nb", "a\nb"), "a\nb");
        assert_eq!(keep("", "x\n"), "x\n");
    }
}
