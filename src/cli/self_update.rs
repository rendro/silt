//! `silt self-update` — update the silt binary from the latest release.

use std::process;

/// Dispatch `silt self-update [--dry-run] [--force]`.
pub(crate) fn dispatch(args: &[String]) {
    let mut dry_run = false;
    let mut force = false;
    for arg in &args[2..] {
        match arg.as_str() {
            "--help" | "-h" => {
                println!("Usage: {}", crate::cli::help::usage("self-update"));
                println!();
                println!("Download the latest release binary and replace this one.");
                println!();
                println!("Options:");
                println!("  --dry-run    Show the latest version without downloading");
                println!("  --force      Reinstall even when already up to date");
                process::exit(0);
            }
            "--dry-run" if dry_run => crate::cli::once_only("self-update", "--dry-run"),
            "--force" if force => crate::cli::once_only("self-update", "--force"),
            "--dry-run" => dry_run = true,
            "--force" => force = true,
            other => {
                let near: [(&[&str], &str); 2] = [
                    (&["--dryrun", "-n"], "--dry-run"),
                    (&["-f", "--reinstall"], "--force"),
                ];
                crate::cli::usage_error("self-update", &crate::cli::unknown_flag(other, &near));
            }
        }
    }
    if let Err(e) = crate::update::run_update(crate::update::UpdateOptions { dry_run, force }) {
        eprintln!("error: silt self-update: {e}");
        process::exit(1);
    }
}
