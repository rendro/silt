//! Watch-mode interceptor: when `--watch` (or `-w`) is present on the
//! command line, strip the flag and hand off to `crate::watch` after
//! doing a dry-validation pass so we don't enter the watch loop on
//! inputs the underlying subcommand would refuse up front. The watcher
//! is given the entry files of the programs the subcommand runs; it
//! watches the files of their analysis.

#[cfg(feature = "watch")]
use std::env;
#[cfg(feature = "watch")]
use std::path::{Path, PathBuf};
#[cfg(feature = "watch")]
use std::process;

#[cfg(feature = "watch")]
use crate::cli::package::find_project_root;
#[cfg(feature = "watch")]
use crate::session::LockPolicy;
#[cfg(feature = "watch")]
use crate::watch::Target;

/// If `--watch` / `-w` is present in `args`, handle the watch loop and
/// return `true`. Return `false` to let the caller proceed with normal
/// dispatch.
///
/// On builds without the `watch` feature, the flag is rejected with a
/// fixed message and the process exits.
pub(crate) fn maybe_handle_watch(args: &[String]) -> bool {
    #[cfg(feature = "watch")]
    {
        if has_watch_flag_before_separator(args) {
            handle_watch(args);
            return true;
        }
    }

    #[cfg(not(feature = "watch"))]
    {
        if has_watch_flag_before_separator(args) {
            eprintln!(
                "The 'watch' feature is not enabled. Rebuild with: cargo build --features watch"
            );
            std::process::exit(1);
        }
    }

    false
}

/// Index (into `args`) of the first standalone `--` token in `args[1..]`,
/// or `args.len()` when there is none. The `--` separator marks the end of
/// silt's own CLI flags: everything after it is verbatim program args (see
/// `cli::run::dispatch` and `cli::check::dispatch`). We skip `args[0]` (the
/// binary path) so a literal `--` program name can't be misread — argv[0]
/// is never a separator.
fn separator_index(args: &[String]) -> usize {
    args.iter()
        .enumerate()
        .skip(1)
        .find(|(_, a)| a.as_str() == "--")
        .map(|(i, _)| i)
        .unwrap_or(args.len())
}

/// True iff `--watch` / `-w` appears as a silt CLI flag — i.e. BEFORE the
/// first standalone `--` separator. A `-w` (or even `--watch`) that the user
/// passes as a program argument (`silt run prog.silt -- -w`) lives after the
/// separator and must NOT trigger watch mode; it is forwarded to the program
/// via `io.args()` instead. Scanning the entire arg vector (the pre-fix
/// behavior) hijacked such program args and forced watch mode.
fn has_watch_flag_before_separator(args: &[String]) -> bool {
    let sep = separator_index(args);
    args[..sep].iter().any(|a| a == "--watch" || a == "-w")
}

#[cfg(feature = "watch")]
fn handle_watch(args: &[String]) {
    // Strip `--watch` / `-w` ONLY from the CLI-flag region (before the
    // first standalone `--`). Everything from the separator onward is
    // forwarded verbatim into the re-invoked subprocess, so a `-w` /
    // `--watch` the user passes as a program arg (`silt run prog.silt
    // -- -w`) survives to `io.args()` instead of being silently dropped.
    // `separator_index` works on the full `args` (it skips `args[0]`); the
    // post-`--` tail starts at `sep` and is spliced through unchanged.
    let sep = separator_index(args);
    if args[1..sep]
        .iter()
        .filter(|a| *a == "--watch" || *a == "-w")
        .count()
        > 1
    {
        let sub = args[1..sep]
            .iter()
            .find(|a| !a.starts_with('-'))
            .map_or("", String::as_str);
        crate::cli::once_only(sub, "--watch");
    }
    let mut filtered: Vec<String> = args[1..sep]
        .iter()
        .filter(|a| *a != "--watch" && *a != "-w")
        .cloned()
        .collect();
    filtered.extend(args[sep..].iter().cloned());

    // BEFORE entering the watcher, dry-validate the underlying subcommand
    // so we don't spawn a watcher for a command that's going to fail
    // immediately on every rerun. Three failure modes we catch up front:
    //
    //   1. `--help` / `-h` combined with `--watch` — the user wants
    //      help, not a watcher. Run the subcommand once (which will
    //      print help and exit 0) and return without watching.
    //
    //   2. The subcommand isn't runnable in a watch context (no
    //      subcommand at all; or `repl`, `init`, `lsp`, `fmt`,
    //      `update`, `add`, `self-update`; or an unknown subcommand).
    //      Re-running these on each save has no meaningful semantics
    //      — they're either interactive (`repl`, `lsp`), one-shot
    //      mutators (`init`, `add`, `update`, `self-update`), or
    //      would create feedback loops (`fmt` rewrites in place).
    //      Reject with a clear error and exit 1 — NOT enter the loop.
    //
    //   3. A runnable subcommand that requires a positional file arg
    //      is missing one outside a silt package — print usage and
    //      exit 1 WITHOUT entering the watch loop (which would
    //      otherwise hang silently forever, because the initial rerun
    //      prints a 1-line usage banner and the loop just sits there
    //      waiting for saves).
    let wants_help = crate::cli::help::asks_for_help(&filtered);
    if wants_help {
        // Run the subcommand once so its own help handler fires, then
        // return without entering the watch loop.
        let exe = std::env::current_exe().unwrap_or_else(|e| {
            eprintln!("error: failed to get executable path: {e}");
            process::exit(1);
        });
        let status = std::process::Command::new(&exe).args(&filtered).status();
        match status {
            Ok(s) => process::exit(s.code().unwrap_or(0)),
            Err(e) => {
                eprintln!("error: failed to invoke subcommand for --help: {e}");
                process::exit(1);
            }
        }
    }

    // Gate non-runnable subcommands BEFORE entering the watch loop.
    // Only `run`, `check`, `disasm`, and `test` have meaningful
    // re-execute-on-save semantics. Anything else (no subcommand,
    // `repl`, `init`, `lsp`, `fmt`, `update`, `add`, `self-update`,
    // or an unknown subcommand) entered the loop pre-fix and silently
    // sat there waiting for file changes — exactly the failure mode
    // the doc-comment above warns about.
    //
    // We reject the empty-argv case and any subcommand outside the
    // runnable allowlist with a fixed error and exit 1, so users get
    // a clear pointer to the supported subcommands instead of a
    // hanging process.
    const RUNNABLE: &[&str] = &["run", "check", "disasm", "test"];
    let sub = filtered.first().map(|s| s.as_str());
    let runnable = sub.map(|s| RUNNABLE.contains(&s)).unwrap_or(false);
    if !runnable {
        match sub {
            None => {
                eprintln!(
                    "error: silt: --watch requires a runnable subcommand (run, check, test, disasm)"
                );
            }
            // A file is run by `silt run`, which watches: the command to
            // write keeps the flags where they are.
            Some(s) if s.ends_with(".silt") => crate::cli::help::file_is_no_command(s, &args[1..]),
            Some(s) => {
                eprintln!(
                    "error: silt {s}: does not support --watch (only run, check, test, disasm do)"
                );
            }
        }
        process::exit(1);
    }

    let sub = sub.expect("runnable check above guarantees Some");
    // Stdin is read once: there is no file to watch.
    if sub == "check" && filtered.iter().any(|a| a == "-") {
        eprintln!("error: silt check: --watch cannot watch stdin ('-'): name the files");
        process::exit(1);
    }
    // What the subcommand refuses without `--watch` (an unknown flag, a
    // second file, a `--` for `check` and `disasm`) it refuses here, by
    // its own reading of its arguments, before anything is watched: the
    // first run would print the refusal, and the loop would wait for a
    // change for ever. Its paths are what it read.
    let argv: Vec<String> = std::iter::once(args[0].clone())
        .chain(filtered.iter().cloned())
        .collect();
    let all: Vec<String> = match sub {
        "run" => crate::cli::run::arguments(&argv).0.into_iter().collect(),
        "check" => crate::cli::check::arguments(&argv).0,
        "test" => crate::cli::test::arguments(&argv).0,
        _ => crate::cli::disasm::arguments(&argv).into_iter().collect(),
    };
    // `run`, `check` and `disasm` with no path take the package of the
    // working directory; outside one they need a file. (`silt test` alone
    // runs the tests found in the working directory.)
    let cwd = env::current_dir().unwrap_or_else(|_| ".".into());
    if sub != "test" && all.is_empty() && !matches!(find_project_root(&cwd), Ok(Some(_))) {
        crate::cli::no_file(sub);
        eprintln!("Usage: {}", crate::cli::help::usage(sub));
        process::exit(1);
    }

    // `check` and `test` find their files in each directory given (a
    // package or another directory); with no path, `test` in the working
    // directory and `check` in its package. A file created or removed
    // where they look is a change when the files found are others.
    let discovery: Vec<PathBuf> = match (sub, all.is_empty()) {
        ("test", true) => vec![cwd],
        ("check", true) => find_project_root(&cwd)
            .ok()
            .flatten()
            .map(|(root, _)| root)
            .into_iter()
            .collect(),
        ("check" | "test", false) => (all.iter())
            .filter(|path| Path::new(path).is_dir())
            .map(PathBuf::from)
            .collect(),
        _ => Vec::new(),
    };
    // `disasm` reads the lockfile; the others bring it up to date.
    let lock = if sub == "disasm" {
        LockPolicy::ReadOnly
    } else {
        LockPolicy::Update
    };
    let sub = sub.to_string();
    let target = Target {
        entries: Box::new(move || entries(&sub, &all)),
        discovery,
        lock,
    };
    crate::watch::watch_and_rerun(target, &filtered);
}

/// The entry files of the programs `silt <sub> <paths>` runs, each path
/// read as the command reads it (`paths::path_arg`): a file given; for a
/// package's directory, the package's `src/main.silt`, and for `check`
/// and `test` the files `silt check` checks of the package
/// (`check::files_of_package`: with its `src/lib.silt` when it has no
/// main, its modules and its test files); for `check`, the `.silt` files
/// under another directory; for `test`, the test files of each directory
/// given or of the working directory, and each file given, with the files
/// of each package that is checked first; with no path, the working
/// directory's package. A path the command refuses has no file.
#[cfg(feature = "watch")]
fn entries(sub: &str, paths: &[String]) -> Vec<PathBuf> {
    use crate::cli::package::{EntryPointKind, package_entry};
    use crate::cli::paths::{PathArg, path_arg};
    let cwd = env::current_dir().unwrap_or_else(|_| ".".into());
    let root_of = |dir: &Path| find_project_root(dir).ok().flatten().map(|(root, _)| root);
    let package_files = |root: &Path| -> Vec<PathBuf> {
        if sub == "run" || sub == "disasm" {
            return vec![package_entry(root, EntryPointKind::RequireMain)];
        }
        let files =
            crate::cli::check::files_of_package(&package_entry(root, EntryPointKind::AllowLib));
        let rest = files.modules.into_iter().chain(files.tests);
        std::iter::once(files.entry)
            .chain(rest)
            .map(PathBuf::from)
            .collect()
    };
    let package_of = |dir: &Path| root_of(dir).map_or_else(Vec::new, |root| package_files(&root));
    if sub == "test" {
        // Each path given, or the working directory.
        let given: Vec<Option<&str>> = match paths.is_empty() {
            true => vec![None],
            false => paths.iter().map(|p| Some(p.as_str())).collect(),
        };
        let mut files = Vec::new();
        for positional in given {
            // (The file given, or none: the test files of the directory.)
            let (dir, given_file) = match positional.map(path_arg) {
                Some(PathArg::File(file)) => {
                    let dir = Path::new(&file)
                        .parent()
                        .filter(|d| !d.as_os_str().is_empty());
                    (
                        dir.unwrap_or(Path::new(".")).to_path_buf(),
                        Some(PathBuf::from(file)),
                    )
                }
                Some(PathArg::Package(dir) | PathArg::Dir(dir)) => (PathBuf::from(dir), None),
                Some(PathArg::NotSilt(_)) => return Vec::new(),
                None => (cwd.clone(), None),
            };
            let root = root_of(&dir);
            // The test files of a package's own directory are among the
            // package's files: the directory is walked once.
            let at_root = (root.as_deref()).is_some_and(|root| {
                crate::source::canonical_path(root) == crate::source::canonical_path(&dir)
            });
            match given_file {
                Some(file) => files.push(file),
                None if at_root => {}
                None => files.extend(
                    (crate::cli::paths::package_test_files(&dir).into_iter()).map(PathBuf::from),
                ),
            }
            // `silt test` checks the package first: its files are the
            // program's too.
            let package = root.map_or_else(Vec::new, |root| package_files(&root));
            files.extend(package.into_iter().filter(|p| p.is_file()));
        }
        return files;
    }
    if paths.is_empty() {
        return package_of(&cwd);
    }
    let mut files = Vec::new();
    for positional in paths {
        match path_arg(positional) {
            PathArg::File(file) => files.push(PathBuf::from(file)),
            PathArg::Package(dir) => files.extend(package_of(Path::new(&dir))),
            PathArg::Dir(dir) if sub == "check" => files.extend(
                crate::cli::paths::find_silt_files(Path::new(&dir))
                    .into_iter()
                    .map(PathBuf::from),
            ),
            PathArg::Dir(_) | PathArg::NotSilt(_) => {}
        }
    }
    files
}
