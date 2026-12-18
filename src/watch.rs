//! Watch mode: run a silt command, and run it again whenever a file of
//! the program changes.
//!
//! The command runs as a child process (the same `silt` binary without
//! `--watch`). The files watched are those of the program: every module
//! file the session's analysis of each entry reaches (an import that
//! names a missing file included, so creating it is a change), plus the
//! project's `silt.toml` and `silt.lock`. A change kills the child if it
//! is still running, then runs the command again, so a program that
//! never ends (a server) is reloaded too.
//!
//! For `silt check` and `silt test` of a directory, the directories the
//! command's walk of its files enters are watched too, each without its
//! subdirectories (`discovery_of`): a file created or removed there is a
//! change when the files found are others; a directory made or removed
//! there changes only what is watched.
//!
//! A change is a change of content: an event for a watched file whose
//! text is what it was when the command last started is ignored, and so
//! is an event for any other file. The watcher resolves the packages
//! under the command's lockfile policy before it reads the files, so the
//! lockfile the command would rewrite is rewritten first and is not a
//! change.

use std::collections::{BTreeMap, BTreeSet};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::Duration;

use notify::{RecursiveMode, Watcher};

use crate::manifest::Manifest;
use crate::session::{Config, LockPolicy, ProjectSetup, Session};

/// Banner printed when the command has finished, so the user knows the
/// watcher is armed for the next save. Test suites grep for
/// `[watch] Watching for changes` (substring) to detect the watcher's
/// signature output, so any future tweak should preserve that substring.
const WATCH_BANNER: &str = "\n[watch] Watching for changes...";

/// How long the watcher waits after a change for more of them (an editor
/// writes a file in several steps), so a save runs the command once.
const SETTLE: Duration = Duration::from_millis(100);

/// How often the watcher looks whether a running command has finished.
const POLL: Duration = Duration::from_millis(50);

/// Clear-screen + cursor-home escape sequence, gated on stderr being a
/// real terminal. When stderr is redirected (e.g. `silt run app.silt
/// --watch 2> watch.log`), this returns `""` so the literal escape bytes
/// (`^[[2J^[[H`) are never written into the log. Honors `NO_COLOR` for
/// parity with the rest of silt's terminal-control gating (see
/// `diagnostic::use_color`'s `is_terminal`-based color decision).
fn clear_screen_seq() -> &'static str {
    clear_screen_seq_for(
        std::env::var_os("NO_COLOR").as_deref(),
        std::io::IsTerminal::is_terminal(&std::io::stderr()),
    )
}

/// [`clear_screen_seq`] for `NO_COLOR` holding `no_color` (`None`: not
/// set) and stderr being a terminal or not. `NO_COLOR` counts when it is
/// not empty, as <https://no-color.org/> and `diagnostic::use_color` say.
fn clear_screen_seq_for(no_color: Option<&std::ffi::OsStr>, terminal: bool) -> &'static str {
    if no_color.is_some_and(|v| !v.is_empty()) || !terminal {
        ""
    } else {
        "\x1B[2J\x1B[H"
    }
}

/// The files of a program and what each held: a hash of its text, or
/// `None` for a file that cannot be read (a missing module). For a
/// command whose entries are discovered in directories (`silt check` and
/// `silt test` of a directory), what was found there.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct WatchSet {
    files: BTreeMap<PathBuf, Option<u64>>,
    discovery: Option<Discovered>,
}

/// The directories entries are discovered in (`given`), the directories
/// looked in for them (`discovery_of`), and the entries found.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Discovered {
    given: Vec<PathBuf>,
    dirs: BTreeSet<PathBuf>,
    entries: BTreeSet<PathBuf>,
}

/// The directories `silt check` and `silt test` look in for the files
/// of the directories `given`: each one given and every directory under
/// it that the walk of its files enters (`paths::enters_package_dir`).
/// A `target/`, `.git/`, `node_modules/` or package of its own, at any
/// depth, is not among them, so it costs no watch.
fn discovery_of(given: &[PathBuf]) -> BTreeSet<PathBuf> {
    let dirs = std::cell::RefCell::new(given.iter().cloned().collect::<BTreeSet<_>>());
    let enter = |path: &Path| {
        let enters = crate::cli::paths::enters_package_dir(path);
        if enters {
            dirs.borrow_mut().insert(path.to_path_buf());
        }
        enters
    };
    for dir in given {
        crate::file_discovery::files_under(dir, &enter, &|_| false);
    }
    dirs.into_inner()
}

impl WatchSet {
    /// The files `paths`, each with what it holds now.
    pub(crate) fn of(paths: impl IntoIterator<Item = PathBuf>) -> WatchSet {
        WatchSet {
            files: paths
                .into_iter()
                .map(|path| {
                    let content = content_hash(&path);
                    (path, content)
                })
                .collect(),
            discovery: None,
        }
    }

    /// The set, with `entries` discovered in the directories `given`: a
    /// `.silt` file or a directory created or removed where they are
    /// looked in (`discovery_of`) is looked at, and when the entries found
    /// there are no longer `entries`, that is a change. The directories
    /// looked in are those of the set `before` (the last run's, kept up
    /// to date by `rediscovered`) when it has them, else found now.
    pub(crate) fn discovered_in(
        mut self,
        given: Vec<PathBuf>,
        entries: BTreeSet<PathBuf>,
        before: Option<&WatchSet>,
    ) -> WatchSet {
        let kept = before.and_then(|set| set.discovery.as_ref());
        let dirs = match kept.filter(|found| found.given == given) {
            Some(found) => found.dirs.clone(),
            None => discovery_of(&given),
        };
        self.discovery = Some(Discovered {
            given,
            dirs,
            entries,
        });
        self
    }

    /// The files of the programs that start at `entries`: the files of
    /// each one's analysis, and its project's `silt.toml` and
    /// `silt.lock`. Each program's packages are resolved under `lock`,
    /// the policy of the command watched: a lockfile the command would
    /// rewrite is rewritten here, before the files are read, so the
    /// command's own rewrite is not a change.
    pub(crate) fn for_entries(entries: &[PathBuf], lock: LockPolicy) -> WatchSet {
        let mut paths = BTreeSet::new();
        for entry in entries {
            let entry = absolute(entry);
            let dir = entry
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from("."));
            let mut session = Session::new(Config {
                project: ProjectSetup::Discover(dir.clone()),
                lock,
                host: Vec::new(),
                builtins: crate::session::Builtins::All,
            });
            if let Ok(packages) = session.packages() {
                packages.lock.announce();
            }
            match session.open(&entry) {
                Ok(file) => {
                    session.analyze(file);
                    paths.extend(session.files(file).into_iter().map(|p| absolute(&p)));
                }
                Err(_) => {
                    paths.insert(entry.clone());
                }
            }
            if let Some(root) = Manifest::find(&dir) {
                paths.insert(root.join("silt.toml"));
                paths.insert(root.join("silt.lock"));
            }
        }
        WatchSet::of(paths)
    }

    /// The files of the set.
    #[cfg(test)]
    pub(crate) fn paths(&self) -> impl Iterator<Item = &Path> {
        self.files.keys().map(PathBuf::as_path)
    }

    /// Whether an event for `path` is to be looked at: a file of the set,
    /// or a `.silt` file or a directory (made, or one looked in removed)
    /// in a directory looked in for entries.
    pub(crate) fn concerns(&self, path: &Path) -> bool {
        let silt = crate::file_discovery::is_silt_file(path);
        self.files.contains_key(path)
            || self.discovery.as_ref().is_some_and(|found| {
                path.parent().is_some_and(|dir| found.dirs.contains(dir))
                    && (silt || path.is_dir() || found.dirs.contains(path))
            })
    }

    /// Whether a file of the set holds something else now than it did,
    /// or the entries discovered now (`entries()`) are others.
    pub(crate) fn changed(&self, entries: impl FnOnce() -> BTreeSet<PathBuf>) -> bool {
        self.files
            .iter()
            .any(|(path, content)| content_hash(path) != *content)
            || (self.discovery.as_ref()).is_some_and(|found| entries() != found.entries)
    }

    /// Whether an event for `path` can make or remove a directory looked
    /// in for entries: a directory made in one, or one of them.
    pub(crate) fn moves_a_directory(&self, path: &Path) -> bool {
        self.discovery.as_ref().is_some_and(|found| {
            found.dirs.contains(path)
                || (path.is_dir() && path.parent().is_some_and(|dir| found.dirs.contains(dir)))
        })
    }

    /// The set with the directories looked in for entries found again,
    /// when they are others (a directory made or removed): `None` when
    /// they are the same. Only the watches change, not the command's run.
    pub(crate) fn rediscovered(&self) -> Option<WatchSet> {
        let found = self.discovery.as_ref()?;
        let dirs = discovery_of(&found.given);
        (dirs != found.dirs).then(|| WatchSet {
            files: self.files.clone(),
            discovery: Some(Discovered {
                dirs,
                ..found.clone()
            }),
        })
    }

    /// The directories to watch, each without its subdirectories: the
    /// directories the files are in (so a file that an editor replaces,
    /// or that does not exist yet, is seen), and the directories looked
    /// in for entries.
    fn watches(&self) -> BTreeSet<PathBuf> {
        let parents = self.files.keys().filter_map(|p| p.parent());
        let dirs = self.discovery.iter().flat_map(|found| found.dirs.iter());
        parents
            .chain(dirs.map(PathBuf::as_path))
            .map(Path::to_path_buf)
            .collect()
    }
}

/// A hash of the text of the file at `path`, or `None` when it cannot be
/// read.
fn content_hash(path: &Path) -> Option<u64> {
    let bytes = std::fs::read(path).ok()?;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hasher);
    Some(hasher.finish())
}

/// `path` made absolute against the working directory, so it compares
/// equal to the paths file events carry.
fn absolute(path: &Path) -> PathBuf {
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    if let Ok(canonical) = path.canonicalize() {
        return canonical;
    }
    // A file that does not exist (a missing module, a file just removed):
    // its directory may.
    match (path.parent().map(Path::canonicalize), path.file_name()) {
        (Some(Ok(dir)), Some(name)) => dir.join(name),
        _ => path,
    }
}

/// The command a watcher runs and stops.
pub(crate) trait Runner {
    /// Start the command.
    fn start(&mut self);
    /// Whether the command started last has finished.
    fn finished(&mut self) -> bool;
    /// Stop the command if it is still running, and wait for it.
    fn stop(&mut self);
}

/// The process id of the command the watcher runs now; 0 when none
/// runs. The watcher's SIGTERM / SIGINT handler stops it.
#[cfg(unix)]
static RUNNING_CHILD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

/// How long the watcher waits, after a SIGINT, for the command it runs to
/// end by the same Ctrl-C before it sends SIGTERM: more than the second a
/// command takes to write out what its program printed
/// (`scheduler::LAST_WORDS`) and to report.
#[cfg(unix)]
const CTRL_C_GRACE: std::time::Duration = std::time::Duration::from_secs(3);

/// On SIGTERM or SIGINT, stop the command the watcher runs, wait for it,
/// and end the watcher by the same signal: killing the watcher leaves no
/// orphaned program behind, and its parent sees it die of the signal. A
/// signal the watcher was started with ignored stays ignored.
///
/// A SIGINT is most often a Ctrl-C at the terminal, which the command
/// got too: it is given [`CTRL_C_GRACE`] to end by it (`silt test` says
/// which test it stopped in) before it is sent SIGTERM, which would end
/// it before it has said so.
#[cfg(unix)]
fn forward_termination_to_the_child() {
    extern "C" fn on_signal(signal: libc::c_int) {
        let pid = RUNNING_CHILD.load(std::sync::atomic::Ordering::SeqCst);
        // SAFETY: kill(2), waitpid(2), nanosleep(2), signal(2) and
        // raise(3) are async-signal-safe.
        unsafe {
            // Whether the command has ended (or was reaped by the
            // watcher's own thread).
            let ended = |pid| libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) != 0;
            let mut gone = false;
            if pid > 0 && signal == libc::SIGINT {
                let step = libc::timespec {
                    tv_sec: 0,
                    tv_nsec: 10_000_000,
                };
                let steps = CTRL_C_GRACE.as_millis() / 10;
                for _ in 0..steps {
                    if ended(pid) {
                        gone = true;
                        break;
                    }
                    libc::nanosleep(&step, std::ptr::null_mut());
                }
            }
            if pid > 0 && !gone {
                libc::kill(pid, libc::SIGTERM);
                libc::waitpid(pid, std::ptr::null_mut(), 0);
            }
            libc::signal(signal, libc::SIG_DFL);
            libc::raise(signal);
        }
    }
    for signal in [libc::SIGTERM, libc::SIGINT] {
        // SAFETY: sigaction(2) with a zeroed, then filled, action; the
        // handler only makes async-signal-safe calls.
        unsafe {
            let mut old: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(signal, std::ptr::null(), &mut old) != 0
                || old.sa_sigaction == libc::SIG_IGN
            {
                continue;
            }
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(signal, &action, std::ptr::null_mut());
        }
    }
}

/// The `silt` binary run with `args`, as a child process.
struct ChildRunner {
    exe: PathBuf,
    args: Vec<String>,
    child: Option<Child>,
}

impl Runner for ChildRunner {
    fn start(&mut self) {
        eprint!("{}", clear_screen_seq());
        match Command::new(&self.exe).args(&self.args).spawn() {
            Ok(child) => {
                #[cfg(unix)]
                RUNNING_CHILD.store(
                    i32::try_from(child.id()).unwrap_or(0),
                    std::sync::atomic::Ordering::SeqCst,
                );
                self.child = Some(child);
            }
            Err(e) => eprintln!(
                "error: failed to run {}: {e}",
                crate::source::shown_path(&self.exe)
            ),
        }
    }

    fn finished(&mut self) -> bool {
        let finished = match &mut self.child {
            Some(child) => !matches!(child.try_wait(), Ok(None)),
            None => true,
        };
        // A reaped child's pid may be reused: the signal handler must not
        // signal it any more.
        #[cfg(unix)]
        if finished {
            RUNNING_CHILD.store(0, std::sync::atomic::Ordering::SeqCst);
        }
        finished
    }

    fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            #[cfg(unix)]
            RUNNING_CHILD.store(0, std::sync::atomic::Ordering::SeqCst);
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// What a watcher watches: the programs of a command.
pub(crate) struct Target {
    /// The entry files of the programs, found again before each run.
    pub entries: Box<dyn Fn() -> Vec<PathBuf>>,
    /// The directories the entries are discovered in, for `silt check`
    /// and `silt test` of a directory or of no path: a `.silt` file
    /// created or removed where they are looked in (`discovery_of`) is a
    /// change when the entries are others.
    pub discovery: Vec<PathBuf>,
    /// The lockfile policy of the command.
    pub lock: LockPolicy,
}

impl Target {
    /// The entries, as absolute paths.
    fn entry_set(&self) -> BTreeSet<PathBuf> {
        (self.entries)().iter().map(|p| absolute(p)).collect()
    }

    /// The files of the programs now (`before`: the set of the last run).
    fn watch_set(&self, before: Option<&WatchSet>) -> WatchSet {
        let entries = self.entry_set();
        let set = WatchSet::for_entries(&entries.iter().cloned().collect::<Vec<_>>(), self.lock);
        match self.discovery.is_empty() {
            false => set.discovered_in(
                self.discovery.iter().map(|d| absolute(d)).collect(),
                entries,
                before,
            ),
            true => set,
        }
    }
}

/// Run `silt <args>` and run it again on every change to the files of
/// the programs of `target`.
pub(crate) fn watch_and_rerun(target: Target, args: &[String]) {
    let (tx, rx) = mpsc::channel();
    // Creating the OS watcher can fail in restrictive environments: sandboxes
    // where inotify is disabled, read-only filesystems, containers that cap
    // file descriptors, or platforms where `notify`'s backend can't initialize.
    // Surface a helpful hint so users know they can fall back to a one-shot
    // compile instead of staring at a raw errno.
    let watcher_failed = |e: &dyn std::fmt::Display| -> ! {
        eprintln!(
            "error: failed to start file watcher: {e}. Try running without --watch to compile once."
        );
        std::process::exit(1);
    };
    let mut watcher =
        notify::recommended_watcher(move |res: notify::Result<notify::Event>| match res {
            Ok(event) => {
                if may_change_a_file(&event.kind) {
                    let _ = tx.send(event.paths);
                }
            }
            Err(e) => eprintln!("watch error: {e}"),
        })
        .unwrap_or_else(|e| watcher_failed(&e));

    let exe = std::env::current_exe().unwrap_or_else(|e| {
        eprintln!("error: failed to get executable path: {e}");
        std::process::exit(1);
    });
    let mut runner = ChildRunner {
        exe,
        args: args.to_vec(),
        child: None,
    };
    #[cfg(unix)]
    forward_termination_to_the_child();
    let mut watched: BTreeSet<PathBuf> = BTreeSet::new();
    // The directories last said to be unwatchable: said again only when
    // they are others.
    let mut said: BTreeSet<PathBuf> = BTreeSet::new();
    let mut first = true;
    run(
        &rx,
        |before| target.watch_set(before),
        || target.entry_set(),
        |set| {
            // One batch of changes: on macOS each change on its own
            // restarts the event stream, and events are lost meanwhile.
            let watches = set.watches();
            let mut batch = watcher.paths_mut();
            for dir in watched.difference(&watches) {
                let _ = batch.remove(dir);
            }
            watched.retain(|dir| watches.contains(dir));
            // A directory that does not exist (that of a missing module, a
            // `tests/` not made yet) cannot be watched now: it is tried
            // again next time. Those that exist and cannot be watched (the
            // OS limit) are said in one line, when they are others than
            // those said before.
            let mut added = Vec::new();
            let mut unwatchable = BTreeSet::new();
            let mut reason = None;
            let mut last_error = None;
            for dir in watches.difference(&watched) {
                match batch.add(dir, RecursiveMode::NonRecursive) {
                    Ok(()) => added.push(dir.clone()),
                    Err(e) => {
                        if dir.is_dir() {
                            unwatchable.insert(dir.clone());
                            reason.get_or_insert_with(|| reason_of(&e));
                        }
                        last_error = Some(e);
                    }
                }
            }
            match batch.commit() {
                Ok(()) => watched.extend(added),
                Err(e) => {
                    if !added.is_empty() {
                        reason.get_or_insert_with(|| reason_of(&e));
                    }
                    unwatchable.extend(added);
                    last_error = Some(e);
                }
            }
            // With nothing watched at all the watcher would never wake.
            if first && watched.is_empty() {
                match last_error {
                    Some(e) => watcher_failed(&e),
                    None => watcher_failed(&"there is no file to watch"),
                }
            }
            first = false;
            if let Some(reason) = reason
                && unwatchable != said
            {
                let dirs: Vec<PathBuf> = unwatchable.iter().cloned().collect();
                eprintln!("{}", unwatchable_line(&dirs, &reason));
            }
            said = unwatchable;
        },
        &mut runner,
        SETTLE,
    );
}

/// What the error `e` says, without the paths it is about.
fn reason_of(e: &notify::Error) -> String {
    let text = e.to_string();
    let about = format!(" about {:?}", e.paths);
    text.strip_suffix(&about).unwrap_or(&text).to_string()
}

/// The line that says the directories `dirs` exist and cannot be
/// watched, for the reason `reason`: one line for them all.
fn unwatchable_line(dirs: &[PathBuf], reason: &str) -> String {
    match dirs {
        [dir] => format!("watch error: cannot watch {}: {reason}", dir.display()),
        _ => format!(
            "watch error: cannot watch {} directories (the first: {}): {reason}",
            dirs.len(),
            dirs.first()
                .map_or(Path::new(""), PathBuf::as_path)
                .display()
        ),
    }
}

/// Whether an event of this kind can be a change of a file: every kind
/// but a file being opened. (On Linux the watcher is told of every open
/// of a watched file; the watcher's own reads, to see whether the files
/// changed, would wake it again and again.)
fn may_change_a_file(kind: &notify::EventKind) -> bool {
    use notify::event::{AccessKind, EventKind};
    !matches!(kind, EventKind::Access(AccessKind::Open(_)))
}

/// The watch loop. Before each run it takes the program's files
/// (`files`, given the set of the run before), has them watched
/// (`watch`), and starts the command. Each
/// item of `events` is the paths of one file event. An event the set
/// concerns, once `settle` has passed with no further event, has the
/// directories looked in for entries found again and watched when the
/// events name a directory, and is a change if the set changed (`entries`
/// gives the entries discovered now): the command is stopped and run
/// again. When `events` is closed, the command is stopped and the loop
/// returns.
pub(crate) fn run(
    events: &Receiver<Vec<PathBuf>>,
    mut files: impl FnMut(Option<&WatchSet>) -> WatchSet,
    mut entries: impl FnMut() -> BTreeSet<PathBuf>,
    mut watch: impl FnMut(&WatchSet),
    runner: &mut impl Runner,
    settle: Duration,
) {
    let mut before = None;
    loop {
        // The files are read before the command starts: a save made
        // while it runs is a change.
        let mut set = files(before.as_ref());
        watch(&set);
        runner.start();
        let mut finished = false;
        loop {
            let paths = if finished {
                match events.recv() {
                    Ok(paths) => paths,
                    Err(_) => return,
                }
            } else {
                match events.recv_timeout(POLL) {
                    Ok(paths) => paths,
                    Err(RecvTimeoutError::Timeout) => {
                        if runner.finished() {
                            finished = true;
                            eprintln!("{WATCH_BANNER}");
                        }
                        continue;
                    }
                    Err(RecvTimeoutError::Disconnected) => {
                        runner.stop();
                        return;
                    }
                }
            };
            if !paths.iter().any(|p| set.concerns(&absolute(p))) {
                continue;
            }
            // Let the writes settle, then take what arrived meanwhile.
            if !settle.is_zero() {
                std::thread::sleep(settle);
            }
            let mut paths = paths;
            while let Ok(more) = events.try_recv() {
                paths.extend(more);
            }
            // A directory made or removed where entries are looked for is
            // watched, or no longer, without a run of its own. (Only then
            // are the directories looked for again.)
            if paths.iter().any(|p| set.moves_a_directory(&absolute(p)))
                && let Some(found) = set.rediscovered()
            {
                set = found;
                watch(&set);
            }
            if set.changed(&mut entries) {
                runner.stop();
                break;
            }
        }
        before = Some(set);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc::Sender;

    // ── clear_screen_seq TTY guard ────────────────────────────────
    //
    // The clear-screen escape must not be written when stderr is
    // redirected. Under `cargo test` stderr is captured (not a terminal),
    // so the helper must return "".
    #[test]
    fn clear_screen_seq_empty_when_not_terminal() {
        assert_eq!(clear_screen_seq(), "");
    }

    /// An empty `NO_COLOR` does not count, as for colours. FAILS on the
    /// base: any `NO_COLOR`, an empty one too, left the screen as it was.
    #[test]
    fn an_empty_no_color_still_clears_a_terminal() {
        use std::ffi::OsStr;
        assert_eq!(clear_screen_seq_for(None, true), "\x1B[2J\x1B[H");
        assert_eq!(
            clear_screen_seq_for(Some(OsStr::new("")), true),
            "\x1B[2J\x1B[H"
        );
        assert_eq!(clear_screen_seq_for(Some(OsStr::new("1")), true), "");
        assert_eq!(clear_screen_seq_for(None, false), "");
    }

    /// An open of a file changes nothing; a write, a creation, a removal
    /// or a rename may. (notify 8 reports opens on Linux: the watcher's
    /// own reads then woke it without end, and it never said it was
    /// watching.)
    #[test]
    fn an_open_of_a_file_is_no_change() {
        use notify::event::{
            AccessKind, AccessMode, CreateKind, DataChange, EventKind, ModifyKind, RemoveKind,
            RenameMode,
        };
        assert!(!may_change_a_file(&EventKind::Access(AccessKind::Open(
            AccessMode::Any
        ))));
        for kind in [
            EventKind::Access(AccessKind::Close(AccessMode::Write)),
            EventKind::Create(CreateKind::File),
            EventKind::Modify(ModifyKind::Data(DataChange::Any)),
            EventKind::Modify(ModifyKind::Name(RenameMode::Both)),
            EventKind::Remove(RemoveKind::File),
            EventKind::Any,
        ] {
            assert!(may_change_a_file(&kind), "{kind:?}");
        }
    }

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    /// A fresh directory for one test.
    fn temp_dir() -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("silt_watch_unit_{}_{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    /// A runner that records what the loop does with it and, when the
    /// `n`th run starts, does what `on_start(n)` says: edits files and
    /// sends the events an OS watcher would, or closes the events.
    struct Script {
        log: Vec<String>,
        runs: usize,
        running: bool,
        on_start: Box<dyn FnMut(usize)>,
    }

    impl Runner for Script {
        fn start(&mut self) {
            self.runs += 1;
            self.running = true;
            self.log.push(format!("start {}", self.runs));
            (self.on_start)(self.runs);
        }
        fn finished(&mut self) -> bool {
            !self.running
        }
        fn stop(&mut self) {
            if self.running {
                self.log.push(format!("kill {}", self.runs));
            }
            self.running = false;
        }
    }

    /// Run the loop over the files `paths` with a script: the events
    /// channel is closed after the run `last` starts.
    fn drive(
        paths: Vec<PathBuf>,
        last: usize,
        step: impl FnMut(usize, &Sender<Vec<PathBuf>>) + 'static,
    ) -> Vec<String> {
        drive_with(
            move |_| WatchSet::of(paths.clone()),
            BTreeSet::new,
            last,
            step,
        )
    }

    /// [`drive`] with the set taken by `files` and the entries
    /// discovered now given by `entries`.
    fn drive_with(
        files: impl FnMut(Option<&WatchSet>) -> WatchSet,
        entries: impl FnMut() -> BTreeSet<PathBuf>,
        last: usize,
        mut step: impl FnMut(usize, &Sender<Vec<PathBuf>>) + 'static,
    ) -> Vec<String> {
        let (tx, rx) = mpsc::channel();
        let mut tx = Some(tx);
        let mut runner = Script {
            log: Vec::new(),
            runs: 0,
            running: false,
            on_start: Box::new(move |n| {
                if let Some(sender) = &tx {
                    step(n, sender);
                }
                if n >= last {
                    tx = None;
                }
            }),
        };
        run(&rx, files, entries, |_| {}, &mut runner, Duration::ZERO);
        runner.log
    }

    #[test]
    fn a_change_while_the_command_runs_kills_it_before_the_rerun() {
        let dir = temp_dir();
        let main = dir.join("main.silt");
        std::fs::write(&main, "v1").unwrap();
        let edited = main.clone();
        let log = drive(vec![main], 2, move |n, tx| {
            if n == 1 {
                std::fs::write(&edited, "v2").unwrap();
                tx.send(vec![edited.clone()]).unwrap();
            }
        });
        assert_eq!(log, ["start 1", "kill 1", "start 2", "kill 2"]);
    }

    #[test]
    fn an_event_for_a_file_outside_the_set_is_ignored() {
        let dir = temp_dir();
        let main = dir.join("main.silt");
        let notes = dir.join("notes.silt");
        std::fs::write(&main, "v1").unwrap();
        let log = drive(vec![main], 1, move |_, tx| {
            std::fs::write(&notes, "x").unwrap();
            tx.send(vec![notes.clone()]).unwrap();
        });
        assert_eq!(log, ["start 1", "kill 1"]);
    }

    #[test]
    fn an_event_with_the_same_content_is_ignored() {
        let dir = temp_dir();
        let main = dir.join("main.silt");
        std::fs::write(&main, "v1").unwrap();
        let touched = main.clone();
        let log = drive(vec![main], 1, move |_, tx| {
            std::fs::write(&touched, "v1").unwrap();
            tx.send(vec![touched.clone()]).unwrap();
        });
        assert_eq!(log, ["start 1", "kill 1"]);
    }

    #[test]
    fn creating_a_missing_watched_file_is_a_change() {
        let dir = temp_dir();
        let util = dir.join("util.silt");
        let created = util.clone();
        let log = drive(vec![util], 2, move |n, tx| {
            if n == 1 {
                std::fs::write(&created, "pub fn f() { 1 }").unwrap();
                tx.send(vec![created.clone()]).unwrap();
            }
        });
        assert_eq!(log, ["start 1", "kill 1", "start 2", "kill 2"]);
    }

    #[test]
    fn a_finished_command_is_not_killed_on_change() {
        let dir = temp_dir();
        let main = dir.join("main.silt");
        std::fs::write(&main, "v1").unwrap();
        let (tx, rx) = mpsc::channel();
        let edited = main.clone();
        let mut runner = Script {
            log: Vec::new(),
            runs: 0,
            running: false,
            on_start: Box::new(|_| {}),
        };
        // The command finishes at once: the loop sees that, then the
        // edit, then the end of the events.
        let mut tx = Some(tx);
        let mut first = true;
        run(
            &rx,
            |_| WatchSet::of(vec![main.clone()]),
            BTreeSet::new,
            |_| {},
            &mut FinishingRunner {
                inner: &mut runner,
                on_finished: Box::new(move || {
                    if first {
                        first = false;
                        std::fs::write(&edited, "v2").unwrap();
                        tx.as_ref().unwrap().send(vec![edited.clone()]).unwrap();
                    } else {
                        tx = None;
                    }
                }),
            },
            Duration::ZERO,
        );
        assert_eq!(runner.log, ["start 1", "start 2"]);
    }

    /// A runner whose command finishes as soon as it starts, and that
    /// calls `on_finished` when the loop sees that.
    struct FinishingRunner<'a> {
        inner: &'a mut Script,
        on_finished: Box<dyn FnMut()>,
    }

    impl Runner for FinishingRunner<'_> {
        fn start(&mut self) {
            self.inner.start();
            self.inner.running = false;
        }
        fn finished(&mut self) -> bool {
            (self.on_finished)();
            true
        }
        fn stop(&mut self) {
            self.inner.stop();
        }
    }

    #[test]
    fn the_set_is_the_files_of_the_analysis_and_the_project_files() {
        let dir = temp_dir();
        std::fs::write(
            dir.join("silt.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        let src = dir.join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            src.join("main.silt"),
            "import util\nimport missing\nfn main() { util.f() }\n",
        )
        .unwrap();
        std::fs::write(src.join("util.silt"), "pub fn f() { 1 }\n").unwrap();
        std::fs::write(src.join("other.silt"), "pub fn g() { 1 }\n").unwrap();
        let set = WatchSet::for_entries(&[src.join("main.silt")], LockPolicy::ReadOnly);
        let paths: Vec<&Path> = set.paths().collect();
        assert_eq!(
            paths,
            [
                dir.join("silt.lock").as_path(),
                dir.join("silt.toml").as_path(),
                src.join("main.silt").as_path(),
                src.join("missing.silt").as_path(),
                src.join("util.silt").as_path(),
            ]
        );
    }

    /// The test files under `dir`, as `silt test` finds them.
    fn test_files(dir: &Path) -> BTreeSet<PathBuf> {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.to_string_lossy().ends_with("_test.silt"))
            .collect()
    }

    /// The set of a `silt test` over `dir`: its test files, discovered.
    fn test_set(dir: &Path) -> WatchSet {
        let entries = test_files(dir);
        WatchSet::of(entries.clone()).discovered_in(vec![dir.to_path_buf()], entries, None)
    }

    #[test]
    fn a_new_test_file_is_a_change() {
        let dir = temp_dir();
        std::fs::write(dir.join("a_test.silt"), "fn test_a() { () }").unwrap();
        let (set_dir, entries_dir, step_dir) = (dir.clone(), dir.clone(), dir.clone());
        let log = drive_with(
            move |_| test_set(&set_dir),
            move || test_files(&entries_dir),
            2,
            move |n, tx| {
                if n == 1 {
                    let b = step_dir.join("b_test.silt");
                    std::fs::write(&b, "fn test_b() { () }").unwrap();
                    tx.send(vec![b]).unwrap();
                }
            },
        );
        assert_eq!(log, ["start 1", "kill 1", "start 2", "kill 2"]);
    }

    #[test]
    fn a_removed_test_file_is_a_change() {
        let dir = temp_dir();
        std::fs::write(dir.join("a_test.silt"), "fn test_a() { () }").unwrap();
        std::fs::write(dir.join("b_test.silt"), "fn test_b() { () }").unwrap();
        let (set_dir, entries_dir, step_dir) = (dir.clone(), dir.clone(), dir.clone());
        let log = drive_with(
            move |_| test_set(&set_dir),
            move || test_files(&entries_dir),
            2,
            move |n, tx| {
                if n == 1 {
                    let b = step_dir.join("b_test.silt");
                    std::fs::remove_file(&b).unwrap();
                    tx.send(vec![b]).unwrap();
                }
            },
        );
        assert_eq!(log, ["start 1", "kill 1", "start 2", "kill 2"]);
    }

    #[test]
    fn a_first_test_file_in_an_empty_directory_is_a_change() {
        let dir = temp_dir();
        let (set_dir, entries_dir, step_dir) = (dir.clone(), dir.clone(), dir.clone());
        let log = drive_with(
            move |_| test_set(&set_dir),
            move || test_files(&entries_dir),
            2,
            move |n, tx| {
                if n == 1 {
                    let a = step_dir.join("a_test.silt");
                    std::fs::write(&a, "fn test_a() { () }").unwrap();
                    tx.send(vec![a]).unwrap();
                }
            },
        );
        assert_eq!(log, ["start 1", "kill 1", "start 2", "kill 2"]);
        // And the empty directory is watched, so the event comes.
        let watches = test_set(&temp_dir()).watches();
        assert_eq!(watches.len(), 1);
    }

    /// A package's files are found in the directories the walk of them
    /// enters, and only those are watched, each without its
    /// subdirectories: a tree the walk skips (a `target/`, a `.git/`, a
    /// package of its own, a fuzz corpus), at any depth, costs no OS
    /// watch. FAILS on a watch of a directory with its subdirectories.
    #[test]
    fn a_tree_the_walk_of_a_package_skips_is_not_watched() {
        let dir = temp_dir();
        std::fs::write(dir.join("silt.toml"), "[package]\nname = \"app\"\n").unwrap();
        for sub in ["src", "examples/deep", ".git/objects", "fuzz/corpus/ft"] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
        }
        std::fs::create_dir_all(dir.join("examples").join("pkg2").join("src")).unwrap();
        std::fs::write(dir.join("examples").join("pkg2").join("silt.toml"), "").unwrap();
        std::fs::write(dir.join("src").join("main.silt"), "fn main() { 1 }\n").unwrap();
        for n in 0..100 {
            std::fs::create_dir_all(dir.join("target").join(format!("d{n}"))).unwrap();
            let below = dir.join("examples").join("target").join(format!("d{n}"));
            std::fs::create_dir_all(below).unwrap();
        }
        let files = [dir.join("silt.toml"), dir.join("src").join("main.silt")];
        let entries = BTreeSet::from([dir.join("src").join("main.silt")]);
        let set = WatchSet::of(files).discovered_in(vec![dir.clone()], entries.clone(), None);
        let expected = BTreeSet::from([
            dir.clone(),
            dir.join("examples"),
            dir.join("examples").join("deep"),
            dir.join("fuzz"),
            dir.join("src"),
        ]);
        assert_eq!(set.watches(), expected);
        // A `.silt` file in a directory the walk enters is looked at; one
        // in a skipped tree is not.
        assert!(set.concerns(&dir.join("examples").join("deep").join("x_test.silt")));
        assert!(set.concerns(&dir.join("a_test.silt")));
        let skipped = dir
            .join("examples")
            .join("target")
            .join("d1")
            .join("x.silt");
        assert!(!set.concerns(&skipped));
        // A directory made where the walk goes is looked at: it is
        // watched from then on, and it is no change of what was found.
        let new = dir.join("examples").join("new");
        std::fs::create_dir_all(&new).unwrap();
        assert!(set.concerns(&new));
        assert!(!set.changed(|| entries.clone()));
        let found = set.rediscovered().expect("examples/new is looked in");
        assert!(found.watches().contains(&new));
        // One made in a skipped tree changes nothing.
        std::fs::create_dir_all(dir.join("target").join("more")).unwrap();
        assert!(found.rediscovered().is_none());
        // The next run keeps the directories looked in: it walks nothing.
        let later = dir.join("later");
        std::fs::create_dir_all(&later).unwrap();
        let next =
            |before| WatchSet::of([]).discovered_in(vec![dir.clone()], BTreeSet::new(), before);
        assert!(!next(Some(&found)).watches().contains(&later));
        assert!(next(None).watches().contains(&later));
    }

    /// A directory made where entries are looked for is watched without a
    /// run of the command.
    #[test]
    fn a_new_directory_is_watched_without_a_rerun() {
        let dir = temp_dir();
        std::fs::write(dir.join("a_test.silt"), "fn test_a() { () }").unwrap();
        let (set_dir, entries_dir, step_dir) = (dir.clone(), dir.clone(), dir.clone());
        let (tx, rx) = mpsc::channel();
        let mut tx = Some(tx);
        let mut runner = Script {
            log: Vec::new(),
            runs: 0,
            running: false,
            on_start: Box::new(move |_| {
                let new = step_dir.join("new");
                std::fs::create_dir_all(&new).unwrap();
                if let Some(sender) = tx.take() {
                    sender.send(vec![new]).unwrap();
                }
            }),
        };
        let mut watched = Vec::new();
        run(
            &rx,
            move |_| test_set(&set_dir),
            move || test_files(&entries_dir),
            |set| watched.push(set.watches().len()),
            &mut runner,
            Duration::ZERO,
        );
        assert_eq!(runner.log, ["start 1", "kill 1"]);
        assert_eq!(watched, [1, 2]);
    }

    /// Directories that cannot be watched are said in one line: how many
    /// and the first, with the reason, without the paths of the error.
    #[test]
    fn unwatchable_directories_are_said_in_one_line() {
        let dirs = [PathBuf::from("a"), PathBuf::from("b"), PathBuf::from("c")];
        let error = notify::Error::new(notify::ErrorKind::MaxFilesWatch).add_path(dirs[0].clone());
        let reason = reason_of(&error);
        assert_eq!(reason, "OS file watch limit reached.");
        let line = unwatchable_line(&dirs, &reason);
        assert_eq!(
            line,
            "watch error: cannot watch 3 directories (the first: a): OS file watch limit reached."
        );
        assert!(!line.contains('\n'));
        assert_eq!(
            unwatchable_line(&dirs[..1], &reason),
            "watch error: cannot watch a: OS file watch limit reached."
        );
    }

    /// An event of a file looks for no new directory: one made meanwhile
    /// is watched only after an event that names it, or the next run.
    #[test]
    fn a_file_event_does_not_look_for_directories() {
        let dir = temp_dir();
        std::fs::write(dir.join("a_test.silt"), "fn test_a() { () }").unwrap();
        let (set_dir, entries_dir, step_dir) = (dir.clone(), dir.clone(), dir.clone());
        let (tx, rx) = mpsc::channel();
        let mut tx = Some(tx);
        let mut runner = Script {
            log: Vec::new(),
            runs: 0,
            running: false,
            on_start: Box::new(move |_| {
                std::fs::create_dir_all(step_dir.join("new")).unwrap();
                let helper = step_dir.join("helper.silt");
                std::fs::write(&helper, "pub fn h() { 1 }").unwrap();
                if let Some(sender) = tx.take() {
                    sender.send(vec![helper]).unwrap();
                }
            }),
        };
        let mut watched = Vec::new();
        run(
            &rx,
            move |_| test_set(&set_dir),
            move || test_files(&entries_dir),
            |set| watched.push(set.watches().len()),
            &mut runner,
            Duration::ZERO,
        );
        assert_eq!(runner.log, ["start 1", "kill 1"]);
        assert_eq!(watched, [1]);
    }

    #[test]
    fn a_new_silt_file_that_is_not_a_test_is_not_a_change() {
        let dir = temp_dir();
        std::fs::write(dir.join("a_test.silt"), "fn test_a() { () }").unwrap();
        let (set_dir, entries_dir, step_dir) = (dir.clone(), dir.clone(), dir.clone());
        let log = drive_with(
            move |_| test_set(&set_dir),
            move || test_files(&entries_dir),
            1,
            move |_, tx| {
                let helper = step_dir.join("helper.silt");
                std::fs::write(&helper, "pub fn h() { 1 }").unwrap();
                tx.send(vec![helper]).unwrap();
            },
        );
        assert_eq!(log, ["start 1", "kill 1"]);
    }

    #[test]
    fn the_lockfile_is_brought_up_to_date_before_the_files_are_read() {
        let dir = temp_dir();
        std::fs::write(
            dir.join("silt.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        let src = dir.join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("main.silt"), "fn main() { let _ = 1 }\n").unwrap();
        let lock = dir.join("silt.lock");
        assert!(!lock.exists());
        // Under the policy of `run`, the watcher's analysis writes the
        // lock the command would write, then reads the files: the
        // command finds the lock up to date and the set unchanged.
        let set = WatchSet::for_entries(&[src.join("main.silt")], LockPolicy::Update);
        assert!(lock.exists(), "the watcher's analysis writes silt.lock");
        assert!(set.paths().any(|p| p == lock));
        assert!(!set.changed(BTreeSet::new));
    }
}
