# Running the tests

## The whole suite

```
cargo nextest run --all-features --no-fail-fast
cargo test --all-features --doc
```

[cargo-nextest](https://nexte.st) runs the test binaries in parallel and
is what CI uses. `.config/nextest.toml` caps the `concurrency` suite at
four threads; its tests assert on timing and fail when the machine is
oversubscribed. With plain `cargo test`, run that suite on its own:
`cargo test --all-features --test concurrency -- --test-threads=4`.

Never run two test runs at once on one machine: the timing tests of the
`concurrency` suite fail under load.

The suites are built with every feature, as above, or with the default
features; they do not build with `--no-default-features`, which CI
checks for the library and the binary only
(`cargo check --no-default-features --lib --bins`).

## Unsafe code under Miri and the sanitizers

The nightly workflow (`.github/workflows/fuzz-nightly.yml`) runs the
unit tests that reach silt's unsafe code under Miri and under the
thread and address sanitizers. With a nightly toolchain (`rustup
component add --toolchain nightly miri rust-src`), on x86_64 Linux:

```
bash .github/scripts/miri.sh
bash .github/scripts/sanitizer.sh thread
bash .github/scripts/sanitizer.sh address
```

Each script says which tests it runs, which it leaves out and why.

## One suite, one area

```
cargo nextest run --all-features --test lang          # lang, meta, typecheck, cli, lsp, frontend, heavy, oracle, concurrency, database
SILT_GOLDEN_FILTER=lang/traits/ cargo nextest run --all-features --test golden
```

The golden cases and their format are described in `golden/README.md`.
The full repro corpus runs with
`SILT_GOLDEN_FULL_CORPUS=1 cargo nextest run --all-features --test golden -E 'test(verdict_shard)'`.

## The database suite

`tests/database` runs silt programs that use the `postgres` module
against a PostgreSQL server: each `<case>.silt` must exit with status 0,
write nothing to stderr and write exactly `<case>.stdout`. The programs
read the server's URL from `SILT_TEST_POSTGRES_URL`; the role it names
must be allowed to create tables in the database, and needs nothing
more. Each case drops the tables it makes. A case whose first lines
are `-- env: NAME=value` runs with those variables set.

```
SILT_TEST_POSTGRES_URL='postgres://silt_orm:silt_orm_dev@127.0.0.1/silt_orm_test?sslmode=disable' \
  cargo nextest run --all-features --test database
```

A server for it, if none is at hand (the one CI starts):

```
docker run --rm -p 127.0.0.1:5432:5432 -e POSTGRES_USER=silt_orm \
  -e POSTGRES_PASSWORD=silt_orm_dev -e POSTGRES_DB=silt_orm_test postgres:16
```

Without the variable every case is skipped: it writes `database case
SKIPPED` to stderr and passes, so the whole suite above stays runnable
on a machine without a server. `cargo nextest` shows those lines (its
summary still counts the cases as passed). Plain `cargo test` hides the
output of a test that passes: there a run without a server reads
"19 passed" and says nothing more, and `cargo test --all-features --test
database -- --nocapture` shows the lines. In CI (`CI` is set) a case
without the variable fails instead: the job that runs this suite starts
the server, and a run that tested nothing must not be green. No other
CI job runs the suite (`.github/scripts/run-test-partition.sh` leaves
it out).

One run at a time against one server: the cases' tables and locks are
named by case, not by run, so two runs of the same case at once disturb
each other (one may wait for the other's lock and never end). Within a
run nextest takes the cases one at a time (`.config/nextest.toml`). A
run that was killed may leave a case's table behind; the case's next
run drops it first.

## The formatter's property runner

`tests/frontend/fmt_property/mod.rs` formats each input and checks that
the formatter did not refuse it, that the result parses and holds the
input's comments, and that a second pass changes nothing. Its inputs are
the examples, the docs' `silt` snippets, the golden cases, the fuzz
corpus `fuzz/corpus/fuzz_formatter`, and comment mutants made in the
test: an input with one `--` or `{- -}` comment in one gap between two
tokens.

```
cargo nextest run --all-features --test frontend -E 'test(fmt_property)'   # the examples and a sample of their mutants
cargo nextest run --all-features --test heavy -E 'test(fmt_property)'      # every input, a sample of the mutants
```

| Variable | Meaning |
|---|---|
| `SILT_FMT_FULL=1` | (`heavy`) a mutant for every gap of every example, snippet and golden case |
| `SILT_FMT_CORPUS=<dir>` | (`heavy`) also every `.silt` file under the directory |
| `SILT_FMT_CORPUS_ALL=1` | (`heavy`) every file under that directory, whatever its name (a fuzz corpus) |
| `SILT_FMT_WORKERS=<n>` | (`heavy`) the number of threads (default: 2, and every CPU for the full sweep) |
| `SILT_FMT_REPORT=<file>` | append the counts and every failure to the file |
| `SILT_FMT_FAILED=<dir>` | keep each input that failed as a file in the directory |
| `SILT_FMT_STRESS=<count>` | (`heavy`) run `random_comments`: that many inputs with 2 to 12 comments each at random sites |
| `SILT_FMT_SEED=<n>` | (`heavy`) the seed of those random sites (default 1) |
| `SILT_FMT_ONLY=<text>` | only the inputs whose name holds the text: one file with every mutant of it (`SILT_FMT_ONLY=fmt/printer__pipelines SILT_FMT_FULL=1`) |

A passing test prints nothing under nextest; add `--success-output
immediate` to see the counts, or read the report file.

No input may fail: a refusal is a defect of the formatter.

The runner also checks that the comments that start a file, up to the
first empty line or declaration, are the first bytes of the result: the
golden harness reads a case's directives there.

The full sweep, with other corpora (a fuzz corpus, generated mutants)
added from outside the tree, and the random comments, in release:

```
SILT_FMT_FULL=1 SILT_FMT_CORPUS=<dir> SILT_FMT_REPORT=/tmp/fmt.txt \
  cargo test --release --all-features --test heavy every_input -- --nocapture
SILT_FMT_STRESS=200000 cargo test --release --all-features --test heavy random_comments -- --nocapture
```

## The order of module initialisers

`tests/heavy/init_order_sweep.rs` holds that `silt fmt` does not change
the order a program's modules are initialised in: for every directory
case of the corpus with more than one `.silt` file, `silt disasm` of the
entry lists the module initialisers in the same order before and after
`silt fmt` of a copy of the case. The run order itself is held by the
golden cases `lang/modules/init_order__*`, whose modules print while
they are initialised.

```
cargo nextest run --all-features --test heavy -E 'test(init_order)'
```

## The differential oracle

`tests/oracle` takes programs that check clean and whose code names no
builtin that reaches outside the VM (files, the environment, the
network, arguments, stdin), compiles each, verifies every compiled
function again, and runs it twice, each run on a VM of its own with its
output in a buffer: once in slices of 2000 steps, and once in slices of
one step, where the program is stopped and resumed after every
instruction (`Vm::set_time_slice`). The two runs must agree in output,
in the failures that nothing read (a stream stage's) and in `main`'s
value or error, and no run, and no task of one, may end in a `type_confusion`
error, an internal error or a panic, or not end
(`tests/oracle/oracle.rs`). A program that uses tasks, channels,
streams, the clock or the system's random source is compared only where
a golden case's exact `.stdout` says what it writes. A program whose
code names `time.now` or `time.since` is never compared by its output,
`.stdout` or not: it reads the time, as a rule to print what something
took, and what it writes is the clock's, on a busy machine as much as
at another slice. It is held to the invariants and, as a golden case,
to ending well at both slices; the report counts these programs apart
("invariants only (reads the time)").

Each run has a step budget (`Vm::set_step_budget`). A program that uses
it up at both slices is cut short: it is counted, and nothing of it is
compared. One that ends at one slice and is cut short at the other is a
finding (`one-slice`), after the run that was cut has been repeated
once with the full sweep's budget: a program that a fault keeps from
going on after a slice boundary looks exactly so. A full sweep also
holds the inputs it cuts short against `tests/oracle/cut.txt`, which
lists each with the reason it needs so many steps: an input that is cut
short and not listed fails the sweep, and so does a listed one that is
no longer cut.

A golden case that is run and must end well is a program the `silt`
command checks, compiles and runs: when the oracle's own session does
not get it to run (a check error, no `main`), that is a finding too,
not a case that is "not run".

A panic counts on whatever thread it happens. The suite records every
panic of its process, and a run during which a thread of the runtime
panicked is a `panic` finding, whether or not the run then ends.

Its inputs, by class:

- the golden cases that are run and must end with status 0; both runs
  must also end well and write the case's exact `.stdout`;
- generated programs (`tests/oracle/generated.rs`): `main` is one `Int`
  expression of a small subset (arithmetic, `match`, `let`, closures,
  a pipe, tuples), and must return what a reference evaluator in the
  test computes, or stop at the integer overflow it predicts. A program
  is named by its seed and number, `generated/1/532`, and a finding is
  shown with the smallest program that still has it;
- typed programs (`tests/oracle/typed.rs`, also the generator of the
  fuzz target `fuzz_typed`): a program is written from its types down,
  generic and recursive records and enums, aliases, impls of `Show`,
  `Display`, `json.Decode` and `json.Encode` with bounds, generic
  functions, and a `main` that builds, compares, hashes, shows, encodes
  and decodes values of those types; each use asks of its type what it
  needs, so nine in ten programs at least must check clean (the test
  fails otherwise). A program is named `typed/<seed>/<number>`;
  `SILT_ORACLE_TYPED_DUMP=<dir>` writes the programs there instead;
- the corpora: the seeds of the fuzz targets that read silt source
  (`fuzz/corpus/`), the examples, and the repro corpus
  (`tests/golden/repros/`). Most of these do not check clean or have no
  `main` and are not run; what runs must agree with itself.

```
cargo nextest run --all-features --test oracle                      # the suite: about a minute
SILT_ORACLE_FULL=1 cargo nextest run --all-features --test oracle   # the full sweep: a larger budget
```

CI runs the suite with the `heavy` suite on every push, and the full
sweep once a day (the `oracle` job of `.github/workflows/fuzz-nightly.yml`).

| Variable | Meaning |
|---|---|
| `SILT_ORACLE_FULL=1` | the full sweep: 20,000,000 steps a run instead of 1,000,000, 10,000 generated programs instead of 400 and 3,000 typed ones instead of 150, the cut inputs held against `cut.txt` |
| `SILT_ORACLE_STEPS=<n>` | the step budget of each run |
| `SILT_ORACLE_ONLY=<text>` | only the inputs whose name holds the text |
| `SILT_ORACLE_WORKERS=<n>` | the number of threads (default: 2) |
| `SILT_ORACLE_REPORT=<file>` | append the counts, every finding and the verdict of each input to the file |
| `SILT_ORACLE_SEED=<n>` | the seed of the generated and the typed programs (default 1) |

A finding is a defect of silt, not of the input. One that is known and
reported has a line in `tests/oracle/skip.txt` that names it; the suite
fails on a finding without a line and on a line whose input has no such
finding any more, so the line goes with the fix.

A program that overflows the native stack ends the process it runs in,
the suite's too, and cannot have a line: it is fixed. The name of each
input is written to stderr before it is examined, so the last names of
an aborted run say which program it was.

## A faster local build

These go in `~/.cargo/config.toml`, not in the repository (CI does not
need them):

```toml
[build]
rustc-wrapper = "sccache"          # dependencies compile once for every checkout and worktree

[target.x86_64-unknown-linux-gnu]
rustflags = ["-C", "link-arg=-fuse-ld=mold"]   # a faster linker for the test binaries

[profile.dev]
debug = "line-tables-only"         # backtraces keep file and line; smaller objects
```

On a four-core machine this takes a fresh checkout's test build from
about 155 s to 55 s and the full suite to under five minutes.
