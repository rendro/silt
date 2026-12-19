//! `silt lsp` — thin wrapper around `crate::lsp::run`.

/// The usage of `silt lsp`: its `--help`, also in a build without the
/// `lsp` feature (`silt --help` lists the command in every build).
pub(crate) fn usage_text() -> String {
    let mut s = String::new();
    s.push_str(&format!("Usage: {}\n", crate::cli::help::usage("lsp")));
    s.push('\n');
    s.push_str("Start the silt language server. Communicates over stdio using the\n");
    s.push_str("Language Server Protocol — invoked automatically by editor extensions\n");
    s.push_str("(VS Code, Vim/Neovim, etc.). Not typically run directly from a terminal.\n");
    s
}

/// Dispatch `silt lsp`.
pub(crate) fn dispatch(args: &[String]) {
    crate::cli::feature_command(args, "lsp", cfg!(feature = "lsp"), &usage_text());
    // (The protocol has a server end with 1 when the editor ended the
    // session without asking for a shutdown.)
    #[cfg(feature = "lsp")]
    if !crate::lsp::run() {
        std::process::exit(1);
    }
}
