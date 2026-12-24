# Real FTP servers in containers of our own, for 07_ftp.sh and scripts/test-ftp.sh.
# They insist on TLS and on data connections that resume the TLS session. Their files
# are visible in $WORK/KIND. The images dyskova-test-KIND are kept for the next run.
FTP_KINDS="${E2E_FTP_KINDS:-vsftpd proftpd pure-ftpd}"
FTP_USER=me
FTP_PW="$(head -c 15 /dev/urandom | base64 | tr -d '+/=')"

ftp_image() { # kind
    docker image inspect "dyskova-test-$1" >/dev/null 2>&1 || docker build -q -t "dyskova-test-$1" --build-arg "KIND=$1" - <<'IMAGE' >/dev/null
FROM debian:13-slim
ARG KIND
RUN apt-get update -qq && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends \
    $(case $KIND in proftpd) echo proftpd-core proftpd-mod-crypto;; *) echo $KIND;; esac) >/dev/null \
    && rm -rf /var/lib/apt/lists/* && useradd -u 1234 -d /data -s /bin/bash me && mkdir -p /var/run/vsftpd/empty /run/proftpd
COPY <<'START' /start.sh
#!/bin/bash
# kind, first passive port, last passive port
set -e
echo "me:$PW" | chpasswd
chown me /data
case $1 in
vsftpd)
    cat >/etc/vsftpd.conf <<CONF
listen=YES
anonymous_enable=NO
local_enable=YES
write_enable=YES
local_umask=022
chroot_local_user=YES
allow_writeable_chroot=YES
ssl_enable=YES
force_local_logins_ssl=YES
force_local_data_ssl=YES
require_ssl_reuse=YES
rsa_cert_file=/tls/server.crt
rsa_private_key_file=/tls/server.key
pasv_min_port=$2
pasv_max_port=$3
pam_service_name=vsftpd
CONF
    exec vsftpd /etc/vsftpd.conf ;;
proftpd)
    cat >/etc/proftpd/proftpd.conf <<CONF
LoadModule mod_ls.c
LoadModule mod_xfer.c
LoadModule mod_tls.c
ServerType standalone
ServerName test
Port 21
User proftpd
Group nogroup
DefaultRoot ~
RequireValidShell off
UseReverseDNS off
PassivePorts $2 $3
TLSEngine on
TLSRequired on
TLSRSACertificateFile /tls/server.crt
TLSRSACertificateKeyFile /tls/server.key
CONF
    exec proftpd -n ;;
pure-ftpd)
    mkdir -p /etc/ssl/private; cat /tls/server.key /tls/server.crt >/etc/ssl/private/pure-ftpd.pem
    chmod 600 /etc/ssl/private/pure-ftpd.pem
    exec pure-ftpd -Y 3 -E -A -H -j -l unix -p "$2:$3" ;;
esac
START
IMAGE
}

ftp_certificate() {
    mkdir -p "$WORK/tls"
    (
        cd "$WORK/tls"
        openssl req -x509 -newkey rsa:2048 -nodes -days 2 -subj "/CN=Dyskova test" -keyout ca.key -out ca.crt
        openssl req -newkey rsa:2048 -nodes -subj "/CN=localhost" -keyout server.key -out server.csr
        printf 'subjectAltName=DNS:localhost,IP:127.0.0.1\nbasicConstraints=CA:FALSE\n' >ext
        openssl x509 -req -in server.csr -CA ca.crt -CAkey ca.key -CAcreateserial -days 2 -extfile ext -out server.crt
    ) >"$WORK/openssl.log" 2>&1
}

start_ftp() { # kind port, uses 12 ports
    local kind=$1 port=$2
    ftp_image "$kind"
    docker rm -f "dyskova-e2e-$kind-$port" >/dev/null 2>&1 || true
    mkdir -p "$WORK/$kind"
    # Pure-FTPd refuses to start without these rights, and ProFTPD waits
    # for the names of all addresses unless that fails at once.
    docker run -d --init --dns 127.0.0.1 --cap-add SYS_NICE --cap-add DAC_READ_SEARCH --name "dyskova-e2e-$kind-$port" -e "PW=$FTP_PW" -v "$WORK/$kind:/data" -v "$WORK/tls:/tls:ro" \
        -p "127.0.0.1:$port:21" -p "127.0.0.1:$((port + 1))-$((port + 11)):$((port + 1))-$((port + 11))" \
        "dyskova-test-$kind" bash /start.sh "$kind" $((port + 1)) $((port + 11)) >/dev/null
    declare -g "PORT_${kind//-/_}=$port"
}
ftp_ready() { timeout 3 bash -c "exec 3<>/dev/tcp/127.0.0.1/$1; head -c 3 <&3 | grep -q 220"; }
ftp_port() { local v="PORT_${1//-/_}"; echo "${!v}"; }
ftp_json() { # kind folder [password]
    printf '{"kind":"ftp","endpoint":"ftps://localhost:%s","folder":"%s","username":"%s","password":"%s"}' \
        "$(ftp_port "$1")" "$2" "$FTP_USER" "${3:-$FTP_PW}"
}
stop_ftp() { for k in $FTP_KINDS; do docker rm -f "dyskova-e2e-$k-$(ftp_port "$k")" >/dev/null 2>&1; done; }
