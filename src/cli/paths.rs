//! Filesystem path helpers used across several CLI subcommands:
//! recursive .silt discovery for `silt fmt`, the session of an entry
//! file and how its files are named in diagnostics, and the
//! path-relative helper that `silt add` uses when recording dependency
//! paths in `silt.toml`. (Lexical `.`/`..` normalization is NOT defined here:
//! `silt add` delegates to `crate::lockfile::normalize_path`, the
//! single definition, so the manifest form and lockfile resolution
//! can never normalize differently.)

use std::path::Path;

use crate::file_discovery::{files_under, is_silt_file};

use crate::session::{Config, LockPolicy, ProjectSetup, Session};
use crate::source::FileId;

use crate::cli::package::{
    EntryPointKind, PackageFailure, die_on_manifest_error, resolve_package_entry_point_in,
};

/// What a path given to `silt run`, `check`, `test`, `fmt` or `disasm`
/// names. One rule for the five: a `.silt` file, or a directory; a
/// directory that holds a `silt.toml` is the directory of that package.
/// Any other file is no program ([`PathArg::NotSilt`]). A path that
/// names nothing is taken for a file: reading it says it is not there
/// (a misspelt name, most likely).
pub(crate) enum PathArg {
    /// A `.silt` file, or a path that names nothing.
    File(String),
    /// The directory of a package: it holds a `silt.toml`.
    Package(String),
    /// Any other directory.
    Dir(String),
    /// A file that is not a `.silt` file (`prog.txt`, `silt.toml`).
    NotSilt(String),
}

/// What the path `arg` names: see [`PathArg`].
pub(crate) fn path_arg(arg: &str) -> PathArg {
    let path = Path::new(arg);
    if path.is_dir() {
        match path.join("silt.toml").is_file() {
            true => PathArg::Package(arg.to_string()),
            false => PathArg::Dir(arg.to_string()),
        }
    } else if arg.ends_with(".silt") || !path.exists() {
        PathArg::File(arg.to_string())
    } else {
        PathArg::NotSilt(arg.to_string())
    }
}

/// The usage error of `silt <command>` given the path `arg`, which is
/// not what it takes (`takes`: "a .silt file or a package directory"):
/// exit 1.
pub(crate) fn refuse_path(command: &str, arg: &str, takes: &str) -> ! {
    eprintln!(
        "error: silt {command}: {} is not {takes}",
        crate::git::escape_for_display(arg)
    );
    std::process::exit(1);
}

/// What `silt run` and `silt disasm` take: they need one program.
pub(crate) const FILE_OR_PACKAGE: &str = "a .silt file or a package directory";

/// The program `silt <command>` (`run` or `disasm`) takes, of the path
/// given (`path`, as [`path_arg`] reads it) or, with none, of the
/// working directory: a file, or a package's `src/main.silt` (a
/// package's directory without one is read as the directory it is). A
/// directory that is no package's, or no path outside a package, is a
/// usage error; a file that is no `.silt` file is told by `not_silt`.
/// Each ends the process with 1.
pub(crate) fn program_of(command: &str, path: Option<&str>, not_silt: impl FnOnce(&str)) -> String {
    let dir = match path.map(path_arg) {
        Some(PathArg::File(file)) => return file,
        Some(PathArg::Dir(dir)) => refuse_path(command, &dir, FILE_OR_PACKAGE),
        Some(PathArg::NotSilt(file)) => {
            not_silt(&file);
            std::process::exit(1);
        }
        Some(PathArg::Package(dir)) => Some(dir),
        None => None,
    };
    let start = match &dir {
        Some(dir) => std::path::PathBuf::from(dir),
        None => std::env::current_dir().unwrap_or_else(|_| ".".into()),
    };
    match resolve_package_entry_point_in(&start, EntryPointKind::RequireMain) {
        Ok(Some(entry)) => entry.to_string_lossy().into_owned(),
        Ok(None) => dir.unwrap_or_else(|| crate::cli::no_file(command, "")),
        Err(()) => std::process::exit(1),
    }
}

/// What `silt check`, `test` and `fmt` take: a directory that is no
/// package stands for the files under it.
pub(crate) const FILE_OR_DIRECTORY: &str = "a .silt file or a directory";

/// The usage error of `silt <command>` (`check` or `fmt`) when the walk
/// of `dir` (`shown`: how it is named) found no `.silt` file: exit 1.
/// Where the files under it are those of packages below it, which the
/// walk leaves to their packages, the message ends in the command that
/// does the work there ([`but_for_packages`]); `line` is the command as
/// given, with its flags and no path (`silt fmt --check`).
pub(crate) fn refuse_empty_walk(command: &str, line: &str, dir: &Path, shown: &str) -> ! {
    let packages = packages_with_silt_files(dir);
    let shown = crate::git::escape_for_display(shown);
    eprintln!(
        "error: silt {command}: no .silt files found in {shown}{}",
        but_for_packages(&packages, line, Below::TheirFiles)
    );
    std::process::exit(1);
}

/// The packages below `dir` that hold a `.silt` file ([`packages_below`]).
pub(crate) fn packages_with_silt_files(dir: &Path) -> Vec<String> {
    let enter = |path: &Path| !crate::file_discovery::should_skip_dir(path);
    packages_below(dir, &|package| {
        !files_under(package, &enter, &is_silt_file).is_empty()
    })
}

/// The most packages [`but_for_packages`] names in a command.
const MANY_PACKAGES: usize = 8;

/// Of what the packages below a directory are told: the files they hold
/// (where `silt check`, `fmt` and `test` found nothing of their own),
/// or the packages themselves (where `silt check` found no package to
/// take).
#[derive(Clone, Copy)]
pub(crate) enum Below {
    /// ", but for those of the package in a": the files.
    TheirFiles,
    /// "; the package below this directory is in a": the packages.
    Packages,
}

/// What `silt check`, `fmt` and `test` say when they found nothing of
/// their own to work on where they looked, of `packages`, the packages
/// below it (as [`packages_below`] names them), each of which the walk
/// left to itself (told as `below` says): the command that works on
/// them, `line` (the command as given, with its flags and no path: `silt
/// fmt --check`) followed by their directories, to paste. Where a name or
/// a flag cannot be pasted (`source::pasteable`), or there are more than
/// [`MANY_PACKAGES`], it says what to do in words. Nothing where there is
/// no package.
pub(crate) fn but_for_packages(packages: &[String], line: &str, below: Below) -> String {
    let pasteable = (packages.iter()).all(|package| crate::source::pasteable(package))
        && line.split(' ').all(crate::cli::pasteable_arg);
    let verb = match line.split(' ').nth(1) {
        Some("fmt") => "format",
        Some(command) => command,
        None => "",
    };
    let (one, many, lots) = match below {
        Below::TheirFiles => (
            ", but for those of the package in",
            ", but for those of the packages in",
            ", but for those of",
        ),
        Below::Packages => (
            "; the package below this directory is in",
            "; the packages below this directory are in",
            "; below this directory are",
        ),
    };
    // (More than a few would make a command no one pastes.)
    if packages.len() > MANY_PACKAGES {
        return format!(
            "{lots} {} packages, such as the one in {}: name a package's directory to {verb} it",
            packages.len(),
            packages[0]
        );
    }
    match (packages, pasteable) {
        ([], _) => String::new(),
        ([only], true) => format!("{one} {only}: run `{line} {only}`"),
        ([only], false) => format!("{one} {only}: name its directory to {verb} it"),
        ([init @ .., last], true) => format!(
            "{many} {} and {last}: run `{line} {}`",
            init.join(", "),
            packages.join(" ")
        ),
        ([init @ .., last], false) => format!(
            "{many} {} and {last}: name their directories to {verb} them",
            init.join(", ")
        ),
    }
}

/// The packages below `dir` (a directory under it that holds a
/// `silt.toml`, not `dir` itself), which a walk of `dir` leaves to
/// themselves, that `holds` takes: in the order of names, each as it is
/// shown (`./pk`, `.\pk` on Windows, as `pk`).
pub(crate) fn packages_below(dir: &Path, holds: &dyn Fn(&Path) -> bool) -> Vec<String> {
    let enter = |path: &Path| !crate::file_discovery::should_skip_dir(path);
    let manifest = |path: &Path| path.file_name().is_some_and(|name| name == "silt.toml");
    files_under(dir, &enter, &manifest)
        .iter()
        .filter_map(|toml| toml.parent())
        .filter(|package| *package != dir)
        .filter(|package| holds(package))
        .map(|package| {
            let package = package.strip_prefix(".").unwrap_or(package);
            crate::source::shown_path(package)
        })
        .collect()
}

/// Recursively find all .silt files in a directory, as `silt fmt` does:
/// in the directories [`enters_package_dir`] lets the walk into.
pub(crate) fn find_silt_files(dir: &Path) -> Vec<String> {
    let names = files_under(dir, &enters_package_dir, &is_silt_file).into_iter();
    let mut results: Vec<String> = names.map(unicode_path).collect();
    // (Name by name, `a/b.silt` before `a-b.silt`, on every system: the
    // order the diagnostics of the files are printed in, `PrintKey`.)
    results.sort_by(|a, b| Path::new(a).cmp(Path::new(b)));
    results
}

/// The path of a file a walk found, as text. A file whose path is not
/// Unicode (its own name, or a directory's on the way) cannot be named to
/// read it, nor is its name a module name: as for such an argument, a
/// usage error (exit 1).
pub(crate) fn unicode_path(path: std::path::PathBuf) -> String {
    match path.into_os_string().into_string() {
        Ok(path) => path,
        Err(path) => {
            eprintln!(
                "error: silt: the path {path:?} is not valid Unicode: rename the file or \
                 directory whose name is not"
            );
            std::process::exit(1);
        }
    }
}

/// Whether a walk of a package's files goes into the directory `path`
/// below its start: not into one of the skip list
/// (`file_discovery::should_skip_dir`: `target/`, `.git/`,
/// `node_modules/`, `fuzz/corpus/...`, generated or vendored files), and
/// not into one that holds a `silt.toml` of its own: another package (a
/// path dependency kept inside this one), whose files are its own.
/// `silt fmt`, `silt test` and `silt check` walk alike.
pub(crate) fn enters_package_dir(path: &Path) -> bool {
    !crate::file_discovery::should_skip_dir(path) && !path.join("silt.toml").is_file()
}

/// The test files under `root` (`*_test.silt`), sorted name by name,
/// as `silt test` and `silt check` find them, in the directories
/// [`enters_package_dir`] lets the walk into.
pub(crate) fn package_test_files(root: &Path) -> Vec<String> {
    let wanted = |path: &Path| {
        let name = path.to_string_lossy();
        name.ends_with("_test.silt")
    };
    let names = files_under(root, &enters_package_dir, &wanted).into_iter();
    let mut out: Vec<String> = names.map(unicode_path).collect();
    out.sort_by(|a, b| Path::new(a).cmp(Path::new(b)));
    out
}

/// A session for the entry file `path`, with the file opened in it. The
/// project is found from the file's directory. When the packages are
/// resolved, a rewritten `silt.lock` is announced; package errors are
/// printed and the process exits. `Err` when the file cannot be read.
pub(crate) fn open_entry(path: &str, lock: LockPolicy) -> std::io::Result<(Session, FileId)> {
    let dir = Path::new(path)
        .canonicalize()
        .unwrap_or_else(|_| Path::new(path).to_path_buf())
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| ".".into()));
    let mut session = Session::new(Config {
        project: ProjectSetup::Discover(dir),
        lock,
        host: Vec::new(),
        builtins: crate::session::Builtins::All,
    });
    let file = session.open(Path::new(path))?;
    Ok(with_packages(session, file))
}

/// How a program read from stdin is named: `silt check -` and `silt fmt -`.
pub(crate) const STDIN_NAME: &str = "<stdin>";

/// [`open_entry`] for the program read from stdin, named [`STDIN_NAME`]:
/// a file of the working directory, whose project is found from there.
/// `Err` when stdin cannot be read (or is not UTF-8).
pub(crate) fn open_stdin(lock: LockPolicy) -> std::io::Result<(Session, FileId)> {
    let text = std::io::read_to_string(std::io::stdin())?;
    let mut session = Session::new(Config {
        project: ProjectSetup::Discover(std::env::current_dir().unwrap_or_else(|_| ".".into())),
        lock,
        host: Vec::new(),
        builtins: crate::session::Builtins::All,
    });
    let file = session.set_overlay(Path::new(STDIN_NAME), text);
    Ok(with_packages(session, file))
}

/// The session of an entry file `file` once its packages are resolved:
/// a rewritten `silt.lock` is announced; package errors are printed and
/// the process exits.
fn with_packages(mut session: Session, file: FileId) -> (Session, FileId) {
    let failure = match session.packages() {
        Ok(packages) => {
            packages.lock.announce();
            None
        }
        Err(diagnostics) => Some(diagnostics.to_vec()),
    };
    if let Some(diagnostics) = failure {
        die_on_manifest_error(PackageFailure {
            sources: session.into_sources(),
            diagnostics,
        });
    }
    (session, file)
}

/// [`open_entry`], where a file that cannot be read is reported and the
/// process exits.
pub(crate) fn open_entry_or_exit(path: &str, lock: LockPolicy) -> (Session, FileId) {
    match open_entry(path, lock) {
        Ok(opened) => opened,
        Err(e) => {
            eprintln!("{}", cannot_read(path, &e));
            std::process::exit(1);
        }
    }
}

/// What silt says of the file at `path` that it could not read (`e`),
/// by the display rule. Windows refuses to open a directory as "access
/// denied": a directory is said to be one, as other systems do.
pub(crate) fn cannot_read(path: impl AsRef<Path>, e: &std::io::Error) -> String {
    let why = match path.as_ref().is_dir() {
        true => "it is a directory".to_string(),
        false => crate::diagnostic::io_error_text(e),
    };
    format!("error reading {}: {why}", crate::source::shown_path(path))
}

/// What silt says of the file at `path` that it could not write (`e`).
pub(crate) fn cannot_write(path: impl AsRef<Path>, e: &std::io::Error) -> String {
    let why = crate::diagnostic::io_error_text(e);
    format!("error writing {}: {why}", crate::source::shown_path(path))
}

/// `paths` with each file once: two paths of one file (two spellings,
/// or a link and what it points to) are the first of them.
pub(crate) fn once_each(mut paths: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    paths.retain(|p| seen.insert(crate::source::canonical_path(Path::new(p))));
    paths
}

/// The files of a source map named by their canonical paths: what a
/// diagnostic is rendered with to tell whether it was shown already,
/// whichever spelling of a file's path the program it was found in was
/// given.
pub(crate) struct CanonicalFiles<'a>(pub(crate) &'a crate::source::SourceMap);

impl crate::diagnostic::SourceView for CanonicalFiles<'_> {
    fn locate(&self, span: crate::source::Span) -> Option<crate::diagnostic::Located> {
        use crate::source::SourceName;
        let file = self.0.get(span.file)?;
        let name = match &file.path {
            SourceName::Path(p) => crate::source::canonical_path(p).display().to_string(),
            other => crate::diagnostic::source_name_for_display(other).unwrap_or_default(),
        };
        Some(crate::diagnostic::Located {
            file: name,
            position: self.0.position(span),
            shown: None,
        })
    }
}

/// What tells two programs' diagnostics apart (`silt check` and `silt
/// test` of several): the file, by its canonical path, the place, the
/// code and the message. The labels are not part of it: a module's parse
/// error found as an import of one program carries "module 'm' is
/// imported here", and is the same problem when found through another.
/// The first found is shown.
pub(crate) type ProblemKey = (Option<String>, u32, u32, crate::diagnostic::Code, String);

pub(crate) fn problem_key(
    files: &CanonicalFiles<'_>,
    d: &crate::diagnostic::Diagnostic,
) -> ProblemKey {
    let file = crate::diagnostic::SourceView::locate(files, d.span).map(|located| located.file);
    (file, d.span.start, d.span.end, d.code, d.message.clone())
}

/// How the files of a program are named in its diagnostics, static and
/// runtime alike: relative to the working directory (with `..` above
/// it), the entry file as the user typed it when that was a relative
/// path. So the header, the `-->` line and every call-stack frame agree,
/// whichever way the entry was named.
pub(crate) struct ProgramFiles<'a> {
    /// The entry file, as the user typed it.
    path: &'a str,
    sources: &'a crate::source::SourceMap,
}

impl<'a> ProgramFiles<'a> {
    pub(crate) fn new(path: &'a str, sources: &'a crate::source::SourceMap) -> Self {
        ProgramFiles { path, sources }
    }

    /// The name of the file `file`.
    fn name(&self, file: &crate::source::SourceFile) -> String {
        use crate::source::SourceName;
        match &file.path {
            SourceName::Path(p) if p == Path::new(self.path) && p.is_relative() => {
                self.path.to_string()
            }
            SourceName::Path(p) => crate::manifest::display_path(p).display().to_string(),
            other => crate::diagnostic::source_name_for_display(other).unwrap_or_default(),
        }
    }
}

impl crate::diagnostic::SourceView for ProgramFiles<'_> {
    fn locate(&self, span: crate::source::Span) -> Option<crate::diagnostic::Located> {
        let file = self.sources.get(span.file)?;
        Some(crate::diagnostic::Located {
            file: self.name(file),
            position: self.sources.position(span),
            shown: crate::package_graph::shown_place(&file.path),
        })
    }

    /// A frame in code silt adds itself is put in the entry file.
    fn frame(&self, span: crate::source::Span) -> String {
        match self.locate(span) {
            Some(located) => located.place(),
            None => format!(
                "{}:<unknown location>",
                crate::manifest::display_path(Path::new(self.path)).display()
            ),
        }
    }
}

/// [`ProgramFiles`] that holds what it names the files by: how the VM
/// that runs the program names them in the report of a runtime error
/// that `task.guard` caught (`Vm::name_files`).
pub(crate) struct HeldProgramFiles {
    path: String,
    sources: std::sync::Arc<crate::source::SourceMap>,
    /// The name of each file named so far, and how a terminal names it:
    /// a name is read off the file system (`display_path`), and a loop
    /// that catches an error each round names the same files again.
    names: parking_lot::Mutex<
        std::collections::HashMap<
            crate::source::FileId,
            (String, Option<crate::diagnostic::ShownPlace>),
        >,
    >,
    /// How a frame in no file is named, held for the same reason.
    no_place: std::sync::OnceLock<String>,
}

impl HeldProgramFiles {
    /// The files of `program`, its entry file named as the user typed
    /// it: `path`.
    pub(crate) fn of(path: &str, program: &crate::program::Program) -> std::sync::Arc<Self> {
        std::sync::Arc::new(HeldProgramFiles {
            path: path.to_string(),
            sources: program.files.clone(),
            names: Default::default(),
            no_place: Default::default(),
        })
    }
}

impl crate::diagnostic::SourceView for HeldProgramFiles {
    fn locate(&self, span: crate::source::Span) -> Option<crate::diagnostic::Located> {
        let file = self.sources.get(span.file)?;
        let (name, shown) = (self.names.lock().entry(span.file))
            .or_insert_with(|| {
                let name = ProgramFiles::new(&self.path, &self.sources).name(file);
                (name, crate::package_graph::shown_place(&file.path))
            })
            .clone();
        Some(crate::diagnostic::Located {
            file: name,
            position: self.sources.position(span),
            shown,
        })
    }

    fn frame(&self, span: crate::source::Span) -> String {
        let unplaced = || ProgramFiles::new(&self.path, &self.sources).frame(span);
        match self.locate(span) {
            Some(located) => located.place(),
            None => self.no_place.get_or_init(unplaced).clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostic::SourceView;
    use crate::source::{SourceMap, SourceName, Span};

    /// The place of a report and the frames of its call stack are named
    /// from one reading of the file system for each file, however many
    /// errors the program catches: a name that was read is not read
    /// again. (The names are changed here behind the files' back, which
    /// a second reading would undo.)
    #[test]
    fn a_file_is_named_from_one_reading_for_every_error() {
        let mut sources = SourceMap::new();
        let main = sources.add(
            SourceName::Path("main.silt".into()),
            "fn main() { 1 }".into(),
        );
        let held = HeldProgramFiles {
            path: "main.silt".to_string(),
            sources: std::sync::Arc::new(sources),
            names: Default::default(),
            no_place: Default::default(),
        };
        let span = Span::point(main, 12);
        assert_eq!(held.frame(span), "main.silt:1:13");
        assert_eq!(held.frame(Span::BUILTIN), "main.silt:<unknown location>");
        for (name, _) in held.names.lock().values_mut() {
            *name = "read once".to_string();
        }
        assert_eq!(held.frame(span), "read once:1:13");
        assert_eq!(
            held.locate(span).map(|at| at.file).as_deref(),
            Some("read once")
        );
        assert!(held.no_place.get().is_some());
    }
}
