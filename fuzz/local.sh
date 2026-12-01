#!/bin/sh
# Discovery-mode fuzz runner for local development.
#
# Runs real libfuzzer mutation against one target (or all targets in
# parallel) for a configurable wall time. Finds NEW bugs that the
# committed corpus hasn't seen yet. Intended to be run at a desk
# during active parser/formatter work, not from CI.
#
# Usage:
#   fuzz/local.sh <target>            # single target, 10 min
#   fuzz/local.sh <target> <seconds>  # single target, custom time
#   fuzz/local.sh all                 # all targets in parallel, 10 min
#   fuzz/local.sh all 3600            # all targets in parallel, 1 hour
#
# When a crash fires, libfuzzer writes it to
# fuzz/artifacts/<target>/crash-<hash>. Follow the workflow in
# fuzz/README.md: minimize, add to corpus, file a bug, fix it.

set -e
cd "$(dirname "$0")/.."

target="${1:-}"
seconds="${2:-600}"

if [ -z "$target" ]; then
  echo "usage: fuzz/local.sh <target|all> [seconds]" >&2
  echo "targets: fuzz_lexer fuzz_parser fuzz_formatter fuzz_roundtrip fuzz_typechecker fuzz_compiler fuzz_http_request fuzz_run fuzz_typed fuzz_decode fuzz_package_files fuzz_csv fuzz_http_response fuzz_lsp_messages fuzz_url" >&2
  exit 1
fi

run_one() {
  t="$1"
  s="$2"
  echo "[$t] fuzzing for ${s}s"
  # (The target is named as in replay.sh: a cargo-fuzz built for musl
  # would default to musl, which the sanitizer refuses.)
  cargo +nightly fuzz run --target x86_64-unknown-linux-gnu "$t" -- -max_total_time="$s"
}

if [ "$target" = "all" ]; then
  # Each target gets its own background process; wait for all.
  # libfuzzer defaults to one worker per invocation; it saturates one
  # core. Running every target at once takes one core each, which is
  # the intended "use the whole machine" behaviour.
  for t in fuzz_lexer fuzz_parser fuzz_formatter fuzz_roundtrip fuzz_typechecker fuzz_compiler fuzz_http_request fuzz_run fuzz_typed fuzz_decode fuzz_package_files fuzz_csv fuzz_http_response fuzz_lsp_messages fuzz_url; do
    run_one "$t" "$seconds" &
  done
  wait
else
  run_one "$target" "$seconds"
fi
