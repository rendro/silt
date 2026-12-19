//! `silt remove <name>` — drop a dependency from the current package's
//! `silt.toml` and regenerate `silt.lock` without it.

use std::process;

use crate::git::escape_for_display;
use crate::intern;

use crate::cli::package::{
    PackageFailure, die_on_manifest_error, edit_manifest, find_project_root,
};

/// Why `silt remove` failed.
enum RemoveError {
    /// A message of one line.
    Message(String),
    /// Diagnostics in the manifests or the lockfile.
    Package(PackageFailure),
}

impl From<String> for RemoveError {
    fn from(message: String) -> Self {
        RemoveError::Message(message)
    }
}

impl From<PackageFailure> for RemoveError {
    fn from(failure: PackageFailure) -> Self {
        RemoveError::Package(failure)
    }
}

/// Dispatch `silt remove <name>`.
pub(crate) fn dispatch(args: &[String]) {
    if args[2..].iter().any(|a| a == "--help" || a == "-h") {
        println!("Usage: {}", crate::cli::help::usage("remove"));
        println!();
        println!("Remove a dependency from the current package's silt.toml,");
        println!("then regenerate silt.lock without it (and without what only");
        println!("it needed).");
        println!();
        println!("Arguments:");
        println!("  <name>             The name the dependency is imported as.");
        println!();
        println!("Example:");
        println!("  silt remove calc");
        process::exit(0);
    }
    match remove(&args[2..]) {
        Ok(()) => {}
        Err(RemoveError::Package(failure)) => die_on_manifest_error(failure),
        Err(RemoveError::Message(message)) => {
            eprintln!("error: silt remove: {}", escape_for_display(&message));
            process::exit(1);
        }
    }
}

/// Remove the dependency the arguments name: from silt.toml (its
/// formatting and comments kept, by `toml_edit`), then from silt.lock,
/// which the package graph rewrites. If the graph does not resolve
/// without it, silt.toml gets its old text back.
fn remove(args: &[String]) -> Result<(), RemoveError> {
    // `silt remove` takes no flag but `--help` (read before this), and
    // runs no program to take what `--` would pass.
    if args.iter().any(|arg| arg == "--") {
        crate::cli::usage_error("remove", "unexpected extra argument '--'");
    }
    if let Some(flag) = args.iter().find(|arg| arg.starts_with('-')) {
        crate::cli::usage_error("remove", &crate::cli::unknown_flag(flag, &[]));
    }
    // One name.
    let name = match args {
        [name] => name.clone(),
        _ => crate::cli::usage_error(
            "remove",
            "expected the name of one dependency: silt remove <name>",
        ),
    };

    let cwd = std::env::current_dir().map_err(|e| format!("failed to determine cwd: {e}"))?;
    let (root, manifest) = match find_project_root(&cwd)? {
        Some(pair) => pair,
        None => {
            return Err("must be run inside a silt package".to_string().into());
        }
    };
    if !manifest
        .dependencies
        .keys()
        .any(|key| intern::resolve(*key) == name)
    {
        return Err(format!("no dependency '{name}' in silt.toml").into());
    }

    // (The manifest loaded, so its dependencies are a table, a header
    // table or an inline one, that holds the name.)
    let change = |doc: &mut toml_edit::DocumentMut| {
        let deps = doc
            .get_mut("dependencies")
            .and_then(|deps| deps.as_table_like_mut());
        match deps.and_then(|deps| deps.remove(&name)) {
            Some(_) => Ok(()),
            None => Err(format!("no dependency '{name}' in silt.toml")),
        }
    };
    edit_manifest(&root, ("remove", true), change, RemoveError::Package)?;
    println!("Removed dependency '{}'", escape_for_display(&name));
    Ok(())
}
