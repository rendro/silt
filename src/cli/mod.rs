//! The `silt` command, inside the library: the binary (src/main.rs)
//! calls [`main`] and adds only the allocator. Nothing here is part of
//! what the crate promises.
//!
//! Each subcommand owns its parsing, help text, and implementation in a
//! dedicated submodule under `crate::cli`. [`main`] decodes the top-level
//! subcommand and delegates to the matching `cli::<subcmd>::dispatch`
//! function.
//!
//! Shared plumbing lives in the non-subcommand modules:
//!   - `package` — manifest/lockfile discovery.
//!   - `paths` — filesystem path helpers, and the session of an entry
//!     file (`silt run|check|disasm|test` each drive it themselves).
//!   - `help` — usage banners and the top-level `--help` text.
//!   - `features` — `cfg!(feature = ...)` list for the help footer.
//!   - `watch` — what `--watch` of `run`, `check`, `test` and `disasm`
//!     watches.

/// What the commands and the REPL write on stdout goes through [`say`]:
/// std's macro of the name panics where the write fails (a full disk),
/// which the `silt` command would tell as a bug in silt.
macro_rules! print {
    ($($text:tt)*) => { $crate::cli::say(&format!($($text)*)) };
}

/// `print!` with a line end.
macro_rules! println {
    () => { $crate::cli::say("\n") };
    ($($text:tt)*) => { $crate::cli::say(&(format!($($text)*) + "\n")) };
}
#[cfg(feature = "repl")]
pub(crate) use println;

pub(crate) mod add;
pub(crate) mod check;
pub(crate) mod disasm;
pub(crate) mod features;
pub(crate) mod fmt;
pub(crate) mod help;
pub(crate) mod init;
pub(crate) mod lsp;
pub(crate) mod package;
pub(crate) mod paths;
pub(crate) mod remove;
pub(crate) mod repl;
pub(crate) mod run;
pub(crate) mod self_update;
pub(crate) mod test;
pub(crate) mod update;
pub(crate) mod watch;

use std::env;
use std::process;

use help::{GLOBAL_FLAGS, usage_text};

// Windows defaults to a 1 MiB main-thread stack which is too tight for
// silt's recursive walks (type canonicalization, the structural judgement,
// supertrait obligation chasing).
// Linux/macOS default to 8 MiB. Spawn the entire dispatcher on a worker
// thread with an explicit reserve so the build behaves identically
// across platforms — same trick rustc uses.
//
// The reserve is 256 MiB, not 8 MiB. The typechecker's and
// compiler's expression walkers recurse per AST level, and a
// left-leaning binop chain (`1 + 1 + ...`) nests one level per term —
// in a debug build each level costs tens of KiB of stack, so an
// 8 MiB reserve aborted (`fatal runtime error: stack overflow`) on
// chains of only ~250 terms. 256 MiB is *virtual* address space:
// pages are only committed as they are actually touched, so the
// steady-state memory cost is unchanged while deep-but-legitimate
// programs (multi-thousand-term chains, very wide records) check and run instead of aborting. All checking/compiling
// entry points (run / check / disasm / test / repl / lsp) and `silt fmt` execute on
// this thread; `--watch` re-invokes the binary as a subprocess whose
// own silt-main gets the same reserve.
//
// Expressed as 32 × the 8 MiB that Linux and macOS give a main thread;
// the golden case cli/run/main_stack_size_lock_tests__aliased_import_*
// needs at least those 8 MiB on Windows.
const SILT_STACK_SIZE: usize = 32 * 8 * 1024 * 1024;

/// Let the process have more files and connections open than the system
/// gives it at first, as far as it may itself: the soft limit is 1,024 on
/// most Linux systems and 256 on macOS, kept low for programs that use
/// `select`, and the servers of a program alone may keep 1,024
/// connections. At most [`DESCRIPTORS`]: a program that silt starts
/// inherits the limit, and macOS takes no more than that. (Such are git,
/// curl and tar, today. A builtin that starts any program would have to
/// give it the limit as it was.)
#[cfg(unix)]
fn raise_descriptor_limit() {
    const DESCRIPTORS: libc::rlim_t = 10_240;
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: both calls read or fill the `rlimit` they are given, and
    // fail without harm: the limit then stays what it is.
    unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) == 0 {
            let most = limit.rlim_max.min(DESCRIPTORS);
            if limit.rlim_cur < most {
                limit.rlim_cur = most;
                libc::setrlimit(libc::RLIMIT_NOFILE, &limit);
            }
        }
    }
}

/// The `silt` command: what the binary (src/main.rs) runs. No part of
/// what the crate promises.
pub fn main() {
    // Restore the default SIGPIPE disposition before anything
    // writes to stdout or spawns a thread. The Rust runtime sets SIGPIPE
    // to ignored, which turns writes to a closed pipe into EPIPE errors
    // that `println!` converts into a panic — so `silt run loud.silt |
    // head -2` spewed a raw "failed printing to stdout: Broken pipe"
    // panic (and `silt disasm … | head` exited 101). With SIG_DFL the
    // process dies quietly on SIGPIPE like every other unix CLI.
    // A SIGPIPE blocked by the parent (the mask is inherited across
    // exec) would turn the signal into EPIPE again: it is unblocked too.
    // `print` and `println` also end the process quietly on EPIPE.
    // SAFETY: no other thread exists yet, so changing the process's
    // signal disposition and this thread's mask races with nothing; the
    // set is a zeroed `sigset_t`, initialised by `sigemptyset` before
    // it is read, and every pointer passed is valid or null.
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGPIPE);
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
    }

    #[cfg(unix)]
    raise_descriptor_limit();

    // An argument that is not Unicode is no file, flag or text silt can
    // take (`env::args` would panic on it): a usage error. The program's
    // own name is only ever shown.
    let mut args: Vec<String> = Vec::new();
    for (at, arg) in env::args_os().enumerate() {
        match arg.into_string() {
            Ok(arg) => args.push(arg),
            Err(arg) if at == 0 => args.push(arg.to_string_lossy().into_owned()),
            Err(arg) => {
                eprintln!("error: silt: argument {at} is not valid Unicode: {arg:?}");
                process::exit(1);
            }
        }
    }
    let join = std::thread::Builder::new()
        .name("silt-main".into())
        .stack_size(SILT_STACK_SIZE)
        .spawn(move || {
            // The process is silt's own: a panic of this thread (the
            // checker, the compiler, the VM on the program's thread) or
            // of a thread of a program's runtime is a bug in silt, and
            // ends the process where it is raised; an embedder would get
            // the panic.
            crate::scheduler::exit_on_panic();
            run_main(args)
        })
        .expect("spawning silt main worker thread");
    // A panic that still reaches the top of silt's own thread was
    // raised on a thread that is not silt's and passed on (the
    // formatter's), or was to unwind (the REPL's line editor): it ends
    // the process here, in the same way.
    // A command that returned may have left threads of a runtime
    // behind: if one of them is ending the process with the internal
    // error, that is how it ends.
    match join.join() {
        Ok(()) => crate::scheduler::exit_with_status(0),
        Err(payload) => crate::scheduler::exit_with_internal_error(&payload),
    }
}

fn run_main(args: Vec<String>) {
    if args.len() < 2 {
        eprint!("{}", usage_text());
        process::exit(1);
    }

    match args[1].as_str() {
        // `-v` is the lowercase long-form convention some UNIX tools accept
        // for `--version`. silt has no verbose flag, so treating `-v` as a
        // synonym for `--version` / `-V` is unambiguous here.
        "--version" | "-V" | "-v" => {
            println!("silt {}", crate::VERSION);
            process::exit(0);
        }
        "--help" | "-h" => {
            print!("{}", usage_text());
            process::exit(0);
        }
        // `--watch` is a flag of the commands that run again on a change
        // (each reads it among its own flags: `cli::watch_flag`).
        "--watch" | "-w" => watch_before_the_command(&args),
        // `silt help` with no extra args mirrors `silt --help`. With a
        // trailing token (`silt help fmt`) it drills into the
        // per-subcommand help by re-dispatching as `silt <cmd> --help`.
        // This matches the convention from cargo / git / rustup so users
        // who type `silt help <X>` reflexively get what they expect
        // instead of the global banner.
        "help" => {
            // (`silt help --watch`: `help` is the command given.)
            if args.get(2).is_some_and(|sub| is_watch_flag(sub)) {
                refuse_watch("help");
            }
            if args.len() >= 3 {
                let sub = args[2].clone();
                let mut forwarded: Vec<String> = Vec::with_capacity(3 + args.len() - 3);
                forwarded.push(args[0].clone());
                forwarded.push(sub);
                forwarded.push("--help".to_string());
                // Pass through any extra trailing tokens — most
                // subcommands ignore them after `--help`, but keeping
                // them lets future per-subcommand `help <topic>`
                // routing work without another touch here.
                for extra in &args[3..] {
                    forwarded.push(extra.clone());
                }
                run_main(forwarded);
                return;
            }
            print!("{}", usage_text());
            process::exit(0);
        }
        name => match COMMANDS.iter().find(|(command, _)| *command == name) {
            Some((_, dispatch)) => dispatch(&args),
            // A file is run by `silt run`, with what follows it.
            None if name.ends_with(".silt") => help::file_is_no_command(name, &args[1..]),
            None => {
                eprintln!(
                    "error: silt: unknown command '{}'",
                    crate::git::escape_for_display(name)
                );
                if let Some(suggestion) = suggest_subcommand(name) {
                    eprintln!("  Did you mean '{suggestion}'?");
                }
                eprintln!("Run 'silt' with no arguments to see available commands.");
                process::exit(1);
            }
        },
    }
}

/// The commands of `silt`, each with what runs it: the one list of them.
/// `run_main` dispatches by it, the "did you mean" hint of an unknown
/// command searches it, and the usage text has a row for each of them
/// and for no other (a test of `help` holds that). The order is the
/// hint's: of two commands as close to a typo, the first is named.
pub(crate) const COMMANDS: &[(&str, fn(&[String]))] = &[
    ("run", run::dispatch),
    ("disasm", disasm::dispatch),
    ("test", test::dispatch),
    ("check", check::dispatch),
    ("lsp", lsp::dispatch),
    ("repl", repl::dispatch),
    ("fmt", fmt::dispatch),
    ("init", init::dispatch),
    ("self-update", self_update::dispatch),
    // Regenerates the lock of the package's dependencies.
    ("update", update::dispatch),
    // `silt add <name> --path <path>` or `silt add <name> --git <url>
    // (--rev|--branch|--tag) <ref>`: a dependency into `silt.toml`, and
    // `silt.lock` regenerated.
    ("add", add::dispatch),
    // A dependency out of `silt.toml`, and `silt.lock` regenerated.
    ("remove", remove::dispatch),
];

/// The commands that run again on a change, each with its reader of
/// arguments: each takes `--watch` (`-w`) among its own flags
/// ([`watch_flag`]). The one list of them: the usage errors of
/// `--watch` name them from it, and `silt -w <command> ...` has the
/// command line it suggests read by the command's reader first.
pub(crate) const WATCHING: &[(&str, fn(&[String]))] = &[
    ("run", |args| {
        let _ = run::arguments(args);
    }),
    ("check", |args| {
        let _ = check::arguments(args);
    }),
    ("test", |args| {
        let _ = test::arguments(args);
    }),
    ("disasm", |args| {
        let _ = disasm::arguments(args);
    }),
];

/// The commands of [`WATCHING`], as a usage error lists them.
fn watching() -> String {
    let names: Vec<&str> = WATCHING.iter().map(|(command, _)| *command).collect();
    names.join(", ")
}

/// The usage error of `--watch` given with no command that takes it:
/// exit 1.
fn watch_needs_a_command() -> ! {
    eprintln!(
        "error: silt: --watch requires a runnable subcommand ({})",
        watching()
    );
    process::exit(1);
}

/// The usage error of `--watch` given to `silt <command>` (or `silt
/// <flag>`), which does not take it: exit 1.
fn refuse_watch(command: &str) -> ! {
    eprintln!("error: silt {command}: {}", no_watch());
    process::exit(1);
}

/// What a usage error says of `--watch` given to a command that does not
/// take it.
fn no_watch() -> String {
    format!("does not support --watch (only {} do)", watching())
}

/// `silt --watch ...`: the flag before any command. A file after it is
/// run by `silt run`, and a command that runs again on a change takes
/// the flag after its name: either way the command to write keeps the
/// other arguments in their places. That command line is read by the
/// command's own reader first, so a usage error in it is told as the
/// command tells it, and no command is suggested that would be refused.
/// Another command, or a flag of `silt` itself, does not take it.
fn watch_before_the_command(args: &[String]) -> ! {
    let Some((at, next)) = (args.iter().enumerate().skip(2)).find(|(_, arg)| !is_watch_flag(arg))
    else {
        watch_needs_a_command();
    };
    if next.ends_with(".silt") {
        help::file_is_no_command(next, &args[1..]);
    }
    if let Some((_, reader)) = WATCHING.iter().find(|(command, _)| command == next) {
        // The command's name first, then the rest as they were given, the
        // flag once.
        let rest = (args.iter().enumerate().skip(1))
            .filter(|&(i, arg)| i != at && (i == 1 || !is_watch_flag(arg)));
        let written: Vec<String> = [args[0].clone(), next.clone()]
            .into_iter()
            .chain(rest.map(|(_, arg)| arg.clone()))
            .collect();
        // (`--help` there shows the command's help, as it does.)
        if !help::asks_for_help(&written[2..]) {
            reader(&written);
        }
        eprintln!("error: silt: --watch is a flag of 'silt {next}': write it after the command");
        if written[1..].iter().all(|arg| pasteable_arg(arg)) {
            eprintln!("  Did you mean 'silt {}'?", written[1..].join(" "));
        }
        process::exit(1);
    }
    let named = COMMANDS.iter().any(|(command, _)| command == next);
    if named || GLOBAL_FLAGS.contains(&next.as_str()) {
        refuse_watch(next);
    }
    watch_needs_a_command();
}

/// Find the closest valid token to `typo` within edit distance 2.
/// Returns `None` if no candidate is within that distance — in which
/// case the caller should suppress the suggestion line entirely rather
/// than offer a wildly unrelated command.
///
/// If `typo` starts with `-` we search the recognized global flag
/// list (`--version`, `--help`, …); otherwise we search the
/// subcommand list. Mixing the two pools would let `silt run` get
/// suggested for `silt -ru` (edit distance 2 to `--run`-shaped flags),
/// which is more confusing than helpful.
fn suggest_subcommand(typo: &str) -> Option<&'static str> {
    let commands: Vec<&'static str> = COMMANDS.iter().map(|(name, _)| *name).collect();
    let pool: &[&'static str] = if typo.starts_with('-') {
        GLOBAL_FLAGS
    } else {
        &commands
    };
    let mut best: Option<(&'static str, usize)> = None;
    for &candidate in pool {
        let d = crate::text::edit_distance(typo, candidate);
        if d <= 2 {
            match best {
                Some((_, bd)) if d >= bd => {}
                _ => best = Some((candidate, d)),
            }
        }
    }
    best.map(|(name, _)| name)
}

/// The usage error of a flag given twice to `silt <command>`: exit 1.
pub(crate) fn once_only(command: &str, flag: &str) -> ! {
    let command = match command {
        "" => "silt".to_string(),
        command => format!("silt {command}"),
    };
    eprintln!("error: {command}: {flag} was specified more than once");
    std::process::exit(1);
}

/// A usage error of `silt <command>`: the message, then where the usage
/// is; exit 1.
pub(crate) fn usage_error(command: &str, message: &str) -> ! {
    eprintln!("error: silt {command}: {message}");
    eprintln!("Run 'silt {command} --help' for usage.");
    std::process::exit(1);
}

/// What a usage error says of `flag`, a flag the command does not take,
/// with the flag it most likely stands for: `near` pairs misspellings
/// with the flag each stands for, and `--h` and `-help` stand for
/// `--help` in every command. Of `--watch` (`-w`) it says which
/// commands take it.
pub(crate) fn unknown_flag(flag: &str, near: &[(&[&str], &str)]) -> String {
    if is_watch_flag(flag) {
        return no_watch();
    }
    let shown = crate::git::escape_for_display(flag);
    match meant_flag(flag, near) {
        Some(meant) => format!("unknown flag '{shown}' (did you mean {meant}?)"),
        None => format!("unknown flag '{shown}'"),
    }
}

/// The flag that `flag`, one the command does not take, most likely
/// stands for ([`unknown_flag`]), if any.
pub(crate) fn meant_flag<'a>(flag: &str, near: &[(&[&str], &'a str)]) -> Option<&'a str> {
    let help: (&[&str], &str) = (&["--h", "-help"], "--help");
    (near.iter().chain([&help]))
        .find(|(misspelled, _)| misspelled.contains(&flag))
        .map(|(_, meant)| *meant)
}

/// Whether `args[*at]` is the value flag `flag` of `silt <command>`,
/// given as `--flag V` or `--flag=V`: then its value is put in `slot`
/// and `*at` moves past it. A flag given twice, or with no value or an
/// empty one, is a usage error; `needs` says what the value is.
pub(crate) fn value_flag(
    command: &str,
    args: &[String],
    at: &mut usize,
    (flag, needs): (&str, &str),
    slot: &mut Option<String>,
) -> bool {
    let (value, taken) = match args[*at].strip_prefix(flag) {
        Some("") => (args.get(*at + 1).map(String::as_str), 2),
        Some(rest) => match rest.strip_prefix('=') {
            Some(value) => (Some(value), 1),
            None => return false,
        },
        None => return false,
    };
    if slot.is_some() {
        once_only(command, flag);
    }
    match value {
        Some(value) if !value.is_empty() => *slot = Some(value.to_string()),
        _ => {
            eprintln!("error: silt {command}: {flag} requires {needs}");
            std::process::exit(1);
        }
    }
    *at += taken;
    true
}

/// Whether `arg`, an argument of a command line silt suggests, can be
/// pasted as it stands: a word `source::pasteable` takes, a flag of
/// one (`--jobs`), with a value of one after `=` (`--jobs=2`,
/// `--n=-1`), `-` or `--`. (A shell reads a `=` inside a word as it
/// stands.)
pub(crate) fn pasteable_arg(arg: &str) -> bool {
    let Some(flag) = arg.strip_prefix('-') else {
        return crate::source::pasteable(arg);
    };
    let flag = flag.strip_prefix('-').unwrap_or(flag);
    let (name, value) = flag.split_once('=').unwrap_or((flag, ""));
    flag.is_empty()
        || (crate::source::pasteable(name)
            && (value.is_empty() || crate::source::pasteable(value.trim_start_matches('-'))))
}

/// `--watch` or its short form `-w`.
pub(crate) fn is_watch_flag(arg: &str) -> bool {
    arg == "--watch" || arg == "-w"
}

/// Whether `args[*at]` is `--watch` (`-w`) of `silt <command>`, one
/// of the commands that run again on a change (`run`, `check`,
/// `test`, `disasm`): then its place is put in `slot` and `*at`
/// moves past it. Each of them reads it among its own flags, so the
/// value of a value flag (`--filter -w`) is that flag's, and an
/// argument after `--` is the program's. Given twice, or where the
/// watch feature is not built, it is a usage error.
pub(crate) fn watch_flag(
    command: &str,
    args: &[String],
    at: &mut usize,
    slot: &mut Option<usize>,
) -> bool {
    if !is_watch_flag(&args[*at]) {
        return false;
    }
    if !cfg!(feature = "watch") {
        eprintln!("{}", feature_missing("watch"));
        std::process::exit(1);
    }
    if slot.is_some() {
        once_only(command, "--watch");
    }
    *slot = Some(*at);
    *at += 1;
    true
}

/// The usage error of `silt <command>` given no file outside a package,
/// where there is no `src/main.silt` to take: `tail` ends its first line
/// (`silt check`'s names the packages below), and the usage follows.
/// Exit 1.
pub(crate) fn no_file(command: &str, tail: &str) -> ! {
    eprintln!(
        "error: silt {command}: no file given, and no silt.toml found in this directory or any \
         parent{tail}"
    );
    eprintln!("Usage: {}", help::usage(command));
    process::exit(1);
}

/// What `silt <command>`, a command that the feature of its name builds
/// (`lsp`, `repl`), answers of its arguments `args` (after the command)
/// before it runs: its `usage` (exit 0) for `--help` or `-h`, also where
/// the feature is not `built`; there, that it is not (exit 1); else
/// nothing. (The tests read it: they run in one build.)
pub fn feature_gate(
    args: &[String],
    command: &str,
    built: bool,
    usage: &str,
) -> Option<(i32, String)> {
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        return Some((0, usage.to_string()));
    }
    (!built).then(|| (1, feature_missing(command)))
}

/// Write `text` on stdout, for a command: a write that fails ends the
/// process ([`stdout_failed`]).
pub(crate) fn say(text: &str) {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    if let Err(e) = out.write_all(text.as_bytes()).and_then(|()| out.flush()) {
        stdout_failed(&e);
    }
}

/// The command cannot write what it has to say to stdout: an error on
/// stderr, exit 1. Where the reader has closed the pipe (`silt disasm
/// x.silt | head`) it ends quietly, as a death by SIGPIPE.
pub(crate) fn stdout_failed(e: &std::io::Error) -> ! {
    if e.kind() == std::io::ErrorKind::BrokenPipe {
        crate::scheduler::exit_with_status(141);
    }
    let command = env::args().nth(1).unwrap_or_default();
    let command = match COMMANDS.iter().find(|(name, _)| *name == command) {
        Some((name, _)) => format!("silt {name}"),
        None => "silt".to_string(),
    };
    let why = crate::diagnostic::io_error_text(e);
    eprintln!("error: {command}: cannot write to stdout: {why}");
    crate::scheduler::exit_with_status(1);
}

/// What silt says of a feature that the build does not hold.
fn feature_missing(feature: &str) -> String {
    format!(
        "The '{feature}' feature is not enabled. Rebuild with: cargo build --features {feature}"
    )
}

/// `silt <command>` of a command that the feature of its name builds:
/// [`feature_gate`]'s answer; then, as it takes no flag and no argument,
/// a usage error of one. What runs the command follows this.
pub(crate) fn feature_command(args: &[String], command: &str, built: bool, usage: &str) {
    match feature_gate(&args[2..], command, built, usage) {
        Some((0, usage)) => {
            print!("{usage}");
            process::exit(0);
        }
        Some((code, text)) => {
            eprintln!("{text}");
            process::exit(code);
        }
        None => {}
    }
    if let Some(flag) = args[2..].iter().find(|arg| arg.starts_with('-')) {
        usage_error(command, &unknown_flag(flag, &[]));
    }
    if let Some(arg) = args.get(2) {
        let shown = crate::git::escape_for_display(arg);
        usage_error(command, &format!("unexpected argument '{shown}'"));
    }
}

/// `silt <command>` refuses to start where the environment sets the
/// runtime's settings (`SILT_IO_TIMEOUT`, `SILT_TIME_SLICE`,
/// `SILT_FRAME_BUDGET`) to a value silt cannot read: exit 1, as for a
/// bad flag.
pub(crate) fn refuse_bad_settings(command: &str) {
    if let Some(error) = crate::scheduler::settings_error() {
        eprintln!("error: silt {command}: {error}");
        std::process::exit(1);
    }
}
