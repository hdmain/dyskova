#!/usr/bin/env bash
# End-to-end tests on the test machine. Uses its own instance in /tmp with its
# own ports, so neither the installed service nor its data is touched.
#
#   scripts/e2e.sh            all suites, in parallel
#   scripts/e2e.sh 01 02      only suites whose name starts with 01 or 02
#
# E2E_JOBS        how many suites run at once, for example 1 on a busy machine
# DYSKOVA_TOOLS   folder with programs the machine lacks, such as jq; they are
#                 copied next to the suites and not installed
set -uo pipefail
cd "$(dirname "$0")/.."
. scripts/lib.sh
check_target

SUITES=()
for file in tests/e2e/[0-9]*.sh; do
    name="$(basename "$file" .sh)"
    if [ $# -eq 0 ]; then SUITES+=("$name"); continue; fi
    for want in "$@"; do [[ "$name" == "$want"* ]] && SUITES+=("$name"); done
done
[ ${#SUITES[@]} -gt 0 ] || die "no matching test suite"

DIR="$(echo 'mktemp -d /tmp/dyskova-e2e.XXXXXX' | remote)"
LOGS="$(mktemp -d)"
trap 'echo "rm -rf -- \"\$1\"" | remote "$DIR"; rm -rf "$LOGS"' EXIT
upload tests/e2e/* "$DIR/"
if [ -n "${DYSKOVA_TOOLS:-}" ]; then
    upload "$DYSKOVA_TOOLS"/* "$DIR/"
    # Copies from Windows lose the mark of executable files.
    echo 'chmod -R u+x -- "$1"' | remote "$DIR"
fi

declare -A JOBS
for suite in "${SUITES[@]}"; do
    while [ "$(jobs -rp | wc -l)" -ge "${E2E_JOBS:-99}" ]; do sleep 0.5; done
    # A hanging mount must not block the run forever.
    remote "$DIR" "$suite" >"$LOGS/$suite" 2>&1 <<'REMOTE' &
export PATH="$1:$PATH"
nice timeout -k 10 "${E2E_TIMEOUT:-300}" bash "$1/$2.sh"
REMOTE
    JOBS[$suite]=$!
done
failed=0
for suite in "${SUITES[@]}"; do
    wait "${JOBS[$suite]}"; code=$?
    if [ $code -eq 77 ]; then
        echo "SKIP $suite: $(grep '^SKIP' "$LOGS/$suite" | cut -d' ' -f2-)"
    elif [ $code -eq 0 ]; then
        echo "PASS $suite ($(grep -c '^  ok' "$LOGS/$suite") checks)"
        [ "${VERBOSE:-0}" = 0 ] || cat "$LOGS/$suite"
    else
        failed=1
        echo "FAIL $suite"
        cat "$LOGS/$suite"
    fi
done
exit $failed
