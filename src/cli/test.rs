//! `silt test [--filter <pat>] [<path>...]` — discover, compile, and run
//! `test_*` functions.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::process;
use std::sync::Mutex;
use std::time::Instant;

use crate::diagnostic::{Diagnostic, render_human};
use crate::session::{Entry, EntryPoint, LockPolicy, TestKind, selected_tests};
use crate::source::SourceMap;
use crate::vm::{Exit, Vm};

use crate::cli::help::test_usage_banner;
use crate::cli::paths::{
    FILE_OR_DIRECTORY, HeldProgramFiles, PathArg, ProgramFiles, door_diagnostics, open_entry,
    package_test_files, path_arg, refuse_path,
};
use crate::cli::run::render_runtime_error;

/// Dispatch `silt test [--filter <pat>] [<path>...]`.
pub(crate) fn dispatch(args: &[String]) {
    let (paths, filter) = arguments(args);
    crate::cli::refuse_bad_settings("test");
    run_tests(&paths, filter);
}

/// The paths and the `--filter` of `silt test <args>` (`args[0]` is the
/// binary, `args[1]` the command). A usage error (an unknown flag, a
/// `--`) ends the process with 1, before anything is read: also before
/// `silt test --watch` watches.
pub(crate) fn arguments(args: &[String]) -> (Vec<String>, Option<String>) {
    let mut paths: Vec<String> = Vec::new();
    let mut filter: Option<String> = None;
    let mut i = 2;
    while i < args.len() {
        if (args[i] == "--filter" || args[i].starts_with("--filter=")) && filter.is_some() {
            crate::cli::once_only("test", "--filter");
        }
        if args[i] == "--filter" {
            // An empty pattern (`--filter ""`) is refused as `--filter=`
            // is: it would select every test.
            if i + 1 < args.len() && !args[i + 1].is_empty() {
                filter = Some(args[i + 1].clone());
                i += 2;
            } else {
                eprintln!("error: silt test: --filter requires a pattern");
                process::exit(1);
            }
        } else if let Some(value) = args[i].strip_prefix("--filter=") {
            // GNU-style `--filter=pat` form, to match `silt add --path=...`
            // and every other subcommand that accepts an `=`-joined value.
            // An empty value (`--filter=`) is a usage error — treat it
            // the same as `--filter` with no following argument.
            if value.is_empty() {
                eprintln!("error: silt test: --filter requires a pattern");
                process::exit(1);
            }
            filter = Some(value.to_string());
            i += 1;
        } else if args[i] == "--" {
            // The tests are functions of the files, called with no
            // arguments: nothing could read what would follow.
            eprintln!(
                "error: silt test: takes no program arguments: '--' passes arguments to a program run by 'silt run'"
            );
            eprintln!("Run 'silt test --help' for usage.");
            process::exit(1);
        } else if args[i] == "--help" || args[i] == "-h" {
            println!("Usage: {}", test_usage_banner());
            println!();
            println!("Options:");
            println!("  --filter <pat>      Only run tests whose name contains <pat>");
            println!("  --watch, -w         Re-run on file changes");
            println!();
            println!("Auto-discovery: when no path is given, recursively runs tests");
            println!("from files matching *_test.silt; a directory given is searched");
            println!("the same way. A file given is run whatever its name. Several");
            println!("paths run the tests of each, with one summary. In a package");
            println!("(also when a path given is in one), it first checks the package");
            println!("as 'silt check' does, and runs no test when the package has an");
            println!("error.");
            process::exit(0);
        } else if args[i].starts_with('-') {
            // Unknown flag — don't silently treat as a filename.
            let suggestion = match args[i].as_str() {
                "--filters" | "-filter" | "-f" => " (did you mean --filter?)",
                "--h" | "-help" => " (did you mean --help?)",
                _ => "",
            };
            eprintln!(
                "error: silt test: unknown flag '{}'{}",
                crate::git::escape_for_display(&args[i]),
                suggestion
            );
            eprintln!("Run 'silt test --help' for usage.");
            process::exit(1);
        } else {
            paths.push(args[i].clone());
            i += 1;
        }
    }
    (paths, filter)
}

/// Print what the session found in `path` (`diagnostics`) and was not
/// shown for an earlier file (`new`), in the order and the form `silt
/// check` prints it, warnings included, with the file named `shown`.
/// `compiled` says whether the file compiled. Returns `true` when the
/// file failed to compile; a line that says so is printed last.
fn report_diagnostics(
    path: &str,
    shown: &str,
    sources: &SourceMap,
    (diagnostics, new): (&[Diagnostic], &[Diagnostic]),
    compiled: bool,
) -> bool {
    let path = crate::source::shown_path(path);
    // (Rendering a diagnostic runs no code of a program.)
    crate::scheduler::report(|| {
        crate::diagnostic::eprint_all(&ProgramFiles::new(shown, sources), new)
    });
    if compiled && !diagnostics.iter().any(Diagnostic::is_error) {
        return false;
    }
    let mut kinds: Vec<&str> = Vec::new();
    for diagnostic in diagnostics.iter().filter(|d| d.is_error()) {
        let kind = diagnostic.phase().word();
        if !kinds.contains(&kind) {
            kinds.push(kind);
        }
    }
    if kinds.is_empty() {
        say(&format!("{path}: failed to compile — errors (see above)\n"));
        return true;
    }
    let kinds: Vec<String> = kinds.iter().map(|kind| format!("{kind} errors")).collect();
    say(&format!(
        "{path}: failed to compile — {} (see above)\n",
        kinds.join(" and ")
    ));
    true
}

/// A `silt test` in a package checks the package first as `silt check`
/// does (its manifest, its lock, every module of `src/` and each other
/// `.silt` file under `src/` and `tests/`; the test files are checked as
/// they are run): a package that does not check
/// fails the run before a test runs, also where no test file imports
/// what is broken. The package is the one the directory `dir` is in:
/// the working directory's, or that of the path given. Its errors are
/// shown; its warnings are left to `silt check`. Outside a package there
/// is nothing to check.
fn check_package_first(dir: &Path) {
    let files = match crate::cli::check::package_files_in(dir) {
        Ok(Some(files)) => files,
        Ok(None) => return,
        Err(()) => process::exit(1),
    };
    let checked = match crate::cli::check::check_package(&files.entry, &files.modules, &[]) {
        Ok(checked) => checked,
        Err(e) => {
            eprintln!(
                "error reading {}: {}",
                files.entry,
                crate::diagnostic::io_error_text(&e)
            );
            process::exit(1);
        }
    };
    if !checked.failed() {
        return;
    }
    let errors: Vec<Diagnostic> = (checked.diagnostics.iter())
        .filter(|d| d.is_error())
        .cloned()
        .collect();
    for (path, e) in &checked.unreadable {
        eprintln!(
            "error reading {}: {}",
            crate::source::shown_path(path),
            crate::diagnostic::io_error_text(e)
        );
    }
    let files = ProgramFiles::new(&files.entry, checked.session.sources());
    crate::diagnostic::eprint_all(&files, &errors);
    // By its name, where its silt.toml gives one: the paths given can be
    // in several packages.
    let name = crate::manifest::Manifest::find(dir)
        .and_then(|root| {
            crate::manifest::Manifest::load(&root.join("silt.toml"), &mut SourceMap::new()).ok()
        })
        .map(|manifest| {
            let name = crate::intern::resolve(manifest.package.name);
            format!(" `{}`", crate::git::escape_for_display(&name))
        })
        .unwrap_or_default();
    eprintln!("error: silt test: the package{name} has errors (see above), so no test was run");
    process::exit(1);
}

/// What `silt test` says when it found no test file in the directories
/// it walked (`walked`): where packages below them that the walk left to
/// themselves have test files, it names them and the command that tests
/// them; where a name cannot be pasted in a command line
/// (`source::pasteable`), it says what to do in words.
fn no_test_files(walked: &[String]) -> String {
    let mut packages: Vec<String> = Vec::new();
    for dir in walked {
        let found = crate::cli::paths::packages_below(Path::new(dir), &|package| {
            !package_test_files(package).is_empty()
        });
        for package in found {
            if !packages.contains(&package) {
                packages.push(package);
            }
        }
    }
    // (Each is named as `source::shown_path` shows it.)
    let pasteable = packages
        .iter()
        .all(|package| crate::source::pasteable(package));
    match (packages.as_slice(), pasteable) {
        ([], _) => "no test files found".to_string(),
        ([one], true) => format!(
            "no test files found, but for those of the package in {one}: run `silt test {one}`"
        ),
        ([one], false) => format!(
            "no test files found, but for those of the package in {one}: name its directory to \
             test it"
        ),
        ([init @ .., last], true) => format!(
            "no test files found, but for those of the packages in {} and {last}: run \
             `silt test {}`",
            init.join(", "),
            packages.join(" ")
        ),
        ([init @ .., last], false) => format!(
            "no test files found, but for those of the packages in {} and {last}: name their \
             directories to test them",
            init.join(", ")
        ),
    }
}

fn run_tests(given: &[String], filter: Option<String>) {
    // A stop signal (Ctrl-C, SIGTERM) that no test's program waits for
    // ends the run with the test it stopped in named.
    crate::builtins::process::when_untaken(stopped);
    // Each path given is what the commands that take one make of it
    // (`paths::path_arg`); one that is none of them, or names nothing
    // (a misspelled file or directory), is refused before anything runs.
    let args: Vec<PathArg> = given.iter().map(|arg| path_arg(arg)).collect();
    for arg in &args {
        match arg {
            PathArg::NotSilt(f) => refuse_path("test", f, FILE_OR_DIRECTORY),
            PathArg::File(f) => {
                if let Err(e) = std::fs::metadata(f) {
                    eprintln!(
                        "error reading {}: {}",
                        crate::source::shown_path(f),
                        crate::diagnostic::io_error_text(&e)
                    );
                    process::exit(1);
                }
            }
            PathArg::Package(_) | PathArg::Dir(_) => {}
        }
    }
    // The package each path is in (or the working directory is in) is
    // checked first, once however many paths are in it.
    let package_of = |dir: &Path| {
        crate::manifest::Manifest::find(dir).map(|root| crate::source::canonical_path(&root))
    };
    let mut checked = HashSet::new();
    let mut check_first = |dir: &Path| {
        if checked.insert(package_of(dir)) {
            check_package_first(dir);
        }
    };
    let mut paths: Vec<String> = Vec::new();
    // The directories walked for test files: where none is found, the
    // packages below them that the walk left to themselves are named.
    let mut walked: Vec<String> = Vec::new();
    for arg in args {
        match arg {
            // silt test dir/ — find all test files in directory recursively
            PathArg::Package(dir) | PathArg::Dir(dir) => {
                check_first(Path::new(&dir));
                paths.extend(package_test_files(Path::new(&dir)));
                walked.push(dir);
            }
            // silt test file.silt — single file
            PathArg::File(f) => {
                let dir = Path::new(&f).parent().filter(|d| !d.as_os_str().is_empty());
                let dir = dir.unwrap_or(Path::new("."));
                // A file reached through a link (to the file, or to a
                // directory on its way) is run in the package of the file
                // it leads to (`open_entry`), so that package is checked.
                // Where the path as given finds the same package, it is
                // looked for from there, so that its files are shown as
                // given.
                let real = crate::source::canonical_path(Path::new(&f));
                match real.parent() {
                    Some(real) if package_of(dir) != package_of(real) => check_first(real),
                    _ => check_first(dir),
                }
                paths.push(f);
            }
            PathArg::NotSilt(_) => unreachable!("refused above"),
        }
    }
    // silt test — find all test files in current directory recursively
    if given.is_empty() {
        check_first(Path::new("."));
        paths = package_test_files(Path::new("."));
        walked.push(".".to_string());
    }
    // A file given twice (two spellings of its path, a link and what it
    // leads to, a file and a directory it is in) is run once.
    let mut seen = HashSet::new();
    paths.retain(|path| seen.insert(crate::source::canonical_path(Path::new(path))));

    if paths.is_empty() {
        // A filter that selects nothing fails the run, also where there
        // is nothing to select from.
        if let Some(filter) = &filter {
            let filter = crate::git::escape_for_display(filter);
            say(&format!("no test matches --filter '{filter}'\n"));
            crate::scheduler::exit_with_status(1);
        }
        // So does finding no test file: a run that ran no test tested
        // nothing.
        say(&format!("{}\n", no_test_files(&walked)));
        crate::scheduler::exit_with_status(1);
    }

    // Files that `--filter` did not rule out. Without a filter, all of them.
    let mut files_considered: usize = 0;
    let mut total = 0;
    let mut skipped = 0;
    let mut counts = Counts::default();
    let mut owners = TaskOwners::default();
    // The diagnostics shown so far, as rendered: the errors and the
    // warnings of a module that several test files import are shown
    // once.
    let mut shown_before: HashSet<String> = HashSet::new();

    for path in &paths {
        // (Its result lines write the path by the display rule.)
        let written = crate::source::shown_path(path);
        // A file found in the working directory is named `./a_test.silt`
        // on its result lines; its diagnostics name it as every other
        // file of the program is named there, `a_test.silt`.
        let shown = match given.is_empty() {
            true => (path.strip_prefix("./"))
                .or_else(|| path.strip_prefix(".\\"))
                .unwrap_or(path),
            false => path.as_str(),
        };
        let (mut session, file) = match open_entry(shown, LockPolicy::Update) {
            Ok(opened) => opened,
            Err(e) => {
                // An unreadable file cannot be asked for its tests, so
                // `--filter` does not rule it out: the error is reported.
                files_considered += 1;
                say(&format!(
                    "{written}: failed to read — {}\n",
                    crate::diagnostic::io_error_text(&e)
                ));
                counts.file_errors.unreadable += 1;
                continue;
            }
        };

        // With a filter, a file without a test whose name it selects is
        // left alone: it is not analysed, and nothing is reported for it.
        // A file with a lex or parse error cannot be asked for its
        // tests (what was read of it need not hold them), so it is kept
        // and its error reported.
        let module = session.graph().module(session.module_of(file));
        if filter.is_some()
            && module.problems.is_empty()
            && let Some(ast) = &module.ast
            && selected_tests(ast, filter.as_deref()).next().is_none()
        {
            continue;
        }
        files_considered += 1;

        // The session analyses the file as `silt check` does, so a test
        // file gets the diagnostics `silt check` gives it: the type
        // errors of the modules it imports, the compiler's warnings, the
        // static checks against declared dependencies. It is compiled for
        // its tests: the declarations, without a call of `main`, and the
        // tests that the filter selects, in source order.
        let compiled = session.compile(
            file,
            Entry::Tests {
                filter: filter.clone(),
            },
        );
        let diagnostics = door_diagnostics(&mut session, file, &compiled);
        let files = ProgramFiles::new(shown, session.sources());
        let new: Vec<Diagnostic> = (diagnostics.iter())
            .filter(|d| shown_before.insert(render_human(&files, d)))
            .cloned()
            .collect();
        let failed_to_compile = report_diagnostics(
            path,
            shown,
            session.sources(),
            (&diagnostics, &new),
            compiled.is_ok(),
        );
        let program = match compiled {
            Ok(program) if !failed_to_compile => program,
            _ => {
                counts.file_errors.not_compiled += 1;
                continue;
            }
        };
        let EntryPoint::Tests(tests) = &program.entry else {
            unreachable!("a program compiled for its tests has tests as its entry point");
        };
        let sources = session.into_sources();
        // Tasks that the file's top-level code spawns are the file's.
        let file_index = owners.add_file(TestFile {
            path: path.clone(),
            shown: shown.to_string(),
            sources,
        });
        let setup_owner = owners.add_owner(file_index);

        let mut vm = Vm::new(crate::HostIo::process());
        // The failures that nothing read are taken from the VM and
        // charged to the test whose task (or stage) failed.
        vm.collect_unread_failures();
        // A `process.exit` fails the file's top-level code, or the test
        // it is in: the other files and tests run.
        vm.set_exit(Exit::FailsTestFile);
        vm.name_files(HeldProgramFiles::of(shown, &program));
        #[cfg(feature = "test-hooks")]
        crate::cli::run::panic_where_a_test_says(&vm);
        vm.set_task_owner(setup_owner);
        Progress::now(
            &counts,
            (total, skipped),
            Some(Running::TopLevel(written.clone())),
        );
        let setup = vm.run_program(&program);
        // The top-level code has ended when its tasks can do no more.
        // Those that wait then stay: a test may be what they wait for.
        if setup.is_ok() {
            vm.wait_until_idle();
        }
        Progress::now(&counts, (total, skipped), None);
        // (No report of the command's once a thread of a runtime has
        // panicked and is ending the process: everything it writes
        // from here on goes through `say`.)
        if let Err(e) = setup {
            // Frame and error-header paths follow the style of the path
            // the user typed, as under `silt run`. The header says what
            // the summary counts ("the top-level code of 1 file
            // failed").
            say(&format!(
                "{written}: the file's top-level code failed:\n{}\n",
                render_runtime_error(&e, shown, &owners.files[file_index].sources)
            ));
            counts.file_errors.setup += 1;
            continue;
        }
        // A failure of the file's top-level code that nothing read (a
        // stage it holds) fails the file.
        let setup_failures = owners.take_task_failures(&vm, setup_owner, &mut counts);
        if !setup_failures.is_empty() {
            owners.fail_file(setup_owner, setup_failures, &mut counts);
        }

        // Run each selected test function
        vm.set_exit(Exit::FailsTest);
        for test in tests {
            let name = &test.name;
            total += 1;
            if test.kind == TestKind::Skip {
                say(&format!("  SKIP {written}::{name}\n"));
                skipped += 1;
                continue;
            }
            // The tasks that this test spawns, and the tasks that those
            // spawn in turn, are the test's: their failures fail it.
            let owner = owners.add_owner(file_index);
            // The tasks of the file's top-level code are still there,
            // and may work for the test.
            vm.set_task_owner_within(owner, setup_owner);
            Progress::now(
                &counts,
                (total, skipped),
                Some(Running::Test(format!("{written}::{name}"))),
            );
            let started = Instant::now();
            let outcome = vm.call_test(test);
            // The test has ended when its tasks can do no more: one
            // that fails after the test function has returned fails
            // this test. Those that still wait are dropped. After an
            // error of the test function nothing is waited for: its
            // tasks are stopped where they are.
            match &outcome {
                Ok(()) => vm.settle(),
                // Raised, or returned as `Err`.
                Err(_) => vm.stop_tasks(),
            }
            // The failures of the test's tasks are reported under its
            // result line: the line and what stands under it are one
            // report.
            let task_failures = owners.take_task_failures(&vm, owner, &mut counts);
            let time = took(started.elapsed());
            let mut said = String::new();
            let test_failed = match outcome {
                // The test ran to its end.
                Ok(()) if task_failures.is_empty() => {
                    said += &format!("  PASS {written}::{name}{time}\n");
                    false
                }
                // The test ran to its end, but a task it spawned failed
                // and was neither joined nor cancelled.
                Ok(()) => {
                    said += &format!("  FAIL {written}::{name}{time}\n");
                    true
                }
                // Raised, or returned as `Err` (typically at a `?`; the
                // assertions after it never ran), at the test's name.
                Err(e) => {
                    said += &format!("  FAIL {written}::{name}{time}\n");
                    // The location is in the file the error's span
                    // names, mirroring `silt run`; the test file itself
                    // is named as typed.
                    // Indented under the FAIL header, with the call stack
                    // when the error crosses two or more meaningful
                    // frames, as under `silt run`.
                    said += &indented(&render_runtime_error(
                        &e,
                        shown,
                        &owners.files[file_index].sources,
                    ));
                    true
                }
            };
            for report in &task_failures {
                said += &indented(report);
            }
            say(&said);
            if test_failed {
                counts.failed += 1;
            } else {
                counts.passed += 1;
            }
            Progress::now(&counts, (total, skipped), None);
        }
        // The file's own tasks: one report for the file.
        owners.report_file(setup_owner, &mut counts);
    }

    // `--filter` ruled every file out: say so instead of printing a
    // summary of nothing. A filter that selects nothing is a mistake
    // (a typo in it would otherwise pass as a green run).
    if files_considered == 0 {
        let filter = crate::git::escape_for_display(filter.as_deref().unwrap_or_default());
        say(&format!("no test matches --filter '{filter}'\n"));
        crate::scheduler::exit_with_status(1);
    }

    let Counts {
        passed,
        failed,
        file_errors,
    } = counts;
    let mut said = summary(total, (passed, failed, skipped, 0), &file_errors, false);
    if total == 0 && !file_errors.any() {
        said +=
            "hint: test functions must be named 'fn test_*'; test files end with '_test.silt'\n";
    }
    // Skipped tests are found, but none of them ran: the run tested
    // nothing.
    let none_ran = passed + failed == 0;
    if none_ran && skipped > 0 {
        said += &format!("no test ran ({skipped} skipped)\n");
    }
    say(&said);
    // (The tests may have left threads: see `vm_run_file`.) Test files
    // that hold no test fail the run, as finding no test file does, and
    // so do test files whose every test is skipped.
    if failed > 0 || file_errors.any() || none_ran {
        crate::scheduler::exit_with_status(1);
    }
}

/// The summary line of a run of `total` tests: how many passed,
/// failed, were skipped and, where the run was stopped in one, `stopped`;
/// then the files that failed as files, and the file whose top-level
/// code was stopped (`stopped_file`).
fn summary(
    total: usize,
    (passed, failed, skipped, stopped): (usize, usize, usize, usize),
    file_errors: &FileErrors,
    stopped_file: bool,
) -> String {
    let test_word = if total == 1 { "test" } else { "tests" };
    let mut said =
        format!("\n{total} {test_word}: {passed} passed, {failed} failed, {skipped} skipped");
    if stopped > 0 {
        said += &format!(", {stopped} stopped");
    }
    let mut files: Vec<String> = Vec::new();
    if file_errors.any() {
        files.push(file_errors.describe());
    }
    if stopped_file {
        files.push("the top-level code of 1 file was stopped".to_string());
    }
    if !files.is_empty() {
        said += &format!(" ({})", files.join(", "));
    }
    said + "\n"
}

/// Where a `silt test` run is, for a stop signal that comes before it
/// ends (`stopped`): the tallies so far, and what runs now.
struct Progress {
    total: usize,
    passed: usize,
    failed: usize,
    skipped: usize,
    file_errors: FileErrors,
    /// What runs, since when; `None` between them (a file is read and
    /// checked, a result is said).
    running: Option<(Running, Instant)>,
}

/// What of a test file runs.
enum Running {
    /// The file's top-level code, of the file as its result lines name
    /// it.
    TopLevel(String),
    /// A test, as its result line names it (`a_test.silt::test_x`).
    Test(String),
}

/// The run's progress, as `Progress::now` last set it.
static PROGRESS: Mutex<Option<Progress>> = Mutex::new(None);

impl Progress {
    /// The run has `counts`, of `total` tests of which `skipped` were
    /// skipped, and now runs `running`.
    fn now(counts: &Counts, (total, skipped): (usize, usize), running: Option<Running>) {
        let progress = Progress {
            total,
            passed: counts.passed,
            failed: counts.failed,
            skipped,
            file_errors: counts.file_errors.clone(),
            running: running.map(|running| (running, Instant::now())),
        };
        let starts = progress.running.is_some();
        *PROGRESS.lock().unwrap_or_else(|e| e.into_inner()) = Some(progress);
        // A stop signal that an earlier test's program took has put the
        // system's way back: what starts now is listened for again.
        if starts {
            crate::builtins::process::when_untaken(stopped);
        }
    }
}

/// A stop signal (Ctrl-C, SIGTERM) came that no test's program waits
/// for: say what it stopped (the test, or a file's top-level code, with
/// how long it had run) and the summary so far, and end the run by the
/// same signal (`interrupt`: SIGINT), so that a loop or script that
/// runs `silt test` stops too. Called on the thread that reads the
/// signals.
fn stopped(interrupt: bool) {
    let progress = PROGRESS.lock().unwrap_or_else(|e| e.into_inner()).take();
    // What the tests printed and the writers still hold goes first, as
    // long as their readers take it.
    let waited = Instant::now();
    crate::vm::drain_process_output(crate::scheduler::LAST_WORDS);
    let mut said = String::new();
    if let Some(progress) = progress {
        // Only what ran is counted: the test, or the file's top-level
        // code, that was stopped. A test that the stop kept from
        // starting is not.
        let (mut stopped, mut stopped_file) = (0, false);
        match &progress.running {
            Some((Running::Test(test), since)) => {
                // (A test that is stopped is counted in `total` already.)
                stopped = 1;
                let after = since.elapsed().as_secs_f64();
                said += &format!("  STOPPED {test} (after {after:.1} s)\n");
            }
            Some((Running::TopLevel(file), since)) => {
                stopped_file = true;
                let after = since.elapsed().as_secs_f64();
                said += &format!("  STOPPED {file} (in its top-level code, after {after:.1} s)\n");
            }
            None => {}
        }
        let tallies = (progress.passed, progress.failed, progress.skipped, stopped);
        said += &summary(progress.total, tallies, &progress.file_errors, stopped_file);
    }
    // On a line of its own where the tests' output left one open. (One
    // bound for both waits: a stdout nobody reads holds the report up
    // no longer than LAST_WORDS.)
    let left = crate::scheduler::LAST_WORDS.saturating_sub(waited.elapsed());
    crate::scheduler::report_on_stderr_within(&said, left);
    crate::scheduler::exit_by_signal(interrupt);
}

/// The tallies of a `silt test` run.
#[derive(Default)]
struct Counts {
    passed: usize,
    failed: usize,
    /// The files that failed as files, by what happened. These are
    /// tracked separately from the per-test failure counter so that `X
    /// tests: Y passed, Z failed` still reflects what actually ran: a
    /// file that does not compile may contain dozens of tests that
    /// could not even be counted.
    file_errors: FileErrors,
}

/// The files of a `silt test` run that failed as files, by what happened
/// to each.
#[derive(Default, Clone)]
struct FileErrors {
    /// Files that could not be read.
    unreadable: usize,
    /// Files that failed to lex, parse, type-check or compile.
    not_compiled: usize,
    /// Files whose top-level code raised an error before any test ran.
    setup: usize,
    /// Files of which a task spawned by the top-level code failed.
    tasks: usize,
    /// Failed tasks that no file can be named for.
    stray_tasks: usize,
}

impl FileErrors {
    fn any(&self) -> bool {
        self.unreadable + self.not_compiled + self.setup + self.tasks + self.stray_tasks > 0
    }

    /// What happened, for the summary line: each kind with its count.
    fn describe(&self) -> String {
        let files = |n: usize| if n == 1 { "file" } else { "files" };
        let mut parts: Vec<String> = Vec::new();
        if self.unreadable > 0 {
            let n = self.unreadable;
            parts.push(format!("{n} {} could not be read", files(n)));
        }
        if self.not_compiled > 0 {
            let n = self.not_compiled;
            parts.push(format!("{n} {} failed to compile", files(n)));
        }
        if self.setup > 0 {
            let n = self.setup;
            parts.push(format!("the top-level code of {n} {} failed", files(n)));
        }
        if self.tasks > 0 {
            let n = self.tasks;
            parts.push(format!("a top-level task of {n} {} failed", files(n)));
        }
        if self.stray_tasks > 0 {
            let n = self.stray_tasks;
            let tasks = if n == 1 { "task" } else { "tasks" };
            parts.push(format!("{n} {tasks} of no test failed"));
        }
        parts.join(", ")
    }
}

/// A test file whose code has run, kept to render the failures of the
/// tasks that its tests spawned.
struct TestFile {
    /// As its result lines name it.
    path: String,
    /// As its diagnostics name it.
    shown: String,
    /// The text of the file and of every module file it imports.
    sources: SourceMap,
}

/// What spawned a task: a test, or the top-level code of a file.
struct TaskOwner {
    /// Index of the file in `TaskOwners::files`.
    file: usize,
    /// For a file's top-level code: the reports of its failures that
    /// nothing read, until the file is reported.
    task_failures: Vec<String>,
}

/// Who spawned the tasks of a `silt test` run, so that the failure of a
/// task can be charged to the test that spawned it. The owner tag of an
/// owner, as the scheduler carries it (`Vm::set_task_owner`),
/// is its index in `owners` plus one; 0 is no owner.
#[derive(Default)]
struct TaskOwners {
    files: Vec<TestFile>,
    owners: Vec<TaskOwner>,
}

impl TaskOwners {
    /// Keep a file, and return its index.
    fn add_file(&mut self, file: TestFile) -> usize {
        self.files.push(file);
        self.files.len() - 1
    }

    /// A new owner in the file at `file`: a test, or the file's
    /// top-level code. Returns its owner tag.
    fn add_owner(&mut self, file: usize) -> u64 {
        self.owners.push(TaskOwner {
            file,
            task_failures: Vec::new(),
        });
        self.owners.len() as u64
    }

    /// Take the failures of the tasks of the owner tagged `current`,
    /// which has just ended (the scheduler has waited for its tasks),
    /// each rendered against the owner's file: the caller prints them
    /// under the owner's result line, and counts it as failed.
    ///
    /// The tasks of every earlier test have ended or were dropped with
    /// it, so a failure of another owner is one of a task of the
    /// file's top-level code, which was woken by the test: it is kept
    /// for the report of the file.
    fn take_task_failures(&mut self, vm: &Vm, current: u64, counts: &mut Counts) -> Vec<String> {
        let taken = vm.take_unread_failures();
        // The reports per owner tag, in the order in which the tasks
        // failed.
        let mut reports: BTreeMap<u64, Vec<String>> = BTreeMap::new();
        for failure in &taken.failures {
            let error = failure.report_error();
            let rendered = match self.file_of(failure.owner) {
                Some(file) => render_runtime_error(&error, &file.shown, &file.sources),
                None => error.to_string(),
            };
            reports.entry(failure.owner).or_default().push(rendered);
        }
        for not_shown in &taken.not_shown {
            let d = not_shown.diagnostic();
            let rendered = match self.file_of(not_shown.owner) {
                Some(file) => render_human(&ProgramFiles::new(&file.shown, &file.sources), &d),
                None => render_human(&SourceMap::new(), &d),
            };
            reports.entry(not_shown.owner).or_default().push(rendered);
        }
        let mut current_reports = Vec::new();
        for (tag, owner_reports) in reports {
            if tag == current {
                current_reports = owner_reports;
            } else {
                self.fail_file(tag, owner_reports, counts);
            }
        }
        current_reports
    }

    /// Keep the failures of tasks of the top-level code tagged `tag`
    /// for the report of its file ([`TaskOwners::report_file`]).
    fn fail_file(&mut self, tag: u64, reports: Vec<String>, counts: &mut Counts) {
        match owner_index(tag).and_then(|index| self.owners.get_mut(index)) {
            Some(owner) => owner.task_failures.extend(reports),
            // Every task of the run is spawned under a tag of this
            // run: this is a failure that nothing can be charged with.
            None => {
                let mut said = "  FAIL a task that no test can be named for failed\n".to_string();
                counts.file_errors.stray_tasks += 1;
                for report in &reports {
                    said += &indented(report);
                }
                say(&said);
            }
        }
    }

    /// The file whose top-level code is tagged `tag` has run its last
    /// test: if tasks of the top-level code failed, at any time, and
    /// nothing read the failures, the file has failed. It is said once, with
    /// every report.
    fn report_file(&mut self, tag: u64, counts: &mut Counts) {
        let Some(owner) = owner_index(tag).and_then(|index| self.owners.get_mut(index)) else {
            return;
        };
        let reports = std::mem::take(&mut owner.task_failures);
        if reports.is_empty() {
            return;
        }
        let path = crate::source::shown_path(&self.files[owner.file].path);
        let mut said =
            format!("  FAIL {path} (a task spawned by the file's top-level code failed)\n");
        counts.file_errors.tasks += 1;
        for report in &reports {
            said += &indented(report);
        }
        say(&said);
    }

    /// The file of the owner tagged `tag`.
    fn file_of(&self, tag: u64) -> Option<&TestFile> {
        let owner = self.owners.get(owner_index(tag)?)?;
        self.files.get(owner.file)
    }
}

/// The index in `TaskOwners::owners` of the owner tagged `tag`.
fn owner_index(tag: u64) -> Option<usize> {
    usize::try_from(tag.checked_sub(1)?).ok()
}

/// How long a test took, as its result line shows it: nothing for a
/// test of a second or less, ` (15.1 s)` for a slower one, so that the
/// slow test stands out and the quick ones read as they are.
fn took(elapsed: std::time::Duration) -> String {
    match elapsed > std::time::Duration::from_secs(1) {
        true => format!(" ({:.1} s)", elapsed.as_secs_f64()),
        false => String::new(),
    }
}

/// A rendered diagnostic as it stands under a test's result line: each
/// line indented, with its line end.
fn indented(text: &str) -> String {
    let mut lines = String::new();
    for line in text.lines() {
        if !line.is_empty() {
            lines += "    ";
            lines += line;
        }
        lines.push('\n');
    }
    lines
}

/// Write `text`, which ends its own lines, on stderr as one report of
/// the command's: whole before the lines of a panic of silt's own
/// code, or not at all (`crate::scheduler::report`).
fn say(text: &str) {
    crate::scheduler::report(|| eprint!("{text}"));
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::took;

    /// A test of a second or less shows no time; a slower one shows it
    /// in seconds, to a tenth.
    #[test]
    fn only_a_test_over_a_second_shows_its_time() {
        assert_eq!(took(Duration::from_millis(20)), "");
        assert_eq!(took(Duration::from_secs(1)), "");
        assert_eq!(took(Duration::from_millis(1500)), " (1.5 s)");
        assert_eq!(took(Duration::from_millis(15_080)), " (15.1 s)");
    }
}
