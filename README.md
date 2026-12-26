# Dyskova

A virtual disk with a small local cache, backed by encrypted cloud storage.

A disk of, say, 500 GB appears in `/mnt/dyskova` on Linux, or as a folder in Explorer on
Windows, but takes only as much
local space as you allow, for example 15 GB. Every file is visible. Missing parts are
downloaded when a program reads them, changes are uploaded in the background, and files in
the cache work without a connection.

```
programs ─ FUSE / Explorer folder ─ client ══ QUIC or TCP, TLS 1.3 ══ server ─ chunker ─ compress ─ crypt ─ storage
```

- **Server** (Linux, x86_64 and ARM64): metadata, encryption, storage providers, web panel.
- **Client** (Linux and Windows): background program and the command `dyskova`; on Windows
  also an icon in the taskbar.
- **Storage:** local folders, S3, WebDAV, FTP with TLS, Google Drive.
- **Proxmox:** the server can act as a Proxmox Backup Server.
- **Upload links:** a computer without Dyskova sends files with a browser, `curl` or `tar`; see
  [Send files without installing anything](#send-files-without-installing-anything).
- **No public address needed:** everything also works through a
  [Cloudflare Tunnel](#without-a-public-address-cloudflare-tunnel).

[PROGRESS.md](PROGRESS.md) lists what was tested and what was not.
[DECISIONS.md](DECISIONS.md) explains why things work the way they do.

## Add the APT repository

For the server and for Linux clients: Debian 12 or newer, or Ubuntu 22.04 or newer.

```sh
curl -fsSL https://hdmain.github.io/dyskova/dyskova.gpg | sudo tee /usr/share/keyrings/dyskova.gpg >/dev/null
echo "deb [signed-by=/usr/share/keyrings/dyskova.gpg] https://hdmain.github.io/dyskova stable main" | sudo tee /etc/apt/sources.list.d/dyskova.list
sudo apt update
```

New versions then arrive with `sudo apt update && sudo apt upgrade`. The packages are also
attached to the [releases](https://github.com/hdmain/dyskova/releases) and can be installed with
`sudo apt install ./FILE.deb`.

## Install the server

```sh
sudo apt install dyskova-server
sudo -u dyskova dyskova-server setup-code
```

Or with Docker and the image from the releases:

```sh
docker load -i dyskova-server_0.7.0_amd64.docker.tar
docker compose -f packaging/compose.yaml up -d
docker exec dyskova-server dyskova-server setup-code
```

Then open `https://SERVER:8443`. The browser warns about the certificate, because the server
made it itself; see [Configuration](#configuration) for using your own. Enter the setup code
and follow the steps:

1. Create the first administrator.
2. Choose an encryption password. It must differ from the sign-in password.
3. Write down the **recovery key**. It is shown once. If you lose both the encryption
   password and the recovery key, encrypted data cannot be read by anybody.

Next, add a storage, a *crypt* storage on top of it, and a virtual disk on the crypt
storage. Disks whose data would reach a provider without encryption are refused.

Open these ports in the firewall: 7443 UDP and TCP for clients, 8443 TCP for the panel, and
8007 TCP if [Proxmox](#backups-of-proxmox) stores its backups here. Without a public address you
need none of them; see [Cloudflare Tunnel](#without-a-public-address-cloudflare-tunnel).

### Storage folders on the server

The service may write only to `/var/lib/dyskova`. To use a folder elsewhere:

```sh
sudo install -d -o dyskova -g dyskova -m 700 /srv/dyskova
sudo systemctl edit dyskova-server      # add the two lines below
#   [Service]
#   ReadWritePaths=/srv/dyskova
sudo systemctl restart dyskova-server
```

### FTP

Use `ftps://HOST`, or `ftps://HOST:990` if the server encrypts from the start. The server
needs a certificate that this machine trusts; add one of your own with
`update-ca-certificates`. Plain FTP to another machine is refused, because it would send
your password readable. Dyskova uses at most
four connections at once. If your provider allows fewer, change *Connections at the same time*
in the settings of the storage, or `"connections": 2` in its JSON description. Every transfer
opens a second connection for its data.

### Upload cache, and providers that do not answer

Uploads first go to a cache on the disk of the server, `spool` in `data_dir`, and from there to
the provider in the background. A device is finished as soon as its data is in this cache. So a
slow provider does not hold it up, but until the data is sent, **the disk of the server has the
only copy**. The page *Storage* shows how much waits. The cache takes up to 10 GB and leaves 1 GB
of the disk free. When it is full, uploads go at the speed of the provider. Change the size on
the page *Settings*, or with `dyskova-server settings upload_cache=BYTES`; 0 turns it off.

When a provider stops answering, Dyskova leaves it alone for 5 seconds, then longer each time,
up to 5 minutes. One request then tries whether it works again, and everything continues by
itself. The page *Storage* shows the reason and the time of the next attempt, and *Test* tries at
once. `dyskova status` shows it when files of a device have to wait.

### Google Drive

Google Drive needs an OAuth client of your own:

1. In the Google Cloud console, create a project, enable the Google Drive API, and create an
   OAuth client of the type "Desktop app".
2. On a computer with a browser, run `rclone authorize "drive" CLIENT_ID CLIENT_SECRET` and
   sign in. The output contains `refresh_token`.
3. Enter the client ID, client secret and refresh token in the panel.

Google ends refresh tokens of apps in the state "Testing" after seven days, so publish the
app in the console. Google Drive was not tested with a real account.

## Install the client

### Linux

```sh
sudo apt install dyskova-client                      # from the APT repository, see above
sudo install -d -o "$USER" /mnt/dyskova
sudo systemctl enable --now "dyskova-client@$USER"
```

### Windows

Windows 10 (version 1809 or newer) or 11, with the folder on an NTFS drive. Nothing else is
needed.

1. Install `dyskova-client_0.7.0_x64.msi`. The installer is not signed, so Windows shows a
   warning, and it asks for an administrator. Using Dyskova later does not.
2. Dyskova asks for the address of your server and a pairing code; see below for the code.
3. Choose a disk and how much space it may use on this computer.

The disk is now the folder `Dyskova\DISK` in the folder of your account, with an entry at the
side of Explorer. All files are visible. Opening one downloads it, and what you change is
uploaded in the background. The column *Status* in Explorer shows the state of each file:

| Symbol | Meaning |
| --- | --- |
| Cloud | Only on the server; opening it needs a connection |
| Arrows | Is being uploaded, or waits for it |
| Check mark | Also on this computer; may be removed when space is needed |
| Filled check mark | Always kept on this computer |

Right-click a file or folder for *Always keep on this device* and *Free up space*. The icon in
the taskbar shows the progress and problems. Closing it with *Quit* stops the sync until the
next sign-in; files that are only on the server cannot be opened then.

Windows opens a file only after all of it was downloaded, so a large video does not start at
once. Each account of the computer has its own connection and folder.

**Coming from version 0.2 or older:** the drive letter and WinFsp are gone. Upload everything
with `dyskova flush` first. After the update, connect to the server again and add the disk.
Old settings stay in `C:\ProgramData\Dyskova` and can be deleted, as can the old device in the
panel.

### Connect and mount with commands

Create a pairing code in the panel under *Devices*, or with
`sudo -u dyskova dyskova-server pair USER`. A code works once, for 15 minutes.

```sh
dyskova pair SERVER                                  # asks for the code
dyskova disks
dyskova mount add Main /mnt/dyskova --cache 15G      # Windows: dyskova mount add Main --cache 15G
dyskova status
```

| Command | Purpose |
| --- | --- |
| `dyskova pin PATH`, `unpin`, `pins` | Always keep files or folders on this device |
| `dyskova mount cache Main 30G` | Change the cache limit |
| `dyskova trash list Main`, `trash restore Main ID` | Deleted files, kept for 30 days |
| `dyskova flush` | Wait until everything is uploaded |
| `dyskova set upload-limit 5M` | Limit the bandwidth, `0` for no limit |
| `dyskova set transport tcp` | Use TCP instead of QUIC |
| `dyskova set server ADDRESS` | Reach the same server at another address, without pairing again |

If two devices change the same file, both versions are kept. The second one is named like
`report (conflict laptop 2026-01-31 10-15-00).txt`.

If the cache is full of changes that are not uploaded yet, writing gets slower and finally
fails with "no space left on device". Changes that wait for their upload are never removed.

## Send files without installing anything

An upload link takes files from a computer that has no Dyskova: a server that you clean out, a
phone, or somebody else's PC. On the page *Upload links* choose *Create link*, a disk, a folder and
how long the link works. The panel then shows the link and ready commands. On the server itself:

```sh
dyskova-server upload-link DISK --folder Received --hours 24 --address https://ADDRESS:8443
```

**In a browser** open the link, then drop files or folders on the page. Files are sent in pieces
and continue after an interruption, also when the page is opened again and the same file is chosen.

**With a command.** `curl` and `tar` are part of nearly every Linux, of macOS and of Windows 11:

```sh
curl -k --pinnedpubkey "sha256//..." -T backup.sql "https://ADDRESS:8443/up/SECRET/"
tar cf - photos | curl -k --pinnedpubkey "sha256//..." -T - "https://ADDRESS:8443/up/SECRET/"
```

The second one sends a whole folder; the server unpacks it. The panel fills in the value of
`--pinnedpubkey`, so that `curl` accepts this server and no other, although its certificate is not
signed by anybody. It is not needed behind a Cloudflare Tunnel or with your own certificate.

- The link is the key: whoever has it can add files to that folder, but cannot list, read, change or
  delete anything. Normally it closes after the first transfer. Otherwise it works until it expires
  or is deleted, or until the person who made it loses access to the disk.
- Nothing is overwritten. If a different file with the same name exists, the new one is called
  `name (conflict upload DATE)`. An equal file is not stored again, so after an interrupted `tar`
  just run the command again.
- Symbolic links and special files in an archive are left out, and the answer names them. The archive
  must not be compressed.
- A single file sent with `curl` starts from the beginning after an interruption.
- **Through a Cloudflare Tunnel** one command can send at most 100 MB on most plans of Cloudflare. The
  page in the browser has no such limit. Unlike the connection of a device, these transfers have no
  second encryption, so Cloudflare could read them. If Cloudflare Access protects the hostname,
  exclude the paths `/up/`, `/api/up/`, `/send.js`, `/style.css` and `/logo.svg`.
- The `tar` of Windows stops with `tar: (null)` at sparse files, such as some disk images. Then use
  `tar --no-read-sparse -cf ...`, or the browser.
- The server speaks only TLS 1.3, which the `curl` of Windows 10 does not know. Use the browser there.

## Backups of Proxmox

Proxmox VE can store backups of virtual machines and containers on a virtual disk. The server
behaves like a Proxmox Backup Server, so nothing has to be installed on the Proxmox side.
Backups go to the upload cache of the server first and then, encrypted, to the storage of the disk.

1. On the page *Settings*, turn on *Accept backups from Proxmox*. The port is 8007 unless you
   change it. With commands: `dyskova-server settings pbs=true pbs_port=8007`.
2. On the page *Proxmox*, create a token. Its password is shown once.
3. In Proxmox VE open *Datacenter → Storage → Add → Proxmox Backup Server* and enter the values
   that the page *Proxmox* shows: server (`ADDRESS:PORT`), username (`NAME@pbs!TOKEN`), password,
   datastore and fingerprint. Or on the command line:

```sh
pvesm add pbs dyskova --server SERVER --port 8007 --datastore DISK --username 'NAME@pbs!TOKEN' \
    --password SECRET --fingerprint AA:BB:... --content backup
```

- Every virtual disk is a datastore. A token opens the disks of its owner and those shared with
  them. Passwords do not work here, because they would go around the second factor.
- After the first backup only changed blocks are sent. Equal blocks are stored once per disk.
- Backups are not files on the disk, so they do not appear in Explorer or in `/mnt/dyskova`. The
  page *Proxmox* lists them. They use the space of the disk, and devices see a disk that is
  smaller by that much.
- Retention, notes, protection, namespaces and the encryption of Proxmox work. Jobs on the server
  such as verification, synchronisation, tape and garbage collection do not exist. Unused blocks
  go away by themselves, after the time under *Hours before unused data is deleted*.
  `dyskova-server disk check --read DISK` reads and checks all blocks, and Proxmox shows the result.
- A backup needs room in the upload cache, or it runs at the speed of the provider. A provider
  that does not answer holds a backup up for 10 minutes, then the backup fails.

## Without a public address: Cloudflare Tunnel

Devices and Proxmox can also reach the server through its web port (8443), as an HTTPS address.
So a server behind a home router works with a Cloudflare Tunnel (Zero Trust), or any other HTTPS
proxy that passes WebSocket. No port has to be opened.

1. In Cloudflare open *Zero Trust → Networks → Tunnels*, create a tunnel and run the command it
   shows on the server.
2. Add a *public hostname*, for example `disk.example.com`, with the service `HTTPS` and
   `localhost:8443`. Under *Additional application settings → TLS* turn on **No TLS Verify**,
   because the server made its certificate itself.
3. Open `https://disk.example.com` for the panel, and use the same address for devices, in the
   Windows client too:

```sh
dyskova pair https://disk.example.com
dyskova set server https://disk.example.com          # for a device that is already connected
```

**Proxmox** cannot use HTTPS proxies itself, so a small helper from the client package runs on the
Proxmox host. Add the [APT repository](#add-the-apt-repository) there, then:

```sh
apt install dyskova-client
systemctl enable --now dyskova-proxmox@disk.example.com
```

In Proxmox VE enter `127.0.0.1:8007` as the server. Token, datastore and fingerprint stay the ones
from the page *Proxmox*. The service must be turned on in the settings as usual.

- **Cloudflare cannot read the data.** Inside the tunnel there is a second TLS 1.3 connection from
  the device to the server, checked with the certificate the device remembers. Only the web panel
  in a browser is decrypted by Cloudflare, as with every website there.
- **Cloudflare Access:** if the hostname is protected by a policy, create a service token with a
  *Service Auth* policy and pair with
  `dyskova pair https://disk.example.com --access-id ID --access-secret SECRET`. For Proxmox put
  `DYSKOVA_ACCESS_ID=` and `DYSKOVA_ACCESS_SECRET=` into `/etc/default/dyskova-proxmox`.
  The Windows window has no fields for this; use the command there.
- **Speed and limits:** everything passes Cloudflare, so it is slower than a direct connection, and
  Cloudflare may limit accounts that send very much. At home use the direct address if you can.
- **Another computer or container runs `cloudflared`:** add its address to `trusted_proxies` in
  `server.toml`. Otherwise all visitors seem to have the same address, and wrong sign-ins of one
  block the others.
- *Settings → Through the web port (HTTPS)* turns this way off.

## Configuration

`/etc/dyskova/server.toml` holds what the server needs to start. Restart the service after
a change.

| Key | Default | Meaning |
| --- | --- | --- |
| `data_dir` | `/var/lib/dyskova` | Metadata, keys, logs |
| `transfer_listen` | `[::]:7443` | Clients, UDP and TCP |
| `web_listen` | `[::]:8443` | Web panel |
| `server_name` | `Dyskova` | Name shown in the panel |
| `web_cert`, `web_key` | not set | Your own certificate for the panel, PEM files |
| `trusted_proxies` | `["127.0.0.1", "::1"]` | Proxies that may report the address of a visitor (`CF-Connecting-IP`) |

Everything else is on the page *Settings*, or in `dyskova-server settings`: transport and
cipher suites, bandwidth limits, days in the trash, encryption method
(XChaCha20-Poly1305 or AES-256-GCM), upload cache, metadata backups and the service for Proxmox.

Layers go in this order: chunker → compress → crypt → storage. *Union* joins several
storages or mirrors them, *combine* arranges storages as folders, and *alias* points to a
folder of another storage.

The client keeps its settings and cache in `/var/lib/dyskova-client/USER` on Linux and in
`%LOCALAPPDATA%\Dyskova` on Windows, where the log `client.log` is as well.

## Backup and recovery

The files themselves are in your storage. The server also keeps **encrypted copies of its
metadata** (names, folders, users, settings, storage credentials) in the storages of the
disks, by default after changes and at most every 15 minutes. Without the metadata the
stored chunks are useless, so check now and then that copies exist:

```sh
sudo -u dyskova dyskova-server backup                 # make a copy now
sudo -u dyskova dyskova-server backup --list STORAGE  # show the copies
```

Keep these outside the server: the **recovery key** or the encryption password, and the
**access data of the storage provider**.

A copy is only made after all data it mentions has left the upload cache.

### Restore onto a new server

1. Install the server package, but do not set it up in the panel. Stop the service:
   `sudo systemctl stop dyskova-server`.
2. Describe the storage that holds the copies in a file, here `/tmp/storage.json`, readable
   for the user `dyskova`:

   ```json
   {"kind":"s3","endpoint":"https://s3.eu-central-1.amazonaws.com","region":"eu-central-1",
    "bucket":"my-bucket","prefix":"","access_key":"…","secret_key":"…"}
   ```

   ```json
   {"kind":"webdav","endpoint":"https://cloud.example/remote.php/dav/files/me","folder":"dyskova",
    "username":"me","password":"…"}
   ```

   ```json
   {"kind":"ftp","endpoint":"ftps://ftp.example.com","folder":"dyskova","username":"me","password":"…"}
   ```

   ```json
   {"kind":"gdrive","folder":"dyskova","client_id":"…","client_secret":"…","refresh_token":"…"}
   ```

   ```json
   {"kind":"local","path":"/srv/dyskova"}
   ```

3. Restore and check:

   ```sh
   sudo -u dyskova dyskova-server restore --storage /tmp/storage.json --list
   sudo -u dyskova dyskova-server restore --storage /tmp/storage.json   # add --recovery-key to use that
   rm /tmp/storage.json
   sudo systemctl start dyskova-server
   sudo -u dyskova dyskova-server disk check Main --read
   ```

Paired clients reconnect by themselves if the new server has the old address. Changes that
were made after the last copy and are still in the cache of a client are uploaded again.

### Lost access

| Problem | Solution |
| --- | --- |
| Sign-in password | `sudo -u dyskova dyskova-server user password NAME` |
| Phone with the second factor | `sudo -u dyskova dyskova-server user reset-totp NAME` |
| Encryption password | `sudo -u dyskova dyskova-server keys change-password --recovery-key` |

In Docker, use `docker exec -it dyskova-server dyskova-server …` instead of `sudo -u dyskova`.

## Upgrade and remove

`sudo apt update && sudo apt upgrade` installs a new version; on Windows open the newer installer.
Data, settings and caches are kept, and running
services are restarted. The server package goes first.

Removing a package, even with `apt purge`, never deletes `/var/lib/dyskova`,
`/var/lib/dyskova-client` or `%LOCALAPPDATA%\Dyskova`. Run `dyskova flush` before you delete
a client folder yourself, because it can hold changes that are not uploaded yet.

When the Windows client or a disk is removed, files with content stay in the folder as normal
files. Files that are only on the server disappear from the folder, but not from the server.

## Build

Rust 1.95 or newer. The server builds only on Linux.

```sh
scripts/package.sh                                   # .deb files and Docker images into dist/
cargo build --release --locked -p dyskova-client -p dyskova-tray     # on Windows
scripts/package-msi.sh target/release/dyskova.exe    # on Linux or WSL
```

`scripts/package.sh` needs Docker with buildx, and builds for x86_64 and ARM64.

GitHub does the same for every push (`.github/workflows/build.yml`): the packages are attached to
the run. A tag such as `v0.7.0` publishes them as a release and in the APT repository, which
`.github/workflows/apt.yml` builds with `scripts/apt-repo.sh`. It needs the secret `APT_SIGNING_KEY`
and GitHub Pages set to the branch `gh-pages`.

## Test

```sh
scripts/check.sh                                     # format, lints, unit tests
scripts/deploy-test.sh                               # installs on the test server over SSH
scripts/e2e.sh                                       # end-to-end tests there; e2e.sh 02 for one suite
scripts/e2e-web-container.sh                         # browser suite in a container, if Chromium is missing there
tests/packages/deb.sh debian:13                      # install, upgrade, remove, purge in a container
tests/packages/apt.sh debian:13                      # APT repository: install, update, wrong signatures
tests/packages/docker.sh                             # server image
scripts/test-ftp.sh                                  # FTP storage against three real servers in containers
scripts/test-windows.ps1 -Server HOST:PORT -Codes CODE1,CODE2        # on Windows
tests/packages/msi.sh dyskova.exe OLD.msi            # Windows installer, in Wine
scripts/check-msi.ps1 FILE.msi -Programs FOLDER      # the same file, read by Windows itself
```

`DYSKOVA_SSH=root@host` selects the test server (it can stand in `.dyskova-test.env`), and `DYSKOVA_TARGET=local` tests the
machine itself. The scripts use SSH keys and never ask for a password. They can be run
repeatedly and do not touch existing data.

## License

MIT or Apache-2.0, at your choice.
