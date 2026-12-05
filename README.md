# silt

A delightful language for programmers who've suffered enough. Types without annotations. Threads without locks. Errors without surprises.

```silt
import list

fn fizzbuzz(n) {
  match (n % 3, n % 5) {
    (0, 0) -> "FizzBuzz"
    (0, _) -> "Fizz"
    (_, 0) -> "Buzz"
    _ -> "{n}"
  }
}

fn main() {
  1..21 |> list.each { n -> println(fizzbuzz(n)) }
}
```

## Pattern matching

How silt branches: there is no `if`. Define your types, then match on their shape. The compiler verifies every case is handled.

```silt
type Shape {
  Circle(Int),
  Square(Int),
  Triangle(Int, Int),
}

fn area(s: Shape) -> Int {
  match s {
    Circle(r) -> 3 * r * r
    Square(w) -> w * w
    Triangle(b, h) -> b * h / 2
  }
}
```

## Parallelism

Run work in lightweight tasks, in parallel on a fixed thread pool, and communicate through channels. A call such as `task.join` returns when its tasks have ended, and a failure in one of them is a failure of the call. Every value is immutable, so there are no data races to debug. I/O operations transparently yield to the scheduler — no async/await needed.

```silt
import channel
import list
import task

fn main() {
  let ch = channel.new(10)

  task.join(
    [
      { -> channel.each(ch) { msg -> println("w1: {msg}") } },
      { -> channel.each(ch) { msg -> println("w2: {msg}") } },
      { ->
        list.each(1..100) { n -> channel.send(ch, n) }
        channel.close(ch)
      },
    ],
  )
}
```

## Errors as values

Every function that can fail returns a Result. The `?` operator propagates errors without nesting. A failure is either such a value or a runtime error (a bug: a `panic`, a division by zero), which ends the call it happens in; `task.guard` turns a runtime error into a Result.

```silt
import io
import json

type Config {
  name: String,
}

fn main() {
  match io.read_file("settings.json") {
    Ok(content) -> match json.parse(content, Config) {
      Ok(cfg) -> println("loaded: {cfg.name}")
      Err(e) -> println("parse error: {e}")
    }
    Err(io.NotFound(path)) -> println("no config at {path} — run `silt init` first")
    Err(e) -> println("read error: {e}")
  }
}
```

Stdlib errors are typed enums — `IoError`, `JsonError`, `HttpError`, and so on — so `match` can fork on specific failures like `NotFound(path)` and still show the long tail with `"{e}"`, which gives its message.

## HTTP

Built-in HTTP client and server. Pattern matching replaces routing frameworks. Requests are handled concurrently.

```silt
import bytes
import http
import json
import tcp
import url

type Todo {
  id: Int,
  title: String,
  done: Bool,
}

-- A body is bytes: this server answers with JSON, and says so.
fn reply(status, data) {
  http.Response {
    status,
    body: bytes.from_string(json.stringify(data)),
    headers: #{ "Content-Type": "application/json" },
  }
}

fn main() {
  when let Ok(listener) = tcp.listen("127.0.0.1:8080") else {
    panic("cannot listen on port 8080")
  }
  http.serve(listener) { req ->
    match (req.method, url.segments(req.url)) {
      (http.GET, ["todos"]) -> {
        let todos = [
          Todo { id: 1, title: "Learn silt", done: true },
          Todo { id: 2, title: "Build an API", done: false },
        ]
        reply(200, todos)
      }
      (http.POST, ["todos"]) -> match bytes.to_string(req.body) {
        Ok(text) -> match json.parse(text, Todo) {
          Ok(todo) -> reply(201, todo)
          Err(e) -> reply(400, #{ "error": "{e}" })
        }
        Err(e) -> reply(400, #{ "error": "{e}" })
      }
      _ -> reply(404, #{ "error": "Not found" })
    }
  }
}
```

## Type inference

The type checker infers the types of your values, closures and functions, so static type safety costs few annotations: a function that reads a field of a parameter names the parameter's record type (`user: User`), and the rest is inferred. Define records, enums, and traits when you need structure.

```silt
type User {
  name: String,
  age: Int,
}

fn greet(user: User) {
  "hello, {user.name} ({user.age})"
}

fn main() {
  let u = User { name: "alice", age: 30 }
  println(greet(u))
  println(greet(u.{ age: 31 })) -- record update
}
```

## Install

```sh
curl -fsSL https://silt-lang.com/install.sh | sh
```

The installer downloads over https only (with curl, or with GNU wget, whose redirects it follows itself and only to https; a wget that cannot be told to stop at a redirect, as busybox's, is not used) and verifies the downloaded binary against the release's `SHA256SUMS` file before extracting — a mismatch aborts the install so a corrupted archive can't land on disk. The checksum comes from the same release as the archive; when the GitHub CLI (`gh`, 2.49 or later) is installed and logged in to github.com, the installer also checks the build attestation the release workflow signed, which a replaced release fails, and refuses an archive that does not verify. Without such a `gh`, it says in one line that the attestation was not checked; `gh attestation verify silt-<version>-<target>.tar.gz --repo rendro/silt` checks a downloaded archive by hand. To upgrade an existing install without re-running the curl pipe, use `silt self-update` (which performs the same verification).

Or build from source:

```sh
git clone https://github.com/rendro/silt.git
cd silt && cargo build --release
cp target/release/silt ~/.local/bin/
```

Then:

```sh
silt init
silt run
silt test
```

`silt init` writes a `silt.toml` manifest, a starter `src/main.silt` and a first test, `src/main_test.silt`; `silt run` (no arguments, inside a package) executes the entry point, and `silt test` runs the test. `silt init --lib` starts a library instead: `src/lib.silt` with its test `src/lib_test.silt`, for other packages to import.

See `examples/` for runnable sample programs; run them from the repository's root directory (`silt run examples/hello.silt`), as some read files under `examples/`. Start with `examples/hello.silt`, `examples/fizzbuzz.silt`, and `examples/records.silt`.

## Tooling

```
silt run <file.silt>       Run a program
silt run                   Run the package's src/main.silt (inside a package)
silt run -w <file.silt>    Run and re-run on file changes
silt check <file.silt>...  Type-check without running, each file on its own
silt check                 Type-check the package (inside a package)
silt check -               Type-check the program read from stdin
silt check --format json <file.silt>   Type-check with JSON output (for CI/editors)
silt check --deny-warnings <file.silt>   Also fail on warnings (for CI)
silt test [<path>...]      Run test functions (of each file or directory given)
silt fmt [files...]        Format source code
silt fmt -                 Format the program read from stdin, to stdout
silt fmt --check           Check formatting without modifying files
silt repl                  Interactive REPL
silt init [--lib]          Create a new silt package (a library with --lib) in this directory
silt lsp                   Start the language server
silt disasm [<file.silt>]  Show bytecode disassembly
silt self-update           Update the silt binary to the latest release
silt update [<name>...]    Regenerate silt.lock for the current package's dependencies (only those named)
silt add <name> --path <path>                             Add a path-based dependency to silt.toml
silt add <name> --git <url> (--rev|--branch|--tag) <ref>  Add a git-based dependency to silt.toml
silt remove <name>         Remove a dependency from silt.toml and silt.lock
```

The `--watch` / `-w` flag works with `run`, `check`, `disasm`, and `test`. It watches the files the command reads (each program, such as a package's test files for `check` and `test`, every module it imports, plus `silt.toml` and `silt.lock`) and re-runs the command when one changes or a new one appears, stopping the previous run first if it is still going.

LSP server with diagnostics, hover types, go-to-definition, go-to-type-definition, go-to-implementation, completion, signature help, document symbols, workspace symbol search, formatting, find references, document highlight, rename, code actions, inlay hints, folding ranges, selection ranges, and semantic tokens. The prebuilt `silt` binary from the install script includes the LSP server — just run `silt lsp` and point your editor at it. Vim/Neovim syntax highlighting and editor setup ship in `editors/`.

## Reference

| Feature | Details |
|---|---|
| **keywords** | `as else fn import let match opaque pub return trait type when where` |
| **types** | inferred, with ADTs, records, and traits |
| **literals** | `42`, `0xFF`, `0b1010`, `1e5`, `1_000`, `"hi {x}"` |
| **branching** | `match`; `when ... else` leaves early |
| **mutability** | none |
| **errors** | Result / Option / ? |
| **concurrency** | CSP with real parallelism |
| **collections** | `[1, 2, 3]` list, `#{"k": "v"}` map, `#[1, 2]` set |
| **stdlib** | small but exhaustive |
| **tools** | REPL, formatter, test runner, LSP |

## Documentation

New here? Read **[Why silt](docs/why-silt.md)** to see how it compares to Rust, Go, Gleam, and OCaml. Then start with **[Getting Started](docs/getting-started.md)** to install silt and walk through the essentials, and see the **[Language Guide](docs/language-guide.md)** for the complete reference. The **[Language card](docs/language-card.md)** puts the syntax in brief and the signature of every builtin function on one page. Each module of the standard library has a reference page, listed in the guide's **[Standard Library](docs/language-guide.md#standard-library)** section; an editor shows the same text when you hover a built-in name (`list.map`, `math.cos`, `Result`, …).

Deeper dives: **[Concurrency](docs/concurrency.md)**, **[FFI](docs/ffi.md)** (embedding silt in Rust), and **[Editor Setup](docs/editor-setup.md)**.

A hosted version with an interactive playground is at [silt-lang.com](https://silt-lang.com).

## License

MIT
