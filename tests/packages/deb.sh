#!/usr/bin/env bash
# Installs, upgrades, removes and purges both Debian packages.
#   tests/packages/deb.sh [ubuntu:22.04]      image to test on, debian:13 by default
# Needs Docker and the packages from scripts/package.sh.
. "$(dirname "$0")/common.sh"
IMAGE="${1:-debian:13}"
TAG="dyskova-test-$(echo "$IMAGE" | tr ':/' '--')"
NAME="$TAG-$$"
cleanup() {
    code=$?
    if [ $code -ne 0 ]; then
        docker exec "$NAME" journalctl -n 40 --no-pager -u 'dyskova*' 2>/dev/null || true
    fi
    docker rm -f "$NAME" >/dev/null 2>&1 || true
    rm -rf "$WORK"
    exit $code
}
trap cleanup EXIT

step "a clean $IMAGE with systemd"
docker build -q -t "$TAG" - >/dev/null <<DOCKER
FROM $IMAGE
RUN apt-get update -qq && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq \
    --no-install-recommends systemd systemd-sysv dbus procps >/dev/null
# Container images forbid packages to start services.
RUN rm -f /usr/sbin/policy-rc.d
CMD ["/sbin/init"]
DOCKER
arch="$(dpkg --print-architecture)"
mkdir "$WORK/new" "$WORK/old"
cp "$DIST"/dyskova-{server,client}_"${VERSION}_$arch.deb" "$WORK/new/"
# The same programs as an older version, to upgrade from.
for kind in server client; do
    dpkg-deb -R "$WORK/new/dyskova-${kind}_${VERSION}_$arch.deb" "$WORK/$kind"
    sed -i 's/^Version: .*/Version: 0.0.9/' "$WORK/$kind/DEBIAN/control"
    dpkg-deb --build --root-owner-group "$WORK/$kind" "$WORK/old/" >/dev/null
done
docker run -d --name "$NAME" --privileged --cgroupns=private --tmpfs /run --tmpfs /tmp \
    -v "$WORK:/packages:ro" "$TAG" >/dev/null
in_box() { docker exec -i "$NAME" "$@"; }
sh_box() { docker exec -i "$NAME" bash -euo pipefail -c "$1"; }
as_user() { docker exec -i "$NAME" runuser -u ann -- "$@"; }
installed() { in_box dpkg-query -W -f '${Version}' "$1"; }
# Only the user may look into the mounted disk, so root reads the list of mounts.
mounted() { sh_box "grep -q ' /mnt/dyskova ' /proc/mounts"; }
booted() { [[ "$(in_box systemctl is-system-running)" =~ ^(running|degraded)$ ]]; }
wait_for 30 "system is running" booted

step "install"
sh_box 'cd /packages/old; apt-get install -y ./*.deb' >"$WORK/log" 2>&1 || { cat "$WORK/log"; fail "installation"; }
grep -q "setup-code" "$WORK/log" || fail "the installation explains the next step"
eq "$(installed dyskova-server)" 0.0.9 "server package is installed"
wait_for 10 "server is running" in_box systemctl is-active dyskova-server
eq "$(in_box systemctl is-enabled dyskova-server)" enabled "server starts with the system"
eq "$(sh_box 'ps -o user= -C dyskova-server')" dyskova "server runs as its own user"
eq "$(in_box stat -c '%U %a' /var/lib/dyskova)" "dyskova 700" "data folder is private"
srv() { in_box runuser -u dyskova -- dyskova-server "$@"; }
[ -n "$(srv setup-code)" ] && ok "setup code is available"

step "use"
sh_box 'useradd -m ann; install -d -o ann /mnt/dyskova; install -d -o dyskova -g dyskova -m 700 /var/lib/dyskova/files'
head -c 18 /dev/urandom | base64 | srv user add ann --admin >/dev/null
srv storage add-local files /var/lib/dyskova/files >/dev/null
srv disk create Main --owner ann --storage files --size 50G >/dev/null
in_box systemctl enable --now dyskova-client@ann 2>/dev/null
wait_for 10 "client is running" as_user dyskova status
code="$(srv pair ann | tail -n 1)"
as_user dyskova pair localhost --name box <<<"$code" >/dev/null 2>&1 || fail "pairing"
as_user dyskova mount add Main /mnt/dyskova --cache 64M >/dev/null
wait_for 10 "disk is mounted" mounted
as_user bash -c 'head -c 90000000 /dev/urandom >/mnt/dyskova/big; echo note >/mnt/dyskova/note; sync /mnt/dyskova/*'
sum() { as_user sha256sum /mnt/dyskova/big | cut -d' ' -f1; }
before="$(sum)"
as_user dyskova flush --timeout 60 >/dev/null
sh_box 'echo "# changed by the administrator" >>/etc/dyskova/server.toml'

step "upgrade"
sh_box 'cd /packages/new; apt-get install -y ./*.deb' >"$WORK/log" 2>&1 || { cat "$WORK/log"; fail "upgrade"; }
eq "$(installed dyskova-server) $(installed dyskova-client)" "$VERSION $VERSION" "both packages are upgraded"
wait_for 10 "server is running" in_box systemctl is-active dyskova-server
wait_for 20 "disk is mounted again" mounted
sh_box 'grep -q "changed by the administrator" /etc/dyskova/server.toml' && ok "changed settings are kept"
eq "$(sum)" "$before" "file is unchanged"

step "remove"
in_box apt-get remove -y dyskova-server dyskova-client >"$WORK/log" 2>&1 || { cat "$WORK/log"; fail "removal"; }
sh_box '! command -v dyskova && ! command -v dyskova-server && ! pgrep dyskova' && ok "programs are gone"
! mounted && ok "disk is unmounted"
sh_box 'test -s /var/lib/dyskova/keystore.json -o -n "$(ls /var/lib/dyskova/*.db)"; test -n "$(ls -A /var/lib/dyskova/files)"' && ok "server data is kept"
sh_box 'test -s /var/lib/dyskova-client/ann/client.toml' && ok "client data is kept"

step "install again"
sh_box 'cd /packages/new; apt-get install -y ./*.deb' >"$WORK/log" 2>&1 || { cat "$WORK/log"; fail "installation"; }
in_box systemctl restart dyskova-client@ann
wait_for 20 "disk is mounted" mounted
as_user dyskova drop-cache >/dev/null
eq "$(sum)" "$before" "file is read back from the server"

step "purge"
in_box apt-get purge -y dyskova-server dyskova-client >"$WORK/log" 2>&1 || { cat "$WORK/log"; fail "purge"; }
grep -q "were kept" "$WORK/log" && ok "purge says that data was kept"
sh_box 'test ! -e /etc/dyskova/server.toml' && ok "settings of the package are gone"
sh_box 'test -n "$(ls -A /var/lib/dyskova/files)"; test -s /var/lib/dyskova-client/ann/client.toml; getent passwd dyskova >/dev/null' && ok "data of users is still there"
sh_box 'cd /packages/new; apt-get install -y ./*.deb' >"$WORK/log" 2>&1 || { cat "$WORK/log"; fail "installation"; }
in_box systemctl enable --now dyskova-client@ann 2>/dev/null
wait_for 20 "disk works after a new installation" mounted
eq "$(sum)" "$before" "file is unchanged"
echo "PASS packages on $IMAGE"
