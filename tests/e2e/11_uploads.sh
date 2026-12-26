#!/usr/bin/env bash
# Files from computers without Dyskova, sent through an upload link with curl and tar.
PORT="${E2E_PORT:-17680}"
. "$(dirname "$0")/common.sh"

start_server
password | srv user add ann --admin >/dev/null
mkdir "$WORK/objects"
srv storage add-local files "$WORK/objects" >/dev/null
srv disk create data --owner ann --storage files --size 1G >/dev/null
start_client a; pair a ann >/dev/null; add_mount a data 64M
A="$WORK/mnt-a"
ADDRESS="https://127.0.0.1:$((PORT + 1))"
new_link() { srv upload-link data --address "$ADDRESS" "$@" >"$WORK/link"; URL="$(sed -n 1p "$WORK/link")"; }
# Runs a command exactly as the server shows it.
shown() { # pattern name
    local cmd; cmd="$(grep "$1" "$WORK/link")"; cmd="${cmd/FILE/\"$2\"}"; cmd="${cmd/FOLDER/\"$2\"}"
    (cd "$WORK" && bash -c "$cmd" 2>>"$WORK/curl.log")
}
here() { [ -e "$1" ]; }

step "one file"
new_link
random_file "$WORK/ą big #1.bin" $((90 * MIB + 7))
shown " -T FILE" "ą big #1.bin" >"$WORK/out"
grep -q '^Received ą big #1.bin (94371847 bytes)' "$WORK/out" || fail "answer: $(cat "$WORK/out")"
wait_for 10 "it appears on the device" here "$A/Received/ą big #1.bin"
eq "$(sum "$A/Received/ą big #1.bin")" "$(sum "$WORK/ą big #1.bin")" "it is the same"
echo again >"$WORK/again"
shown " -T FILE" again | grep -q "was used" || fail "the link worked twice"; ok "the link works once"
PIN="$(grep -o 'sha256//[^"]*' "$WORK/link" | head -1)"
if curl -s -k --pinnedpubkey "sha256//$(head -c 32 /dev/zero | base64)" -T "$WORK/again" "$URL" >/dev/null; then fail "another key was accepted"; fi
ok "curl refuses a server with another key"

step "a folder"
mkdir -p "$WORK/project/src/empty"; echo hello >"$WORK/project/src/a file"; ln "$WORK/project/src/a file" "$WORK/project/twin"
ln -s /etc/passwd "$WORK/project/outside"; random_file "$WORK/project/big" $((20 * MIB)); chmod 750 "$WORK/project/big"
for i in $(seq 300); do echo "$i" >"$WORK/project/src/$i"; done
touch -d "2020-02-03 04:05:06" "$WORK/project/big"
new_link --folder "a/b"
shown "tar cf" project >"$WORK/out"
grep -q "^Received 303 files" "$WORK/out" && grep -q "project/outside" "$WORK/out" || fail "answer: $(cat "$WORK/out")"
rm "$WORK/project/outside"
same() { diff -r "$WORK/project" "$A/a/b/project"; }
wait_for 20 "all files and folders are there" same
eq "$(stat -c '%a %Y' "$A/a/b/project/big")" "$(stat -c '%a %Y' "$WORK/project/big")" "time and rights are kept"

step "interruptions"
new_link --folder cut
echo "$URL" >"$WORK/url"
(tar cf - -C "$WORK" project | head -c $((12 * MIB)); sleep 3) |
    timeout -s KILL 1.5 curl -s -k --pinnedpubkey "$PIN" -T - "$URL" >/dev/null || true
tar cf - -C "$WORK" project | head -c $((12 * MIB)) | curl -s -k --pinnedpubkey "$PIN" -T - "$URL" >"$WORK/out" || true
grep -q "Error: the archive ends too early" "$WORK/out" || fail "a part of an archive was accepted: $(cat "$WORK/out")"
ok "a part of an archive is refused"
shown "tar cf" project | grep -q "^Received 303 files" || fail "sending again failed"
same() { diff -r "$WORK/project" "$A/cut/project"; }
wait_for 20 "sending it again completes the folder without copies" same
new_link --many
MANY="$URL"; random_file "$WORK/slow" $((40 * MIB))
curl -s -k --limit-rate 20M -T "$WORK/slow" "$URL" >/dev/null & CURL=$!
sleep 0.8; kill -9 "$(cat "$WORK/server.pid")"; wait $CURL || true
start_server
curl -s -k -T "$WORK/slow" "$URL" | grep -q "^Received slow" || fail "the link did not survive"
wait_for 20 "the link works after a crash" here "$A/Received/slow"
eq "$(sum "$A/Received/slow")" "$(sum "$WORK/slow")" "and the file is complete"
curl -s -k -T "{$WORK/slow,$WORK/again}" "$URL" | grep -c "^Received" | grep -qx 2 || fail "several files in one command"
ok "several files in one command"

step "files with holes"
mkdir "$WORK/vm"
for f in holes end none; do truncate -s 9M "$WORK/vm/$f"; done
for at in 1 3 8; do head -c 100000 /dev/urandom | dd of="$WORK/vm/holes" bs=1M seek="$at" conv=notrunc status=none; done
echo x | dd of="$WORK/vm/end" bs=1 seek=$((9 * MIB)) conv=notrunc status=none
for format in gnu posix; do
    tar -cSf - --format="$format" -C "$WORK" vm --transform "s/^vm/vm-$format/" | curl -s -k -T - "$MANY" >"$WORK/out"
    grep -q "^Received 3 files" "$WORK/out" && ! grep -q "Not taken" "$WORK/out" || fail "answer: $(cat "$WORK/out")"
    same() { diff -r "$WORK/vm" "$A/Received/vm-$format"; }
    wait_for 20 "holes in the format $format" same
done

step "leftovers"
random_file "$WORK/huge" $((200 * MIB))
srv disk create small --owner ann --storage files --size 100M >/dev/null
srv upload-link small --address "$ADDRESS" >"$WORK/link"; URL="$(sed -n 1p "$WORK/link")"
curl -s -k -T "$WORK/huge" "$URL" | grep -q "not enough room" || fail "a file larger than the disk was accepted"
curl -s -k -T - "${URL}huge" <"$WORK/huge" | grep -q "not enough room" || fail "a stream larger than the disk was accepted"
ok "a full disk is reported"
srv settings gc_grace_secs=1 maintenance_interval_secs=1 >/dev/null
SMALL="$(srv disk list | awk '$2 == "small" {print $1}')"
clean() { [ -z "$(find "$WORK/objects/data/$SMALL" -type f 2>/dev/null)" ]; }
wait_for 20 "data of refused files is deleted" clean
srv disk check --read data >/dev/null || fail "the disk is damaged"; ok "every chunk of the disk is intact"
