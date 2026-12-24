#!/usr/bin/env bash
# Tests the FTP storage directly against vsftpd, ProFTPD and Pure-FTPd in containers.
# Needs Linux, root (some test files belong to others), Docker and openssl.
set -euo pipefail
cd "$(dirname "$0")/.."
WORK="$(mktemp -d /tmp/dyskova-ftp.XXXXXX)"
. tests/e2e/ftp-server.sh
trap 'stop_ftp; rm -rf "$WORK"' EXIT
ftp_certificate
export SSL_CERT_FILE="$WORK/tls/ca.crt"
port="${E2E_PORT:-17600}"
for kind in $FTP_KINDS; do start_ftp "$kind" $port; port=$((port + 20)); done
SERVERS=""
for kind in $FTP_KINDS; do
    for _ in $(seq 50); do ftp_ready "$(ftp_port "$kind")" && break; sleep 0.2; done
    SERVERS+="$kind $WORK/$kind $(ftp_json "$kind" "sub/deep")"$'\n'
done
DYSKOVA_FTP_SERVERS="$SERVERS" cargo test -p dyskova-server ftp:: -- --ignored --nocapture
