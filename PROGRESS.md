# Progress

Work happens in five stages, one commit each. To resume, read this file, then
`DECISIONS.md`, and continue with the first stage that is not done.

| Stage | Content | State |
| --- | --- | --- |
| 1 | Server, client, protocol, pairing, FUSE cache, local storage | done, tested |
| 2 | crypt, S3, metadata backup and restore | done, tested |
| 3 | Web panel | done, tested |
| 4 | union, chunker, compress, combine, alias, WebDAV, Google Drive | done, tested; Google Drive untested |
| 5 | Windows client, installers | done; the Windows drive was replaced by a folder in 0.3.0 |

## Where tests ran

- **Test server** (Debian 13, x86_64), after all stages were finished:
  `scripts/deploy-test.sh` twice, then all six suites, 178 checks pass. The login was
  refused while the stages were being built. The server also runs other services, so the
  suites ran two at a time, and the browser suite ran in a container. Dyskova stays
  installed there and waits for its setup in the web panel.
- **Windows 11 client against that server** over the local network:
  `scripts/test-windows.ps1` passes over QUIC and over TCP.
- During development: a separate WSL distro named `dyskova-test` (Debian 13, systemd,
  FUSE) on the development PC. The results of the stages below come from there.

## Version 0.7.0: upload links

A computer without Dyskova can send files to a disk with a link from the panel or from
`dyskova-server upload-link`: in a browser, or with `curl` and `tar`.

- `tests/e2e/11_uploads.sh` uses the commands exactly as the server shows them: a file, a folder with
  300 files, hard links and files with holes, a wrong server key, broken transfers, a server killed
  during a transfer, a full disk, and removal of what refused files left behind.
- The browser suite sends files and a folder through the page, runs the command from the panel and
  checks that a used and a deleted link stop working.
- **Windows 11**, PowerShell 5.1, with the `curl` and `tar` of Windows: file, folder, names with Polish
  letters, a wrong server key.
- Found by the tests: an archive that was cut off within a file left a part of that file as if it were
  complete. The size is compared now.

Not tested: macOS, Windows 10, and upload links through a real Cloudflare Tunnel.

## Version 0.6.0: Cloudflare Tunnel and an APT repository

Devices and Proxmox can reach the server through its web port, so also through a Cloudflare Tunnel
or another HTTPS proxy. A WebSocket carries the usual connection with its own TLS. Proxmox uses a
helper from the client package (`dyskova proxmox`, `dyskova-proxmox@HOST.service`). Devices can
change to another address of their server with `dyskova set server`.

- `tests/e2e/10_tunnel.sh` has nginx in the place of Cloudflare: 19 checks, among them a proxy that
  goes away during an upload, a sign-in page in front, and a machine that is backed up and restored.
- **A real Cloudflare Tunnel** (without an account) between the test server and a client in another
  place: 30 MB sent and read back, a machine backed up and restored with the programs of Proxmox,
  and a connection that was quiet for two minutes.
- `tests/packages/apt.sh` runs on Debian 13 and Ubuntu 22.04: a repository made by
  `scripts/apt-repo.sh`, installation over a server that was copied by hand, `apt update` and
  `apt upgrade` to a new version, and refusal of another key and of changed lists.

Not tested:

- A tunnel with a Cloudflare account and its own host name, and a real Cloudflare Access policy
  (nginx played its part).
- The folder in Explorer through a tunnel. The Windows client was only paired through a real one and
  listed the disks.
- The ARM64 packages from the repository.

Found on the way: a disk could not be unmounted when a container held a copy of the mount, a server
package did not restart a server that was copied by hand, and a command that ran at
the very moment of the first start could leave a server with a certificate that did not fit its key.

## Version 0.5.0: backups of Proxmox

The server can behave like a Proxmox Backup Server on a port of its own (`pbs`, `pbs_port`, off by
default). Every virtual disk is a datastore, and backups go through the upload cache, the layers
and the encryption like files. The panel has a page *Proxmox* with tokens, the values to enter in
Proxmox VE and the list of backups.

`tests/e2e/09_proxmox.sh` runs real programs of Proxmox VE in a container (Debian 13, no mocks):

- `proxmox-backup-client` 4.2: backup, incremental backup, restore, encryption by the client, notes,
  protection, namespaces, a full disk, `kill -9` of the server during a backup, a provider that
  does not answer, and a restore onto a new server.
- QEMU of Proxmox VE 11.1: three backups of a machine with a dirty bitmap, then `pbs-restore`.
- The storage plug-in of Proxmox VE (`PBSPlugin.pm`): status, list, configuration, notes,
  protection, retention, deletion.

Not tested:

- **A complete Proxmox VE installation** with its web interface, scheduled jobs and `vzdump`. The
  parts it uses were tested one by one, see above.
- Containers (LXC), live restore, restore of single files from the web interface.
- Machines larger than 1 GB and backups over a slow connection.

Found on the way: suite 06 could fail without a reason, because it searched the log for "423" and
found it in a time.

## Version 0.4.1: folders are not shown as pending, builds on GitHub

Explorer showed folders on Windows as "sync pending" although everything was sent. Windows
clears the mark of a folder when it gets another name or place, which is also what *New folder*
does, and Dyskova set it again only for files. Now folders get it back as soon as the server
knows about the change, and so does the main folder. Existing folders are repaired at the next
start. `scripts/test-windows.ps1` checks after every step that nothing is shown as pending:
71 checks pass.

`.github/workflows/build.yml` checks the code on Linux and Windows and builds all packages for
every push and pull request. A tag `vVERSION` publishes them as a release. The end-to-end suites
do not run there.

## Version 0.4.0: upload cache on the server, pauses for providers

A provider of FTP storage stopped answering after about 330 MB, and Dyskova kept trying.
Whether it was a limit of the provider is likely but not confirmed. Now uploads are kept on
the server first, there are far fewer logins, a provider that does not answer is left alone for
longer and longer, and the number of FTP connections is a setting.

| Command | Result |
| --- | --- |
| `scripts/check.sh` | fmt and clippy clean, 73 tests pass on Linux, 33 on Windows |
| `scripts/test-ftp.sh` | vsftpd, ProFTPD and Pure-FTPd pass |
| `scripts/e2e.sh` | all eight suites pass, 225 checks |
| `scripts/test-windows.ps1` on Windows 11 | 68 checks pass; see the note below |
| Package tests | Debian 13 and Ubuntu 22.04 25 checks each, Docker image 9, MSI in Wine 26; `scripts/check-msi.ps1` passes |

New suite `tests/e2e/08_outage.sh`: blocks the port of a local FTP server during an upload,
checks that attempts become rarer and that `dyskova status` tells the reason, unblocks it, and
compares checksums. The same with the upload cache, `kill -9` of the server and a full cache.

On the test server the new version took 7 GB from a Windows client and sends it on to the FTP
provider at 1.5 to 2 MB/s, so far without an error.

Note: in the first 2 of 7 runs of `test-windows.ps1` one file could not be opened for a moment
at the last step; its content was right. The reason is not known. The test now repeats such a
read for up to two seconds and prints the message.

## Version 0.3.1: the installer works on Windows

The installer of 0.3.0 stopped on Windows with error 2717 and changed nothing. A condition
held two backslashes too many; Wine accepts that, Windows does not. `scripts/check-msi.ps1`
now lets Windows Installer evaluate all conditions and run the steps that end the client,
without installing anything. It fails for 0.3.0 and passes for 0.3.1. Still not tested by
us: a complete installation on Windows, which needs an administrator.

## Version 0.3.0: a folder in Explorer on Windows

Dyskova is now a normal folder on Windows, made with the Cloud Files API of Windows, and has
an icon in the taskbar. The WinFsp drive and the Windows service are gone. Server, protocol,
encryption and storage did not change.

| Command | Result |
| --- | --- |
| `scripts/check.sh` | fmt and clippy clean, 68 tests pass on Linux, 32 on Windows |
| `scripts/test-windows.ps1` on Windows 11 | 68 checks pass |
| The same with `-RandomOnly`, seeds 7, 8, 9 | 2348 random changes on two devices, 39 restarts of the client: both agree, no content lost |
| `tests/packages/msi.sh` in Wine, upgrade from the released 0.2.2 | 27 checks pass; the old service is removed |
| `scripts/e2e.sh` and package tests on Linux | all seven suites pass, 203 checks; packages on Debian 13, Ubuntu 22.04 and Docker pass |

`test-windows.ps1` runs two clients on one computer against a real server and compares
checksums: listing, download on open, upload, edits, renames, deletions, changes while the
client does not run, killing the client during an upload, conflicts, the space limit,
*Always keep on this device*, *Free up space*, a server that cannot be reached, 1500 small
files (17 to 38 s), long paths, removing and adding the folder, and `dyskova forget`, which the
installer runs on removal. The server was still 0.2.2 in these runs, so both versions work
together.

Looked at by hand or with small scripts, not in the test suite: the states, menu entries and
the sidebar entry in Explorer, and the windows of the taskbar program (pairing, a wrong code,
adding a disk, progress, restart after a crash, quitting, and the icon after a restart of
Explorer).

Not tested:

- **Installing the MSI on Windows itself.** It needs an administrator. In Wine, installation,
  upgrade and removal work, but Wine has no Cloud Files.
- **Windows 10**, Windows on ARM, and several accounts on one computer.
- Folders on another drive than `C:`, and folders inside OneDrive.
- Signing out or turning the computer off during an upload (killing the client is tested).

Known limits:

- Windows downloads the whole file before a program can read it. A large video does not
  start at once.
- When the program is removed, only the folder of the account that removes it leaves Explorer.
- After an update from 0.2, the computer has to be paired again.

## Version 0.2.2: listeners after a change of settings

On the test server, `dyskova-server` once stopped after a change of the cipher suites:
"cannot listen on UDP … Address already in use". Closed connections can hold the port for a
moment, so the server now tries again for ten seconds. A port that is busy when the program
starts is still an error at once. A test in `transfer.rs` keeps the port busy on purpose; it
fails without the retries.

Known and not changed: writing in very small pieces (8 KB, like `head -c`) updates the
client's database for every piece, which writes about five times the amount of data.

## Version 0.2.1: deadlock in the Linux client

Found while looking into a package test that did not finish: reading a file could hang
forever while a change to it was announced. The cause was in all earlier versions;
DECISIONS.md explains it. The package test itself was also just slow: the test system is on
a hard disk, where it needs up to six minutes. `tests/e2e/02_sync.sh` now reads with
downloads while another device changes the file: 0.2.0 hung in two of two runs, 0.2.1
passed two of two.

## Version 0.2.0: FTP storage

| Command | Result |
| --- | --- |
| `scripts/check.sh` | fmt and clippy clean, 67 tests pass on Linux, 31 on Windows |
| `scripts/test-ftp.sh` | vsftpd, ProFTPD and Pure-FTPd pass, all with TLS and required session reuse |
| `tests/e2e/07_ftp.sh` | 22 checks pass: encryption, eviction, `kill -9` with an outage, deletion, restore |
| all other suites | pass, 05_web with one more check for the FTP form |

Untested: FTP over IPv6, implicit TLS on port 990, and FTP servers on Windows (only the
format of their listings has a unit test).

`dyskova pair` now finds out whether it can save the result before it uses up the code.
On Windows without administrator rights the code was lost before.

## Stage 1 results

| Command | Result |
| --- | --- |
| `scripts/check.sh` | fmt and clippy clean, 41 tests pass (client 12, common 11, server 18) |
| `tests/e2e/01_cache.sh` | 19 checks pass |
| `tests/e2e/02_sync.sh` | 34 checks pass, also with four copies running at once |

Covered: 500 GiB disk with a 48 MiB cache and about 200 MiB of data, reading the
middle of a large file, checksums before and after eviction, conflicts, `kill -9`,
offline use, trash, pins, used and revoked pairing codes, cipher selection, refusal
of TLS 1.2, bandwidth limits.

## Stage 2 results

| Command | Result |
| --- | --- |
| `scripts/check.sh` | fmt and clippy clean, 50 tests pass (client 12, common 12, server 26) |
| `tests/e2e/03_crypt.sh` | 27 checks pass |
| `tests/e2e/04_restore.sh` | 27 checks pass |

The S3 server is VersityGW in a container. Covered: wrong credentials, wrong password
and recovery key, no plain names or contents at the provider, both encryption methods,
`kill -9` of server and client during an upload, storage outage with a full cache
(ENOSPC, nothing lost), manual unlock, automatic backups, restore onto a clean
installation, devices that bring back changes made after the backup.

Not tested: Amazon S3 itself and other S3 services.

## Stage 3 results

| Command | Result |
| --- | --- |
| `scripts/check.sh` | fmt and clippy clean, 60 tests pass (client 12, common 12, server 36) |
| `tests/e2e/05_web.sh` | 35 checks pass in headless Chromium over HTTPS |

Covered: setup, roles, second factor, sign-in limits, every page with real data, a device
paired with a code from the panel, dashboard numbers compared with the client, dark mode,
a narrow window, no script errors. The suite needs `chromium-driver` and
`python3-selenium`; without them it is skipped and says so.

Not tested: Firefox, Safari and real phones.

## Stage 4 results

| Command | Result |
| --- | --- |
| `scripts/check.sh` | fmt and clippy clean, 65 tests pass (client 12, common 12, server 41) |
| `tests/e2e/05_web.sh` | 37 checks pass, now also sets up every layer in the panel |
| `tests/e2e/06_layers.sh` | 34 checks pass |

The WebDAV server is `rclone serve webdav` in a container. Covered: every layer alone and
on top of crypt, all of them at once, wrong orders, interrupted uploads of split objects,
loss of a mirror, a full union member, `kill -9` during an outage of WebDAV, deletion of
all parts, restore from WebDAV.

Not tested: **Google Drive** (needs an account with an OAuth client; only the refusal of
wrong credentials was seen), Nextcloud and other WebDAV servers.

## Stage 5 results

| Command | Result |
| --- | --- |
| `scripts/check.sh` on Linux | fmt and clippy clean, 65 tests pass (client 12, common 12, server 41) |
| `scripts/check.sh` on Windows | fmt and clippy clean, 31 tests pass (client 19, common 12) |
| `scripts/e2e.sh` | all six suites pass, 178 checks |
| `scripts/test-windows.ps1` | 5 checks pass on Windows 11 against a server in WSL, over TCP |
| `tests/packages/deb.sh` | 25 checks pass on `debian:13` and on `ubuntu:22.04` |
| `tests/packages/docker.sh` | 9 checks pass; `packaging/compose.yaml` starts |
| `tests/packages/msi.sh` | 16 checks pass in Wine 10 |
| ARM64 programs with `qemu-aarch64` | suites 01, 02, 03, 04 and 06 pass |

Covered: install, upgrade, removal, purge and a new installation with the data still there,
the Windows drive functions called without the driver, names and case, access rules, a file
twice as large as the cache uploaded and read back on Windows.

Not tested:

- **Mounting a drive on Windows.** It needs the WinFsp driver, which needs administrator
  rights to install. The functions WinFsp calls are tested, WinFsp calling them is not.
- **The MSI on Windows itself.** Windows Installer unpacks it, but a real installation needs
  administrator rights. Install, upgrade and removal ran in Wine.
- Windows on ARM.
- **ARM64 hardware** and the ARM64 Docker image. The programs in it ran in emulation.

Found and fixed at this stage: after a restore, a client that opened two connections at the
same moment could miss it and compare its files up to 25 seconds late (3 of 30 runs before
the fix, none of 98 after it).

## Commands

```sh
scripts/check.sh                                   # fmt, clippy, unit tests
DYSKOVA_TARGET=local scripts/deploy-test.sh        # on the machine itself, as root
DYSKOVA_TARGET=local scripts/e2e.sh                # all suites, or: e2e.sh 02
DYSKOVA_SSH=root@HOST scripts/deploy-test.sh
E2E_JOBS=2 scripts/e2e.sh 01 02 03 04 06           # two at a time on a busy machine
scripts/e2e-web-container.sh                       # browser suite without installing Chromium
scripts/package.sh                                 # packages and images into dist/
scripts/package-msi.sh dyskova.exe                 # Windows installer
tests/packages/deb.sh ubuntu:22.04                 # also docker.sh and msi.sh
```
