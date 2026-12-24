# Progress

Work happens in five stages, one commit each. To resume, read this file, then
`DECISIONS.md`, and continue with the first stage that is not done.

| Stage | Content | State |
| --- | --- | --- |
| 1 | Server, client, protocol, pairing, FUSE cache, local storage | done, tested |
| 2 | crypt, S3, metadata backup and restore | done, tested |
| 3 | Web panel | done, tested |
| 4 | union, chunker, compress, combine, alias, WebDAV, Google Drive | done, tested; Google Drive untested |
| 5 | Windows client, installers | done; tested except mounting on Windows, see below |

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
