# Helpers for the package tests. They run in containers with their own systemd,
# so the machine under test is never changed.
set -euo pipefail
cd "$(dirname "$0")/../.."
DIST="$(realpath "${DYSKOVA_DIST:-dist}")"
VERSION="$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)"
WORK="$(mktemp -d /tmp/dyskova-packages.XXXXXX)"
step() { echo "== $*"; }
ok() { echo "  ok: $*"; }
fail() { echo "  FAILED: $*"; exit 1; }
eq() { [ "$1" = "$2" ] || fail "$3 (got '$1', expected '$2')"; ok "$3"; }
wait_for() { # seconds description command...
    local limit=$1 what=$2; shift 2
    for _ in $(seq $((limit * 5))); do "$@" >/dev/null 2>&1 && { ok "$what"; return; }; sleep 0.2; done
    fail "$what (waited $limit s)"
}
