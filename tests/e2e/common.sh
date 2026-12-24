# Helpers for the end-to-end suites. Every suite sets PORT and gets a private
# server with its own data folder and any number of clients.
set -euo pipefail
SUITE="$(basename "$0" .sh)"
WORK="$(mktemp -d "/tmp/dyskova-$SUITE.XXXXXX")"
SRV="${DYSKOVA_SERVER_BIN:-/usr/bin/dyskova-server}"
CLI="${DYSKOVA_CLIENT_BIN:-/usr/bin/dyskova}"
MIB=1048576

cleanup() {
    code=$?
    set +e
    if [ $code -ne 0 ]; then
        echo "--- FAILED (exit $code) near line ${BASH_LINENO[0]}"
        for log in "$WORK"/*.log; do
            echo "--- $log"
            grep -A3 "panicked at" "$log" | head -12
            tail -n "${E2E_LOG_LINES:-15}" "$log"
        done
    fi
    for pidfile in "$WORK"/*.pid; do
        [ -f "$pidfile" ] && kill "$(cat "$pidfile")" 2>/dev/null
    done
    sleep 0.5
    for pidfile in "$WORK"/*.pid; do
        [ -f "$pidfile" ] && kill -9 "$(cat "$pidfile")" 2>/dev/null
    done
    for mnt in "$WORK"/mnt-*; do
        mountpoint -q "$mnt" 2>/dev/null && fusermount3 -uz "$mnt"
        # A dead mount is not recognised by mountpoint.
        grep -q " $mnt " /proc/mounts && umount -l "$mnt"
    done
    type extra_cleanup >/dev/null 2>&1 && extra_cleanup
    rm -rf --one-file-system "$WORK"
    exit $code
}
trap cleanup EXIT

step() { echo "== $*"; }
ok() { echo "  ok: $*"; }
fail() { echo "  FAILED: $*"; exit 1; }
eq() { [ "$1" = "$2" ] || fail "$3 (got '$1', expected '$2')"; ok "$3"; }

wait_for() { # seconds description command...
    local limit=$1 what=$2; shift 2
    for _ in $(seq $((limit * 5))); do "$@" >/dev/null 2>&1 && { ok "$what"; return; }; sleep 0.2; done
    fail "$what (waited $limit s)"
}

srv() { "$SRV" --config "$WORK/${SERVER:-server}.toml" "$@" 2>>"$WORK/cli.log"; }
password() { head -c 18 /dev/urandom | base64; }

start_server() {
    local n="${SERVER:-server}"
    if [ ! -f "$WORK/$n.toml" ]; then
        mkdir -p "$WORK/$n"
        printf 'data_dir = "%s"\ntransfer_listen = "127.0.0.1:%s"\nweb_listen = "127.0.0.1:%s"\n' \
            "$WORK/$n" "$PORT" "$((PORT + 1))" >"$WORK/$n.toml"
    fi
    "$SRV" --config "$WORK/$n.toml" run >>"$WORK/$n.log" 2>&1 &
    echo $! >"$WORK/$n.pid"
    disown
    wait_for 15 "server is listening" bash -c "ss -Hltn 'sport = :$PORT' | grep -q ."
}
stop_server() { # [signal]
    local pid; pid="$(cat "$WORK/${SERVER:-server}.pid")"
    kill "${1:--TERM}" "$pid"
    for _ in $(seq 100); do kill -0 "$pid" 2>/dev/null || break; sleep 0.1; done
}

cli() { local c=$1; shift; "$CLI" --data-dir "$WORK/$c" "$@"; }
start_client() {
    "$CLI" --data-dir "$WORK/$1" run >>"$WORK/$1.log" 2>&1 &
    echo $! >"$WORK/$1.pid"
    disown
    wait_for 15 "client $1 is running" cli "$1" status
}
stop_client() { # name [signal]
    local pid; pid="$(cat "$WORK/$1.pid")"
    kill "${2:--TERM}" "$pid"
    for _ in $(seq 100); do kill -0 "$pid" 2>/dev/null || break; sleep 0.1; done
}
pair() { # client user [options]
    local c=$1 user=$2; shift 2
    srv pair "$user" | cli "$c" pair "127.0.0.1:$PORT" --name "$c" "$@" 2>/dev/null
}
add_mount() { # client disk cache
    cli "$1" mount add "$2" "$WORK/mnt-$1" --cache "$3" >/dev/null
    wait_for 10 "disk is mounted on $1" mountpoint -q "$WORK/mnt-$1"
}
stat_of() { cli "$1" status --json | jq -r ".[0].$2"; }
sum() { b=$(sha256sum "$1"); echo "${b%% *}"; }
random_file() { head -c "$2" /dev/urandom >"$1"; }
# Bytes the cache of a client really occupies.
cache_bytes() { find "$WORK/$1/disks" -path '*/slots/*' -type f -printf '%s\n' | awk '{s+=$1} END {print s+0}'; }
