//! What `--watch` (`-w`) of `silt run`, `check`, `test` and `disasm`
//! does: each of them reads the flag among its own flags
//! (`cli::watch_flag`) and, before it reads anything else, hands its
//! arguments here. The command runs again, without the flag, on each
//! change: the watcher is given the entry files of the programs the
//! command runs; it watches the files of their analysis.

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

/// `silt <sub> <args>`, whose reader found `--watch` at `args[at]`,
/// read the paths `all` and refused nothing: run it again, without the
/// flag, on each change of a file of its programs. What it would refuse
/// on each run (stdin, no file outside a package) is refused here,
/// before anything is watched: the loop would wait for a change for
/// ever.
#[cfg(feature = "watch")]
pub(crate) fn watch(sub: &str, args: &[String], at: usize, all: Vec<String>) {
    // The command without the flag; the program's arguments after `--`
    // as they are.
    let rerun: Vec<String> = (args.iter().enumerate())
        .filter(|&(i, _)| i != 0 && i != at)
        .map(|(_, arg)| arg.clone())
        .collect();
    // Stdin is read once: there is no file to watch.
    if sub == "check" && all.iter().any(|a| a == "-") {
        eprintln!("error: silt check: --watch cannot watch stdin ('-'): name the files");
        process::exit(1);
    }
    // `run`, `check` and `disasm` with no path take the package of the
    // working directory; outside one they need a file. (`silt test` alone
    // runs the tests found in the working directory.)
    let cwd = env::current_dir().unwrap_or_else(|_| ".".into());
    if sub != "test" && all.is_empty() && !matches!(find_project_root(&cwd), Ok(Some(_))) {
        // (The arguments are the command and its flags: there is no path.)
        if sub == "check" {
            let line: Vec<&str> = std::iter::once("silt")
                .chain(args[1..].iter().map(String::as_str))
                .collect();
            crate::cli::check::refuse_no_path(&line.join(" "));
        }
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
    crate::watch::watch_and_rerun(target, &rerun);
}

#[cfg(not(feature = "watch"))]
pub(crate) fn watch(_: &str, _: &[String], _: usize, _: Vec<String>) {
    unreachable!("--watch is refused where the watch feature is not built (cli::watch_flag)")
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
