#!/usr/bin/env bash
# Stage 1: several devices, offline use, conflicts, trash, pins and restarts.
PORT="${E2E_PORT:-17420}"
. "$(dirname "$0")/common.sh"

start_server
password | srv user add ann --admin >/dev/null
password | srv user add bob >/dev/null
srv storage add-local store "$WORK/store" >/dev/null
srv disk create data --owner ann --storage store --size 10G >/dev/null
start_client a; start_client b; start_client c

step "pairing"
code="$(srv pair ann)"
echo "$code" | cli a pair "127.0.0.1:$PORT" --name a >/dev/null 2>&1
if echo "$code" | cli c pair "127.0.0.1:$PORT" >/dev/null 2>&1; then fail "a code worked twice"; fi
ok "a code works only once"
# Same secret, but the fingerprint of a different server.
wrong="$(python3 - "$code" <<'PY'
import sys
c = sys.argv[1]; print(("A" if c[-1] != "A" else "B").join([c[:-1], ""]))
PY
)"
if echo "$wrong" | cli c pair "127.0.0.1:$PORT" >/dev/null 2>&1; then fail "a wrong code was accepted"; fi
ok "a mistyped code is refused"
pair b ann --transport tcp >/dev/null
pair c bob >/dev/null
eq "$(cli c disks | wc -l)" 0 "bob sees no disks of ann"
add_mount a data 64M; add_mount b data 64M
A="$WORK/mnt-a"; B="$WORK/mnt-b"

step "changes appear on the other device (QUIC and TCP)"
echo one >"$A/f"; mkdir -p "$A/x/y"; ln -s ../f "$A/x/link"; chmod 750 "$A/x"
wait_for 10 "content arrives" grep -qx one "$B/f"
wait_for 10 "link arrives" test "$(readlink "$A/x/link")" = "../f" -a -L "$B/x/link"
eq "$(stat -c %a "$B/x")" 750 "permissions"
mv "$B/f" "$B/x/y/g"
wait_for 10 "rename arrives" test -f "$A/x/y/g" -a ! -e "$A/f"
rm -r "$B/x"
wait_for 10 "deletion arrives" test ! -e "$A/x"

step "trash"
id="$(cli a trash list data | awk -F'\t' '$4 == "/x/y/g" {print $1}')"
cli a trash restore data "$id" >/dev/null
wait_for 10 "file is restored with its folders" grep -qx one "$B/x/y/g"

step "offline use"
random_file "$WORK/ref" $((9 * MIB)); cp "$WORK/ref" "$A/cached"
echo base >"$A/both"; echo base >"$A/gone"
random_file "$A/pinned" $((5 * MIB)); mkdir "$A/keep"; echo k >"$A/keep/k"
cli a flush --timeout 30 >/dev/null
wait_for 10 "b has the files" grep -qx k "$B/keep/k"
wait_for 10 "b has the content" grep -qx base "$B/both"
grep -qx base "$B/gone"
cli b pin "$B/pinned" >/dev/null; cli b pin "$B/keep" >/dev/null
wait_for 15 "pinned data is stored" bash -c "[ \$('$CLI' --data-dir '$WORK/b' status --json | jq '.[0].stats.pinned_bytes') -ge $((5 * MIB)) ]"
cli b drop-cache >/dev/null
stop_server
eq "$(sum "$A/cached")" "$(sum "$WORK/ref")" "cached file is readable offline"
eq "$(sum "$B/pinned")" "$(sum "$A/pinned")" "pinned file survived emptying the cache"
if timeout 60 cat "$B/cached" >/dev/null 2>&1; then fail "read data that is not cached"; fi
ok "missing data is an error, not a hang"
wait_for 10 "status says offline" bash -c "'$CLI' --data-dir '$WORK/a' status | grep -q offline"

step "conflicting offline changes"
echo from-a >"$A/both"; echo from-b >"$B/both"
rm "$A/gone"; echo changed >"$B/gone"
echo a-new >"$A/same"; echo b-new >"$B/same"
mkdir "$A/newdir" "$B/newdir"; echo 1 >"$A/newdir/a"; echo 2 >"$B/newdir/b"
stop_client a -KILL
fusermount3 -uz "$A" 2>/dev/null || true
start_client a
wait_for 10 "a is mounted again after kill -9" mountpoint -q "$A"
eq "$(cat "$A/both")" from-a "offline change survived kill -9"
start_server
cli a flush --timeout 40 >/dev/null; cli b flush --timeout 40 >/dev/null
settled() { diff -r "$A" "$B" && [ "$(cat "$A"/both* | sort | xargs)" = "from-a from-b" ]; }
wait_for 20 "both devices agree and kept both versions" settled
eq "$(cat "$A"/same* | sort | xargs)" "a-new b-new" "both new files with the same name exist"
eq "$(ls "$A/newdir" | xargs)" "a b" "folders with the same name are merged"
eq "$(cat "$A/gone")" changed "a change wins over a deletion"

step "reading while the other device changes the file"
random_file "$WORK/busy" $((24 * MIB)); cp "$WORK/busy" "$A/busy"; cli a flush --timeout 40 >/dev/null
wait_for 20 "the file arrived" cmp "$WORK/busy" "$B/busy"
( while [ ! -e "$WORK/enough" ]; do touch "$B/busy"; sleep 0.02; done ) &
# Every announced change makes the kernel wait for the reads that are under way, and
# those wait for downloads.
for _ in $(seq 25); do
    cli a drop-cache >/dev/null
    timeout -k 1 20 cmp "$WORK/busy" "$A/busy" || { touch "$WORK/enough"; fail "reading hangs or returns wrong data"; }
done
touch "$WORK/enough"; wait $!
ok "reads are answered while changes are announced"

step "transport security"
echo x | timeout 5 bash -c "cat >/dev/tcp/127.0.0.1/$PORT" || true
srv settings 'cipher_suites=["TLS_CHACHA20_POLY1305_SHA256"]' >/dev/null
cipher() { echo | timeout 5 openssl s_client -connect "127.0.0.1:$PORT" -alpn dyskova/1 2>/dev/null | grep -oE 'TLS_[A-Z0-9_]+' | head -1; }
is_chacha() { [ "$(cipher)" = TLS_CHACHA20_POLY1305_SHA256 ]; }
wait_for 10 "the configured cipher suite is used" is_chacha
if echo | timeout 5 openssl s_client -connect "127.0.0.1:$PORT" -tls1_2 2>/dev/null | grep -q 'Cipher is [^(]'; then fail "TLS 1.2 accepted"; fi
ok "TLS 1.2 is refused"
echo after >"$A/after"
wait_for 20 "clients reconnect after a cipher change" grep -qx after "$B/after"

step "bandwidth limit"
cli a set upload-limit 2M >/dev/null
random_file "$WORK/slow" $((8 * MIB))
start=$(date +%s%N); cp "$WORK/slow" "$A/slow"; cli a flush --timeout 60 >/dev/null
took=$((($(date +%s%N) - start) / 1000000))
[ $took -ge 3000 ] || fail "8 MiB at 2 MiB/s took only $took ms"
ok "8 MiB at 2 MiB/s took $took ms"
