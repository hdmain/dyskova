#!/usr/bin/env bash
# Stage 2: metadata backup at S3 and restore onto a clean installation.
PORT="${E2E_PORT:-17440}"
. "$(dirname "$0")/common.sh"

start_s3
start_server
password | srv user add ann --admin >/dev/null
SECRET="$(password)"
echo "$SECRET" | srv keys init | grep -E '^  ' >"$WORK/recovery"
s3_json main | srv storage add s3 >/dev/null
echo '{"kind":"crypt","storage":"s3"}' | srv storage add safe >/dev/null
srv disk create data --owner ann --storage safe --size 10G >/dev/null
start_client a; start_client b
pair a ann >/dev/null; pair b ann >/dev/null
add_mount a data 64M; add_mount b data 64M
A="$WORK/mnt-a"; B="$WORK/mnt-b"

step "backup"
mkdir "$A/private-documents"; random_file "$A/private-documents/big" $((9 * MIB)); echo v1 >"$A/private-documents/changed"; echo x >"$A/moved"; echo x >"$A/deleted"
cli a flush --timeout 40 >/dev/null
first="$(sum "$A/private-documents/big")"
srv backup >/dev/null
eq "$(srv backup --list s3 | wc -l)" 1 "one backup at the provider"
if grep -raqE "private-documents|BEGIN PRIVATE|SQLite format" "$WORK/s3/bucket/main"; then fail "readable metadata at the provider"; fi
ok "the backup is encrypted"
srv settings backup_interval_secs=1 >/dev/null
echo auto >"$A/auto"; cli a flush --timeout 20 >/dev/null
more_backups() { [ "$(srv backup --list s3 | wc -l)" -ge 2 ]; }
wait_for 15 "changes are backed up automatically" more_backups
sleep 3; count="$(srv backup --list s3 | wc -l)"; sleep 3
eq "$(srv backup --list s3 | wc -l)" "$count" "nothing is backed up without changes"
srv settings backup=false >/dev/null; sleep 3
count="$(srv backup --list s3 | wc -l)"

step "changes after the backup"
wait_for 10 "b is up to date" test -f "$B/auto"
echo v2 >"$A/private-documents/changed"; mkdir "$A/late"; random_file "$A/late/file" $((5 * MIB)); mv "$A/moved" "$A/private-documents/moved"; rm "$A/deleted"
cli a flush --timeout 40 >/dev/null
late="$(sum "$A/late/file")"
wait_for 10 "b has the late changes" bash -c "cmp '$A/late/file' '$B/late/file' && [ ! -e '$B/deleted' ]"
stop_server -KILL

step "wrong key and dangerous restores"
s3_json main >"$WORK/s3.json"
restore() { srv restore --storage "$WORK/s3.json" "$@"; }
if echo "$SECRET" | restore >/dev/null; then fail "restored over an existing server"; fi
ok "an existing server is not overwritten"
export SERVER=clean; mkdir "$WORK/clean"
sed "s|$WORK/server|$WORK/clean|" "$WORK/server.toml" >"$WORK/clean.toml"
eq "$(restore --list | wc -l)" "$count" "copies are listed without a key"
if echo "not the password" | restore >/dev/null; then fail "wrong password accepted"; fi
if echo "AAAAA-BBBBB" | restore --recovery-key >/dev/null; then fail "wrong recovery key accepted"; fi
[ ! -e "$WORK/clean/keystore.json" ] || fail "a failed restore left files"
ok "a wrong key changes nothing"

step "restore with the recovery key"
restore --recovery-key <"$WORK/recovery" >"$WORK/restored"
ok "$(head -1 "$WORK/restored")"
start_server
if echo "$SECRET" | restore >/dev/null; then fail "restore while the service runs"; fi
grep -q "service is running" "$WORK/cli.log" || fail "unclear message"
ok "a running service blocks a restore"
cli a flush --timeout 60 >/dev/null; cli b flush --timeout 60 >/dev/null
# The clients no longer remember a file that was deleted after the backup, so
# it comes back; that is safer than the opposite.
settled() {
    diff -r "$A" "$B" && [ "$(cat "$A/private-documents/changed")" = v2 ] && [ ! -e "$A/moved" ] && [ -e "$A/private-documents/moved" ] &&
        [ -e "$A/deleted" ] && [ "$(find "$A" | wc -l)" = 9 ]
}
wait_for 20 "devices reconnect and bring back later changes" settled
start_client c; pair c ann >/dev/null; add_mount c data 64M
C="$WORK/mnt-c"
wait_for 15 "a new device sees everything" bash -c "diff <(cd '$A'; find . | sort) <(cd '$C'; find . | sort)"
eq "$(sum "$C/private-documents/big")" "$first" "old data is intact"
eq "$(sum "$C/late/file")" "$late" "data uploaded after the backup is intact"
srv disk check data --read | grep -q ", 0 bad," || fail "damaged chunks"
ok "every chunk is intact"

step "another server cannot overwrite the backup"
stop_server; export SERVER=other PORT=$((PORT + 3))
start_server
password | srv user add eve --admin >/dev/null
password | srv keys init >/dev/null
srv storage add s3 <"$WORK/s3.json" >/dev/null
echo '{"kind":"crypt","storage":"s3"}' | srv storage add safe >/dev/null
srv disk create data --owner eve --storage safe --size 10G >/dev/null
if srv backup >/dev/null; then fail "the backup of another server was overwritten"; fi
grep -q "another Dyskova server" "$WORK/cli.log" || fail "unclear message"
ok "a foreign backup is left alone"
