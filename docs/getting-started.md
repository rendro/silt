---
title: "Getting Started"
section: "Guide"
order: 1
description: "Install silt, write your first program, and tour the language through runnable examples."
---

# Getting Started

Silt is a statically-typed, expression-based language with a small, fixed keyword set, full immutability, and CSP-style concurrency. Branching is pattern matching: there is no `if`. Types are inferred. Errors are values.

This guide walks you through the essentials. For the complete reference, see the [Language Guide](language-guide.md).

## Install

```sh
curl -fsSL https://silt-lang.com/install.sh | sh
```

Or build from source:

```sh
git clone https://github.com/rendro/silt.git
cd silt && cargo build --release
cp target/release/silt ~/.local/bin/
```

## Your first program

```sh
silt init
silt run
silt test
```

`silt init` creates a `silt.toml` manifest, a starter `src/main.silt` and a first test, `src/main_test.silt`. `silt run` (with no arguments, inside the package directory) executes the package's entry point, and `silt test` runs the test. That's the whole loop. (`silt init --lib` creates a library instead, `src/lib.silt` with its test `src/lib_test.silt`, for other packages to import.)

See `examples/` in the repository for runnable sample programs — start with `examples/hello.silt`, `examples/fizzbuzz.silt`, and `examples/records.silt`.

## 1. Bindings

Everything is immutable. `let` binds a name to a value. You can shadow within a block or function body, but you can't reassign. (Top-level names must be unique at module scope, so shadowing applies to local bindings.)

```silt
fn main() {
  let x = 42
  let x = x + 1 -- shadows, x is now 43
  print(x)
}
```

## 2. Functions

```silt
fn add(a, b) {
  a + b
}
```

The last expression is the return value. No `return` keyword needed (though it exists for early exits).

Closures are written in braces, parameters before the `->`:

```silt
let double = { x -> x * 2 }
let add = { x: Int, y: Int -> x + y }
```

## 3. Pattern matching

How silt branches: there is no `if`. Match on constructors, tuples, lists, records, guards, ranges, or-patterns.

```silt
fn describe(n) {
  match n {
    0 -> "zero"
    1 | 2 | 3 -> "small"
    _ when n < 0 -> "negative"
    _ -> "big"
  }
}
```

Match destructures:

```silt
let (x, y) = (1, 2)

match items {
  [] -> "empty"
  [head, ..tail] -> "non-empty"
}
```

## 4. Types

Types are inferred. You only write them for declarations:

```silt
type User {
  name: String,
  age: Int,
}

type Shape {
  Circle(Float),
  Rect(Float, Float),
}

fn area(shape) {
  match shape {
    Circle(r) -> 3.14 * r * r
    Rect(w, h) -> w * h
  }
}
```

## 5. Modules and imports

Every `.silt` file is a module. Items are private unless marked `pub`. Import a module to use its contents:

```silt
import geometry -- qualified:  geometry.area(3, 4)
import geometry as g -- aliased:    g.area(3, 4)
import geometry.{ area, perim } -- direct:     area(3, 4)
```

`import` brings in both stdlib modules (`list`, `io`, `channel`, …) and your own files. If `src/geometry.silt` defines a `pub fn area`, then any other file in the package can `import geometry` and call `geometry.area(...)`:

```silt
-- src/geometry.silt
pub fn area(w, h) {
  w * h
}

fn helper(x) {
  x * 2
} -- private: only visible inside geometry.silt
```

```silt
-- src/main.silt — anywhere in this file, `geometry.area(3, 4)` now resolves.
import geometry
```

A package that other packages use is a library: what they get from
`import <name>` is its `src/lib.silt`, the one module a dependency
exposes, and it needs no `src/main.silt`. A package declares a
dependency with `silt add <name> --path <path>`, or with
`silt add <name> --git <url> --tag <tag>` (a git dependency names its
tag, `--branch <branch>` or `--rev <commit>`).

See [Modules](language/modules.md) for the full rules.

## 6. Errors as values

No exceptions. Fallible functions return `Result`. The `?` operator propagates errors when the
surrounding function returns the same `Err` type:

```silt
import io

fn read_head(path) {
  let content = io.read_file(path)?
  Ok(content)
}
```

Where the error types differ, wrap each error in a variant of your own error
type first. A variant is a function of its fields, so `result.map_err` takes
it by name:

```silt
import io
import json
import result

type Config {
  port: Int,
}

type LoadError {
  Unreadable(io.IoError),
  Malformed(json.JsonError),
}

fn load(path: String) -> Result(Config, LoadError) {
  let text = io.read_file(path) |> result.map_err(Unreadable)?
  json.parse(text, Config) |> result.map_err(Malformed)
}
```

`main` may return a `Result` too, and use `?`. An `Err` that reaches the end
of `main` is the program's message to its user: `silt run` writes it as one
line, `error: <e>`, and the program exits with status 1.

```silt
-- noexec
import io

fn main() -> Result((), io.IoError) {
  let content = io.read_file("app.json")?
  println(content)
  Ok(())
}
```

Use `match` to handle the result. Every stdlib error enum (here `IoError`) is shown as its
message, so you can pattern-match on specific variants and show anything else with `"{e}"`:

```silt
import io
import string

fn main() {
  match io.read_file("app.json") {
    Ok(content) -> println("loaded {string.length(content)} characters")
    Err(io.NotFound(path)) -> println("file does not exist: {path}")
    Err(e) -> println("error: {e}")
  }
}
```

## 7. Pipes and trailing closures

The `|>` operator passes the left value as the first argument of the right:

```silt
import list

[1, 2, 3, 4, 5]
|> list.filter { n -> n > 2 }
|> list.map { n -> n * n }
|> list.fold(0) { acc, n -> acc + n }
```

## 8. Concurrency

Run work in lightweight tasks that run in parallel, and communicate through channels. A call such as `task.join` returns when its tasks have ended, and a failure in one of them is a failure of the call. I/O inside tasks transparently yields — no async/await.

```silt
import channel
import task

fn main() {
  let ch = channel.new(10)

  task.join([
    { -> channel.each(ch) { msg -> println("got: {msg}") } },
    { ->
      channel.send(ch, "hello")
      channel.send(ch, "world")
      channel.close(ch)
    },
  ])
}
```

## Tooling

```sh
silt run <file.silt>       -- run a program
silt run                   -- run the package's src/main.silt (inside a package)
silt run <dir>             -- run the package in that directory (its src/main.silt)
silt run <file.silt> -- a b   -- run it with the arguments a and b (io.args())
silt run -w <file.silt>    -- run and re-run on file changes
silt check <file.silt>...  -- type-check without running, each file on its own
silt check                 -- type-check the package (inside a package)
silt check -               -- type-check the program read from stdin
silt check --format json <file.silt>   -- type-check with JSON output (for CI/editors)
silt check --deny-warnings <file.silt>   -- also fail on warnings (for CI)
silt test [<path>...]      -- run test functions (of each file or directory given)
silt fmt [files...]        -- format source code
silt fmt -                 -- format the program read from stdin, to stdout
silt fmt --check           -- check formatting without modifying files
silt repl                  -- interactive REPL
silt init [--lib]          -- create a new silt package (a library with --lib) in this directory
silt lsp                   -- start the language server
silt disasm [<file.silt>]  -- show bytecode disassembly
silt self-update           -- update the silt binary to the latest release
silt update [<name>...]    -- regenerate silt.lock for the current package's dependencies (only those named)
silt add <name> --path <path>  -- add a path-based dependency to silt.toml
silt add <name> --git <url> (--rev|--branch|--tag) <ref>  -- add a git-based dependency to silt.toml
silt remove <name>         -- remove a dependency from silt.toml and silt.lock
```

A path given to `run`, `check`, `test`, `fmt` or `disasm` is a `.silt` file or a directory, and a directory that holds a `silt.toml` is that package: `silt check app` checks the package `app` as `silt check` inside it does, and `silt disasm app` shows its `src/main.silt`. Another directory stands for the `.silt` files under it (for `test`, its test files); `run` and `disasm` need one program, so they take only a package's directory. Any other file is refused: `silt check notes.txt` is an error, not a check of the text as silt.

The `--watch` / `-w` flag works with `run`, `check`, `disasm`, and `test`. It watches the files the command reads (each program, such as a package's test files for `check` and `test`, every module it imports, plus `silt.toml` and `silt.lock`) and re-runs the command when one changes or a new one appears, stopping the previous run first if it is still going.

`silt check -` and `silt fmt -` read the program from stdin, as an editor that pipes a buffer through them needs: `silt fmt -` writes the formatted program to stdout (with `--check`, nothing, and exit 1 when it is not formatted), and `silt check -` reports what it finds at `<stdin>`. The program is a file of the working directory: it imports the modules beside it and belongs to the package there. `-` takes no other file with it.

`silt fmt` changes the layout of a file and, beside it, only these spellings, each of which the checker reads the same:

- parentheses that group nothing and trailing commas go; a closure that is the last argument is written behind the call (in a `match` header, inside the parentheses);
- imports move to the top of the file, sorted;
- `(a | b) | c` in a pattern is written `a | b | c`, and a closure's or a `match` arm's body of one expression in braces of its own is written without them;
- `xs |> f()` is written `xs |> f`;
- a `return x` on the last line of a function is written `x`;
- a last line `()` behind a `let` in a function's body is left out;
- `-> ()` of a function at the top level is left out when the body's value is `()` by its form (the body is empty, or its last line is a `let`, `()` or `return ()`) and the signature names no type variable, or a parameter has no type; it stays when the function's own body has a `return` of anything but a written `()` (a `return` in a closure is the closure's; `return u` with `let u = ()` keeps `-> ()`, since the form shows no `()`). Anywhere else `-> ()` stays: it is a return type, like `-> Int`, that the checker holds the function to, and leaving it out could change what the checker says (a body that ends in a call might return a value by mistake; with a type variable, the signature is what lets the body call the function at another type). The methods of traits and impls keep theirs.

A comment at a token that is left out stays, next to where the token was.

`silt check` checks a file as a module: a file needs no `main` to check (a library module, a file of types and traits, a test file), and a `main` it has must take no parameters. `silt run` starts a program at `main`, so it asks for one.

`silt check` reports what is wrong with the whole file: a declaration that does not parse is one error, and the declarations behind it are read and checked all the same, as is the text behind a character that belongs to no token. A file's errors and warnings come in the order of their places in it, the errors of a line before its warnings, and every command reports the files in the order of their paths, compared name by name (`a/b.silt` before `a-b.silt`, on every system). At most fifty syntax errors of a file are shown, with a count of the rest. A file that ends inside a string or a `{- -}` comment that is not closed reports that and nothing else. A file with a syntax error is never run or formatted.

Some problems are warnings, not errors: an import that nothing uses, a name that nothing reads, a private function that nothing calls, a local that hides an import. A warning never stops a program: `silt run`, `silt test` and the REPL show it and go on. Every command shows the warnings of every module that the program or its tests import, each once, and never a dependency's. A warning's help line names its fix, and changing the code is the only way to silence it. In a package, `silt check` checks every module in `src/`, imported or not, each other `.silt` file in a sub-directory of `src/` or under `tests/` (as a program of its own, which imports the package's modules), and the test files (`*_test.silt`), so one command sees every error and warning, and `silt check --deny-warnings` exits with 1 when there is one: that is the step for CI. When it finds no error, `silt check` says so in one line, with the number of modules it checked (each file of silt code, a test file and a dependency's module too), after the warnings if there are any: `checked 9 modules: no errors`; with `--format json` it writes the array alone. `silt test` checks the package the same way before it runs a test (also when the path it is given is in the package), and fails when the package has an error, even one that no test file imports.

Errors and warnings are shown in color when stderr is a terminal. `NO_COLOR` set to any value but the empty one turns color off, and so do `FORCE_COLOR=0` and `TERM=dumb`; `FORCE_COLOR` set to anything else but the empty value turns it on, also into a pipe or a file. `NO_COLOR` wins over `FORCE_COLOR`.

`silt repl` checks each input as `silt check` checks a file, and runs it. The REPL runs an input as soon as it is complete, so a line that starts with `|>` is a new input: end the line before it with `|>`, or put the pipeline in parentheses. Piped input (stdin is not a terminal) is read as a file is: a line that starts with `|>` or another infix operator but `+` and `-` goes on with the input before it. A command (`:type`, `:doc`, `:help`, `:quit`: a `:` and a command's name, then the end of the line or a space, however far in the line stands) is one also while an input goes on over several lines: the lines read so far are dropped, and the REPL says so. Any other line is code (`: Int) -> Int`, a parameter's type on a line of its own), and in a string or a `{- -}` comment that is still open a line is text. It sees the directory it was started in as a script does: `import shapes` loads `shapes.silt` beside it, or `src/shapes.silt` and the dependencies of the package there. An input sees what the inputs before it define; an input that the checker refuses is dropped and changes nothing. An input that fails while it runs binds no name, but what it did before that stays: a value it sent is in the channel, a task it started goes on, and the type it gave a channel of an earlier input is that channel's type (`channel.send(c, 1)` and then an error leaves `c` a channel of `Int`). Defining a function again replaces it for every caller: the functions, closures and tasks of earlier inputs call the new one from then on, so a fix to a helper reaches the code that uses it. While code of the session uses the function, the new one must have its type: one with another type is refused, with the names of what uses it, and the old one stays (a `let` whose value can hold no function, a number or a list of numbers, uses nothing: its code ran when its input did); once nothing uses it, the new type is accepted, as a new function. A function value taken before (`let f = h`) stays the function it was, and what it calls by name, itself too, is the newest: in the session below, `f(3)` runs the old body once and the new one below it, so it gives 21 where `h(3)` gives 30:

```
silt> deep fn h(n: Int) -> Int {
  ...   match n {
  ...     0 -> 0
  ...     _ -> 1 + h(n - 1)
  ...   }
  ... }
silt> let f = h
silt> deep fn h(n: Int) -> Int {
  ...   match n {
  ...     0 -> 0
  ...     _ -> 10 + h(n - 1)
  ...   }
  ... }
silt> f(3)
21
silt> h(3)
30
```

Defining a `let`, a type or a trait again makes a new definition for the inputs after it: code from earlier inputs keeps the one it was written against. The value of a `let` that binds a name again reads the earlier one (`let x = x + 1`), but in `let f = { ... }`, a closure written right there (also under `as`), `f` is that closure, as in a file: a fixed closure entered again calls itself, not the old one. Errors are shown at `<repl:n>:line:col`, the `n`th input. A module is read the first time an input imports it and kept for the session: edits to its file are seen after a restart. In a package, the REPL updates `silt.lock` as `silt run` does. An input may hold several declarations and then statements, as a paste of some lines does. Ctrl-C stops the input that runs and gives the prompt back; a second one ends the REPL, for a call that does not return. `:type <expr>` shows the type of an expression without running it (`:type Some` is `Fn(a) -> Option(a)`; its expression is checked as an input, and counts as one), and `:doc <name>` what a builtin is: a function's signature, the declaration of a type, a trait or a variant's enum, with what its docs say first, or all a module declares (`:doc list.map`, `:doc Option`, `:doc string`). `:doc` takes a name as code writes it, also a variant by its enum and a method by its trait (`:doc Option.Some`, `:doc Number.from_int`, `:doc json.Encode.encode`). Of a function an input defined, or one of a module an input imported (`:doc shapes.area` after `import shapes`), `:doc` shows the signature and the doc comment; of a type, a variant or a trait an input declared or imported (`:doc Shape`, `:doc Shape.Circle`, `:doc shapes.Shape.Circle`), the declaration as it was written (a trait with one method a line and without the default bodies of its methods, an opaque type of an imported module by its header, as another module sees it) and its doc comment; of a method of a trait (`:doc Describe.describe`, `:doc Number.from_int`), its signature and its doc comment, else the trait's; of a `let` an input bound (`:doc k`), its name and its type as `:type` writes it (`k: Int`), and its doc comment; of a module an input imported (`:doc shapes`, or the name it is imported as), all it declares, as of a builtin module. An input of nothing but comments is the doc comment of the declaration the next input starts with, as comments right above a declaration are in a file. `:help` lists the commands.

### Staying up to date

Run `silt self-update` to replace the installed binary with the latest GitHub release. It detects your platform, fetches the prebuilt archive over https, verifies it against the release's SHA-256 checksum and, when the GitHub CLI (`gh`, 2.49 or later) is installed and logged in to github.com, against the build attestation the release workflow signed, and atomically swaps the binary in place — no need to re-run the install script. Verification is fail-closed: a mismatch, a missing `SHA256SUMS` file or an attestation that does not verify aborts the update without touching the installed binary. Pass `--dry-run` to preview the version that would be installed, or `--force` to reinstall when already current.

The bare `silt update` command regenerates `silt.lock` from the current package's `silt.toml`, and prints a line for each dependency whose pin changed (``frontmatter: 27ae3b4 -> 3b8d81f (tag `v0.2.0` now names another commit)``; a dependency that is new or gone says `added` or `removed`), or `silt.lock is up to date.`; a `silt.lock` it cannot read is said first (`silt.lock could not be read (E0607): written again from silt.toml`), and each dependency is then `added`. Use `silt self-update` for binary self-updates.

`silt check`, `silt run` and `silt test` fetch the git dependencies of `silt.toml` that are not in silt's cache. The language server fetches nothing: opening a folder in an editor runs no git and connects to no host. A git dependency that is not fetched yet is an error on its line of `silt.toml` in the editor, "not fetched: run `silt check`" ("not fetched or not pinned in silt.lock: run `silt check`" when `silt.lock` pins no commit for it); once `silt check` has fetched it and pinned its commit, the editor reads it from the cache. A project that `silt check` refuses gets no `silt.lock`: `silt check` says why.

`silt.lock` pins each git dependency to a commit and to a checksum of its sources (`silt.toml` and `src/`). Every command that loads the dependency compares its checkout with that checksum and refuses one that differs, naming the dependency, both checksums and the checkout in silt's cache: a checkout that was changed after it was fetched never runs. A checkout holds the files of its commit, byte for byte whatever your git configuration makes of line ends (`core.autocrlf`), and not the repository's history, so the cache grows by the size of the code. The files of a checkout are read-only once its checksum is taken, so an editor warns before an edit of one (go-to-definition opens them); its directories are not, so the checkout can be deleted. Delete that checkout to fetch the commit again (in Windows PowerShell with `Remove-Item -Recurse -Force`: without `-Force` it refuses read-only files). An error in the code of a git dependency is shown at the file's path in the dependency, followed by the dependency, its ref and its commit: ``src/lib.silt:4:3 (dependency `frontmatter`, branch `main` at 0f1a42a)``. `silt update` takes nothing from the cache: it fetches every git dependency afresh and pins what it fetched. `silt update frontmatter` does that for the dependency `frontmatter` alone (several names may follow): its branch or tag is looked up again (and a dependency of another package on the same repository and ref moves with it), and every other dependency keeps the commit `silt.lock` pins it to. A name that is not a key of the package's `[dependencies]` is an error. A package in the same repository that a git dependency names by a path (`inner = { path = "inner" }`) is pinned as a part of it: its entry holds the repository, the commit, its directory as `path` and a checksum of its own. A path dependency of your own package has no checksum in `silt.lock`: its sources change as you work on them. A path dependency, and a git dependency given by a relative path (`git = "../repo"`), is written as a path relative to the directory of `silt.toml`, so a package moved or checked out elsewhere together with its dependencies keeps its `silt.lock`. A pin holds however the repository's URL is written: written another way in `silt.toml` (`file://` and an absolute path for `../repo`, say), the dependency keeps the commit `silt.lock` pins, and `silt.lock` then writes the URL as `silt.toml` does. Until it has, the editor and `silt disasm`, which do not write `silt.lock`, say "silt.lock writes the URL of dependency `frontmatter` another way than silt.toml": `silt check` writes it and keeps the pin. The cache holds one checkout of each commit of a repository, however its URL is written, and a checkout of the commit `silt.lock` pins is read from it also when a repository on this machine is no longer there (moved, deleted).

## What's next

- **[Language Guide](language-guide.md)** — complete coverage of every feature
- **[Standard Library](language-guide.md#standard-library)** — a reference
  page for each built-in module, with the signature and an example of each
  function. An editor shows the same text when you hover `list.map`,
  `math.cos`, `Result`, …
- **[Concurrency](concurrency.md)** — the full CSP model, channels, and select
- **[FFI Guide](ffi.md)** — embed silt in Rust applications
- **[Editor Setup](editor-setup.md)** — configure your editor for silt
