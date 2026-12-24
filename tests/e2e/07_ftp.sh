#!/usr/bin/env bash
# FTP storage on vsftpd, ProFTPD and Pure-FTPd, below encryption.
PORT="${E2E_PORT:-17470}"
. "$(dirname "$0")/common.sh"
. "$(dirname "$0")/ftp-server.sh"
extra_cleanup() { stop_ftp; }
docker info >/dev/null 2>&1 || skip "docker is not available, FTP was not tested"
command -v openssl >/dev/null || skip "openssl is missing, FTP was not tested"

ftp_certificate
FTP_PORT=$((PORT + 1000))
for k in $FTP_KINDS; do start_ftp "$k" $FTP_PORT; FTP_PORT=$((FTP_PORT + 20)); done
for k in $FTP_KINDS; do wait_for 20 "$k is running" ftp_ready "$(ftp_port "$k")"; done
FIRST="${FTP_KINDS%% *}"

refuse() { # description json
    if echo "$2" | srv storage add refused >/dev/null; then fail "$1 was accepted"; fi
    ok "$1 is refused"
}
step "storages"
SSL_CERT_FILE="$WORK/tls/ca.crt"; export SSL_CERT_FILE
start_server
SECRET="$(password)"
password | srv user add ann --admin >/dev/null
echo "$SECRET" | srv keys init >/dev/null
refuse "a wrong password" "$(ftp_json "$FIRST" x wrong)"
refuse "unencrypted FTP to another machine" '{"kind":"ftp","endpoint":"ftp://example.com","username":"u","password":"p"}'
# The test certificate is only trusted because of SSL_CERT_FILE.
SSL_CERT_FILE=/etc/ssl/certs/ca-certificates.crt refuse "an unknown certificate" "$(ftp_json "$FIRST" x)"
grep -qiE "certificate|UnknownIssuer" "$WORK/cli.log" || fail "refused for another reason"
start_client a; pair a ann >/dev/null
for k in $FTP_KINDS; do
    ftp_json "$k" "my backup/dyskova" | srv storage add "$k" >/dev/null || fail "cannot add $k: $(tail -1 "$WORK/cli.log")"
    if srv disk create leak --owner ann --storage "$k" --size 1G >/dev/null; then fail "unencrypted disk on FTP"; fi
    echo "{\"kind\":\"crypt\",\"storage\":\"$k\"}" | srv storage add "c-$k" >/dev/null
    srv disk create "d-$k" --owner ann --storage "c-$k" --size 1G >/dev/null
    cli a mount add "d-$k" "$WORK/mnt-a-$k" --cache 40M >/dev/null
done
ok "a disk needs encryption above FTP"
for k in $FTP_KINDS; do wait_for 10 "the disk on $k is mounted" mountpoint -q "$WORK/mnt-a-$k"; done

step "write, evict and read back"
random_file "$WORK/noise" $((25 * MIB + 77))
for k in $FTP_KINDS; do cp "$WORK/noise" "$WORK/mnt-a-$k/visible-name"; echo "recognisable plain text" >"$WORK/mnt-a-$k/text"; done
cli a flush --timeout 90 >/dev/null; cli a drop-cache >/dev/null
wait_for 60 "everything arrives at the providers" nothing_spooled
for k in $FTP_KINDS; do
    cmp "$WORK/noise" "$WORK/mnt-a-$k/visible-name" || fail "the file differs on $k"
    srv disk check "d-$k" --read | grep -q ", 0 bad," || fail "damaged chunks on $k"
    [ -n "$(find "$WORK/$k/my backup/dyskova" -type f -size +3M)" ] || fail "no objects on $k"
    if grep -raq "recognisable plain" "$WORK/$k" || find "$WORK/$k" | grep -E "visible|/data/data"; then fail "readable data on $k"; fi
    [ -z "$(find "$WORK/$k" -path '*unfinished/*')" ] || fail "interrupted uploads on $k"
    ok "$k returns the same data and sees only encrypted objects"
done

step "faults"
for k in $FTP_KINDS; do docker pause "dyskova-e2e-$k-$(ftp_port "$k")" >/dev/null; done
random_file "$WORK/late" $((9 * MIB))
for k in $FTP_KINDS; do cp "$WORK/late" "$WORK/mnt-a-$k/late"; done
cli a flush --timeout 30 >/dev/null || fail "uploads wait for the provider"
[ "$(spooled)" -ge $((3 * $(wc -w <<<"$FTP_KINDS"))) ] || fail "the server did not keep the uploads"
stop_server -KILL
for k in $FTP_KINDS; do docker unpause "dyskova-e2e-$k-$(ftp_port "$k")" >/dev/null; done
start_server
wait_for 60 "waiting uploads arrive at the providers" nothing_spooled
cli a flush --timeout 90 >/dev/null; cli a drop-cache >/dev/null
for k in $FTP_KINDS; do cmp "$WORK/late" "$WORK/mnt-a-$k/late" || fail "the late file differs on $k"; done
ok "uploads survive kill -9 and an outage of the FTP servers"

step "deleted files leave nothing behind"
srv settings gc_grace_secs=0 backup=false maintenance_interval_secs=1 >/dev/null
objects() { find "$WORK/$1" -type f -size +3M | wc -l; }
for k in $FTP_KINDS; do rm "$WORK/mnt-a-$k/visible-name"; done
cli a flush --timeout 30 >/dev/null
for k in $FTP_KINDS; do srv disk empty-trash "d-$k" >/dev/null; done
stop_server; start_server
only_late() { for k in $FTP_KINDS; do [ "$(objects "$k")" -le 2 ] || return 1; done; }
wait_for 30 "unused objects are deleted on every server" only_late

step "restore from FTP"
srv settings backup=true >/dev/null
srv backup >/dev/null; srv backup >/dev/null
ok "a backup replaces the older key file"
stop_server -KILL
ftp_json "$FIRST" "my backup/dyskova" >"$WORK/ftp.json"
export SERVER=clean; mkdir "$WORK/clean"
sed "s|$WORK/server|$WORK/clean|" "$WORK/server.toml" >"$WORK/clean.toml"
echo "$SECRET" | srv restore --storage "$WORK/ftp.json" >/dev/null || fail "restore failed: $(tail -2 "$WORK/cli.log")"
start_server; cli a flush --timeout 60 >/dev/null; cli a drop-cache >/dev/null
wait_for 20 "the restored server delivers the data" cmp "$WORK/late" "$WORK/mnt-a-$FIRST/late"
