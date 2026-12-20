//! `silt repl` — thin wrapper around `crate::repl::run_repl`.

/// The usage of `silt repl`: its `--help`, also in a build without the
/// `repl` feature (`silt --help` lists the command in every build).
pub(crate) fn usage_text() -> String {
    let mut s = String::new();
    s.push_str(&format!("Usage: {}\n", crate::cli::help::usage("repl")));
    s.push('\n');
    s.push_str("Start an interactive REPL session. Type :help inside for commands.\n");
    s
}

/// Dispatch `silt repl`.
pub(crate) fn dispatch(args: &[String]) {
    crate::cli::feature_command(args, "repl", cfg!(feature = "repl"), &usage_text());
    #[cfg(feature = "repl")]
    {
        crate::cli::refuse_bad_settings("repl");
        crate::repl::run_repl();
    }
}
