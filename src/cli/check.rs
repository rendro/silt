//! `silt check [--format json] [--deny-warnings] <file>...` — analyse
//! and compile programs without executing them, reporting diagnostics.
//! `-` reads the program from stdin.

use std::collections::HashSet;
use std::path::Path;
use std::process;

use crate::diagnostic::{Diagnostic, SourceView, render_human};
use crate::session::{Entry, LockPolicy, Session};

use crate::cli::help::usage;
use crate::cli::package::{EntryPointKind, resolve_package_entry_point_in};
use crate::cli::paths::{
    Below, CanonicalFiles, FILE_OR_DIRECTORY, PathArg, ProgramFiles, STDIN_NAME, but_for_packages,
    find_silt_files, open_entry, open_stdin, package_test_files, packages_with_silt_files,
    path_arg, refuse_empty_walk, refuse_path, unicode_path,
};

/// Output format for `silt check` — human-readable by default, or
/// machine-readable JSON when `--format json` is passed.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum OutputFormat {
    Human,
    Json,
}

/// Dispatch `silt check [--format json] [--deny-warnings] <file>...`.
pub(crate) fn dispatch(args: &[String]) {
    let (files, format, deny_warnings, watch) = arguments(args);
    if let Some(at) = watch {
        return crate::cli::watch::watch("check", args, at, files);
    }
    if format == OutputFormat::Json {
        crate::cli::package::print_manifest_errors_as_json();
    }
    // The command as given, without its paths.
    let mut line = "silt check".to_string();
    if format == OutputFormat::Json {
        line += " --format json";
    }
    if deny_warnings {
        line += " --deny-warnings";
    }
    let programs: Vec<PackageFiles> = match files.is_empty() {
        false => programs_of(&files, &line),
        true => match package_files() {
            Ok(Some(files)) => vec![files],
            Ok(None) => refuse_no_path(&line),
            Err(()) => process::exit(1),
        },
    };
    check_files(&programs, format, deny_warnings);
}

/// The paths, the output format, `--deny-warnings` and the place of
/// `--watch` of `silt check <args>` (`args[0]` is the binary, `args[1]` the command). A usage
/// error (an unknown flag, `-` with another file) ends the process with
/// 1, before anything is read: also before `silt check --watch`
/// watches.
pub(crate) fn arguments(args: &[String]) -> (Vec<String>, OutputFormat, bool, Option<usize>) {
    let mut files: Vec<String> = Vec::new();
    let mut format: Option<String> = None;
    let mut deny_warnings = false;
    let mut watch = None;
    let mut i = 2;
    while i < args.len() {
        if crate::cli::watch_flag("check", args, &mut i, &mut watch) {
            continue;
        }
        if args[i] == "--" {
            // `silt check` runs no program, so it takes no program
            // arguments: `--` is an argument too many.
            crate::cli::usage_error("check", "unexpected extra argument '--'");
        } else if crate::cli::value_flag("check", args, &mut i, ("--format", "'json'"), &mut format)
        {
            // JSON is the one format besides the default.
            if format.as_deref() != Some("json") {
                eprintln!("error: silt check: --format requires 'json'");
                process::exit(1);
            }
        } else if args[i] == "--deny-warnings" {
            if deny_warnings {
                crate::cli::once_only("check", "--deny-warnings");
            }
            deny_warnings = true;
            i += 1;
        } else if args[i] == "--help" || args[i] == "-h" {
            println!("Usage: {}", usage("check"));
            println!();
            println!("Options:");
            println!("  --format json       Emit diagnostics as JSON");
            println!("  --deny-warnings     Exit with 1 when there is a warning");
            println!("  --watch, -w         Re-run on file changes");
            println!();
            println!("Each file is checked as a program of its own; '-' reads the");
            println!("program from stdin. A package's directory is checked as a package:");
            println!("every module of it, its test files, and each other .silt file under");
            println!("src/ as a program of its own. Another directory stands for the .silt");
            println!("files under it. With no path, inside a silt package, the package is");
            println!("checked.");
            process::exit(0);
        } else if args[i] == "-" {
            files.push(args[i].clone());
            i += 1;
        } else if args[i].starts_with('-') {
            // Unknown flag — don't silently treat as a filename.
            let near: (&[&str], &str) = (&["--formats", "-format", "-f"], "--format");
            crate::cli::usage_error("check", &crate::cli::unknown_flag(&args[i], &[near]));
        } else {
            files.push(args[i].clone());
            i += 1;
        }
    }
    // Stdin is read once, and is the program: no file goes with it.
    if files.len() > 1 && files.iter().any(|f| f == "-") {
        let message = "'-' reads the program from stdin, and takes no other file";
        crate::cli::usage_error("check", message);
    }
    let format = match format {
        Some(_) => OutputFormat::Json,
        None => OutputFormat::Human,
    };
    (files, format, deny_warnings, watch)
}

/// The programs `silt check <paths>` checks: a file as a program of its
/// own, the package of a package's directory, and each `.silt` file
/// under another directory (as `silt fmt` finds them) as a program of
/// its own. A path that names one of them again is left out; a path that
/// is none of them is a usage error (exit 1).
/// The usage error of `silt check` given no path outside a package
/// (`line`: the command as given, which has no path): where packages
/// below the working directory hold `.silt` files, it ends in the
/// command that checks them (`paths::but_for_packages`). The usage
/// follows. Exit 1.
pub(crate) fn refuse_no_path(line: &str) -> ! {
    let packages = packages_with_silt_files(Path::new("."));
    eprintln!(
        "error: silt check: no file given, and no silt.toml found in this directory or any \
         parent{}",
        but_for_packages(&packages, line, Below::Packages)
    );
    eprintln!("Usage: {}", usage("check"));
    process::exit(1);
}

/// `line` is the command as given, without its paths.
fn programs_of(paths: &[String], line: &str) -> Vec<PackageFiles> {
    let file = |entry: String| PackageFiles {
        entry,
        modules: Vec::new(),
        tests: Vec::new(),
    };
    let mut programs = Vec::new();
    for arg in paths {
        if arg == "-" {
            programs.push(file(arg.clone()));
            continue;
        }
        match path_arg(arg) {
            PathArg::File(path) => programs.push(file(path)),
            PathArg::Package(dir) => match package_files_in(Path::new(&dir)) {
                Ok(Some(files)) => programs.push(files),
                Ok(None) => {}
                Err(()) => process::exit(1),
            },
            PathArg::Dir(dir) => {
                let found = find_silt_files(Path::new(&dir));
                if found.is_empty() {
                    refuse_empty_walk("check", line, Path::new(&dir), &dir);
                }
                // Each file named as an import of another names it,
                // relative to where the command was given, without a
                // leading `./` (`check .` finds `./b.silt`, which
                // main.silt's `import b` reads as `b.silt`): one written
                // form per file in one output.
                let written = |found: String| match Path::new(&found).strip_prefix(".") {
                    Ok(rest) if !rest.as_os_str().is_empty() => rest.to_string_lossy().into_owned(),
                    _ => found,
                };
                programs.extend(found.into_iter().map(written).map(file));
            }
            PathArg::NotSilt(path) => refuse_path("check", &path, FILE_OR_DIRECTORY),
        }
    }
    // One file given twice (two spellings of its path, a link and what
    // it leads to) is checked once, and so is one package.
    let mut seen = HashSet::new();
    programs.retain(|program| {
        let package = !program.modules.is_empty() || !program.tests.is_empty();
        program.entry == "-"
            || seen.insert((
                package,
                crate::source::canonical_path(Path::new(&program.entry)),
            ))
    });
    programs
}

/// The files of a program that `silt check` checks: a file named on the
/// command line, or a package.
pub(crate) struct PackageFiles {
    /// `src/main.silt`, or `src/lib.silt` in a library; the file named,
    /// or `-` for stdin.
    pub(crate) entry: String,
    /// Every other `.silt` file of `src/` and `tests/` but for the test
    /// files, imported or not: the modules (the files directly in
    /// `src/`), then the files in the sub-directories of `src/` and
    /// under `tests/`, which are no modules and are each checked as a
    /// program of their own, as `silt check src tests` does.
    pub(crate) modules: Vec<String>,
    /// The test files of the package.
    pub(crate) tests: Vec<String>,
}

/// The files of the package of the working directory, so that one
/// command sees every error and warning of the package. `Ok(None)`
/// outside a package; `Err` when the package has no entry file (said).
/// A library (`src/lib.silt` with no `src/main.silt`) is checked too:
/// that is the shape of a dependency.
pub(crate) fn package_files() -> Result<Option<PackageFiles>, ()> {
    package_files_in(&std::env::current_dir().unwrap_or_else(|_| ".".into()))
}

/// [`package_files`] for the package that the directory `dir` is in.
pub(crate) fn package_files_in(dir: &Path) -> Result<Option<PackageFiles>, ()> {
    let entry = resolve_package_entry_point_in(dir, EntryPointKind::AllowLib)?;
    Ok(entry.map(|entry| files_of_package(&entry)))
}

/// The files `silt check` checks of the package whose entry file is
/// `entry` (`<root>/src/main.silt` or `lib.silt`).
pub(crate) fn files_of_package(entry: &Path) -> PackageFiles {
    let root = entry
        .parent()
        .and_then(Path::parent)
        .unwrap_or(Path::new("."));
    let tests = package_test_files(root);
    PackageFiles {
        entry: entry.to_string_lossy().into_owned(),
        modules: package_modules(root, entry, &tests),
        tests,
    }
}

/// The files a session has read, by their canonical paths. The session
/// only adds files, so each one is made canonical once, when it is first
/// seen: asking about every module of a large package costs one call per
/// file, not one per pair of a module and a file read.
#[derive(Default)]
struct Loaded {
    /// How many of the session's files are in `paths`.
    seen: usize,
    paths: HashSet<std::path::PathBuf>,
}

impl Loaded {
    /// Whether the session has read the file at `path` (as an import of
    /// a file checked before).
    fn has(&mut self, session: &Session, path: &Path) -> bool {
        let names = session.sources().files().map(|file| &file.path);
        self.has_in(names, path, &mut crate::source::canonical_path)
    }

    /// [`Loaded::has`] of the session whose files are named `names`, in
    /// the order read, with `canonical` making a path canonical.
    fn has_in<'a>(
        &mut self,
        names: impl Iterator<Item = &'a crate::source::SourceName>,
        path: &Path,
        canonical: &mut impl FnMut(&Path) -> std::path::PathBuf,
    ) -> bool {
        for name in names.skip(self.seen) {
            self.seen += 1;
            if let crate::source::SourceName::Path(p) = name {
                self.paths.insert(canonical(p));
            }
        }
        self.paths.contains(&canonical(path))
    }
}

/// The files of `src/` and `tests/` of the package at `root` that the
/// package check checks besides its entry file `entry` and its test
/// files `tests` (checked as tests): every `.silt` file directly in
/// `src/` (a module), every `.silt` file in a sub-directory of `src/`
/// and every one under `tests/` (not those of a package kept inside),
/// sorted by path as `silt check src tests` sorts them. Such a file is
/// no module, and no import reaches it (an import looks only in `src/`):
/// it is checked as a program of its own, its imports the package's
/// modules.
fn package_modules(root: &Path, entry: &Path, tests: &[String]) -> Vec<String> {
    let src = root.join("src");
    let Ok(dir) = std::fs::read_dir(&src) else {
        return Vec::new();
    };
    let mut files: Vec<String> = dir
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| crate::file_discovery::is_silt_file(p) && p.is_file())
        .map(unicode_path)
        .collect();
    let below = find_silt_files(&src).into_iter().filter(|file| {
        let path = Path::new(file);
        path.parent().is_some_and(|dir| dir != src)
    });
    files.extend(below);
    let tests_dir = root.join("tests");
    if tests_dir.is_dir() {
        files.extend(find_silt_files(&tests_dir));
    }
    files.sort_by(|a, b| Path::new(a).cmp(Path::new(b)));
    without_entry_and_tests(files, entry, tests, crate::source::canonical_path)
}

/// `files`, in their order, but for the entry file `entry` and the test
/// files `tests`, told apart by their canonical paths (`canonical`). Each
/// path is made canonical once: the entry and the tests into a set, then
/// one look-up for each file, so a package with many files and many tests
/// costs one call per file, not one per pair of them.
fn without_entry_and_tests(
    files: Vec<String>,
    entry: &Path,
    tests: &[String],
    mut canonical: impl FnMut(&Path) -> std::path::PathBuf,
) -> Vec<String> {
    let mut apart: HashSet<std::path::PathBuf> = tests
        .iter()
        .map(|test| canonical(Path::new(test)))
        .collect();
    apart.insert(canonical(entry));
    files
        .into_iter()
        .filter(|file| !apart.contains(&canonical(Path::new(file))))
        .collect()
}

/// What checking a program found.
pub(crate) struct Checked {
    /// The session it was checked in: its sources name the files.
    pub(crate) session: Session,
    /// The files that could not be read, each with why.
    pub(crate) unreadable: Vec<(String, std::io::Error)>,
    /// What was found, each diagnostic once, in the one order of every
    /// door (`diagnostic::in_print_order`), whichever file was checked
    /// first.
    pub(crate) diagnostics: Vec<Diagnostic>,
}

impl Checked {
    /// Whether a file could not be read or an error was found.
    pub(crate) fn failed(&self) -> bool {
        !self.unreadable.is_empty() || self.diagnostics.iter().any(Diagnostic::is_error)
    }
}

/// Check the entry file `path` (stdin for `-`), the test files `tests`
/// and the modules `modules` of its package in one session. A module
/// that the entry or a test imports is checked there, as an import (its
/// errors show where it is imported); only the others are opened as files
/// of their own. What is found is in the one order of every door
/// (`diagnostic::in_print_order`), the entry and the tests among the
/// other files, for both callers (`silt check`, the package check of
/// `silt test`). `Err` when the entry file cannot be read.
pub(crate) fn check_package(
    path: &str,
    modules: &[String],
    tests: &[String],
) -> std::io::Result<Checked> {
    // `silt check` checks each file as a module: the session's analysis
    // and the compile step, as the language server does. A module needs
    // no `main`; `silt run` asks for one. A `main` the file binds must be
    // able to start, and so must its test functions in a test file.
    let (mut session, file) = match path {
        "-" => open_stdin(LockPolicy::Update)?,
        path => open_entry(path, LockPolicy::Update)?,
    };
    let mut unreadable = Vec::new();
    // Each once, in the order found (a set beside the list: a program
    // can have many thousands of warnings).
    let mut diagnostics: Vec<Diagnostic> = Vec::new();
    let mut seen: HashSet<Diagnostic> = HashSet::new();
    let mut check = |session: &mut Session, file| {
        let compiled = session.compile(file, Entry::Module);
        for d in session.door_diagnostics(file, &compiled) {
            if seen.insert(d.clone()) {
                diagnostics.push(d);
            }
        }
    };
    check(&mut session, file);
    for test in tests {
        match session.open(Path::new(test)) {
            Ok(file) => check(&mut session, file),
            Err(e) => unreadable.push((test.clone(), e)),
        }
    }
    let mut loaded = Loaded::default();
    for module in modules {
        if loaded.has(&session, Path::new(module)) {
            continue;
        }
        match session.open(Path::new(module)) {
            Ok(file) => check(&mut session, file),
            Err(e) => unreadable.push((module.clone(), e)),
        }
    }
    crate::diagnostic::in_print_order(session.sources(), &mut diagnostics);
    Ok(Checked {
        session,
        unreadable,
        diagnostics,
    })
}

/// Check each of `programs`, as a program of its own, and report what
/// was found: each diagnostic once, also where two programs import one
/// module; under `--format json` all of it as one JSON array. All of it
/// in the one order of every door (`diagnostic::PrintKey`: by the
/// canonical path of the file, whichever program found what and however
/// the file is spelled, `./b.silt` or `b.silt`), each file's by line.
fn check_files(programs: &[PackageFiles], format: OutputFormat, deny_warnings: bool) {
    let mut failed = false;
    let mut warnings = 0;
    // Each diagnostic as it is shown, with its place in the one order
    // of every door (`diagnostic::PrintKey`).
    let mut found: Vec<(crate::diagnostic::PrintKey, Shown)> = Vec::new();
    let mut json_unreadable: Vec<serde_json::Value> = Vec::new();
    // What was shown, each by its problem ([`ProblemKey`]), the file
    // named by its canonical path: a file reached by two spellings of
    // its path (in two programs) is one file, and a module that one
    // program imports and another checks as its own shows its errors
    // once.
    let mut shown: HashSet<ProblemKey> = HashSet::new();
    // The files of silt code checked, by their canonical paths: a module
    // that two programs import is one.
    let mut modules: HashSet<std::path::PathBuf> = HashSet::new();
    for program in programs {
        let path = match program.entry.as_str() {
            "-" => STDIN_NAME,
            path => path,
        };
        let checked = check_package(&program.entry, &program.modules, &program.tests);
        let checked = match checked {
            Ok(checked) => checked,
            Err(e) => {
                failed = true;
                let unreadable = [(path.to_string(), e)];
                match format {
                    OutputFormat::Json => json_unreadable.extend(json_errors(
                        &crate::source::SourceMap::new(),
                        &unreadable,
                        &[],
                    )),
                    OutputFormat::Human => report_unreadable(&unreadable),
                }
                continue;
            }
        };
        failed |= checked.failed();
        for file in checked.session.sources().files() {
            if let crate::source::SourceName::Path(p) | crate::source::SourceName::Overlay(p) =
                &file.path
            {
                modules.insert(crate::source::canonical_path(p));
            }
        }
        let files = ProgramFiles::new(path, checked.session.sources());
        // (One program's diagnostics are each once already: what two
        // programs both found is told apart by its problem. A single
        // program does not pay for that.)
        let canonical = CanonicalFiles(checked.session.sources());
        let diagnostics: Vec<Diagnostic> = (checked.diagnostics.iter())
            .filter(|d| programs.len() == 1 || shown.insert(problem_key(&canonical, d)))
            .cloned()
            .collect();
        warnings += diagnostics.iter().filter(|d| d.is_warning()).count();
        let mut order = crate::diagnostic::PrintOrder::new(checked.session.sources());
        let mut file_of = |d: &Diagnostic| order.key(d);
        match format {
            OutputFormat::Json => {
                json_unreadable.extend(json_errors(&files, &checked.unreadable, &[]));
                found.extend(diagnostics.iter().map(|d| {
                    let entry = crate::diagnostic::render_json(&files, d);
                    (file_of(d), Shown::Json(entry))
                }));
            }
            OutputFormat::Human => {
                report_unreadable(&checked.unreadable);
                found.extend(diagnostics.iter().map(|d| {
                    let text = render_human(&files, d);
                    (file_of(d), Shown::Human(text))
                }));
            }
        }
    }
    // (A stable sort: what two programs found at one place keeps its
    // order of finding.)
    found.sort_by(|a, b| a.0.cmp(&b.0));
    let mut json = json_unreadable;
    let any_shown = !found.is_empty();
    for (i, (_, shown)) in found.into_iter().enumerate() {
        match shown {
            Shown::Json(entry) => json.push(entry),
            // F14: diagnostics are separated by blank lines.
            Shown::Human(text) => {
                if i > 0 {
                    eprintln!();
                }
                eprintln!("{text}");
            }
        }
    }
    if format == OutputFormat::Json {
        match serde_json::to_string(&json) {
            Ok(json) => println!("{json}"),
            Err(e) => {
                eprintln!("internal error: failed to serialize diagnostics: {e}");
                process::exit(1);
            }
        }
    }

    if failed {
        process::exit(1);
    }
    if deny_warnings && warnings > 0 {
        let noun = if warnings == 1 { "warning" } else { "warnings" };
        eprintln!("error: silt check: {warnings} {noun}, denied by --deny-warnings");
        process::exit(1);
    }
    // Found nothing wrong: one line says so, and what was checked, so
    // that a check of nothing is not taken for a check that passed.
    // (JSON output is the array alone.)
    if format == OutputFormat::Human {
        // (Apart from the warnings above, as they are from each other.)
        if any_shown {
            eprintln!();
        }
        let n = modules.len();
        let noun = if n == 1 { "module" } else { "modules" };
        eprintln!("checked {n} {noun}: no errors");
    }
}

/// What tells two programs' diagnostics apart in `check_files`: the
/// file, by its canonical path, the place, the code and the message.
/// The labels are not part of it: a module's parse error found as an
/// import of one program carries "module 'm' is imported here", and is
/// the same problem as the one found when the module is checked as a
/// program of its own (`silt check .` in a directory of both). The
/// first found is shown.
type ProblemKey = (Option<String>, u32, u32, crate::diagnostic::Code, String);

fn problem_key(files: &CanonicalFiles<'_>, d: &Diagnostic) -> ProblemKey {
    let file = files.locate(d.span).map(|located| located.file);
    (file, d.span.start, d.span.end, d.code, d.message.clone())
}

/// A diagnostic of `check_files` as it is shown.
enum Shown {
    Human(String),
    Json(serde_json::Value),
}

/// The files that could not be read, each with why: `error reading
/// <file>: <why>` lines.
fn report_unreadable(unreadable: &[(String, std::io::Error)]) {
    for (path, e) in unreadable {
        eprintln!(
            "error reading {}: {}",
            crate::source::shown_path(path),
            crate::diagnostic::io_error_text(e)
        );
    }
}

/// A file that could not be read as an entry of the JSON array: the
/// fields of a diagnostic (`diagnostic::render_json`), with the file as
/// its place, at its line 1, column 1 (it has no position in it).
fn unreadable_json(path: &str, e: &std::io::Error) -> serde_json::Value {
    serde_json::json!({
        "code": crate::diagnostic::Code::ModuleNotFound.id(),
        "col": 1,
        "end_col": 1,
        "end_line": 1,
        "file": path,
        "help": [],
        "kind": "compile",
        "labels": [],
        "line": 1,
        "message": format!("error reading {path}: {}", crate::diagnostic::io_error_text(e)),
        "notes": [],
        "severity": "error",
    })
}

/// The files that could not be read, then `errors`, as entries of the
/// JSON array (see `diagnostic::render_json`). Nothing in it is colored:
/// the renderer writes no escape sequences.
fn json_errors(
    files: &dyn SourceView,
    unreadable: &[(String, std::io::Error)],
    errors: &[Diagnostic],
) -> Vec<serde_json::Value> {
    unreadable
        .iter()
        .map(|(path, e)| unreadable_json(path, e))
        .chain(
            errors
                .iter()
                .map(|d| crate::diagnostic::render_json(files, d)),
        )
        .collect()
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use crate::source::SourceName;

    use super::{Loaded, without_entry_and_tests};

    /// The files a session has read are made canonical once each, as
    /// the session reads them: asking about 400 modules of a session
    /// that grows to 800 files makes 800 + 400 calls, not one per pair.
    #[test]
    fn a_file_read_is_made_canonical_once() {
        let mut names: Vec<SourceName> = Vec::new();
        let mut loaded = Loaded::default();
        let mut calls = 0;
        let mut canonical = |path: &Path| {
            calls += 1;
            path.to_path_buf()
        };
        let mut found = 0;
        for n in 0..400 {
            // Each module checked reads it and one import of its own.
            names.push(SourceName::Path(PathBuf::from(format!("src/d/i{n}.silt"))));
            let module = PathBuf::from(format!("src/d/m{n}.silt"));
            found += usize::from(loaded.has_in(names.iter(), &module, &mut canonical));
            names.push(SourceName::Path(module));
            let import = PathBuf::from(format!("src/d/i{n}.silt"));
            found += usize::from(loaded.has_in(names.iter(), &import, &mut canonical));
        }
        assert_eq!(
            found, 400,
            "each import is found, no module before it is read"
        );
        assert_eq!(calls, 800 + 800, "one call per file read and per question");
    }

    /// The entry and the test files are left out, the rest keep their
    /// order, and each path is made canonical once: as many calls as
    /// paths, however many files and tests there are (the walk was
    /// once one call per pair of a file and a test).
    #[test]
    fn each_path_is_made_canonical_once() {
        let files: Vec<String> = (0..400)
            .map(|n| format!("src/d{}/f{n}.silt", n % 20))
            .chain((0..400).map(|n| format!("src/d{}/f{n}_test.silt", n % 20)))
            .chain(["src/main.silt".to_string()])
            .collect();
        let tests: Vec<String> = (0..400)
            .map(|n| format!("./src/d{}/f{n}_test.silt", n % 20))
            .collect();
        let mut calls = 0;
        // (The canonical path of `./x` is `x` here.)
        let canonical = |path: &Path| {
            calls += 1;
            PathBuf::from(path.to_string_lossy().trim_start_matches("./"))
        };
        let kept = without_entry_and_tests(files, Path::new("./src/main.silt"), &tests, canonical);
        let expected: Vec<String> = (0..400)
            .map(|n| format!("src/d{}/f{n}.silt", n % 20))
            .collect();
        assert_eq!(kept, expected);
        assert_eq!(
            calls,
            801 + 400 + 1,
            "one call per file, test file and the entry"
        );
    }
}
