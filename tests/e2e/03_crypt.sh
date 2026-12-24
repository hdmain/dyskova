#!/usr/bin/env bash
# Stage 2: encrypted S3 storage and faults during uploads.
PORT="${E2E_PORT:-17430}"
. "$(dirname "$0")/common.sh"

start_s3
start_server
password | srv user add ann --admin >/dev/null

step "setup"
if s3_json main | srv storage add s3 >/dev/null; then fail "S3 worked without an encryption key"; fi
ok "an external storage needs an encryption key"
password | srv keys init >"$WORK/recovery"
srv settings upload_cache=0 >/dev/null # This suite is about the way to the provider.
grep -qE '^  ([A-Z2-9]{5}-)+' "$WORK/recovery" || fail "no recovery key"
ok "the recovery key is shown"
if password | srv keys init >/dev/null; then fail "the key was replaced"; fi
ok "an existing key is never replaced"
if s3_json main wrong | srv storage add s3 >/dev/null; then fail "wrong S3 credentials accepted"; fi
ok "wrong S3 credentials are noticed"
s3_json main | srv storage add s3 >/dev/null
if srv disk create raw --owner ann --storage s3 --size 1G >/dev/null; then fail "unencrypted disk at S3"; fi
ok "a disk cannot use S3 without encryption"
echo '{"kind":"crypt","storage":"s3"}' | srv storage add safe >/dev/null
srv disk create data --owner ann --storage safe --size 10G >/dev/null
if grep -aq "$S3_SECRET" "$WORK/server/dyskova.db"*; then fail "S3 secret readable in the database"; fi
ok "the S3 secret is encrypted in the database"

start_client a
cli a set write-stall 3 >/dev/null
pair a ann >/dev/null
add_mount a data 40M
A="$WORK/mnt-a"

step "the provider sees no names and no contents"
mkdir "$A/visible-folder-name"
yes "recognisable plain text" | head -c $((6 * MIB)) >"$A/visible-folder-name/visible-file-name.txt" || true
srv settings encryption=aes-256-gcm >/dev/null; sleep 3
random_file "$WORK/gcm" $((5 * MIB)); cp "$WORK/gcm" "$A/gcm"
cli a flush --timeout 60 >/dev/null
[ "$(find "$WORK/s3/bucket/main" -type f | wc -l)" -ge 3 ] || fail "nothing arrived at S3"
if grep -raq "recognisable plain" "$WORK/s3"; then fail "plain text at the provider"; fi
hashes="$(srv disk list | cut -f1)"
if find "$WORK/s3" | grep -E "visible|/data/|$hashes"; then fail "plain names at the provider"; fi
ok "only encrypted names and contents are stored"

step "more data than cache, read back from S3"
mkdir "$WORK/ref"
for i in 1 2 3 4; do random_file "$WORK/ref/$i" $((17 * MIB + i * 1000)); cp "$WORK/ref/$i" "$A/f$i"; done
cli a flush --timeout 60 >/dev/null; cli a drop-cache >/dev/null
for i in 1 2 3 4; do [ "$(sum "$A/f$i")" = "$(sum "$WORK/ref/$i")" ] || fail "f$i differs"; done
eq "$(sum "$A/gcm")" "$(sum "$WORK/gcm")" "AES-256-GCM objects are readable"
ok "all checksums match"

step "kill -9 of server and client during an upload"
srv settings upload_limit=$((6 * MIB)) >/dev/null; sleep 2.5
random_file "$WORK/ref/kill" $((30 * MIB)); cp "$WORK/ref/kill" "$A/kill"; sync -f "$A/kill"
sleep 1; stop_server -KILL
start_server
sleep 1; [ "$(stat_of a stats.pending_bytes)" -gt 0 ] || fail "the upload was already finished"
stop_client a -KILL; fusermount3 -uz "$A" 2>/dev/null || true
srv settings upload_limit=0 >/dev/null
start_client a
wait_for 10 "mounted again" mountpoint -q "$A"
cli a flush --timeout 60 >/dev/null; cli a drop-cache >/dev/null
eq "$(sum "$A/kill")" "$(sum "$WORK/ref/kill")" "the file is complete"

step "the storage disappears during an upload, and the cache fills up"
docker pause "$S3_NAME" >/dev/null
random_file "$WORK/ref/net" $((12 * MIB)); cp "$WORK/ref/net" "$A/net"
eq "$(sum "$A/net")" "$(sum "$WORK/ref/net")" "writing continues into the cache"
if timeout 60 dd if=/dev/urandom of="$A/toomuch" bs=1M count=60 conv=fsync 2>"$WORK/dd"; then fail "60 MiB fitted into a full 40 MiB cache"; fi
grep -q "No space left" "$WORK/dd" || fail "unexpected error: $(cat "$WORK/dd")"
ok "a full cache reports ENOSPC"
[ "$(cache_bytes a)" -le $((41 * MIB)) ] || fail "the cache grew to $(cache_bytes a)"
ok "the cache limit holds"
rm "$A/toomuch"
eq "$(sum "$A/net")" "$(sum "$WORK/ref/net")" "accepted data is still there"
docker unpause "$S3_NAME" >/dev/null
cli a flush --timeout 90 >/dev/null; cli a drop-cache >/dev/null
eq "$(sum "$A/net")" "$(sum "$WORK/ref/net")" "the upload finished after the outage"
srv disk check data --read | grep -q ", 0 bad," || fail "damaged chunks"
ok "every chunk in S3 is intact"

step "manual unlock"
srv keys auto-unlock off
stop_server; start_server
sleep 1; cli a drop-cache >/dev/null
if timeout 5 cat "$A/f1" >/dev/null 2>&1; then fail "read data from a locked server"; fi
ok "a locked server delivers no data"
if echo "a wrong password" | srv keys unlock >/dev/null; then fail "wrong password accepted"; fi
grep -q "wrong password" "$WORK/cli.log" || fail "unclear message"
ok "a wrong password is refused"
grep -E '^  ' "$WORK/recovery" | srv keys unlock --recovery-key >/dev/null
wait_for 40 "data is readable after unlocking" cmp "$A/f1" "$WORK/ref/1"
