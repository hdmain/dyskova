#!/usr/bin/env bash
# Formatting, lints and unit tests. The jobs run in parallel and use separate
# target folders, so they do not wait for each other's cargo lock.
set -uo pipefail
cd "$(dirname "$0")/.."
BASE="${CARGO_TARGET_DIR:-$PWD/target}"
LOGS="$(mktemp -d)"
trap 'rm -rf "$LOGS"' EXIT

# The server supports Linux only.
SCOPE=(--workspace)
[ "$(uname -s)" = Linux ] || SCOPE=(-p dyskova-common -p dyskova-client -p dyskova-tray)

declare -A JOBS
cargo fmt --all --check >"$LOGS/fmt" 2>&1 & JOBS[fmt]=$!
CARGO_TARGET_DIR="$BASE/clippy" cargo clippy "${SCOPE[@]}" --all-targets -- -D warnings >"$LOGS/clippy" 2>&1 & JOBS[clippy]=$!
# Only the tests themselves are limited in time, not their compilation.
(
    export CARGO_TARGET_DIR="$BASE/test"
    cargo test "${SCOPE[@]}" --no-run && timeout "${TEST_TIMEOUT:-300}" cargo test "${SCOPE[@]}"
) >"$LOGS/test" 2>&1 & JOBS[test]=$!

failed=0
for job in fmt clippy test; do
    if wait "${JOBS[$job]}"; then
        echo "PASS $job"
    else
        failed=1
        echo "FAIL $job"
        grep -vE '^ *(Compiling|Checking|Downloaded|Downloading)' "$LOGS/$job" | head -n "${CHECK_LINES:-150}"
    fi
done
grep -hE '^test result' "$LOGS/test"
exit $failed
