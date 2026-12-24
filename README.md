# Dyskova

A virtual disk with a small local cache, backed by encrypted cloud storage.

A disk of, say, 500 GB appears in `/mnt/dyskova` or as drive `X:`, but takes only as much
local space as you allow, for example 15 GB. Every file is visible. Missing parts are
downloaded when a program reads them, changes are uploaded in the background, and files in
the cache work without a connection.

```
programs ─ FUSE / WinFsp ─ client with cache ══ QUIC or TCP, TLS 1.3 ══ server ─ chunker ─ compress ─ crypt ─ storage
```

- **Server** (Linux, x86_64 and ARM64): metadata, encryption, storage providers, web panel.
- **Client** (Linux and Windows): background service and the command `dyskova`.
- **Storage:** local folders, S3, WebDAV, FTP with TLS, Google Drive.

[PROGRESS.md](PROGRESS.md) lists what was tested and what was not.
[DECISIONS.md](DECISIONS.md) explains why things work the way they do.

## Install the server

Debian 12 or newer, or Ubuntu 22.04 or newer. Build the packages first
([below](#build)), then:

```sh
sudo apt install ./dyskova-server_0.2.2_amd64.deb     # or _arm64.deb
sudo -u dyskova dyskova-server setup-code
```

Or with Docker:

```sh
docker load -i dyskova-server_0.2.2_amd64.docker.tar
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

Open these ports in the firewall: 7443 UDP and TCP for clients, 8443 TCP for the panel.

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
your password readable. Dyskova uses at most four connections at once.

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
sudo apt install ./dyskova-client_0.2.2_amd64.deb
sudo install -d -o "$USER" /mnt/dyskova
sudo systemctl enable --now "dyskova-client@$USER"
```

### Windows

1. Install [WinFsp](https://winfsp.dev). Dyskova uses its driver to show the drive.
2. Install `dyskova-client_0.2.2_x64.msi`. It adds the service *Dyskova*. The installer is
   not signed, so Windows shows a warning.
3. Use the commands below in a terminal opened **as administrator**.

Mounting a drive on Windows was not tested, because it needs the driver; see
[PROGRESS.md](PROGRESS.md).

### Connect and mount

Create a pairing code in the panel under *Devices*, or with
`sudo -u dyskova dyskova-server pair USER`. A code works once, for 15 minutes.

```sh
dyskova pair SERVER                                  # asks for the code
dyskova disks
dyskova mount add Main /mnt/dyskova --cache 15G      # Windows: dyskova mount add Main X: --cache 15G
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

If two devices change the same file, both versions are kept. The second one is named like
`report (conflict laptop 2026-01-31 10-15-00).txt`.

If the cache is full of changes that are not uploaded yet, writing gets slower and finally
fails with "no space left on device". Changes that wait for their upload are never removed.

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

Everything else is on the page *Settings*, or in `dyskova-server settings`: transport and
cipher suites, bandwidth limits, days in the trash, encryption method
(XChaCha20-Poly1305 or AES-256-GCM) and metadata backups.

Layers go in this order: chunker → compress → crypt → storage. *Union* joins several
storages or mirrors them, *combine* arranges storages as folders, and *alias* points to a
folder of another storage.

The client keeps its settings and cache in `/var/lib/dyskova-client/USER` on Linux and in
`C:\ProgramData\Dyskova` on Windows.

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

Install the newer package over the old one. Data, settings and caches are kept, and running
services are restarted. The server package goes first.

Removing a package, even with `apt purge`, never deletes `/var/lib/dyskova`,
`/var/lib/dyskova-client` or `C:\ProgramData\Dyskova`. Run `dyskova flush` before you delete
a client folder yourself, because it can hold changes that are not uploaded yet.

## Build

Rust 1.95 or newer. The server builds only on Linux.

```sh
scripts/package.sh                                   # .deb files and Docker images into dist/
cargo build --release --locked -p dyskova-client     # on Windows; WinFsp is not needed for this
scripts/package-msi.sh target/release/dyskova.exe    # on Linux or WSL
```

`scripts/package.sh` needs Docker with buildx, and builds for x86_64 and ARM64.

## Test

```sh
scripts/check.sh                                     # format, lints, unit tests
scripts/deploy-test.sh                               # installs on the test server over SSH
scripts/e2e.sh                                       # end-to-end tests there; e2e.sh 02 for one suite
scripts/e2e-web-container.sh                         # browser suite in a container, if Chromium is missing there
tests/packages/deb.sh debian:13                      # install, upgrade, remove, purge in a container
tests/packages/docker.sh                             # server image
scripts/test-ftp.sh                                  # FTP storage against three real servers in containers
scripts/test-windows.ps1 -Server HOST:PORT -Code CODE
```

`DYSKOVA_SSH=root@host` selects the test server (it can stand in `.dyskova-test.env`), and `DYSKOVA_TARGET=local` tests the
machine itself. The scripts use SSH keys and never ask for a password. They can be run
repeatedly and do not touch existing data.

## License

MIT or Apache-2.0, at your choice. `vendor/winfsp_wrs_sys` is a changed copy of an MIT
licensed crate. WinFsp itself is a separate program with its own license.
