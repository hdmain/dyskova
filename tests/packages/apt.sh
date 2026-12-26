#!/usr/bin/env bash
# Installs and updates Dyskova with apt from a repository made by scripts/apt-repo.sh.
#   tests/packages/apt.sh [ubuntu:22.04]      image to test on, debian:13 by default
# Needs Docker and the packages from scripts/package.sh. The signing keys are made here.
. "$(dirname "$0")/common.sh"
IMAGE="${1:-debian:13}"
TAG="dyskova-test-apt-$(echo "$IMAGE" | tr ':/' '--')"
NAME="$TAG-$$"
cleanup() {
    code=$?
    if [ $code -ne 0 ]; then
        docker exec "$NAME" journalctl -n 30 --no-pager -u 'dyskova*' 2>/dev/null || true
    fi
    docker rm -f "$NAME-web" "$NAME" >/dev/null 2>&1 || true
    rm -rf "$WORK"
    exit $code
}
trap cleanup EXIT

step "a repository and a clean $IMAGE"
docker build -q -t "$TAG" - >/dev/null <<DOCKER
FROM $IMAGE
RUN apt-get update -qq && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq \
    --no-install-recommends systemd systemd-sysv dbus procps curl sudo ca-certificates \
    apt-utils gnupg >/dev/null
RUN rm -f /usr/sbin/policy-rc.d
CMD ["/sbin/init"]
DOCKER
arch="$(dpkg --print-architecture)"
mkdir "$WORK/new" "$WORK/old" "$WORK/web"
chmod 755 "$WORK"
cp "$DIST"/dyskova-{server,client}_"${VERSION}_$arch.deb" "$WORK/new/"
for kind in server client; do
    dpkg-deb -R "$WORK/new/dyskova-${kind}_${VERSION}_$arch.deb" "$WORK/$kind"
    sed -i 's/^Version: .*/Version: 0.0.9/' "$WORK/$kind/DEBIAN/control"
    dpkg-deb --build --root-owner-group "$WORK/$kind" "$WORK/old/" >/dev/null
    cp "$WORK/old/dyskova-${kind}_0.0.9_$arch.deb" "$WORK/new/"
done
docker run -d --name "$NAME" --privileged --cgroupns=private --tmpfs /run --tmpfs /tmp \
    -v "$WORK:/packages:ro" -v "$PWD/scripts:/scripts:ro" "$TAG" >/dev/null
docker run -d --name "$NAME-web" --network "container:$NAME" -v "$WORK/web:/usr/share/nginx/html:ro" \
    nginx:alpine >/dev/null
in_box() { docker exec -i "$NAME" "$@"; }
sh_box() { docker exec -i "$NAME" bash -euo pipefail -c "$1"; }
quiet() { "$@" >"$WORK/log" 2>&1 || { cat "$WORK/log"; fail "$*"; }; }
new_key() {
    sh_box 'export GNUPGHOME=$(mktemp -d); gpg --batch --quiet --passphrase "" --quick-generate-key test ed25519 sign never 2>/dev/null
        gpg --armor --export-secret-keys test; rm -rf "$GNUPGHOME"'
}
publish() { # folder key
    docker exec -i -e APT_SIGNING_KEY="$2" -e APT_URL=http://localhost "$NAME" bash -euc \
        "rm -rf /tmp/site; bash /scripts/apt-repo.sh /packages/$1 /tmp/site >/dev/null; tar -C /tmp/site -c ." >"$WORK/site.tar"
    find "$WORK/web" -mindepth 1 -delete
    tar -C "$WORK/web" -xf "$WORK/site.tar"
}
installed() { in_box dpkg-query -W -f '${Version}' "$1"; }
booted() { [[ "$(in_box systemctl is-system-running)" =~ ^(running|degraded)$ ]]; }
main_pid() { in_box systemctl show -P MainPID "$1"; }
wait_for 30 "system is running" booted
KEY="$(new_key)"
publish old "$KEY"
wait_for 10 "the repository is served" in_box curl -sf http://localhost/dists/stable/InRelease
[ -z "$(grep -rl "PRIVATE KEY" "$WORK/web")" ] && ok "the private key is not published"

step "install over a server that was copied by hand"
dpkg-deb -x "$WORK/old/dyskova-server_0.0.9_$arch.deb" "$WORK/manual"
sh_box 'useradd --system --home-dir /var/lib/dyskova --no-create-home --shell /usr/sbin/nologin dyskova
    cp -r /packages/manual/usr /packages/manual/etc /; rm -r /usr/share/doc/dyskova-server
    install -d -m 700 -o dyskova -g dyskova /var/lib/dyskova /var/lib/dyskova/files; systemctl daemon-reload; systemctl enable --now dyskova-server' 2>/dev/null
srv() { in_box runuser -u dyskova -- dyskova-server "$@"; }
head -c 18 /dev/urandom | base64 | srv user add ann --admin >/dev/null
srv storage add-local files /var/lib/dyskova/files >/dev/null
srv disk create Main --owner ann --storage files --size 5G >/dev/null
before="$(main_pid dyskova-server)"
# The commands that the page of the repository shows.
sed -n '/<pre id="add">/,/<\/pre>/p' "$WORK/web/index.html" | sed 's/<[^>]*>//g; s/&gt;/>/g; s/&amp;/\&/g' >"$WORK/add.sh"
quiet in_box bash -euo pipefail /packages/add.sh
! grep -E "^[WE]:" "$WORK/log" || fail "apt is not content with the repository"
ok "the commands of the page add the repository"
quiet in_box env DEBIAN_FRONTEND=noninteractive apt-get install -y dyskova-server dyskova-client
eq "$(installed dyskova-server) $(installed dyskova-client)" "0.0.9 0.0.9" "both packages come from the repository"
[ "$(main_pid dyskova-server)" != "$before" ] && ok "the copied server is replaced by the one of the package"
wait_for 10 "its data is still there" srv user list

step "use"
sh_box 'useradd -m ann; install -d -o ann /mnt/dyskova'
in_box systemctl enable --now dyskova-client@ann 2>/dev/null
as_user() { in_box runuser -u ann -- "$@"; }
wait_for 10 "client is running" as_user dyskova status
srv pair ann | tail -n 1 | as_user dyskova pair https://localhost:8443 --name box >/dev/null 2>&1 || fail "pairing"
as_user dyskova mount add Main /mnt/dyskova --cache 64M >/dev/null
as_user bash -c 'echo note >/mnt/dyskova/note'
as_user dyskova flush --timeout 30 >/dev/null
in_box systemctl enable --now dyskova-proxmox@disk.example.com 2>/dev/null
helper() { sh_box '</dev/tcp/127.0.0.1/8007'; }
wait_for 10 "the helper for Proxmox listens" helper
sh_box 'echo "# changed by the administrator" >>/etc/dyskova/server.toml'
server="$(main_pid dyskova-server)"; client="$(main_pid dyskova-client@ann)"

step "a new version appears"
publish new "$KEY"
quiet sh_box 'apt update && apt upgrade -y </dev/null'
eq "$(installed dyskova-server) $(installed dyskova-client)" "$VERSION $VERSION" "apt update and apt upgrade install it"
[ "$(main_pid dyskova-server)" != "$server" ] && [ "$(main_pid dyskova-client@ann)" != "$client" ] || fail "restart"
ok "server and client run the new version"
wait_for 10 "the helper for Proxmox runs again" helper
sh_box 'grep -q "changed by the administrator" /etc/dyskova/server.toml' && ok "changed settings are kept"
note() { [ "$(as_user cat /mnt/dyskova/note)" = note ]; }
wait_for 20 "the disk is mounted with its files" note

step "somebody changes the repository"
refused() { ! in_box apt-get update -o APT::Update::Error-Mode=any >"$WORK/log" 2>&1; }
publish new "$(new_key)"
refused || fail "a repository with another key was accepted"
grep -qE "NO_PUBKEY|not signed|Missing key" "$WORK/log" && ok "another key is refused"
publish new "$KEY"
quiet in_box apt-get update
sh_box 'rm -rf /var/lib/apt/lists/*'
find "$WORK/web/dists" -name 'Packages*' -delete
find "$WORK/web/dists" -path '*by-hash*' -type f -exec sh -c 'echo changed >>"$1"' _ {} \;
refused && ok "changed lists of packages are refused"
echo "PASS apt repository on $IMAGE"
