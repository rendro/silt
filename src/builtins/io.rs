//! IO, filesystem and environment builtin functions (`io.*`, `fs.*`,
//! `env.*`).

use std::sync::{Arc, OnceLock, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use super::typed::{Bytes, builtins};
use crate::builtins::time::make_datetime;
use crate::typeinfo::{BuiltinVariant, bv, ty};
use crate::value::Value;
use crate::vm::{Leave, Step, VmError};

mod glob_walk;

/// Program arguments forwarded by the CLI for `io.args()`.
///
/// The CLI subcommands (`silt run`, `silt check`, `silt disasm`) recognize
/// `--` as a separator; everything after `--` is forwarded here verbatim
/// and surfaced to silt programs via `io.args()`.
///
/// `io.args()` once returned the raw
/// `std::env::args()` of the silt binary itself (`["silt", "run",
/// "file.silt", ...]`), forcing programs to know they had to drop the
/// first 3 positions to recover their own user-supplied args. That coupling
/// to the binary's argv layout was both fragile and undocumented; it also
/// broke entirely when the CLI started rejecting bare extras after the
/// script file (the only previous way to pass user args). The `--` form
/// makes the contract explicit and preserves the forwarding path.
fn program_args_lock() -> &'static RwLock<Vec<String>> {
    static ARGS: OnceLock<RwLock<Vec<String>>> = OnceLock::new();
    ARGS.get_or_init(|| RwLock::new(Vec::new()))
}

/// Set the program arguments returned by `io.args()`. Called by the CLI
/// after parsing positionals out of `argv` and locating the `--` separator.
pub(crate) fn set_program_args(args: Vec<String>) {
    if let Ok(mut guard) = program_args_lock().write() {
        *guard = args;
    }
}

/// Read a snapshot of the currently-set program arguments.
pub(crate) fn program_args() -> Vec<String> {
    program_args_lock()
        .read()
        .map(|g| g.clone())
        .unwrap_or_default()
}

/// The `mode` of `fs.stat`: the permission bits of the Unix mode, its
/// low 12 bits (the permissions, setuid, setgid and sticky), without
/// the file type, which `is_file`, `is_dir` and `is_symlink` say. 0 on
/// Windows, which has no such bits (`FILE_ATTRIBUTE_*` are no
/// permissions); `readonly` says what it has.
fn permission_bits(md: &std::fs::Metadata) -> i64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        i64::from(md.mode() & 0o7777)
    }
    #[cfg(not(unix))]
    {
        let _ = md;
        0
    }
}

/// Convert a `SystemTime` into a Silt `Option(DateTime)`. A missing /
/// unsupported timestamp (the OS returned `Err`, or the value predates
/// UNIX_EPOCH by more than chrono can represent) collapses to `None`
/// rather than failing the whole `fs.stat` call — some filesystems do
/// not expose creation time (`btime`) at all, and ext4 inodes created
/// before Linux 4.11 lack it even where the kernel supports it.
fn system_time_to_option_datetime(t: Result<SystemTime, std::io::Error>) -> Value {
    let Ok(t) = t else {
        return Value::variant(bv::NONE, []);
    };
    // Seconds since 1970 and the nanoseconds after them: a time before
    // 1970 is a negative second and the nanoseconds forward from it.
    // `chrono::DateTime::from_timestamp` returns None if they compose
    // to a value outside chrono's range.
    let (secs, nanos) = match t.duration_since(UNIX_EPOCH) {
        Ok(d) => (
            i64::try_from(d.as_secs()).unwrap_or(i64::MAX),
            d.subsec_nanos(),
        ),
        Err(before) => {
            let d = before.duration();
            let secs = i64::try_from(d.as_secs()).map_or(i64::MIN, |s| -s);
            match d.subsec_nanos() {
                0 => (secs, 0),
                n => (secs.saturating_sub(1), 1_000_000_000 - n),
            }
        }
    };
    let Some(dt) = chrono::DateTime::from_timestamp(secs, nanos) else {
        return Value::variant(bv::NONE, []);
    };
    Value::variant(bv::SOME, [make_datetime(dt.naive_utc())])
}

/// The path a failed `fs.rename` of `from` to `to` is about, as
/// `fs.copy` names the side that fails: `from` when it cannot be
/// looked at (it is not there, or its directory cannot be looked
/// into); `to` when it is there already (`kind`), when it cannot be
/// looked at for want of permission, or when the directory it goes
/// into is not there, cannot be looked at or is read-only; else
/// `from`.
fn rename_failed_at<'a>(kind: std::io::ErrorKind, from: &'a str, to: &'a str) -> &'a str {
    use std::io::ErrorKind;
    use std::path::Path;
    if std::fs::symlink_metadata(from).is_err() {
        return from;
    }
    let into = Path::new(to)
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let unreachable = std::fs::metadata(into).map_or(true, |md| md.permissions().readonly());
    let hidden =
        std::fs::symlink_metadata(to).is_err_and(|e| e.kind() == ErrorKind::PermissionDenied);
    match kind == ErrorKind::AlreadyExists || unreachable || hidden {
        true => to,
        false => from,
    }
}

/// Whether `fs.rename` of `from` to `to` would move the directory
/// `from` into itself: `to` is in it, at any depth.
fn moves_into_itself(from: &str, to: &str) -> bool {
    use std::path::Path;
    if !std::fs::symlink_metadata(from).is_ok_and(|md| md.is_dir()) {
        return false;
    }
    let into = Path::new(to)
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    match (std::fs::canonicalize(from), std::fs::canonicalize(into)) {
        (Ok(from), Ok(into)) => into.starts_with(from),
        _ => false,
    }
}

/// The error of a failed file operation about `path`: a fault with an
/// `IoError` variant of its own is that variant; any other is `Other`
/// that says what the fault is and names the path (`is a directory:
/// dir`), in the words the kind of fault has, or in the system's where
/// it has no kind of its own.
pub(crate) fn path_err(err: &std::io::Error, path: &str) -> Value {
    use std::io::ErrorKind;
    if is_link_loop(err) {
        return path_err_text("symlink loop", path);
    }
    match err.kind() {
        ErrorKind::NotFound
        | ErrorKind::PermissionDenied
        | ErrorKind::AlreadyExists
        | ErrorKind::InvalidInput
        | ErrorKind::Interrupted
        | ErrorKind::UnexpectedEof
        | ErrorKind::WriteZero => io_result_err(err, path),
        ErrorKind::IsADirectory => path_err_text("is a directory", path),
        ErrorKind::NotADirectory => path_err_text("not a directory", path),
        kind => {
            let words = kind.to_string();
            let what = match kind == ErrorKind::Other || words == "uncategorized error" {
                true => err.to_string(),
                false => words,
            };
            path_err_text(&what, path)
        }
    }
}

/// The error of a failed write of `path` (`io.write_file`,
/// `stream.write_to_file`, the target of `fs.copy` and `fs.rename`): as
/// `path_err`, except that a file not found because the folder it goes
/// into is missing is that folder's own error, `FolderNotFound(folder)`:
/// the message points at what is missing, not at a file the program
/// never meant to read.
pub(crate) fn write_err(err: &std::io::Error, path: &str) -> Value {
    if err.kind() == std::io::ErrorKind::NotFound {
        let into = std::path::Path::new(path)
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .unwrap_or(std::path::Path::new("."));
        if std::fs::metadata(into).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
            let folder = Value::string(into.to_string_lossy().into_owned());
            return io_err(Value::variant(bv::IO_FOLDER_NOT_FOUND, [folder]));
        }
    }
    path_err(err, path)
}

/// Whether `err` is a loop of symbolic links, by the system's code for
/// it (ELOOP on Unix, ERROR_CANT_RESOLVE_FILENAME on Windows): the kind
/// std gives it is not stable yet, and its words may change. Where no
/// code is known, by those words.
fn is_link_loop(err: &std::io::Error) -> bool {
    #[cfg(unix)]
    {
        err.raw_os_error() == Some(libc::ELOOP)
    }
    #[cfg(windows)]
    {
        const ERROR_CANT_RESOLVE_FILENAME: i32 = 1921;
        err.raw_os_error() == Some(ERROR_CANT_RESOLVE_FILENAME)
    }
    #[cfg(not(any(unix, windows)))]
    {
        err.kind().to_string().contains("symlink loop")
    }
}

/// The error of a listing of `dir` that meets the name `name`, which is
/// no UTF-8: a String cannot hold it, and a name changed to fit (U+FFFD
/// for the bytes) would name no file. (`InvalidInput`, which `path_err`
/// keeps with its words.)
pub(crate) fn name_not_utf8(dir: &std::path::Path, name: &std::ffi::OsStr) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        format!(
            "a name in {} is not UTF-8: {}",
            dir.to_string_lossy(),
            name.to_string_lossy()
        ),
    )
}

/// `Err(Other("<what>: <path>"))`, the form of `file not found: <path>`.
fn path_err_text(what: &str, path: &str) -> Value {
    io_result_err_unknown(format!("{what}: {path}"))
}

/// Whether the paths `a` and `b` name one file: on Unix the same device
/// and inode (a hard link too), elsewhere the same canonical path. A
/// path that does not exist names no file.
fn same_file(a: &str, b: &str) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match (std::fs::metadata(a), std::fs::metadata(b)) {
            (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
            _ => false,
        }
    }
    #[cfg(not(unix))]
    {
        match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        }
    }
}

/// Maximum number of entries that may be materialized into a single
/// `fs.walk` / `fs.glob` result list. Mirrors the philosophy of
/// `MAX_COLLECTION_LEN` in `src/value/list.rs`: keep recursive traversal
/// bounded so a sprawling filesystem cannot silently OOM the VM. Hitting the cap
/// surfaces as `Err("fs.walk: exceeded N entries (cap)")` so users can
/// paginate or narrow their root instead of getting a crash.
const MAX_FS_WALK_ENTRIES: usize = 1_000_000;

/// Make an `Ok(inner)` variant value.
fn fs_ok(inner: Value) -> Value {
    Value::variant(bv::OK, [inner])
}

/// What an operation on `path` gave, as a `Result(a, IoError)`.
fn result<T>(done: std::io::Result<T>, path: &str, ok: impl FnOnce(T) -> Value) -> Value {
    match done {
        Ok(value) => fs_ok(ok(value)),
        Err(e) => path_err(&e, path),
    }
}

fn unit<T>(_: T) -> Value {
    Value::Unit
}

/// Wrap an `IoError` variant value inside an `Err(...)` outer Result.
fn io_err(inner: Value) -> Value {
    Value::variant(bv::ERR, [inner])
}

/// The error of a text that is no UTF-8: `of` (a path, `stdin`, a line
/// of either) is not, from byte `at` on where that is known.
pub(crate) fn not_utf8(of: &str, at: Option<usize>) -> Value {
    let at = at.map_or(String::new(), |at| format!(" at byte {at}"));
    let why = Value::string(format!("{of} is not UTF-8{at}"));
    io_err(Value::variant(bv::IO_INVALID_INPUT, [why]))
}

/// `bytes` as text, or the error that `of` (a path, `stdin`) is not
/// UTF-8 ([`not_utf8`]).
fn text_of(bytes: Vec<u8>, of: &str) -> Value {
    match String::from_utf8(bytes) {
        Ok(text) => fs_ok(Value::string(text)),
        Err(e) => not_utf8(of, Some(e.utf8_error().valid_up_to())),
    }
}

/// Classify a `std::io::Error` into one of the `IoError` enum variants.
/// Shared by every io/fs builtin that surfaces a filesystem / stdio
/// failure to silt code. `path` is used for variants that carry a path
/// (NotFound / PermissionDenied / AlreadyExists); pass "" when the
/// builtin has no path context (e.g. `io.read_line`).
///
/// See `module.rs::builtin_error_enum_variants_with_arity` for
/// Phase 0 background; this function lives at the Phase 1 boundary
/// (mapping native I/O failures into the typed `IoError` enum).
pub(crate) fn io_error_to_variant(err: &std::io::Error, path: &str) -> Value {
    use std::io::ErrorKind;
    let (variant, arg): (BuiltinVariant, Option<String>) = match err.kind() {
        ErrorKind::NotFound => (bv::IO_NOT_FOUND, Some(path.into())),
        ErrorKind::PermissionDenied => (bv::IO_PERMISSION_DENIED, Some(path.into())),
        ErrorKind::AlreadyExists => (bv::IO_ALREADY_EXISTS, Some(path.into())),
        ErrorKind::InvalidInput => (bv::IO_INVALID_INPUT, Some(err.to_string())),
        ErrorKind::Interrupted => (bv::IO_INTERRUPTED, None),
        ErrorKind::UnexpectedEof => (bv::IO_UNEXPECTED_EOF, None),
        ErrorKind::WriteZero => (bv::IO_WRITE_ZERO, None),
        _ => (bv::IO_OTHER, Some(err.to_string())),
    };
    match arg {
        Some(a) => Value::variant(variant, [Value::string(a)]),
        None => Value::variant(variant, []),
    }
}

/// Build a full `Err(IoError)` from a `std::io::Error`. Convenience
/// wrapper around `io_error_to_variant` for sites that always wrap in
/// `Err(...)` (i.e. every io/fs failure path).
pub(crate) fn io_result_err(err: &std::io::Error, path: &str) -> Value {
    io_err(io_error_to_variant(err, path))
}

/// Build an `Err(IoError)` with a synthetic `Other(msg)` variant
/// for cases where no underlying `std::io::Error` exists (e.g. the
/// `fs.walk` entry-cap cutoff). Keeps the result type
/// `Result(T, IoError)` uniform.
pub(crate) fn io_result_err_unknown<S: Into<Arc<str>>>(msg: S) -> Value {
    io_err(Value::variant(bv::IO_OTHER, [Value::string(msg)]))
}

/// How `IoError` shows the variant `tag` with `fields`:
/// `None` if they are no variant of it.
pub(crate) fn error_text(tag: &str, fields: &[Value]) -> Option<String> {
    Some(match (tag, fields) {
        ("NotFound", [Value::String(p, _)]) => format!("file not found: {p}"),
        ("FolderNotFound", [Value::String(f, _)]) => format!("folder not found: {f}"),
        ("PermissionDenied", [Value::String(p, _)]) => {
            format!("permission denied: {p}")
        }
        ("AlreadyExists", [Value::String(p, _)]) => format!("already exists: {p}"),
        ("InvalidInput", [Value::String(m, _)]) => format!("invalid input: {m}"),
        ("Interrupted", []) => "operation interrupted".to_string(),
        ("UnexpectedEof", []) => "unexpected end of file".to_string(),
        ("WriteZero", []) => "zero-byte write".to_string(),
        ("Other", [Value::String(m, _)]) => m.to_string(),
        _ => return None,
    })
}

/// The bytes stdin has to its end.
fn read_all_stdin() -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut bytes = Vec::new();
    std::io::stdin().lock().read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// A line as read, without its line end: `\n` or `\r\n`. A last line
/// with no line end is whole.
fn without_line_end(line: &str) -> &str {
    line.strip_suffix('\n')
        .map_or(line, |rest| rest.strip_suffix('\r').unwrap_or(rest))
}

/// The error of an `io` function whose operation has no value of its
/// own: its wait timed out, or the operation could not run. Either
/// way `Other` with the reason.
fn io_unknown_err(failure: crate::vm::IoFailure<'_>) -> Value {
    io_err(Value::variant(
        bv::IO_OTHER,
        [Value::string(failure.text())],
    ))
}

builtins! {
    fn eprint(vm, value: &Value) -> Result<Step, VmError> {
        vm.print_value(value, crate::vm::Stream::Stderr, "io.eprint", false)
    }

    fn eprintln(vm, value: &Value) -> Result<Step, VmError> {
        vm.print_value(value, crate::vm::Stream::Stderr, "io.eprintln", true)
    }

    fn inspect(x: &Value) -> Result<String, VmError> {
        x.writable()?;
        // (No longer than a string may be, as it is written.)
        let mut text = super::common::Bounded::default();
        let _ = x.write_silt(&mut text);
        text.text("io.inspect", None)
    }

    fn read_file(vm, path: &str) -> Result<Step, VmError> {
        let path = path.to_string();
        vm.io("io.read_file", io_unknown_err, Leave::RunsOut, move |_| {
            match std::fs::read(&path) {
                Ok(bytes) => text_of(bytes, &path),
                Err(e) => path_err(&e, &path),
            }
        })
    }

    // The bytes of the file as they are: a file that is no UTF-8 is
    // read too (`bytes.to_string_lossy`).
    fn read_bytes(vm, path: &str) -> Result<Step, VmError> {
        let path = path.to_string();
        vm.io("io.read_bytes", io_unknown_err, Leave::RunsOut, move |_| {
            result(std::fs::read(&path), &path, |bytes| {
                Value::Bytes(std::sync::Arc::new(bytes))
            })
        })
    }

    fn write_file(vm, path: &str, contents: &str) -> Result<Step, VmError> {
        let (path, contents) = (path.to_string(), contents.to_string());
        vm.io("io.write_file", io_unknown_err, Leave::RunsOut, move |_| {
            match std::fs::write(&path, &contents) {
                Ok(()) => fs_ok(Value::Unit),
                Err(e) => write_err(&e, &path),
            }
        })
    }

    // The bytes as they are, by the rules of `write_file`.
    fn write_bytes(vm, path: &str, contents: Bytes) -> Result<Step, VmError> {
        let (path, contents) = (path.to_string(), contents.clone());
        vm.io("io.write_bytes", io_unknown_err, Leave::RunsOut, move |_| {
            match std::fs::write(&path, contents.as_slice()) {
                Ok(()) => fs_ok(Value::Unit),
                Err(e) => write_err(&e, &path),
            }
        })
    }

    // The end of stdin is a value, `Ok(None)`, as the end of every
    // other source is.
    fn read_line(vm) -> Result<Step, VmError> {
        vm.io("io.read_line", io_unknown_err, Leave::RunsOut, move |_| {
            let mut line = String::new();
            match std::io::stdin().read_line(&mut line) {
                Ok(0) => fs_ok(Value::variant(bv::NONE, [])),
                // Only the line end goes, as in `stream.stdin_lines`:
                // spaces and tabs at the end of the line are its own.
                Ok(_) => fs_ok(Value::variant(
                    bv::SOME,
                    [Value::string(without_line_end(&line))],
                )),
                // As `read_stdin` and `stream.stdin_lines` say it.
                Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                    not_utf8("a line of stdin", None)
                }
                Err(e) => io_result_err(&e, ""),
            }
        })
    }

    // All of stdin, to its end, as text.
    fn read_stdin(vm) -> Result<Step, VmError> {
        vm.io("io.read_stdin", io_unknown_err, Leave::RunsOut, move |_| {
            match read_all_stdin() {
                Ok(bytes) => text_of(bytes, "stdin"),
                Err(e) => io_result_err(&e, ""),
            }
        })
    }

    // All of stdin, to its end, as the bytes it is.
    fn read_stdin_bytes(vm) -> Result<Step, VmError> {
        vm.io("io.read_stdin_bytes", io_unknown_err, Leave::RunsOut, move |_| {
            match read_all_stdin() {
                Ok(bytes) => fs_ok(Value::Bytes(Arc::new(bytes))),
                Err(e) => io_result_err(&e, ""),
            }
        })
    }

    // Whether a person types the program's input: stdin is a terminal,
    // not a file or a pipe (nor the playground, which has no terminal).
    fn stdin_is_terminal() -> bool {
        use std::io::IsTerminal;
        std::io::stdin().is_terminal()
    }

    // Only the program args explicitly forwarded by the CLI past a `--`
    // separator (`silt run script.silt -- foo bar` → `["foo", "bar"]`).
    fn args() -> Vec<Value> {
        let args = program_args().into_iter();
        args.map(Value::string).collect()
    }
}

/// `fs.*`
pub(crate) mod fs {
    use std::path::Path;

    use super::*;

    /// Remove the path itself, never what a link leads to: a link to a
    /// directory is unlinked as a link to a file is (on Windows such a
    /// link is removed as a directory is, which is how the system
    /// removes it). A directory must be empty.
    fn remove_one(at: &Path) -> std::io::Result<()> {
        let directory = std::fs::symlink_metadata(at).is_ok_and(|md| {
            #[cfg(windows)]
            {
                use std::os::windows::fs::FileTypeExt;
                md.is_dir() || md.file_type().is_symlink_dir()
            }
            #[cfg(not(windows))]
            {
                md.is_dir()
            }
        });
        match directory {
            true => std::fs::remove_dir(at),
            false => std::fs::remove_file(at),
        }
    }

    /// A separator of the parts of a path: `/`, and `\` on Windows too.
    fn separator(c: char) -> bool {
        c == '/' || (cfg!(windows) && c == '\\')
    }

    /// `path` without the separators at its end, where a name is left
    /// before them (`link/` is `link`; `/` and `C:\` stay as they are).
    fn without_trailing_separators(path: &str) -> &str {
        let trimmed = path.trim_end_matches(separator);
        match Path::new(trimmed).components().next_back() {
            Some(std::path::Component::Normal(_)) => trimmed,
            _ => path,
        }
    }

    /// The path `fs.remove` and `fs.remove_all` remove for `path`. A
    /// separator at the end makes the system follow a link (`link/` is
    /// the directory it leads to, which `remove_dir_all` would empty):
    /// a link to a directory given so is removed as the link, without
    /// the separators. On Unix `f/` of a file, or of a link to a file,
    /// is "not a directory", and nothing is removed: looked at here, as
    /// macOS now and then removes the file it is given so. Any other
    /// path is as given, to the system's own check.
    fn removed_as(path: &str) -> std::io::Result<&str> {
        let trimmed = without_trailing_separators(path);
        if trimmed == path {
            return Ok(path);
        }
        let a_link = || std::fs::symlink_metadata(trimmed).is_ok_and(|md| md.is_symlink());
        match std::fs::metadata(trimmed) {
            Ok(md) if cfg!(unix) && !md.is_dir() => Err(std::io::ErrorKind::NotADirectory.into()),
            Ok(md) if md.is_dir() && a_link() => Ok(trimmed),
            _ => Ok(path),
        }
    }

    /// Whether `fs.remove_all` refuses `path`: its last part is `.` or
    /// `..` (`out/.`, `..`), it is a root (`/`, `C:\`), or on Windows
    /// it is a drive alone (`C:`, the current directory of that drive,
    /// as `.` is of the current one).
    fn refused_by_remove_all(path: &str) -> bool {
        let trimmed = path.trim_end_matches(separator);
        let last = trimmed.rsplit(separator).next().unwrap_or(trimmed);
        let at = Path::new(path);
        let mut parts = at.components().peekable();
        // (A drive alone, or a drive and `.`: `C:`, `C:.`.)
        let a_drive_alone = parts.peek().is_some()
            && parts.all(|part| {
                matches!(
                    part,
                    std::path::Component::Prefix(_) | std::path::Component::CurDir
                )
            });
        matches!(last, "." | "..") || (at.has_root() && at.parent().is_none()) || a_drive_alone
    }

    #[cfg(test)]
    mod tests {
        #[cfg(unix)]
        use super::removed_as;
        use super::{refused_by_remove_all, without_trailing_separators};

        /// What `fs.remove_all` refuses, on every system: `.`, `..` and a
        /// root; on Windows a drive alone too, which elsewhere is a name.
        #[test]
        fn remove_all_refuses_dot_dot_dot_a_root_and_a_drive_alone() {
            for refused in [
                ".",
                "..",
                "./",
                "../",
                "out/.",
                "out/sub/..",
                "a/./",
                "/",
                "//",
                "/..",
            ] {
                assert!(refused_by_remove_all(refused), "{refused} is refused");
            }
            for removed in ["out", "out/", "a//", "link/", "", "C:x", "a/C:"] {
                assert!(!refused_by_remove_all(removed), "{removed} is not refused");
            }
            for drive in ["C:", "c:", "C:\\", "C:/", "C:."] {
                assert_eq!(refused_by_remove_all(drive), cfg!(windows), "{drive}");
            }
        }

        /// `f/` of a file, or of a link to a file, is "not a directory"
        /// before the system is asked to remove anything (macOS now and
        /// then removed the file so); a link to a directory given so is
        /// the link, and any other path is as given.
        #[cfg(unix)]
        #[test]
        fn a_file_given_with_a_separator_at_its_end_is_refused_here() {
            let dir = std::env::temp_dir().join(format!("silt_removed_as_{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("d")).unwrap();
            std::fs::write(dir.join("f"), "f").unwrap();
            std::os::unix::fs::symlink(dir.join("f"), dir.join("flink")).unwrap();
            std::os::unix::fs::symlink(dir.join("d"), dir.join("dlink")).unwrap();
            let at = |name: &str| format!("{}/{name}", dir.display());
            for refused in ["f/", "f//", "flink/"] {
                let refused = at(refused);
                let kind = removed_as(&refused).map_err(|e| e.kind());
                assert_eq!(kind, Err(std::io::ErrorKind::NotADirectory), "{refused}");
            }
            assert_eq!(removed_as(&at("dlink//")).unwrap(), at("dlink"));
            for kept in ["d/", "f", "dlink", "gone/"] {
                assert_eq!(removed_as(&at(kept)).unwrap(), at(kept), "{kept}");
            }
            std::fs::remove_dir_all(&dir).unwrap();
        }

        /// A path that ends in separators is looked at without them, where
        /// a name is left; a root and a drive stay as they are.
        #[test]
        fn trailing_separators_go_where_a_name_is_left() {
            for (given, looked_at) in [
                ("link/", "link"),
                ("link//", "link"),
                ("a/b/", "a/b"),
                ("link", "link"),
                ("/", "/"),
                ("//", "//"),
                ("", ""),
            ] {
                assert_eq!(without_trailing_separators(given), looked_at, "{given}");
            }
            #[cfg(windows)]
            for (given, looked_at) in [("link\\", "link"), ("a\\b\\/", "a\\b"), ("C:\\", "C:\\")] {
                assert_eq!(without_trailing_separators(given), looked_at, "{given}");
            }
        }
    }

    builtins! {
        fn exists(path: &str) -> bool {
            Path::new(path).exists()
        }

        fn is_file(path: &str) -> bool {
            Path::new(path).is_file()
        }

        fn is_dir(path: &str) -> bool {
            Path::new(path).is_dir()
        }

        fn list_dir(path: &str) -> Value {
            let names = std::fs::read_dir(path).and_then(|entries| {
                let names = entries.map(|entry| {
                    let name = entry?.file_name();
                    match name.into_string() {
                        Ok(name) => Ok(Value::string(name)),
                        Err(name) => Err(name_not_utf8(Path::new(path), &name)),
                    }
                });
                names.collect::<std::io::Result<Vec<Value>>>()
            });
            result(names, path, Value::list)
        }

        // (The system makes "" without a word: it is no path, as for
        // every other function of the module.)
        fn mkdir(path: &str) -> Value {
            let made = match path.is_empty() {
                true => Err(std::io::ErrorKind::NotFound.into()),
                false => std::fs::create_dir_all(path),
            };
            result(made, path, unit)
        }

        fn remove(path: &str) -> Value {
            let removed = removed_as(path).and_then(|at| remove_one(Path::new(at)));
            result(removed, path, unit)
        }

        // A directory goes with everything in it; a file or a link goes
        // as `fs.remove` removes it, and no link is followed, also inside
        // the tree (`remove_dir_all` follows none). An error names the
        // path given, wherever in the tree it happened. A path that ends
        // in `.` or `..`, or is a root or a drive alone, is refused, as
        // `rm -r` refuses it: nothing is removed. A link to a directory
        // given with a separator at its end (`link/`) is removed itself:
        // the system would follow it, and empty what it leads to.
        fn remove_all(path: &str) -> Value {
            if refused_by_remove_all(path) {
                return io_err(Value::variant(
                    bv::IO_INVALID_INPUT,
                    [Value::string(format!(
                        "fs.remove_all does not remove ., .., a root or a drive: {path}"
                    ))],
                ));
            }
            let removed = removed_as(path).and_then(|at| {
                let at = Path::new(at);
                match std::fs::symlink_metadata(at)?.is_dir() {
                    true => std::fs::remove_dir_all(at),
                    false => remove_one(at),
                }
            });
            result(removed, path, unit)
        }

        fn rename(from: &str, to: &str) -> Value {
            match std::fs::rename(from, to) {
                Ok(()) => fs_ok(Value::Unit),
                Err(_) if moves_into_itself(from, to) => {
                    path_err_text("cannot move a directory into itself", to)
                }
                Err(e) => {
                    let about = match e.kind() {
                        _ if std::fs::symlink_metadata(from).is_err() => from,
                        std::io::ErrorKind::IsADirectory
                        | std::io::ErrorKind::NotADirectory
                        | std::io::ErrorKind::DirectoryNotEmpty => to,
                        kind => rename_failed_at(kind, from, to),
                    };
                    match about == to {
                        true => write_err(&e, to),
                        false => path_err(&e, about),
                    }
                }
            }
        }

        // A copy of a file onto itself would empty it (the destination
        // is truncated before the source is read): it is refused, and
        // nothing is written. An error names the path it is about: the
        // source is opened first, so a failure to open it names `from`,
        // and a failure after that names `to`.
        fn copy(from: &str, to: &str) -> Value {
            if same_file(from, to) {
                let same = std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "source and destination are the same file",
                );
                return result(Err::<u64, _>(same), from, unit);
            }
            if let Err(e) = std::fs::File::open(from) {
                return result(Err::<u64, _>(e), from, unit);
            }
            // (A directory opens on some systems, and is no file to copy.)
            if std::fs::metadata(from).is_ok_and(|md| md.is_dir()) {
                return path_err_text("is a directory", from);
            }
            match std::fs::copy(from, to) {
                Ok(_) => fs_ok(Value::Unit),
                Err(e) => write_err(&e, to),
            }
        }

        fn stat(path: &str) -> Value {
            // Use symlink_metadata so the returned stat describes the path
            // itself (and `is_symlink` reflects that), rather than the
            // target's metadata. Users who want the target's metadata can
            // call `fs.read_link` then `fs.stat` on the result.
            result(std::fs::symlink_metadata(path), path, |md| {
                // When the entry is a symlink, symlink_metadata reports
                // is_file=false / is_dir=false. Surface that directly so
                // callers can see "this is a symlink, neither file nor
                // dir" without a follow step.
                // modified() can fail on platforms that don't track
                // mtime, accessed() on filesystems mounted with
                // `noatime`, and created() (`btime`) is notoriously
                // flaky: it's absent on older ext4, only surfaced via
                // statx(2) on Linux, and not exposed at all on some
                // Unixes. All three map to Option(DateTime) so callers can
                // pattern-match rather than probe for sentinels.
                Value::builtin_record(ty::FILE_STAT, [
                    ("size", Value::Int(md.len() as i64)),
                    ("is_file", Value::Bool(md.is_file())),
                    ("is_dir", Value::Bool(md.is_dir())),
                    ("is_symlink", Value::Bool(md.file_type().is_symlink())),
                    ("modified", system_time_to_option_datetime(md.modified())),
                    ("readonly", Value::Bool(md.permissions().readonly())),
                    ("mode", Value::Int(permission_bits(&md))),
                    ("accessed", system_time_to_option_datetime(md.accessed())),
                    ("created", system_time_to_option_datetime(md.created())),
                ])
            })
        }

        // (The link itself is asked, not what it leads to.)
        fn is_symlink(path: &str) -> bool {
            std::fs::symlink_metadata(path).is_ok_and(|md| md.file_type().is_symlink())
        }

        fn read_link(path: &str) -> Value {
            match std::fs::read_link(path) {
                // (What the system says of a path that is no link names
                // neither the fault nor the path.)
                Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => io_err(Value::variant(
                    bv::IO_INVALID_INPUT,
                    [Value::string(format!("not a symlink: {path}"))],
                )),
                // (A target that is no UTF-8 is shown by no String: with
                // U+FFFD in it, it named no file.)
                Ok(target) if target.to_str().is_none() => {
                    let why = std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!(
                            "the target of {path} is not UTF-8: {}",
                            target.to_string_lossy()
                        ),
                    );
                    path_err(&why, path)
                }
                done => result(done, path, |target| {
                    Value::string(target.to_string_lossy().into_owned())
                }),
            }
        }

        fn walk(root: &str) -> Value {
            // Default: do NOT follow symlinks. This avoids infinite loops
            // on cyclic trees and matches the principle of least surprise
            // for build tooling (a symlink loop in node_modules should not
            // hang a build).
            let walker = walkdir::WalkDir::new(root).follow_links(false);
            // Each path is the root as given joined with the entry's path
            // inside the tree, as walkdir makes it: `content`,
            // `content/a.md`, the root first, a directory before what is
            // in it. A relative root gives relative paths, an absolute one
            // absolute paths. A link inside the tree is so shown as
            // itself, never as the path it leads to; a root that is a link
            // is gone into (walkdir follows the root) and named as given.
            let base = std::path::Path::new(root);
            let mut out: Vec<Value> = Vec::new();
            for entry in walker {
                let entry = match entry {
                    Ok(entry) => entry,
                    // The error names the path that failed, as walkdir
                    // made it from `root` (`w/locked`, not `w`): one
                    // directory that cannot be read fails the whole walk.
                    // A cause that is no io error (a loop of links, which
                    // a walk that follows none does not meet) is Other.
                    Err(err) => {
                        let at = err.path().map_or(root.into(), |at| at.to_string_lossy());
                        return match err.io_error() {
                            Some(io_error) => path_err(io_error, &at),
                            None => io_result_err_unknown(err.to_string()),
                        };
                    }
                };
                if out.len() >= MAX_FS_WALK_ENTRIES {
                    return io_result_err_unknown(format!(
                        "fs.walk: exceeded {MAX_FS_WALK_ENTRIES} entries (cap)"
                    ));
                }
                // A name that is no UTF-8 fails the walk, naming the
                // directory it is in (met before what is in it).
                if entry.depth() > 0 && entry.file_name().to_str().is_none() {
                    let dir = entry.path().parent().unwrap_or(base);
                    let why = name_not_utf8(dir, entry.file_name());
                    return path_err(&why, &dir.to_string_lossy());
                }
                out.push(Value::string(entry.path().to_string_lossy().into_owned()));
            }
            fs_ok(Value::list(out))
        }

        fn glob(pattern: &str) -> Value {
            let paths = match super::glob_walk::matches(pattern) {
                Ok(paths) => paths,
                // PatternError (bad glob pattern) is a user-input problem;
                // route to InvalidInput so callers can distinguish
                // "your pattern was malformed" from fs failures.
                Err(e) => {
                    return io_err(Value::variant(
                        bv::IO_INVALID_INPUT,
                        [Value::string(e.to_string())],
                    ));
                }
            };
            let mut out: Vec<Value> = Vec::new();
            for entry in paths {
                if out.len() >= MAX_FS_WALK_ENTRIES {
                    return io_result_err_unknown(format!(
                        "fs.glob: exceeded {MAX_FS_WALK_ENTRIES} entries (cap)"
                    ));
                }
                match entry {
                    Ok(path) => out.push(Value::string(path.to_string_lossy().into_owned())),
                    // The directory that could not be listed, not the
                    // pattern: one fails the whole call.
                    Err((dir, e)) => return path_err(&e, &dir.to_string_lossy()),
                }
            }
            fs_ok(Value::list(out))
        }
    }
}

/// `env.*`
pub(crate) mod env {
    use super::*;

    /// Refuses a change of the environment once the program has
    /// started a task or an I/O operation: from then on a thread other
    /// than the program's own may read it, and one that reads it
    /// through the C library (`getenv`: a name lookup, a TLS library)
    /// is not synchronized with `setenv`, nor takes the lock that
    /// `std::env` takes. (A spawned task is always refused: its start
    /// was the first.)
    fn not_begun(vm: &crate::vm::Vm, name: &str) -> Result<(), VmError> {
        match vm.runtime.scheduler.begun() {
            false => Ok(()),
            true => Err(VmError::new(format!(
                "{name} cannot change the environment once tasks or I/O have started: \
                 set it at the start of main"
            ))),
        }
    }

    /// Refuses a name that no variable of the environment can have:
    /// the empty one, one with `=` or one with a NUL character. (The
    /// standard library panics on them.)
    fn variable_name(name: &str, variable: &str) -> Result<(), VmError> {
        match variable.is_empty() || variable.contains(['=', '\0']) {
            true => Err(VmError::new(format!(
                "{name}: the name of a variable is not empty and holds no `=` and no NUL \
                 character, got {variable:?}"
            ))),
            false => Ok(()),
        }
    }

    builtins! {
        fn get(key: &str) -> Option<Value> {
            let value = std::env::var(key).ok();
            value.map(Value::string)
        }

        fn set(vm, key: &str, value: &str) -> Result<(), VmError> {
            variable_name("env.set", key)?;
            if value.contains('\0') {
                return Err(VmError::new(format!(
                    "env.set: the value of a variable holds no NUL character, got {value:?}"
                )));
            }
            not_begun(vm, "env.set")?;
            // SAFETY: the program has started no task and no I/O
            // operation (`not_begun`), so no thread of its runtime that
            // may read the environment exists: the change races with
            // nothing of silt's. The threads of an embedder are its own
            // to keep off it (docs/ffi.md).
            unsafe { std::env::set_var(key, value) };
            Ok(())
        }

        fn remove(vm, name: &str) -> Result<(), VmError> {
            variable_name("env.remove", name)?;
            not_begun(vm, "env.remove")?;
            // Removing a variable that is not set does nothing.
            // SAFETY: as for `env.set`.
            unsafe { std::env::remove_var(name) };
            Ok(())
        }

        // A snapshot of the environment at call time. The iteration
        // order is unspecified (on glibc it's roughly insertion order
        // into `environ`; we don't sort, to avoid lying about
        // stability). Each entry becomes a `(String, String)` tuple.
        // A variable whose name or value is not Unicode is left out,
        // as `env.get` gives `None` for it (`std::env::vars` would
        // panic on it).
        fn vars() -> Vec<Value> {
            std::env::vars_os()
                .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
                .map(|(k, v)| Value::tuple(vec![Value::string(k), Value::string(v)]))
                .collect()
        }
    }
}

#[cfg(test)]
mod line_end_tests {
    use super::without_line_end;

    /// `io.read_line` drops the line end and nothing else: spaces and
    /// tabs at the end of a line are kept, as `stream.stdin_lines`
    /// keeps them.
    #[test]
    fn only_the_line_end_is_dropped() {
        for (read, line) in [
            ("  padded \t\n", "  padded \t"),
            ("quit \r\n", "quit "),
            ("\t\r\n", "\t"),
            ("\n", ""),
            ("\r\n", ""),
            ("last line  ", "last line  "),
            ("a\r", "a\r"),
            ("a\r\r\n", "a\r"),
        ] {
            assert_eq!(without_line_end(read), line, "{read:?}");
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::io::ErrorKind;
    use std::os::unix::fs::PermissionsExt;

    use super::{permission_bits, rename_failed_at, system_time_to_option_datetime};

    /// `mode` is the permission bits only, with setuid, setgid and
    /// sticky: the file type is not in it, for a file or a directory.
    #[test]
    fn the_mode_holds_only_the_permission_bits() {
        let dir = std::env::temp_dir().join(format!("silt_stat_mode_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("d")).unwrap();
        std::fs::write(dir.join("f.txt"), "f").unwrap();
        for (name, mode) in [
            ("f.txt", 0o644),
            ("f.txt", 0o4755),
            ("d", 0o1775),
            ("d", 0o700),
        ] {
            let path = dir.join(name);
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            let md = std::fs::symlink_metadata(&path).unwrap();
            assert_eq!(permission_bits(&md), i64::from(mode), "{name} {mode:o}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A time of a file before 1970 is a date as any other.
    #[test]
    fn a_file_time_before_1970_is_a_date() {
        use std::time::{Duration, UNIX_EPOCH};
        for (before, shown) in [
            (
                Duration::new(315_619_199, 500_000_000),
                "Some(1960-01-01T00:00:00.500)",
            ),
            (Duration::new(1, 0), "Some(1969-12-31T23:59:59)"),
            (Duration::new(0, 1), "Some(1969-12-31T23:59:59.999999999)"),
        ] {
            let time = system_time_to_option_datetime(Ok(UNIX_EPOCH - before));
            assert_eq!(time.to_string(), shown, "{before:?} before 1970");
        }
    }

    /// A failed rename names the side that fails: the source when it is
    /// not there, else the destination when its directory is not there
    /// or may not be written or looked into, as fs.copy does.
    #[test]
    fn a_failed_rename_names_the_side_that_fails() {
        let dir = std::env::temp_dir().join(format!("silt_rename_side_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("closed")).unwrap();
        std::fs::create_dir_all(dir.join("open")).unwrap();
        std::fs::write(dir.join("a.txt"), "a").unwrap();
        std::fs::set_permissions(dir.join("closed"), std::fs::Permissions::from_mode(0o000))
            .unwrap();
        let at = |name: &str| dir.join(name).to_string_lossy().into_owned();
        let (a, gone) = (at("a.txt"), at("gone.txt"));
        let (closed, missing, open) = (at("closed/b.txt"), at("missing/b.txt"), at("open/b.txt"));
        for (kind, from, to, about) in [
            (ErrorKind::PermissionDenied, &a, &closed, &closed),
            (ErrorKind::NotFound, &a, &missing, &missing),
            (ErrorKind::NotFound, &gone, &open, &gone),
            (ErrorKind::AlreadyExists, &a, &open, &open),
            (ErrorKind::PermissionDenied, &a, &open, &a),
        ] {
            assert_eq!(
                rename_failed_at(kind, from, to),
                about,
                "{kind:?} {from} -> {to}"
            );
        }
        std::fs::set_permissions(dir.join("closed"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
