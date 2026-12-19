//! Top-level help text, usage banners, and the shared signature/description
//! alignment plumbing. Kept apart from the dispatcher so the banner helpers can
//! share one source-of-truth and the `tests/cli/cli_help_rows_and_banners_tests.rs` lockers
//! keep passing across refactors.

use crate::cli::features::enabled_features;

/// The rows of `silt --help`, in its order: what each command takes,
/// and what it does. A command's own help and its usage errors write
/// its first row ([`usage`]). A command that takes `--watch` says so
/// in its row; where the watch feature is not compiled in, its
/// description says that `--watch` needs it.
const USAGE: &[(&str, &str)] = &[
    (
        "silt run [--watch] [<file.silt>] [-- <args>...]",
        "Run a program",
    ),
    (
        "silt check [--format json] [--deny-warnings] [--watch] [<path>...]",
        "Type-check without running",
    ),
    (
        "silt test [--filter <pattern>] [--watch] [<path>...]",
        "Run test functions",
    ),
    ("silt fmt [--check] [<path>...]", "Format source code"),
    ("silt repl", "Interactive REPL  [feature: repl]"),
    (
        "silt init [--lib]",
        "Create a new silt package (a library with --lib) in this directory",
    ),
    ("silt lsp", "Start the language server  [feature: lsp]"),
    (
        "silt disasm [--watch] [<file.silt>]",
        "Show bytecode disassembly",
    ),
    (
        "silt self-update [--dry-run] [--force]",
        "Update the silt binary to the latest release",
    ),
    (
        "silt update [<name>...]",
        "Regenerate silt.lock for the current package's dependencies (only those named)",
    ),
    (
        "silt add <name> --path <path>",
        "Add a path-based dependency to silt.toml",
    ),
    (
        "silt add <name> --git <url> (--rev|--branch|--tag) <ref>",
        "Add a git-based dependency to silt.toml",
    ),
    (
        "silt remove <name>",
        "Remove a dependency from silt.toml and silt.lock",
    ),
];

/// The usage line of `silt <command>`: its first row of `silt --help`.
pub(crate) fn usage(command: &str) -> &'static str {
    (USAGE.iter())
        .map(|(usage, _)| *usage)
        .find(|usage| {
            usage
                .strip_prefix("silt ")
                .and_then(|rest| rest.split(' ').next())
                == Some(command)
        })
        .expect("every command has a row")
}

/// Render the usage text shown by `silt --help` and the no-args screen.
///
/// Subcommands gated by Cargo features are annotated inline with the
/// feature they require, and the bottom line lists which features were
/// compiled in. This lets users discover missing features BEFORE running
/// a subcommand that would otherwise fail with "The 'X' feature is not
/// enabled" only after invocation. The marker is present regardless of
/// whether the feature is compiled in, so `silt --help` is the same in
/// every build but for the `--watch` caveat.
pub(crate) fn usage_text() -> String {
    // Each row is `  <signature (padded to SIG_WIDTH)>  <desc>`; SIG_WIDTH
    // is wide enough for the longest signature, `silt check`'s (69
    // chars), so that every description column aligns (the help-row
    // alignment tests in tests/cli/cli_help_rows_and_banners_tests.rs
    // fail otherwise).
    const SIG_WIDTH: usize = 69;
    let line = |sig: &str, desc: &str| format!("  {sig:<SIG_WIDTH$}  {desc}\n");
    let mut out = String::new();
    out.push_str("silt — a statically-typed, expression-based language\n");
    out.push('\n');
    out.push_str("Usage:\n");
    for (sig, desc) in USAGE {
        let caveat = match sig.contains("[--watch]") && !cfg!(feature = "watch") {
            true => "  [--watch requires feature: watch]",
            false => "",
        };
        out.push_str(&line(sig, &format!("{desc}{caveat}")));
    }
    out.push('\n');
    out.push_str("Global flags:\n");
    out.push_str(&line(
        "--version, -V, -v",
        "Print the silt version and exit",
    ));
    out.push_str(&line(
        "--help, -h",
        "Show this usage banner; pair with `silt help <cmd>` for per-subcommand help",
    ));
    out.push('\n');
    out.push_str(&format!("Enabled features: {}\n", enabled_features()));
    out
}

/// Recognized top-level global flag tokens. Used by the unknown-command
/// suggestion path so a typo like `silt --verison` surfaces a "did you
/// mean '--version'" hint rather than the generic "Unknown command"
/// noise. Keep in sync with the match arms in `run_main`.
pub(crate) const GLOBAL_FLAGS: &[&str] = &["--version", "-V", "-v", "--help", "-h", "help"];

/// What silt says when its first argument is no command but a file
/// (`silt hello.silt`), and exits 1: `silt run` runs it, and the command
/// to write keeps every argument (`args`, after the program's name) in
/// its place, `silt -w hello.silt` as `silt run -w hello.silt`.
pub(crate) fn file_is_no_command(file: &str, args: &[String]) -> ! {
    eprintln!(
        "error: silt: unknown command '{}'",
        crate::git::escape_for_display(file)
    );
    // (The command to paste only with words it can hold as they stand: a
    // flag the user typed keeps its `-`; see `pasteable`.)
    let pasteable = |arg: &String| {
        crate::source::pasteable(arg)
            || (arg.starts_with('-') && crate::source::pasteable(arg.trim_start_matches('-')))
    };
    match args.iter().all(pasteable) {
        true => eprintln!("  Did you mean 'silt run {}'?", args.join(" ")),
        false => eprintln!("  To run the file, give it to 'silt run'."),
    }
    eprintln!("Run 'silt' with no arguments to see available commands.");
    std::process::exit(1);
}

/// Whether `--help` or `-h` is one of silt's own arguments in `args`:
/// the ones before `--`, after which every argument is the program's
/// (`silt run main.silt -- --help` runs the program with `--help`).
pub(crate) fn asks_for_help(args: &[String]) -> bool {
    (args.iter())
        .take_while(|a| *a != "--")
        .any(|a| a == "--help" || a == "-h")
}

/// Full body of `silt run --help`, rendered to stdout.
pub(crate) fn run_help_text() -> String {
    let mut s = String::new();
    s.push_str(&format!("Usage: {}\n", usage("run")));
    s.push('\n');
    s.push_str("Options:\n");
    s.push_str("  --watch, -w         Re-run on file changes\n");
    s.push_str("  -- <args>...        Pass the arguments after it to the program (io.args())\n");
    s.push('\n');
    s.push_str("Examples:\n");
    s.push_str("  silt run                      (inside a package, runs src/main.silt)\n");
    s.push_str("  silt run ../app               (a package's directory, runs its src/main.silt)\n");
    s.push_str("  silt run main.silt\n");
    s.push_str("  silt run main.silt -- input.txt\n");
    s.push_str("  silt run --watch main.silt\n");
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The command a file argument is told to write reads back as the
    /// arguments it was given: a word of plain characters as it is, any
    /// other in double quotes with what a shell reads in them escaped.
    /// The usage text has a row for each command of `cli::COMMANDS`, and
    /// names no other: a command added to the table without a row, or a
    /// row left for a command that is gone, fails here.
    #[test]
    fn the_usage_rows_are_the_commands() {
        let text = usage_text();
        let rows: std::collections::BTreeSet<&str> = text
            .lines()
            .filter_map(|line| line.strip_prefix("  silt "))
            .filter_map(|rest| rest.split_whitespace().next())
            .collect();
        let commands: std::collections::BTreeSet<&str> =
            crate::cli::COMMANDS.iter().map(|(name, _)| *name).collect();
        assert_eq!(rows, commands);
    }

    /// The rows that show `[--watch]` are those of the commands that take
    /// it (`cli::WATCHING`), and no other.
    #[test]
    fn the_watch_rows_are_the_watching_commands() {
        let rows: std::collections::BTreeSet<&str> = (USAGE.iter())
            .filter(|(usage, _)| usage.contains("[--watch]"))
            .filter_map(|(usage, _)| usage.strip_prefix("silt ")?.split(' ').next())
            .collect();
        let watching: std::collections::BTreeSet<&str> =
            crate::cli::WATCHING.iter().map(|(name, _)| *name).collect();
        assert_eq!(rows, watching);
    }
}
