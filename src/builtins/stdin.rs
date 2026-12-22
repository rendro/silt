//! The process's stdin, read through one buffer by each of its readers:
//! a program's `io.read_line`, `io.read_stdin` and
//! `stream.stdin_lines`, and the lines of a REPL that is not typed at a
//! terminal. So the REPL can look at the lines after an entry (whether
//! one goes on with it) and leave them to the program the entry runs.

use std::io::{self, BufRead, Read};

use parking_lot::{Mutex, MutexGuard};

/// What has been read of stdin and not taken.
pub(crate) struct Stdin {
    /// The bytes read, taken up to `start`.
    held: Vec<u8>,
    start: usize,
    /// Whether a read found the end.
    ended: bool,
}

static STDIN: Mutex<Stdin> = Mutex::new(Stdin {
    held: Vec::new(),
    start: 0,
    ended: false,
});

/// Stdin, for one reader at a time.
pub(crate) fn stdin() -> MutexGuard<'static, Stdin> {
    STDIN.lock()
}

/// Whether a reader holds stdin: one that may wait for it.
#[cfg(feature = "repl")]
pub(crate) fn is_being_read() -> bool {
    STDIN.is_locked()
}

/// How many bytes one read of stdin takes at most (more than the buffer
/// of `std::io::Stdin`, so its reads go past that buffer, which nothing
/// fills).
const READ_AT_ONCE: usize = 64 * 1024;

/// The next line, with its `\n` if it has one, taken, if stdin's buffer
/// holds it whole (its `\n`, or stdin's end after it); `None`, with
/// nothing taken, if it does not, or another reader holds the buffer
/// (one that may wait for stdin). It never waits.
pub(crate) fn held_line() -> Option<Vec<u8>> {
    let mut stdin = STDIN.try_lock()?;
    let held = &stdin.held[stdin.start..];
    let n = match held.iter().position(|b| *b == b'\n') {
        Some(at) => at + 1,
        None if stdin.ended && !held.is_empty() => held.len(),
        None => return None,
    };
    let line = held[..n].to_vec();
    stdin.start += n;
    Some(line)
}

impl Stdin {
    /// Read stdin once, adding what it gives to what is held; how many
    /// bytes it gave (none at the end).
    fn read_more(&mut self) -> io::Result<usize> {
        self.held.drain(..self.start);
        self.start = 0;
        let old = self.held.len();
        self.held.resize(old + READ_AT_ONCE, 0);
        let read = io::stdin().lock().read(&mut self.held[old..]);
        self.held.truncate(old + *read.as_ref().unwrap_or(&0));
        self.ended = read.as_ref().is_ok_and(|n| *n == 0);
        read
    }

    /// The next line, without its `\n` or `\r\n`; `None` at the end.
    /// The bytes after the last `\n` are the last line.
    pub(crate) fn next_line(&mut self) -> io::Result<Option<String>> {
        let mut line = String::new();
        if self.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        line.truncate(without_line_end(&line).len());
        Ok(Some(line))
    }

    /// The line `n` lines after the next one (0: the next line) as
    /// [`Stdin::next_line`] will give it, without taking it, if stdin
    /// has it: held, or written and waiting to be read. A line that is
    /// not written yet is not waited for.
    #[cfg(feature = "repl")]
    pub(crate) fn line_ahead(&mut self, n: usize) -> Option<String> {
        loop {
            let mut lines = self.held[self.start..].split_inclusive(|b| *b == b'\n');
            if let Some(line) = lines.nth(n)
                && (line.ends_with(b"\n") || self.ended)
            {
                return Some(without_line_end(&String::from_utf8_lossy(line)).to_string());
            }
            if self.ended || !waiting() || self.read_more().is_err() {
                return None;
            }
        }
    }
}

impl Read for Stdin {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let held = self.fill_buf()?;
        let n = held.len().min(out.len());
        out[..n].copy_from_slice(&held[..n]);
        self.consume(n);
        Ok(n)
    }
}

impl BufRead for Stdin {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        if self.start == self.held.len() {
            self.read_more()?;
        }
        Ok(&self.held[self.start..])
    }

    fn consume(&mut self, n: usize) {
        self.start = (self.start + n).min(self.held.len());
    }
}

/// A line as read, without its line end: `\n` or `\r\n`. A last line
/// with no line end is whole.
pub(crate) fn without_line_end(line: &str) -> &str {
    line.strip_suffix('\n')
        .map_or(line, |rest| rest.strip_suffix('\r').unwrap_or(rest))
}

/// Whether a read of stdin would not wait: bytes or its end are there.
#[cfg(all(feature = "repl", unix))]
fn waiting() -> bool {
    let mut fd = libc::pollfd {
        fd: libc::STDIN_FILENO,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: `fd` is one valid `pollfd`, and the count says one; a
    // timeout of 0 asks without waiting.
    unsafe { libc::poll(&mut fd, 1, 0) > 0 }
}

/// Whether a read of stdin would not wait: a pipe holds bytes or its
/// writer has closed it; a file always.
#[cfg(all(feature = "repl", windows))]
fn waiting() -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_PIPE, GetFileType};
    use windows_sys::Win32::System::Pipes::PeekNamedPipe;
    let handle = io::stdin().as_raw_handle();
    // SAFETY: `handle` is the process's stdin handle; `PeekNamedPipe`
    // writes one u32 to `available` and reads no buffer (null, size 0).
    unsafe {
        if GetFileType(handle) != FILE_TYPE_PIPE {
            return true;
        }
        let mut available: u32 = 0;
        let null = std::ptr::null_mut();
        PeekNamedPipe(handle, null, 0, null.cast(), &mut available, null.cast()) == 0
            || available > 0
    }
}

/// (Elsewhere a read is taken to have its line.)
#[cfg(all(feature = "repl", not(any(unix, windows))))]
fn waiting() -> bool {
    true
}

#[cfg(test)]
mod tests {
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
