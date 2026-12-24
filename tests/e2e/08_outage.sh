#!/usr/bin/env bash
# The port of an FTP server is blocked during an upload.
PORT="${E2E_PORT:-17540}"
. "$(dirname "$0")/common.sh"
E2E_FTP_KINDS=vsftpd
. "$(dirname "$0")/ftp-server.sh"
extra_cleanup() { stop_ftp; }
docker info >/dev/null 2>&1 || skip "docker is not available, blocked FTP was not tested"
command -v openssl >/dev/null || skip "openssl is missing, blocked FTP was not tested"

ftp_certificate
start_ftp vsftpd $((PORT + 1000))
wait_for 20 "the FTP server is running" ftp_ready "$(ftp_port vsftpd)"
PROXY=$((PORT + 900))
python3 "$(dirname "$0")/port-proxy.py" $PROXY "$(ftp_port vsftpd)" "$WORK/connections" "$WORK/block" 2>"$WORK/proxy.log" &
echo $! >"$WORK/proxy.pid"; disown
export SSL_CERT_FILE="$WORK/tls/ca.crt"

start_server
password | srv user add ann --admin >/dev/null
password | srv keys init >/dev/null
srv settings upload_cache=0 backup=false >/dev/null
wait_for 10 "the proxy is running" ftp_ready $PROXY
ftp_json vsftpd files | sed "s/localhost:[0-9]*/localhost:$PROXY/; s/}\$/,\"connections\":3}/" | srv storage add ftp >/dev/null
echo '{"kind":"crypt","storage":"ftp"}' | srv storage add safe >/dev/null
srv disk create data --owner ann --storage safe --size 1G >/dev/null
start_client a; pair a ann >/dev/null; add_mount a data 200M
A="$WORK/mnt-a"

count() { grep -c "$1" "$WORK/connections" || true; }
problem() { cli a status --json | jq -r '.[0].problem // ""'; }
problem_is() { problem | grep -q "$1"; }
# The server looks for changed settings every two seconds.
set_server() { srv settings "$@" >/dev/null; sleep 2.5; }

step "few logins"
: >"$WORK/connections"
random_file "$WORK/one" $((60 * MIB)); cp "$WORK/one" "$A/one"
cli a flush --timeout 60 >/dev/null
[ "$(count open)" -le 4 ] || fail "$(count open) logins for 15 chunks"
ok "15 chunks needed $(count open) logins"

step "the port is blocked during an upload"
set_server upload_limit=$((8 * MIB))
random_file "$WORK/two" $((60 * MIB)); cp "$WORK/two" "$A/two"
sleep 2; [ "$(stat_of a stats.pending_bytes)" -gt $((20 * MIB)) ] || fail "the upload was too fast for this test"
 : >"$WORK/connections"; touch "$WORK/block"
wait_for 20 "status tells the reason" problem_is "FTP server is not answering, next attempt in"
sleep 38
awk '{print $1}' "$WORK/connections" >"$WORK/times"
N="$(wc -l <"$WORK/times")"
[ "$N" -ge 3 ] || fail "nobody tried again"
[ "$N" -le 9 ] || fail "$N attempts in 40 s"
GAPS="$(awk 'NR > 1 {printf "%d ", $1 - last} {last = $1}' "$WORK/times")"
# The last gaps without those of connections that failed together.
echo "$GAPS" | tr ' ' '\n' | awk '$1 >= 3 {if ($1 < last) bad = 1; last = $1; n++} END {exit bad || n < 2}' || fail "attempts do not become rarer: $GAPS"
ok "attempts become rarer (seconds between them: $GAPS)"
srv storage list | grep -q "not answering\|unknown" || fail "the storage looks healthy"
[ "$(stat_of a stats.pending_bytes)" -gt 0 ] || fail "confirmed without a server"
rm "$WORK/block"; srv settings upload_limit=0 >/dev/null
cli a flush --timeout 100 >/dev/null || fail "the upload did not continue"
ok "the upload continues by itself"
eq "$(problem)" "" "the problem is gone"
cli a drop-cache >/dev/null
eq "$(sum "$A/two")" "$(sum "$WORK/two")" "the file is complete"

step "the server keeps uploads until the provider answers"
set_server upload_cache=$((100 * MIB))
touch "$WORK/block"
random_file "$WORK/three" $((40 * MIB)); cp "$WORK/three" "$A/three"
cli a flush --timeout 30 >/dev/null || fail "the upload waited for the provider"
ok "the upload finishes while the port is blocked"
[ "$(spooled)" -ge 10 ] || fail "only $(spooled) objects wait"
cli a drop-cache >/dev/null
eq "$(sum "$A/three")" "$(sum "$WORK/three")" "waiting data can be read"
stop_server -KILL; start_server
wait_for 20 "the client is back" cli a flush --timeout 5
cli a drop-cache >/dev/null
eq "$(sum "$A/three")" "$(sum "$WORK/three")" "waiting data survives kill -9"
random_file "$WORK/four" $((80 * MIB)); cp "$WORK/four" "$A/four"
sleep 6
[ "$(find "$WORK/server/spool" -type f -printf '%s\n' | awk '{s+=$1} END {print s+0}')" -le $((100 * MIB)) ] || fail "the upload cache grew over its limit"
wait_for 20 "a full upload cache is reported" problem_is "FTP server is not answering"
rm "$WORK/block"
cli a flush --timeout 100 >/dev/null || fail "the upload did not continue"
wait_for 60 "everything arrives at the provider" nothing_spooled
cli a drop-cache >/dev/null
for f in one two three four; do cmp "$WORK/$f" "$A/$f" || fail "$f differs"; done
ok "all files are complete"
srv disk check data --read | grep -q ", 0 bad," || fail "damaged chunks"
ok "every chunk at the provider is intact"
