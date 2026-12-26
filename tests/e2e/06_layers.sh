#!/usr/bin/env bash
# Stage 4: storage layers alone and on top of encryption, and WebDAV.
PORT="${E2E_PORT:-17460}"
. "$(dirname "$0")/common.sh"

DAV_PORT=$((PORT + 6)); DAV_NAME="dyskova-e2e-dav-$PORT"; DAV_PW="$(head -c 15 /dev/urandom | base64 | tr -d '+/=')"
extra_cleanup() {
    docker rm -f "$DAV_NAME" >/dev/null 2>&1
    mountpoint -q "$WORK/small" && umount "$WORK/small"
}
docker info >/dev/null 2>&1 || skip "docker is not available, WebDAV was not tested"
docker rm -f "$DAV_NAME" >/dev/null 2>&1 || true
mkdir "$WORK/dav"
docker run -d --name "$DAV_NAME" -p "127.0.0.1:$DAV_PORT:8080" -v "$WORK/dav:/data" \
    "${E2E_DAV_IMAGE:-rclone/rclone:latest}" serve webdav /data --addr :8080 --user me --pass "$DAV_PW" >/dev/null
dav_json() { # folder [password]
    printf '{"kind":"webdav","endpoint":"http://127.0.0.1:%s","folder":"%s","username":"me","password":"%s"}' "$DAV_PORT" "$1" "${2:-$DAV_PW}"
}

start_server
SECRET="$(password)"
password | srv user add ann --admin >/dev/null
echo "$SECRET" | srv keys init >/dev/null
srv settings upload_cache=0 >/dev/null # This suite is about the way to the provider.
wait_for 20 "WebDAV server is running" curl -sf -u "me:$DAV_PW" "http://127.0.0.1:$DAV_PORT/"

add() { # name json
    echo "$2" | srv storage add "$1" >/dev/null || fail "cannot add storage $1: $(tail -1 "$WORK/cli.log")"
}
refuse() { # description json
    if echo "$2" | srv storage add refused >/dev/null; then fail "$1 was accepted"; fi
    ok "$1 is refused"
}
folder() { srv storage add-local "$1" "$WORK/$1" >/dev/null; }

step "storages"
refuse "a wrong WebDAV password" "$(dav_json x wrong)"
refuse "unencrypted WebDAV on another machine" '{"kind":"webdav","endpoint":"http://example.com","username":"u","password":"p"}'
mkdir "$WORK/small"; mount -t tmpfs -o size=8m tmpfs "$WORK/small"
for n in chunk pack one two mirror1 mirror2 tree1 small; do folder $n; done
add dav "$(dav_json main)"
# alone
add l-chunker '{"kind":"chunker","storage":"chunk","part_size":1048576}'
add l-compress '{"kind":"compress","storage":"pack"}'
add l-union '{"kind":"union","storages":["small","two"],"policy":"ff"}'
add l-combine '{"kind":"combine","folders":{"here":"tree1","there":"one"}}'
add l-alias '{"kind":"alias","storage":"l-combine","path":"here/deep"}'
# with encryption, up to everything at once
add mirror '{"kind":"union","storages":["mirror1","mirror2"],"policy":"all"}'
add c-mirror '{"kind":"crypt","storage":"mirror"}'
add c-dav '{"kind":"crypt","storage":"dav"}'
add z-dav '{"kind":"compress","storage":"c-dav","level":9}'
add full '{"kind":"chunker","storage":"z-dav","part_size":1048576}'
refuse "encryption above compression" '{"kind":"crypt","storage":"z-dav"}'
refuse "compression above the chunker" '{"kind":"compress","storage":"full"}'
if srv disk create leak --owner ann --storage dav --size 1G >/dev/null; then fail "unencrypted disk at WebDAV"; fi
ok "a disk cannot use WebDAV without encryption"
DISKS="l-chunker l-compress l-union l-alias c-mirror full"
start_client a; pair a ann >/dev/null
for d in $DISKS; do
    srv disk create "$d" --owner ann --storage "$d" --size 1G >/dev/null
    cli a mount add "$d" "$WORK/mnt-a-$d" --cache 40M >/dev/null
done
for d in $DISKS; do wait_for 10 "disk $d is mounted" mountpoint -q "$WORK/mnt-a-$d"; done

step "write, evict and read back through every layer"
random_file "$WORK/noise" $((9 * MIB + 77)); yes "recognisable plain text" | head -c $((9 * MIB)) >"$WORK/text" || true
for d in $DISKS; do cp "$WORK/noise" "$WORK/text" "$WORK/mnt-a-$d/"; echo tiny >"$WORK/mnt-a-$d/visible-name"; done
cli a flush --timeout 90 >/dev/null; cli a drop-cache >/dev/null
for d in $DISKS; do
    for f in noise text; do cmp "$WORK/$f" "$WORK/mnt-a-$d/$f" || fail "$f differs on $d"; done
    [ "$(cat "$WORK/mnt-a-$d/visible-name")" = tiny ] || fail "small file differs on $d"
    srv disk check "$d" --read | grep -q ", 0 bad," || fail "damaged chunks on $d"
    ok "$d returns the same data"
done

step "what the providers see"
size() { du -sb --apparent-size "$1" | cut -f1; }
[ -z "$(find "$WORK/chunk" -type f -size +1025k)" ] || fail "a part is too large"
[ "$(find "$WORK/chunk" -name '*~*' | wc -l)" -ge 12 ] || fail "no parts"
ok "the chunker keeps every object below its limit"
[ "$(size "$WORK/pack")" -lt $((11 * MIB)) ] || fail "text was not compressed"
ok "text is compressed"
[ "$(find "$WORK/small" -type f | wc -l)" -ge 1 ] && [ "$(find "$WORK/two" -type f | wc -l)" -ge 1 ] || fail "the union did not spread the data"
ok "a full member of the union passes data on to the next"
[ -d "$WORK/tree1/deep/data" ] && [ -z "$(find "$WORK/one" -type f)" ] || fail "the alias points to the wrong place"
ok "alias and combine use the right folder"
eq "$(cd "$WORK/mirror1"; find . -type f | sort | sha256sum)" "$(cd "$WORK/mirror2"; find . -type f | sort | sha256sum)" "both mirrors hold the same objects"
[ "$(size "$WORK/dav/main")" -lt $((11 * MIB)) ] || fail "data was compressed after encryption"
[ -z "$(find "$WORK/dav" -type f -size +1026k)" ] || fail "an object at WebDAV is too large"
if grep -raq "recognisable plain" "$WORK/dav" "$WORK/mirror1"; then fail "plain text below the encryption"; fi
if find "$WORK/dav" "$WORK/mirror1" | grep -E "visible|/data/|~"; then fail "plain names below the encryption"; fi
ok "WebDAV holds small, compressed objects without readable names or contents"

step "faults"
rm -rf "${WORK:?}/mirror1/"*; cli a drop-cache >/dev/null
cmp "$WORK/noise" "$WORK/mnt-a-c-mirror/noise" || fail "the mirror did not help"
ok "data survives the loss of one mirror"
docker pause "$DAV_NAME" >/dev/null
random_file "$WORK/late" $((6 * MIB)); cp "$WORK/late" "$WORK/mnt-a-full/late"; sleep 2
[ "$(cli a status --json | jq '[.[] | select(.name == "full") | .stats.pending_bytes] | add')" -gt 0 ] || fail "confirmed without a provider"
stop_server -KILL; docker unpause "$DAV_NAME" >/dev/null; start_server
cli a flush --timeout 60 >/dev/null; cli a drop-cache >/dev/null
cmp "$WORK/late" "$WORK/mnt-a-full/late" || fail "the late file differs"
ok "an upload survives kill -9 and an outage of WebDAV"
if grep -Eq "(status: |=> )423|Locked" "$WORK/server.log"; then fail "parallel uploads collided at WebDAV"; fi
find "$WORK/dav/main" -mindepth 1 -maxdepth 1 -name '[a-v0-9]*' -exec mv {} "$WORK/taken" \;
random_file "$WORK/new" $((5 * MIB)); cp "$WORK/new" "$WORK/mnt-a-full/new"; cli a flush --timeout 40 >/dev/null
cp -a "$WORK/taken/." "$(find "$WORK/dav/main" -mindepth 1 -maxdepth 1 -name '[a-v0-9]*')/"
cli a drop-cache >/dev/null; cmp "$WORK/new" "$WORK/mnt-a-full/new" || fail "the new file differs"
ok "removed folders at the provider are created again"

step "deleted files leave nothing behind"
srv settings gc_grace_secs=0 backup=false maintenance_interval_secs=1 >/dev/null
for d in l-chunker full; do rm "$WORK/mnt-a-$d/"*; done
cli a flush --timeout 20 >/dev/null
for d in l-chunker full; do srv disk empty-trash "$d" >/dev/null; done
stop_server; start_server
empty() { [ -z "$(find "$WORK/chunk" -path '*/data/*' -type f)" ]; }
wait_for 20 "all parts are deleted" empty

step "restore from WebDAV"
srv settings backup=true >/dev/null
cp "$WORK/late" "$WORK/mnt-a-full/again"; cli a flush --timeout 30 >/dev/null
srv backup >/dev/null
stop_server -KILL
dav_json main >"$WORK/dav.json"
export SERVER=clean; mkdir "$WORK/clean"
sed "s|$WORK/server|$WORK/clean|" "$WORK/server.toml" >"$WORK/clean.toml"
echo "$SECRET" | srv restore --storage "$WORK/dav.json" >/dev/null || fail "restore failed: $(tail -2 "$WORK/cli.log")"
start_server; cli a flush --timeout 60 >/dev/null; cli a drop-cache >/dev/null
wait_for 20 "the restored server delivers the data" cmp "$WORK/late" "$WORK/mnt-a-full/again"
