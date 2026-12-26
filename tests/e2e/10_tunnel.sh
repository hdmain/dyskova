#!/usr/bin/env bash
# Devices and Proxmox reach a server that is only available over HTTPS. nginx takes the
# part of the proxy: it passes WebSocket but no other protocol, and ends quiet connections.
# E2E_CLOUDFLARE=1 uses a real Cloudflare Tunnel instead (without an account, for the time
# of the test; the data in it is random).
PORT="${E2E_PORT:-17620}"
. "$(dirname "$0")/common.sh"
docker info >/dev/null 2>&1 || skip "docker is not available, the tunnel was not tested"
HERE="$(cd "$(dirname "$0")" && pwd)"
PROXY="dyskova-e2e-proxy-$PORT"; BOX="dyskova-e2e-proxmox-$PORT"; IMAGE=dyskova-e2e-proxmox
FRONT=$((PORT + 3)); LOCKED=$((PORT + 4)); RELAY=$((PORT + 7)); PBS=$((PORT + 9))
extra_cleanup() { docker rm -f "$PROXY" "$BOX" >/dev/null 2>&1; }
docker rm -f "$PROXY" "$BOX" >/dev/null 2>&1 || true
CLOUD="${E2E_CLOUDFLARE:-}"

start_server
password | srv user add ann --admin >/dev/null
mkdir "$WORK/objects"
srv storage add-local files "$WORK/objects" >/dev/null
srv disk create data --owner ann --storage files --size 2G >/dev/null
PANEL="https://127.0.0.1:$((PORT + 1))"

if [ -n "$CLOUD" ]; then
    step "a real Cloudflare Tunnel"
    docker run -d --name "$PROXY" --network host cloudflare/cloudflared:latest \
        tunnel --no-autoupdate --protocol http2 --url "$PANEL" --no-tls-verify >/dev/null
    find_url() { URL="$(docker logs "$PROXY" 2>&1 | grep -o 'https://[a-z0-9-]*\.trycloudflare\.com' | head -1)"; [ -n "$URL" ]; }
    wait_for 40 "the tunnel has an address" find_url
    find_url; sleep 5
else
    step "a proxy that passes only HTTPS"
    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 2 -subj /CN=e2e-ca \
        -keyout "$WORK/ca.key" -out "$WORK/ca.pem" 2>/dev/null
    openssl req -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -subj /CN=localhost \
        -keyout "$WORK/front.key" -out "$WORK/front.csr" 2>/dev/null
    printf 'subjectAltName=DNS:localhost\nextendedKeyUsage=serverAuth\n' >"$WORK/ext"
    openssl x509 -req -in "$WORK/front.csr" -CA "$WORK/ca.pem" -CAkey "$WORK/ca.key" -CAcreateserial \
        -days 2 -extfile "$WORK/ext" -out "$WORK/front.pem" 2>/dev/null
    chmod 644 "$WORK"/front.*; chmod 755 "$WORK"
    pass="proxy_pass $PANEL; proxy_http_version 1.1; proxy_set_header Upgrade \$http_upgrade;
        proxy_set_header Connection \$connection_upgrade; proxy_set_header CF-Connecting-IP 198.51.100.7;
        proxy_read_timeout 32s; proxy_send_timeout 32s;"
    cat >"$WORK/nginx.conf" <<CONF
events {}
http {
    map \$http_upgrade \$connection_upgrade { websocket upgrade; default close; }
    ssl_certificate /w/front.pem; ssl_certificate_key /w/front.key;
    server { listen 127.0.0.1:$FRONT ssl; location / { $pass } }
    server { listen 127.0.0.1:$LOCKED ssl; location / {
        if (\$http_cf_access_client_id != "device") { return 302 https://localhost/login; }
        if (\$http_cf_access_client_secret != "token") { return 403; }
        $pass } }
}
CONF
    docker run -d --name "$PROXY" --network host -v "$WORK:/w:ro" nginx:alpine nginx -c /w/nginx.conf -g 'daemon off;' >/dev/null
    export SSL_CERT_FILE="$WORK/ca.pem"
    URL="https://localhost:$FRONT"
fi
answers() { curl -sf --max-time 5 "$URL/api/state"; }
wait_for 60 "the panel answers through it" answers

step "a device behind it"
start_client a
connect() { srv pair ann | cli a pair "$1" --name a "${@:2}" 2>>"$WORK/cli.log"; }
if connect "http://localhost:$FRONT" >/dev/null; then fail "an address without encryption was accepted"; fi
if connect "$URL/path" >/dev/null; then fail "an address with a path was accepted"; fi
if [ -z "$CLOUD" ]; then
    if connect "https://localhost:$LOCKED" >/dev/null; then fail "connected without a service token"; fi
    grep -q "asks for a sign-in (HTTP 302)" "$WORK/cli.log" || fail "the message does not mention the sign-in"
    connect "https://localhost:$LOCKED" --access-id device --access-secret token >/dev/null
    cli a disks >/dev/null; ok "a service token of Cloudflare Access opens the way"
    if SSL_CERT_FILE=/etc/ssl/certs/ca-certificates.crt connect "$URL" >/dev/null; then fail "a proxy without a valid certificate was accepted"; fi
fi
connect "$URL" >/dev/null; ok "the device is paired"
[ -n "$CLOUD" ] || grep -q 'paired device "a" peer=198.51.100.7' "$WORK/server.log" || fail "the server does not know the address of the device"
add_mount a data 64M
A="$WORK/mnt-a"
random_file "$WORK/big" $((150 * MIB)); cp "$WORK/big" "$A/big"
cli a flush --timeout 200 >/dev/null; ok "a file larger than the cache is sent"
cli a drop-cache >/dev/null
eq "$(sum "$A/big")" "$(sum "$WORK/big")" "it is the same when read back"
if [ -z "$CLOUD" ]; then
    ! docker logs "$PROXY" 2>&1 | grep -q '"GET /tunnel/transfer HTTP/1.1" [45]' || fail "connections failed"
fi

step "interruptions"
random_file "$WORK/second" $((40 * MIB)); cp "$WORK/second" "$A/second" &
sleep 0.3; docker restart -t 0 "$PROXY" >/dev/null; wait $!
if [ -z "$CLOUD" ]; then
    cli a flush --timeout 60 >/dev/null; cli a drop-cache >/dev/null
    eq "$(sum "$A/second")" "$(sum "$WORK/second")" "an upload continues after the proxy was away"
    # The proxy ends connections after 32 quiet seconds.
    sleep 36; echo late >"$A/late"; cli a flush --timeout 10 >/dev/null
    ok "a quiet device stays connected"
    srv settings web=false >/dev/null; sleep 1
    offline() { cli a status | grep -q offline; }
    wait_for 40 "turning it off in the settings disconnects devices" offline
    srv settings web=true >/dev/null
    online() { cli a status | grep -q online; }
    wait_for 30 "turning it on connects them again" online
    cli a set server "127.0.0.1:$PORT" >/dev/null
    echo direct >"$A/direct"; cli a flush --timeout 20 >/dev/null; ok "the address can be changed without pairing again"
    # The container of the proxy holds a copy of the mount since its restart.
    timeout 15 "$CLI" --data-dir "$WORK/a" set write-stall 31 >/dev/null || fail "the disk cannot be mounted again"
    eq "$(cat "$A/direct")" direct "the disk is mounted again although a container holds it"
    cli a set server "$PANEL" >/dev/null; echo own >"$A/own"
    cli a flush --timeout 20 >/dev/null; ok "https works without a proxy and with the certificate of the server"
else
    # The address of a tunnel without an account changes with a restart.
    find_new() { URL="$(docker logs "$PROXY" 2>&1 | grep -o 'https://[a-z0-9-]*\.trycloudflare\.com' | tail -1)"; answers; }
    wait_for 60 "the tunnel is back" find_new
    find_new; cli a set server "$URL" >/dev/null
    cli a flush --timeout 100 >/dev/null; cli a drop-cache >/dev/null
    eq "$(sum "$A/second")" "$(sum "$WORK/second")" "an upload continues at another address"
fi

step "Proxmox behind it"
[ -n "$(docker images -q "$IMAGE")" ] || docker build -q -t "$IMAGE" - <"$HERE/proxmox.Dockerfile" >/dev/null ||
    skip "the container with the programs of Proxmox cannot be built"
srv settings pbs=true "pbs_port=$PBS" >/dev/null
srv user proxmox-token ann pve >"$WORK/token"
FP="$(openssl x509 -in "$WORK/server/tls-cert.pem" -noout -fingerprint -sha256 | cut -d= -f2)"
"$CLI" proxmox "$URL" --listen "127.0.0.1:$RELAY" >>"$WORK/relay.log" 2>&1 &
echo $! >"$WORK/relay.pid"; disown
docker run -d --name "$BOX" --network host -v "$WORK:/w" \
    -e PBS_REPOSITORY="$(sed -n 1p "$WORK/token")@127.0.0.1:$RELAY:data" -e PBS_PASSWORD="$(sed -n 2p "$WORK/token")" \
    -e PBS_FINGERPRINT="$FP" "$IMAGE" sleep infinity >/dev/null
box() { docker exec -i "$BOX" "$@" 2>>"$WORK/pbs.log"; }
wait_for 15 "Proxmox signs in" box proxmox-backup-client status
echo "name: test-vm" >"$WORK/vm.conf"
random_file "$WORK/disk.raw" $((60 * MIB))
docker cp "$HERE/proxmox-vm.py" "$BOX:/tmp/vm.py" >/dev/null
NOW=$(date +%s)
printf '%s\n' "backup 100 $((NOW - 1000))" "write 8M 64k 7" "backup 100 $NOW" quit |
    box python3 /tmp/vm.py /w/disk.raw $((60 * MIB)) >"$WORK/vm.out"
eq "$(grep -c '"status": "done"' "$WORK/vm.out")" 2 "a machine is backed up twice"
truncate -s $((60 * MIB)) "$WORK/disk.out"
SNAPSHOT="vm/100/$(date -u -d "@$NOW" +%Y-%m-%dT%H:%M:%SZ)"
box pbs-restore --repository "$(sed -n 1p "$WORK/token")@127.0.0.1:$RELAY:data" "$SNAPSHOT" drive-scsi0.img.fidx /w/disk.out --format raw >/dev/null
eq "$(sum "$WORK/disk.out")" "$(sum "$WORK/disk.raw")" "the restored disk is identical"
grep -q "Proxmox backup of vm/100 is complete" "$WORK/server.log" || fail "the backup did not reach the server"
srv settings pbs=false >/dev/null
closed() { ! box proxmox-backup-client status >/dev/null; }
wait_for 10 "turning the service off closes this way as well" closed
grep -q "HTTP 404" "$WORK/relay.log" || fail "the relay does not say why"
