# The programs of a real Proxmox VE host that talk to a backup server.
FROM debian:13
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl jq openssl perl python3
RUN curl -fsSL https://enterprise.proxmox.com/debian/proxmox-archive-keyring-trixie.gpg \
        -o /usr/share/keyrings/proxmox-archive-keyring.gpg \
    && printf 'Types: deb\nURIs: http://download.proxmox.com/debian/pve\nSuites: trixie\nComponents: pve-no-subscription\nSigned-By: /usr/share/keyrings/proxmox-archive-keyring.gpg\n' \
        >/etc/apt/sources.list.d/pve.sources
# Services of these packages cannot start in a container.
RUN printf '#!/bin/sh\nexit 101\n' >/usr/sbin/policy-rc.d && chmod +x /usr/sbin/policy-rc.d
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        proxmox-backup-client pve-qemu-kvm libpve-storage-perl
