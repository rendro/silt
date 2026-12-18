//! `silt disasm [<file>]` — show bytecode disassembly without running.

use std::io::Write;
use std::path::Path;
use std::process;

use crate::diagnostic::Diagnostic;
use crate::disassemble::disassemble_function;
use crate::intern::intern;
use crate::program::ENTRY_POINT;
use crate::session::{Entry, LockPolicy};

use crate::cli::help::{asks_for_help, usage};
use crate::cli::package::{
    EntryPointKind, resolve_package_entry_point, resolve_package_entry_point_in,
};
use crate::cli::paths::{
    FILE_OR_PACKAGE, PathArg, ProgramFiles, door_diagnostics, open_entry_or_exit, path_arg,
    refuse_path,
};

/// Dispatch `silt disasm [<file>]`.
pub(crate) fn dispatch(args: &[String]) {
    if asks_for_help(&args[2..]) {
        println!("Usage: {}", usage("disasm"));
        println!();
        println!("Prints the compiled bytecode disassembly for <file.silt>.");
        println!("A package's directory, or no file inside a package, disassembles");
        println!("the package's src/main.silt.");
        println!();
        println!("Options:");
        println!("  --watch, -w     Re-run on file changes");
        println!();
        println!("Example:");
        println!("  silt disasm main.silt");
        process::exit(0);
    }
    let (positional, watch) = arguments(args);
    if let Some(at) = watch {
        return crate::cli::watch::watch("disasm", args, at, positional.into_iter().collect());
    }
    // The path given is what the five commands that take one make of
    // it (`paths::path_arg`): a package's directory is its program.
    let path = match positional.as_deref().map(path_arg) {
        Some(PathArg::File(p)) => p,
        Some(PathArg::Package(dir)) => {
            match resolve_package_entry_point_in(Path::new(&dir), EntryPointKind::RequireMain) {
                Ok(Some(p)) => p.to_string_lossy().into_owned(),
                Ok(None) => dir,
                Err(()) => process::exit(1),
            }
        }
        Some(PathArg::Dir(p) | PathArg::NotSilt(p)) => refuse_path("disasm", &p, FILE_OR_PACKAGE),
        None => match resolve_package_entry_point() {
            Ok(Some(p)) => p.to_string_lossy().into_owned(),
            Ok(None) => {
                crate::cli::no_file("disasm");
                eprintln!("Usage: {}", usage("disasm"));
                process::exit(1);
            }
            Err(()) => process::exit(1),
        },
    };
    disasm_file(&path);
}

/// The path and the place of `--watch` of `silt disasm <args>`
/// (`args[0]` is the binary, `args[1]` the command). A usage error (an unknown flag, a second path) ends
/// the process with 1, before anything is read: also before `silt
/// disasm --watch` watches.
pub(crate) fn arguments(args: &[String]) -> (Option<String>, Option<usize>) {
    // Reject unknown flags before interpreting args as filenames, and
    // every positional after the first.
    let mut positional: Option<String> = None;
    let mut watch = None;
    let mut i = 2;
    while i < args.len() {
        if crate::cli::watch_flag("disasm", args, &mut i, &mut watch) {
            continue;
        }
        let arg = &args[i];
        i += 1;
        if arg == "--" {
            // `silt disasm` runs no program, so it takes no program
            // arguments: `--` is an argument too many.
            crate::cli::usage_error("disasm", "unexpected extra argument '--'");
        } else if arg.starts_with('-') && arg != "--help" && arg != "-h" {
            crate::cli::usage_error("disasm", &crate::cli::unknown_flag(arg, &[]));
        } else if !arg.starts_with('-') {
            if positional.is_some() {
                let message = format!("unexpected extra argument '{arg}'");
                crate::cli::usage_error("disasm", &message);
            }
            positional = Some(arg.clone());
        }
    }
    (positional, watch)
}

/// Disassemble a file's bytecode without running it: the program that
/// starts at `main` when the file binds one, otherwise its declarations.
fn disasm_file(path: &str) {
    // Read-only command — never writes `silt.lock`. A lock that no
    // longer matches the manifest is a package error ("silt.lock is out
    // of date", exit 1); `silt update` rewrites it.
    let (mut session, file) = open_entry_or_exit(path, LockPolicy::ReadOnly);
    session.analyze(file);
    let binds_main = session
        .module_analysis(session.module_of(file))
        .is_some_and(|analysis| analysis.top_level.contains_key(&intern(ENTRY_POINT)));
    let target = if binds_main { Entry::Main } else { Entry::Cell };
    let compiled = session.compile(file, target);
    let diagnostics = door_diagnostics(&mut session, file, &compiled);
    crate::diagnostic::eprint_all(&ProgramFiles::new(path, session.sources()), &diagnostics);
    let program = match compiled {
        Ok(program) if !diagnostics.iter().any(Diagnostic::is_error) => program,
        _ => process::exit(1),
    };

    // Print disassembly of each function. A closed pipe (`silt disasm
    // x.silt | head`) ends the process quietly, as a death by SIGPIPE.
    let mut out = std::io::stdout().lock();
    for func in &program.functions {
        let text = format!("{}\n", disassemble_function(func, &program.globals));
        if let Err(e) = out.write_all(text.as_bytes()) {
            if e.kind() == std::io::ErrorKind::BrokenPipe {
                process::exit(141);
            }
            eprintln!(
                "error: silt disasm: cannot write to stdout: {}",
                crate::diagnostic::io_error_text(&e)
            );
            process::exit(1);
        }
    }
}
