#!/usr/bin/env bash
# Starts the server image, stores a file, replaces the container and reads it back.
# Needs Docker, the output of scripts/package.sh, and the client in DYSKOVA_CLIENT_BIN.
. "$(dirname "$0")/common.sh"
CLI="${DYSKOVA_CLIENT_BIN:-/usr/bin/dyskova}"
PORT="${PORT:-17700}"
NAME="dyskova-image-test-$$"
MNT="$WORK/mnt"
arch="$(dpkg --print-architecture)"
cleanup() {
    code=$?
    [ $code -eq 0 ] || docker logs "$NAME" 2>&1 | tail -n 20
    [ -z "${CLIENT:-}" ] || { kill "$CLIENT"; wait "$CLIENT" || true; } 2>/dev/null
    grep -q " $MNT " /proc/mounts && umount -l "$MNT"
    docker rm -f "$NAME" >/dev/null 2>&1 || true
    docker volume rm "$NAME" >/dev/null 2>&1 || true
    rm -rf --one-file-system "$WORK"
    exit $code
}
trap cleanup EXIT
start() {
    docker run -d --name "$NAME" --read-only --cap-drop ALL --security-opt no-new-privileges \
        --tmpfs /tmp -v "$NAME:/var/lib/dyskova" -p "127.0.0.1:$PORT:7443/udp" \
        -p "127.0.0.1:$PORT:7443/tcp" -p "127.0.0.1:$((PORT + 1)):8443" "dyskova-server:$VERSION" >/dev/null
    wait_for 15 "web panel answers" curl -skf "https://127.0.0.1:$((PORT + 1))/"
}
srv() { docker exec -i "$NAME" dyskova-server "$@"; }
cli() { "$CLI" --data-dir "$WORK/client" "$@"; }

step "image"
docker load -q -i "$DIST/dyskova-server_${VERSION}_$arch.docker.tar" >/dev/null
start
eq "$(docker exec "$NAME" dyskova-server --version)" "dyskova-server $VERSION" "version"
eq "$(docker inspect -f '{{.Config.User}}' "$NAME")" "10001:10001" "does not run as root"
[ -n "$(srv setup-code)" ] && ok "setup code is available"
head -c 18 /dev/urandom | base64 | srv user add ann --admin >/dev/null
srv storage add-local files /var/lib/dyskova/files >/dev/null
srv disk create Main --owner ann --storage files --size 5G >/dev/null
"$CLI" --data-dir "$WORK/client" run >"$WORK/client.log" 2>&1 & CLIENT=$!
wait_for 10 "client is running" cli status
srv pair ann | tail -n 1 | cli pair "127.0.0.1:$PORT" --name box >/dev/null 2>&1
cli mount add Main "$MNT" --cache 64M >/dev/null
wait_for 10 "disk is mounted" mountpoint -q "$MNT"
head -c 30000000 /dev/urandom >"$MNT/file"
before="$(sha256sum <"$MNT/file")"
cli flush --timeout 60 >/dev/null

step "replace the container, keep the volume"
docker rm -f "$NAME" >/dev/null
start
wait_for 40 "client is connected again" bash -c "'$CLI' --data-dir '$WORK/client' status --json | jq -e '.[0].online'"
cli drop-cache >/dev/null
eq "$(sha256sum <"$MNT/file")" "$before" "file is read back"
echo "PASS server image"
