#!/usr/bin/env bash
# Programs of a real Proxmox VE store backups on a virtual disk: the backup client, the
# virtual machine and the storage plugin.
PORT="${E2E_PORT:-17600}"
. "$(dirname "$0")/common.sh"
IMAGE=dyskova-e2e-proxmox
BOX="dyskova-e2e-proxmox-$PORT"
HERE="$(cd "$(dirname "$0")" && pwd)"
docker info >/dev/null 2>&1 || skip "docker is not available, Proxmox was not tested"
[ -n "$(docker images -q "$IMAGE")" ] || docker build -q -t "$IMAGE" - <"$HERE/proxmox.Dockerfile" >/dev/null ||
    skip "the container with the programs of Proxmox cannot be built"
extra_cleanup() {
    docker rm -f "$BOX" >/dev/null 2>&1
    [ -z "${S3_NAME:-}" ] || docker rm -f "$S3_NAME" >/dev/null 2>&1
}

PBS=$((PORT + 9))
set_server() { srv settings "$@" >/dev/null; sleep 2.5; }
listens() { ss -Hltn "sport = :$PBS" | grep -q .; }

start_s3
start_server
password | srv user add ann --admin >/dev/null
password | srv user add bob >/dev/null
password | srv keys init | grep -E '^  ' >"$WORK/recovery"
s3_json files | srv storage add s3 >/dev/null
echo '{"kind":"crypt","storage":"s3"}' | srv storage add safe >/dev/null
srv disk create backups --owner ann --storage safe --size 1G >/dev/null
srv disk create "Zdjęcia 2" --owner bob --storage safe --size 100M >/dev/null

step "the service follows the settings"
! listens || fail "the port is open although the service is off"
srv settings pbs_port=80 >/dev/null 2>&1 && fail "a port without rights was accepted"
srv settings pbs=true pbs_port=$PBS backup=false >/dev/null
wait_for 10 "the port opens" listens
srv user proxmox-token ann pve >"$WORK/token"
LOGIN="$(sed -n 1p "$WORK/token")"; SECRET="$(sed -n 2p "$WORK/token")"
srv user proxmox-token bob other >"$WORK/token-bob"
FP="$(openssl x509 -in "$WORK/server/tls-cert.pem" -noout -fingerprint -sha256 | cut -d= -f2)"
docker rm -f "$BOX" >/dev/null 2>&1 || true
docker run -d --name "$BOX" --network host -v "$WORK:/w" \
    -e PBS_REPOSITORY="$LOGIN@127.0.0.1:$PBS:backups" -e PBS_PASSWORD="$SECRET" -e PBS_FINGERPRINT="$FP" \
    -e PBS_PORT="$PBS" -e PBS_LOGIN="$LOGIN" -e PBS_STORE=backups "$IMAGE" sleep infinity >/dev/null
box() { docker exec -i "$BOX" "$@"; }
pbs() { box proxmox-backup-client "$@" 2>>"$WORK/pbs.log"; }
pbs_as() { # login secret command...
    local login=$1 secret=$2; shift 2
    docker exec -e PBS_REPOSITORY="$login@127.0.0.1:$PBS:${STORE:-backups}" -e PBS_PASSWORD="$secret" "$BOX" proxmox-backup-client "$@" 2>&1 || true
}
last() { # group: the path of its newest backup
    pbs snapshot list "$1" --output-format json |
        jq -r 'max_by(."backup-time") | "\(."backup-type")/\(."backup-id")/\(."backup-time" | todate)"'
}
snapshots() { pbs snapshot list ${1:+"$1"} --output-format json | jq length; }

step "access"
pbs_as "$LOGIN" wrong status | grep -q "token is not valid" || fail "a wrong secret was accepted"
pbs_as root@pam secret status | grep -qi "token" || fail "a password was accepted"
pbs_as "ann@pbs!other" "$(sed -n 2p "$WORK/token-bob")" status | grep -q "token is not valid" || fail "a token works for another user"
pbs_as "$(sed -n 1p "$WORK/token-bob")" "$(sed -n 2p "$WORK/token-bob")" status | grep -q "no datastore" || fail "a stranger sees the disk"
ok "only the owner of the disk gets in"

step "files of a computer"
mkdir -p "$WORK/src/sub"; random_file "$WORK/src/big" $((40 * MIB)); echo hello >"$WORK/src/sub/small"; ln -s small "$WORK/src/sub/link"
pbs backup files.pxar:/w/src --backup-id laptop >/dev/null; ok "a backup is made"
sleep 1; echo changed >"$WORK/src/sub/small"
pbs backup files.pxar:/w/src --backup-id laptop >/dev/null
grep -q "reused" "$WORK/pbs.log" || fail "the second backup was not incremental"; ok "the second backup sends only changes"
pbs restore "$(last host/laptop)" files.pxar /w/out >/dev/null
diff -r --no-dereference "$WORK/src" "$WORK/out" || fail "the restored files differ"; ok "restored files are identical"
eq "$(snapshots host/laptop)" 2 "both backups are listed"
[ -n "$(find "$WORK/s3" -type f -size +100k | head -1)" ] || wait_for 30 "data arrives at the provider" bash -c "find '$WORK/s3' -type f -size +100k | grep -q ."
! grep -rqs "small\|laptop" "$WORK/s3" || fail "the provider sees names"; ok "the provider sees only encrypted data"

step "encryption by the client"
pbs key create /w/key.json --kdf none >/dev/null
pbs backup files.pxar:/w/src --backup-id secret --keyfile /w/key.json >/dev/null
rm -rf "$WORK/out"; pbs restore "$(last host/secret)" files.pxar /w/out --keyfile /w/key.json >/dev/null
diff -r --no-dereference "$WORK/src" "$WORK/out" || fail "the restored files differ"; ok "an encrypted backup can be restored"

step "a virtual machine"
echo "name: test-vm" >"$WORK/vm.conf"
random_file "$WORK/disk.raw" $((90 * MIB)); truncate -s $((202 * MIB)) "$WORK/disk.raw"
NOW=$(date +%s)
docker cp "$HERE/proxmox-vm.py" "$BOX:/tmp/vm.py" >/dev/null; docker cp "$HERE/proxmox-plugin.pl" "$BOX:/tmp/plugin.pl" >/dev/null
printf '%s\n' "backup 100 $((NOW - 200000))" "write 8M 64k 7" "write 100M 1M 9" "backup 100 $((NOW - 100000))" "backup 100 $NOW" quit |
    box python3 /tmp/vm.py /w/disk.raw $((202 * MIB)) >"$WORK/vm.out" 2>"$WORK/vm.log"
eq "$(grep -c '"status": "done"' "$WORK/vm.out")" 3 "three backups of the running machine"
DIRTY="$(grep '"done"' "$WORK/vm.out" | sed -n 2p | jq .dirty)"
[ "$DIRTY" -gt 0 ] && [ "$DIRTY" -le $((16 * MIB)) ] || fail "$DIRTY bytes were sent again"
ok "the second backup reads only changed blocks"
RESTORE="$(last vm/100)"; truncate -s $((202 * MIB)) "$WORK/disk.out"
box pbs-restore --repository "$LOGIN@127.0.0.1:$PBS:backups" "$RESTORE" drive-scsi0.img.fidx /w/disk.out --format raw --skip-zero >/dev/null 2>>"$WORK/pbs.log"
eq "$(sum "$WORK/disk.out")" "$(sum "$WORK/disk.raw")" "the restored disk is identical"

step "the storage plugin of Proxmox VE"
box bash -c 'mkdir -p /etc/pve/priv/storage; echo "$PBS_PASSWORD" >/etc/pve/priv/storage/dyskova.pw'
plugin() { box perl /tmp/plugin.pl "$@" 2>>"$WORK/plugin.log"; }
eq "$(plugin activate)" 1 "the storage can be used"
eq "$(plugin status | jq -c '[.[0], .[3]]')" "[$((1024 * MIB)),1]" "it shows the size of the disk"
[ "$(plugin status | jq '.[2]')" -gt $((100 * MIB)) ] || fail "the used space is wrong"
eq "$(plugin list | jq 'map(select(.vmid == 100)) | length')" 3 "it lists the backups"
VOLUME="$(plugin list | jq -r 'max_by(.ctime).volid')"
plugin config "$VOLUME" | grep -q test-vm || fail "the configuration is missing"; ok "it reads the configuration of the machine"
plugin set-notes "$VOLUME" "before the update"
eq "$(plugin list | jq -r 'max_by(.ctime).notes')" "before the update" "notes are kept"
OLDEST="$(plugin list | jq -r 'min_by(.ctime).volid')"
plugin set-protected "$OLDEST" 1
eq "$(plugin list | jq -r 'min_by(.ctime).protected')" 1 "a backup can be protected"
plugin free "$OLDEST" 2>/dev/null && fail "a protected backup was deleted"
plugin prune 100 1 | jq -r '.[].mark' | sort | tr '\n' ' ' >"$WORK/marks"
eq "$(cat "$WORK/marks")" "keep protected remove " "old backups are removed, protected ones stay"
plugin set-protected "$OLDEST" 0; plugin free "$OLDEST"
eq "$(plugin list | jq length)" 1 "a backup can be deleted"

step "limits and interruptions"
mkdir "$WORK/large"; random_file "$WORK/large/x" $((900 * MIB))
pbs backup files.pxar:/w/large --backup-id large >/dev/null && fail "a backup larger than the disk was accepted"
grep -q "virtual disk is full" "$WORK/pbs.log" || fail "the client does not learn the reason"; ok "a full disk refuses the backup and says why"
eq "$(snapshots host/large)" 0 "nothing of it is listed"
truncate -s $((300 * MIB)) "$WORK/large/x"
set_server upload_limit=$((20 * MIB))
pbs backup files.pxar:/w/large --backup-id large >/dev/null & sleep 4
stop_server -KILL; wait $! && fail "a backup without a server succeeded"
start_server; wait_for 10 "the service is back after a crash" listens
eq "$(snapshots host/large)" 0 "an interrupted backup is not listed"
set_server upload_limit=0
pbs backup files.pxar:/w/large --backup-id large >/dev/null; ok "the backup can be repeated"
rm -rf "$WORK/out"; pbs restore "$(last host/large)" files.pxar /w/out >/dev/null
eq "$(sum "$WORK/out/x")" "$(sum "$WORK/large/x")" "its data is correct"

step "deleting frees the space"
used() { pbs status --output-format json | jq .used; }
used_below() { [ "$(used)" -lt "$1" ]; }
FULL="$(used)"
pbs snapshot forget "$(last host/large)" >/dev/null
wait_for 20 "the space is free again" used_below $((FULL - 250 * MIB))
wait_for 60 "everything is at the provider" nothing_spooled
set_server gc_grace_secs=0 maintenance_interval_secs=2
clean() { srv disk check backups 2>/dev/null | grep -q " 0 bad, 0 unreferenced"; }
wait_for 60 "unused chunks are deleted at the provider" clean
srv disk check backups --read | tail -1
rm -rf "$WORK/out"; pbs restore "$(last host/laptop)" files.pxar /w/out >/dev/null
diff -r --no-dereference "$WORK/src" "$WORK/out" || fail "other backups are damaged"; ok "other backups are complete"
eq "$(pbs snapshot list host/laptop --output-format json | jq -r '.[0].verification.state')" ok "Proxmox sees that the backups were checked"

step "disks with unusual names"
box curl -sk -H "Authorization: PBSAPIToken=$(sed -n 1p "$WORK/token-bob"):$(sed -n 2p "$WORK/token-bob")" \
    "https://127.0.0.1:$PBS/api2/json/admin/datastore" | jq -r '.data[0].store' >"$WORK/store"
grep -Eq '^Zdj_cia_2-[0-9a-f]{6}$' "$WORK/store" || fail "the datastore is called $(cat "$WORK/store")"
STORE="$(cat "$WORK/store")" pbs_as "$(sed -n 1p "$WORK/token-bob")" "$(sed -n 2p "$WORK/token-bob")" status >/dev/null; ok "they get a name that Proxmox accepts"

step "the provider does not answer"
docker pause "$S3_NAME" >/dev/null
mkdir "$WORK/new"; random_file "$WORK/new/x" $((20 * MIB))
pbs backup files.pxar:/w/new --backup-id new >/dev/null; ok "the backup goes to the cache of the server"
rm -rf "$WORK/out"; pbs restore "$(last host/new)" files.pxar /w/out >/dev/null
eq "$(sum "$WORK/out/x")" "$(sum "$WORK/new/x")" "it can be restored from there"
docker unpause "$S3_NAME" >/dev/null
wait_for 90 "the data follows later" nothing_spooled

step "restore onto a new server"
srv backup >/dev/null
stop_server -KILL
s3_json files >"$WORK/s3.json"
export SERVER=clean; mkdir "$WORK/clean"
sed "s|$WORK/server|$WORK/clean|" "$WORK/server.toml" >"$WORK/clean.toml"
srv restore --storage "$WORK/s3.json" --recovery-key <"$WORK/recovery" >/dev/null
start_server; wait_for 10 "the service is on there as well" listens
rm -rf "$WORK/out"; pbs restore "$(last host/laptop)" files.pxar /w/out >/dev/null
diff -r --no-dereference "$WORK/src" "$WORK/out" || fail "the restored files differ"
ok "Proxmox reads its backups with the same token and fingerprint"

step "turning the service off"
srv settings pbs=false >/dev/null
closed() { ! listens; }
wait_for 10 "the port closes" closed
