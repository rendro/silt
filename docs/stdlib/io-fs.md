---
title: "io / fs / env"
section: "Standard Library"
order: 8
---

# io

Functions for file I/O, stdin, stderr, command-line arguments, and debug
inspection.

## Summary

| Function | Signature | Description |
|----------|-----------|-------------|
| `args` | `() -> List(String)` | Command-line arguments |
| `eprint` | `(a) -> () where a: Display` | Print a value to stderr without trailing newline |
| `eprintln` | `(a) -> () where a: Display` | Print a value to stderr with trailing newline |
| `inspect` | `(a) -> String` | Debug representation of any value |
| `read_bytes` | `(String) -> Result(Bytes, io.IoError)` | Read entire file as bytes |
| `read_file` | `(String) -> Result(String, io.IoError)` | Read entire file as string |
| `read_line` | `() -> Result(Option(String), io.IoError)` | Read one line from stdin, or None at its end |
| `read_stdin` | `() -> Result(String, io.IoError)` | Read all of stdin as a string |
| `read_stdin_bytes` | `() -> Result(Bytes, io.IoError)` | Read all of stdin as bytes |
| `stdin_is_terminal` | `() -> Bool` | True when stdin is a terminal, false for a file or a pipe |
| `write_bytes` | `(String, Bytes) -> Result((), io.IoError)` | Write bytes to file |
| `write_file` | `(String, String) -> Result((), io.IoError)` | Write string to file |

## Errors

Every fallible `io` / `fs` function returns `Result(T, IoError)`.

| Variant                      | Meaning                                    |
|------------------------------|--------------------------------------------|
| `NotFound(path)`           | file or directory does not exist           |
| `FolderNotFound(folder)`   | the folder a write goes into does not exist |
| `PermissionDenied(path)`   | OS denied access                           |
| `AlreadyExists(path)`      | destination already exists                 |
| `InvalidInput(msg)`        | malformed argument                         |
| `Interrupted`              | syscall was interrupted                    |
| `UnexpectedEof`            | stream ended before the requested bytes    |
| `WriteZero`                | write returned 0 bytes                     |
| `Other(msg)`             | everything else: the fault, then the path (`is a directory: dir`) |

An `IoError` is shown as a human-readable summary: `"{e}"`. Most call
sites destructure specific variants when they need to branch (e.g. "create
a default when the file does not exist") and show the error otherwise. See
[stdlib errors](errors.md) for how every error enum is shown.

A function that writes (`io.write_file`, `io.write_bytes`,
`stream.write_to_file`, the target of `fs.copy` and `fs.rename`) into a
folder that does not exist gives `FolderNotFound(folder)`, which names that
folder, the one the path's last part goes into: the folder is not made
(`fs.mkdir` makes it). Shown, it reads `folder not found: <folder>`. Reads keep
`NotFound(path)`, which names the file.

```silt
import io

fn main() {
  println(io.write_file("no-such-dir/out.txt", "x")) -- Err(folder not found: no-such-dir)
  println(io.read_file("no-such-dir/out.txt")) -- Err(file not found: no-such-dir/out.txt)
}
```

See also [bytes](bytes.md) for reading/writing binary data.


## `io.args`

```
io.args() -> List(String)
```

Returns the program's own arguments as a list of strings: what the command
line has after `--` (`silt run main.silt -- a b` gives `["a", "b"]`), and the
empty list without it. Every one is text: silt refuses a command line with an
argument that is not Unicode before the program starts (`error: silt: argument 4 is
not valid Unicode`).

```silt
import io
import list

fn main() {
  let args = io.args()
  list.each(args) { a -> println(a) }
}
```


## `io.eprint`

```
io.eprint(value: a) -> () where a: Display
```

Prints a value to stderr, as `print` prints it to stdout: shown as `Display`
says, without a newline. A write to stderr that fails (a closed stderr) is
ignored: there is nowhere left to say it. Each call's text reaches stderr whole
(a text of any length, as `println`'s), so the texts of two tasks never mix
inside one call's text.

```silt
import io

fn main() {
  io.eprint("loading... ")
  io.eprintln("done")
  println("the output")
}
```


## `io.eprintln`

```
io.eprintln(value: a) -> () where a: Display
```

Prints a value to stderr followed by a newline, as `println` does to stdout.
It keeps a program's errors apart from its output: a pipe or a redirection
takes stdout only.

```silt
import io

fn main() {
  println("42")
  io.eprintln("warning: the input had an empty line")
}
```

`silt run main.silt > out.txt` writes `42` to `out.txt` and shows the
warning.


## `io.inspect`

```
io.inspect(x: a) -> String
```

Returns a debug-style string representation of any value, using silt syntax:
every string is in quotes and escaped as a program writes it (`"a\"b"`),
lists show brackets. Its result is a string, so it holds at most 10,000,000
bytes (1,000,000 in the playground): the text of a larger value is a runtime
error, as string interpolation and `string.from` of it are.

```silt
import io

fn main() {
  let s = io.inspect((1, "hello", true))
  println(s) -- (1, "hello", true)
}
```


## `io.read_bytes`

```
io.read_bytes(path: String) -> Result(Bytes, io.IoError)
```

Reads the entire contents of a file as bytes, whatever they are: a file
that is no UTF-8 (an image, a log with stray bytes) is read too. Its errors
are those of `io.read_file`. `bytes.to_string_lossy` turns the bytes into
text, with U+FFFD for what is no UTF-8.

```silt
import bytes
import io

fn main() {
  match io.read_bytes("data.bin") {
    Ok(raw) -> println(bytes.length(raw))
    Err(io.NotFound(path)) -> println("no such file: {path}")
    Err(e) -> println("Error: {e}")
  }
}
```


## `io.read_file`

```
io.read_file(path: String) -> Result(String, io.IoError)
```

Reads the entire contents of a file. Returns `Ok(contents)` on success or
`Err(IoError)` on failure. A file that is not UTF-8 is `Err(InvalidInput(...))`
with the byte where it stops being UTF-8, as for `io.read_stdin`; read it with
`io.read_bytes` instead. When called from a task, the operation
transparently yields to the scheduler while the file is being read.

```silt
import io

fn main() {
  match io.read_file("data.txt") {
    Ok(contents) -> println(contents)
    Err(io.NotFound(path)) -> println("no such file: {path}")
    Err(e) -> println("Error: {e}")
  }
}
```


## `io.read_line`

```
io.read_line() -> Result(Option(String), io.IoError)
```

Reads a single line from stdin without its line end (`\n` or `\r\n`);
spaces and tabs at the end of the line are kept. Returns
`Ok(Some(line))` for a line, `Ok(None)` at the end of stdin (and on every read
after it), as the end of a channel or of a stream is a value, and
`Err(IoError)` on failure: a line that is not UTF-8 is `Err(InvalidInput(...))`,
as for `io.read_stdin` and `stream.stdin_lines`. When called from a
task, the operation transparently yields to the scheduler. To read all of stdin at once, use
`io.read_stdin`; to read it a line at a time as a stream, `stream.stdin_lines`.

```silt
import io

fn main() {
  print("Name: ")
  match io.read_line() {
    Ok(Some(name)) -> println("Hello, {name}!")
    Ok(None) -> println("(no input)")
    Err(e) -> println("Error: {e}")
  }
}
```


## `io.read_stdin`

```
io.read_stdin() -> Result(String, io.IoError)
```

Reads all of stdin, to its end, as one string: `Ok(text)`, line ends
included, or `Err(IoError)`. Input that is not UTF-8 is
`Err(InvalidInput(...))` with the byte where it stops being UTF-8; read it with
`io.read_stdin_bytes` instead. Stdin that is already at its end gives
`Ok("")`. This is the way to write a filter: read the input, work on it, print
the result.

```silt
import io
import list
import string

fn main() {
  match io.read_stdin() {
    Ok(text) -> println("{list.length(string.lines(text))} lines")
    Err(e) -> println("Error: {e}")
  }
}
```


## `io.read_stdin_bytes`

```
io.read_stdin_bytes() -> Result(Bytes, io.IoError)
```

Reads all of stdin, to its end, as the bytes it is: `Ok(bytes)` or
`Err(IoError)`. Any input will do, UTF-8 or not.

```silt
import bytes
import io

fn main() {
  match io.read_stdin_bytes() {
    Ok(b) -> println("{bytes.length(b)} bytes")
    Err(e) -> println("Error: {e}")
  }
}
```


## `io.stdin_is_terminal`

```
io.stdin_is_terminal() -> Bool
```

`true` when standard input is a terminal, where a person types the
program's input; `false` when it is a file or a pipe (`silt run prog.silt <
input.txt`, `cat input.txt | silt run prog.silt`), and in the playground.
A program that reads commands from stdin uses it to show a prompt to a
person and none to a file.

```silt
import io

fn main() {
  let prompt = match io.stdin_is_terminal() {
    true -> "> "
    false -> ""
  }
  print(prompt)
  match io.read_line() {
    Ok(Some(line)) -> println("read {line}")
    Ok(None) -> println("(no input)")
    Err(e) -> println("Error: {e}")
  }
}
```


## `io.write_bytes`

```
io.write_bytes(path: String, contents: Bytes) -> Result((), io.IoError)
```

Writes bytes to a file as they are, creating or overwriting it: the other
half of `io.read_bytes`. Its rules and errors are those of `io.write_file`.
Bytes that are no UTF-8 (an image, a file with a stray byte for a test) are
written too.

```silt
import bytes
import io

fn main() {
  when let Ok(data) = bytes.from_list([104, 105, 255]) else {
    return println("not bytes")
  }
  match io.write_bytes("data.bin", data) {
    Ok(_) -> println("written")
    Err(e) -> println("Error: {e}")
  }
}
```


## `io.write_file`

```
io.write_file(path: String, contents: String) -> Result((), io.IoError)
```

Writes a string to a file, creating or overwriting it. Returns `Ok(())` on
success or `Err(IoError)` on failure. When called from a task, the
operation transparently yields to the scheduler while the file is being
written.

```silt
import io

fn main() {
  match io.write_file("output.txt", "hello") {
    Ok(_) -> println("written")
    Err(e) -> println("Error: {e}")
  }
}
```


---

# env

Environment variable access. Requires `import env`.

## Summary

| Function | Signature | Description |
|----------|-----------|-------------|
| `get` | `(String) -> Option(String)` | Read an environment variable |
| `set` | `(String, String) -> ()` | Set an environment variable |
| `remove` | `(String) -> ()` | Unset an environment variable (idempotent) |
| `vars` | `() -> List((String, String))` | Snapshot every environment variable |


## `env.get`

```
env.get(key: String) -> Option(String)
```

Returns `Some(value)` if the environment variable `key` is set, or `None`
if it is not.

```silt
import env

fn main() {
  match env.get("HOME") {
    Some(home) -> println("Home directory: {home}")
    None -> println("HOME not set")
  }
}
```


## `env.set`

```
env.set(key: String, value: String) -> ()
```

Sets the environment variable `key` to `value` for the current process.
A `key` that is empty or holds a `=` or a NUL character, and a `value`
that holds a NUL character, is no variable the environment can hold: a
runtime error.

The environment belongs to the whole process, and a change to it is not
synchronized with a thread that reads it at the same moment: a task, or
an I/O operation (a name lookup reads it, so may a TLS library). Until
the program starts its first task or I/O operation, its own thread is
the only one that runs; from then on, `env.set` is a runtime error, also
once those tasks have ended. A task (a piece of `task.join` and the other
calls of `task`, the function of `task.deadline`, the stages of a
stream, a server's handlers) counts, and so does every I/O
operation that runs on silt's I/O threads, the ones a program can wait
for (reading or writing a file, reading stdin, accepting, connecting, a
request); printing does not, nor do `env.get`, `fs.exists` and
`tcp.listen`. A task can never change the environment. In
`silt test` the rule holds for the whole run. Set the environment at the
start of `main`:

```text
env.set cannot change the environment once tasks or I/O have started: set it at the start of main
```

In the REPL the rule holds for the session: after its first task or
I/O operation, a new session is needed to change the environment.

```silt
import env

fn main() {
  env.set("MY_VAR", "hello")
  println(env.get("MY_VAR")) -- Some("hello")
}
```


## `env.remove`

```
env.remove(name: String) -> ()
```

Unsets the environment variable `name` for the current process.
Idempotent: removing a variable that is not set is not an error. A
`name` that no variable can have (empty, or holding a `=` or a NUL
character) is a runtime error, as for `env.set`.

```silt
import env

fn main() {
  env.set("MY_VAR", "hello")
  env.remove("MY_VAR")
  println(env.get("MY_VAR")) -- None

  -- Already unset — still OK.
  env.remove("MY_VAR")
}
```

Like `env.set`, `env.remove` is a runtime error once the program has
started a task or an I/O operation, for the same reason.


## `env.vars`

```
env.vars() -> List((String, String))
```

Returns a snapshot of every environment variable as a list of
`(name, value)` pairs. The list is materialized at call time and is
not affected by subsequent `env.set` / `env.remove` calls. A variable
whose name or value is not Unicode is left out, as `env.get` gives
`None` for it.

```silt
import env
import list

fn main() {
  let all = env.vars()
  println("env has {list.length(all)} vars")
}
```

Ordering of the returned list is unspecified — it mirrors whatever
order the underlying platform iterator produces (typically insertion
order on glibc, but do not depend on it). If you need a stable order,
sort the result yourself. A `List` of pairs was chosen over a `Map` so
that callers who *do* want to preserve platform order can, and so
duplicate-key environments (which some shells can produce) round-trip
without silent dedup.


---

# fs

Filesystem operations: queries, directory management, and file manipulation.

## Summary

| Function | Signature | Description |
|----------|-----------|-------------|
| `copy` | `(String, String) -> Result((), io.IoError)` | Copy a file |
| `exists` | `(String) -> Bool` | Check if path exists |
| `glob` | `(String) -> Result(List(String), io.IoError)` | Match paths by glob pattern |
| `is_dir` | `(String) -> Bool` | Check if path is a directory |
| `is_file` | `(String) -> Bool` | Check if path is a file |
| `is_symlink` | `(String) -> Bool` | Check if path is a symlink (without following) |
| `list_dir` | `(String) -> Result(List(String), io.IoError)` | List entries in a directory |
| `mkdir` | `(String) -> Result((), io.IoError)` | Create a directory (and parents) |
| `read_link` | `(String) -> Result(String, io.IoError)` | Read a symlink's target (without following) |
| `remove` | `(String) -> Result((), io.IoError)` | Remove a file or empty directory |
| `remove_all` | `(String) -> Result((), io.IoError)` | Remove a file, or a directory and everything in it |
| `rename` | `(String, String) -> Result((), io.IoError)` | Rename / move a file or directory |
| `stat` | `(String) -> Result(fs.FileStat, io.IoError)` | Fetch filesystem metadata for a path |
| `walk` | `(String) -> Result(List(String), io.IoError)` | Recursively list all paths under a directory |


## `fs.copy`

```
fs.copy(from: String, to: String) -> Result((), io.IoError)
```

Copies a file from `from` to `to`. Returns `Ok(())` on success or
`Err(IoError)` on failure. A `to` that is the file `from` names, by the
same path or another spelling of it (`dir/./a.txt`) or as a hard link of
it, is `Err(InvalidInput("source and destination are the same file"))`,
and nothing is written.

```silt
import fs

fn main() {
  match fs.copy("original.txt", "backup.txt") {
    Ok(_) -> println("copied")
    Err(e) -> println("Error: {e}")
  }
}
```


## `fs.exists`

```
fs.exists(path: String) -> Bool
```

Returns `true` if the file or directory at `path` exists.

```silt
import fs

fn main() {
  match {
    fs.exists("config.toml") -> println("found config")
    _ -> println("no config")
  }
}
```


## `fs.is_file`

```
fs.is_file(path: String) -> Bool
```

Returns `true` if the path exists and is a regular file.

```silt
import fs

fn main() {
  match {
    fs.is_file("data.csv") -> println("it's a file")
    _ -> println("not a file")
  }
}
```


## `fs.is_dir`

```
fs.is_dir(path: String) -> Bool
```

Returns `true` if the path exists and is a directory.

```silt
import fs

fn main() {
  match {
    fs.is_dir("src") -> println("it's a directory")
    _ -> println("not a directory")
  }
}
```


## `fs.list_dir`

```
fs.list_dir(path: String) -> Result(List(String), io.IoError)
```

Returns `Ok(entries)` with a list of entry names in the given directory,
or `Err(IoError)` if the path does not exist or is not a directory. The
entries come in the order the file system gives them, which is no order
in particular: sort the list where the order matters.

A file name that is not UTF-8 (some systems allow any bytes in a name)
cannot be a `String`, and a name with its bytes replaced would name no
file. So a directory that holds one cannot be listed: `fs.list_dir`,
`fs.walk` and `fs.glob` return
`Err(InvalidInput("a name in <dir> is not UTF-8: <name>"))`, with U+FFFD
for the bytes in `<name>`, until the file is renamed.

```silt
import fs
import list

fn main() {
  match fs.list_dir(".") {
    Ok(entries) -> list.each(entries) { name -> println(name) }
    Err(e) -> println("Error: {e}")
  }
}
```


## `fs.mkdir`

```
fs.mkdir(path: String) -> Result((), io.IoError)
```

Creates a directory at `path`, including any missing parent directories.
Returns `Ok(())` on success or `Err(IoError)` on failure.

```silt
import fs

fn main() {
  match fs.mkdir("output/reports") {
    Ok(_) -> println("directory created")
    Err(e) -> println("Error: {e}")
  }
}
```


## `fs.remove`

```
fs.remove(path: String) -> Result((), io.IoError)
```

Removes a file or an empty directory. Returns `Ok(())` on success or
`Err(IoError)` on failure. A symlink is removed itself, never what it
points to: a link to a directory is removed as a link to a file is,
and the directory stays. A link to a directory given with a separator at its end
is removed as the link: `fs.remove("link/")` removes it as `fs.remove("link")`
does. A file given so (`f/`) is no directory: `Err(not a directory: f/)`. To remove a
directory with what is in it, use `fs.remove_all`.

```silt
import fs

fn main() {
  match fs.remove("temp.txt") {
    Ok(_) -> println("removed")
    Err(e) -> println("Error: {e}")
  }
}
```


## `fs.remove_all`

```
fs.remove_all(path: String) -> Result((), io.IoError)
```

Removes a file, or a directory and everything in it, at any depth: this can
delete a lot, and nothing asks first. A symlink is removed itself, never what
it points to, also inside the tree (as `fs.walk` lists a link as itself): a
link to a directory elsewhere goes, and that directory stays. So does a link
to a directory given as `path`, with a separator at its end or without
(`link/`, `link`): the link goes, and what it points to stays. A file or a
link to a file given with a separator at its end is no directory, and
nothing is removed. A path that does
not exist is `Err(NotFound(path))`; a program that wants "gone either way"
matches it. An error from inside the tree (a directory that may not be
changed) names `path`, and what was removed before it stays removed.

A `path` whose last part is `.` or `..` (`.`, `out/.`, `../`), that is a
root (`/`, `C:\`), or on Windows a drive alone (`C:`, the current directory of
that drive) is refused, as `rm -r` refuses it, and nothing is removed:
`Err(InvalidInput("fs.remove_all does not remove ., .., a root or a drive: .."))`.

```silt
import fs
import io

fn main() {
  match fs.remove_all("out") {
    Ok(_) | Err(io.NotFound(_)) -> println("out is gone")
    Err(e) -> println("Error: {e}")
  }
}
```


## `fs.rename`

```
fs.rename(from: String, to: String) -> Result((), io.IoError)
```

Renames (moves) a file or directory from `from` to `to`. Returns `Ok(())`
on success or `Err(IoError)` on failure.

```silt
import fs

fn main() {
  match fs.rename("old_name.txt", "new_name.txt") {
    Ok(_) -> println("renamed")
    Err(e) -> println("Error: {e}")
  }
}
```


## `fs.stat`

```
fs.stat(path: String) -> Result(fs.FileStat, io.IoError)
```

```
record FileStat {
    size: Int,                   // size in bytes
    is_file: Bool,
    is_dir: Bool,
    is_symlink: Bool,            // true if the path itself is a symlink
    modified: Option(DateTime),  // last-modified time, or None if unsupported
    readonly: Bool,              // true if the OS reports the path as read-only
    mode: Int,                   // Unix permission bits; 0 on Windows
    accessed: Option(DateTime),  // last-access time, or None if unsupported / noatime
    created: Option(DateTime),   // creation (birth) time, or None if unsupported
}
```

Returns filesystem metadata for `path`. The stat is taken on the path
itself (via `symlink_metadata`): if the path is a symlink, `is_symlink`
is `true` and `is_file` / `is_dir` both report on the link rather than
its target. To stat the target, call `fs.read_link` and then `fs.stat`
on the result.

`mode` holds the Unix permission bits: the permissions, with setuid,
setgid and sticky above them (the low 12 bits of the system's mode). A
file with the permissions `rw-r--r--` (octal 644) has the mode 420
(`0x1A4`), a directory with `rwxrwxr-x` (octal 775) 509. The file type is in
`is_file`, `is_dir` and `is_symlink`. On Windows `mode` is always `0`: it
has no such bits; use `readonly` there.

`modified`, `accessed` and `created` are `Option(DateTime)` because no
timestamp is universally available:

- **`modified`** is missing only where the platform keeps no
  modification time.
- **`accessed`** is missing when the filesystem is mounted with
  `noatime` (common on modern Linux). Where present, it may also be
  coalesced (`relatime`) so it does not strictly reflect the *last*
  read.
- **`created`** (also called *birth time* or `btime`) is absent on
  older ext4 inodes, some network filesystems, and any platform that
  pre-dates the relevant `statx(2)` / `getattrlist(2)` surface.

All three fields are expressed as naive UTC `DateTime` records (no timezone
— see the `time` module's "naive" conventions).

Returns `Err(IoError)` when the path does not exist, permission is
denied, or the OS reports another I/O error.

```silt
import fs

fn main() {
  match fs.stat("README.md") {
    Ok(s) -> {
      println("size = {s.size}, modified = {s.modified}")
      match s.created {
        Some(dt) -> println("created at {dt.date.year}-{dt.date.month}-{dt.date.day}")
        None -> println("creation time not tracked on this filesystem")
      }
    }
    Err(e) -> println("Error: {e}")
  }
}
```


## `fs.is_symlink`

```
fs.is_symlink(path: String) -> Bool
```

Returns `true` if `path` names a symlink. Does **not** follow the
symlink (unlike `fs.is_file` / `fs.is_dir`, which follow). Returns
`false` if the path does not exist.

```silt
import fs

fn main() {
  match {
    fs.is_symlink("link") -> println("it's a symlink")
    _ -> println("not a symlink")
  }
}
```


## `fs.read_link`

```
fs.read_link(path: String) -> Result(String, io.IoError)
```

Returns the raw target of a symlink (the value it points at, not the
resolved destination). Errors when `path` is not a symlink or cannot
be read.

```silt
import fs

fn main() {
  match fs.read_link("link") {
    Ok(target) -> println("points at {target}")
    Err(e) -> println("Error: {e}")
  }
}
```


## `fs.walk`

```
fs.walk(root: String) -> Result(List(String), io.IoError)
```

Recursively walks the directory tree rooted at `root` and returns a
flat list of every path discovered — the root, files **and**
directories. Each path is `root` as given, joined with the entry's path
inside the tree, as `find` lists them: `fs.walk("content")` gives
`"content"`, `"content/a.md"`, `"content/sub"`, `"content/sub/b.md"`. So a
path inside the tree is the path with `root` taken off its start
(`string.strip_prefix(p, "content/")`), and every path names its file
from where `root` does: a relative `root` gives relative paths, an
absolute one absolute paths. Nothing is resolved: `..` and symlinks in
`root` stay as written. On Windows the parts are joined with `\`.

The root comes first, and a directory comes before what is in it; the
order of the entries of one directory is the file system's, which is no
order in particular: sort the list where the order matters.

**Symlinks are not followed.** A symlink inside the tree is listed as
itself (`<root>/link`), never as the path it points to, and the walk
does not go into a symlinked directory. This avoids infinite loops on
cyclic trees (including trees with a `link -> .` inside them), and a
program that walks and then removes what it found removes the link,
not its target. A `root` that is itself a symlink to a directory is
walked, and its paths are named by the link. If you need to follow
symlinks, walk, then post-filter with `fs.stat` / `fs.read_link`.

**Entry cap.** To avoid accidental OOM on huge trees, `fs.walk`
refuses to materialize more than `1_000_000` entries. Hitting the cap
returns `Err(Other("fs.walk: exceeded 1000000 entries (cap)"))` rather than
silently truncating — callers can then narrow the root or paginate at
a higher layer.

**A directory that cannot be read fails the walk.** The error names that
directory, as `fs.list_dir` would: `Err(PermissionDenied("src/locked"))`
for `fs.walk("src")`. No partial list is returned, so a list that comes
back is complete. A file name that is not UTF-8 fails the walk too (see
`fs.list_dir`).

```silt
import fs

fn main() {
  match fs.walk("src") {
    Ok(paths) -> println("{paths}")
    Err(e) -> println("Error: {e}")
  }
}
```


## `fs.glob`

```
fs.glob(pattern: String) -> Result(List(String), io.IoError)
```

Returns the list of paths matching a Unix-style glob `pattern`.
Patterns are anchored at the current working directory unless they
start with `/` (or a drive prefix on Windows). Syntax mirrors the
`glob` crate:

- `*` matches any sequence except `/`
- `?` matches a single character
- `[abc]` / `[!abc]` matches one of a character set
- `**` matches any number of directories recursively

**Symlinks are not followed** while matching, as by `fs.walk`: a symlink
is matched by its own name and is gone into only where the start of the
pattern, with no wildcard before it, names the path through it
(`out/link/*.txt` lists the directory `out/link` leads to, but
`out/l*/x.txt` and `out/*/link/x.txt` find nothing through a link), so a
`link -> .` makes no loop, and `*/` and `**/` do not list a link to a
directory.

Returns `Err(InvalidInput(msg))` if the pattern itself is malformed. The result
is subject to the same `1_000_000`-entry cap as `fs.walk`. A directory the
pattern has to list and cannot read fails the call, as for `fs.walk`, and the
error names that directory, not the pattern. So does a directory it lists
that holds a file name that is not UTF-8 (see `fs.list_dir`).

```silt
import fs

fn main() {
  match fs.glob("src/**/*.silt") {
    Ok(files) -> println("{files}")
    Err(e) -> println("Error: {e}")
  }
}
```
