# Progress

Work happens in five stages, one commit each. To resume, read this file, then
`DECISIONS.md`, and continue with the first stage that is not done.

| Stage | Content | State |
| --- | --- | --- |
| 1 | Server, client, protocol, pairing, FUSE cache, local storage | done, tested in a local Linux distro |
| 2 | crypt, S3, metadata backup and restore | done, tested in a local Linux distro |
| 3 | Web panel | done, tested in a local Linux distro |
| 4 | union, chunker, compress, combine, alias, WebDAV, Google Drive | done, tested in a local Linux distro; Google Drive untested |
| 5 | Windows client, installers | in progress |

## Where tests ran

- **Test server `192.168.0.154`: nothing deployed or tested yet.** The login is
  refused: `Permission denied (publickey,password)`. The public key of this PC is
  not installed there. Login is retried at every stage.
- Substitute: a separate WSL distro named `dyskova-test` (Debian 13, systemd, FUSE)
  on the development PC. Results below come from there.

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

## Commands

```sh
scripts/check.sh                                   # fmt, clippy, unit tests
DYSKOVA_TARGET=local scripts/deploy-test.sh        # on the machine itself, as root
DYSKOVA_TARGET=local scripts/e2e.sh                # all suites, or: e2e.sh 02
DYSKOVA_SSH=root@192.168.0.154 scripts/deploy-test.sh
```
