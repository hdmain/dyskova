#!/usr/bin/env bash
# Builds Dyskova and installs it on the test machine. Safe to run repeatedly:
# existing data and settings are kept. See lib.sh for the variables.
set -euo pipefail
cd "$(dirname "$0")/.."
. scripts/lib.sh
check_target

ARCH="$(echo 'uname -m' | remote)"
case "$ARCH" in
    x86_64) TRIPLE=x86_64-unknown-linux-gnu ;;
    aarch64) TRIPLE=aarch64-unknown-linux-gnu ;;
    *) die "unsupported architecture $ARCH" ;;
esac

if [ "${DYSKOVA_SKIP_BUILD:-0}" = 0 ]; then
    [ "$(uname -s)" = Linux ] || die "build on Linux, or set DYSKOVA_SKIP_BUILD=1 and DYSKOVA_BIN"
    [ "$TRIPLE" = "$(uname -m)-unknown-linux-gnu" ] ||
        export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc
    cargo build --release --locked --target "$TRIPLE" -p dyskova-server -p dyskova-client
fi
BIN="${DYSKOVA_BIN:-${CARGO_TARGET_DIR:-target}/$TRIPLE/release}"

STAGE="$(echo 'mktemp -d /tmp/dyskova-deploy.XXXXXX' | remote)"
upload "$BIN/dyskova-server" "$BIN/dyskova" packaging/server/dyskova-server.service packaging/server/server.toml "$STAGE/"

remote "$STAGE" <<'REMOTE'
set -euo pipefail
STAGE="$1"
trap 'rm -rf "$STAGE"' EXIT
command -v fusermount3 >/dev/null || {
    apt-get update -qq
    DEBIAN_FRONTEND=noninteractive apt-get install -y -qq fuse3 >/dev/null
}
getent passwd dyskova >/dev/null ||
    useradd --system --home-dir /var/lib/dyskova --no-create-home --shell /usr/sbin/nologin dyskova

# Never take a port away from another program.
if ! systemctl is-active --quiet dyskova-server; then
    conf=/etc/dyskova/server.toml
    [ -f "$conf" ] || conf="$STAGE/server.toml"
    for port in $(grep -E '^(transfer|web)_listen' "$conf" | grep -oE '[0-9]+"' | tr -d '"'); do
        if ss -Hltnu "sport = :$port" | grep -q .; then
            echo "port $port is already in use; change /etc/dyskova/server.toml" >&2
            exit 1
        fi
    done
fi

install -d -m 0755 /etc/dyskova
[ -f /etc/dyskova/server.toml ] || install -m 0644 "$STAGE/server.toml" /etc/dyskova/server.toml
install -d -m 0700 -o dyskova -g dyskova /var/lib/dyskova
install -m 0755 "$STAGE/dyskova-server" "$STAGE/dyskova" /usr/bin/
# The same place as in the package, so that a package can replace it later.
install -m 0644 "$STAGE/dyskova-server.service" /usr/lib/systemd/system/
rm -f /etc/systemd/system/dyskova-server.service
systemctl daemon-reload
systemctl enable --quiet dyskova-server
systemctl restart dyskova-server
sleep 1
systemctl is-active --quiet dyskova-server || {
    journalctl -u dyskova-server -n 30 --no-pager >&2
    exit 1
}
dyskova-server --version
REMOTE
echo "deployed to $DYSKOVA_TARGET ($ARCH)"
