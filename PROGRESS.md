# Progress

Work happens in five stages, one commit each. To resume, read this file, then
`DECISIONS.md`, and continue with the first stage that is not done.

| Stage | Content | State |
| --- | --- | --- |
| 1 | Server, client, protocol, pairing, FUSE cache, local storage | done, tested in a local Linux distro |
| 2 | crypt, S3, metadata backup and restore | in progress |
| 3 | Web panel | open |
| 4 | union, chunker, compress, combine, alias, WebDAV, Google Drive | open |
| 5 | Windows client, installers | open |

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

## Commands

```sh
scripts/check.sh                                   # fmt, clippy, unit tests
DYSKOVA_TARGET=local scripts/deploy-test.sh        # on the machine itself, as root
DYSKOVA_TARGET=local scripts/e2e.sh                # all suites, or: e2e.sh 02
DYSKOVA_SSH=root@192.168.0.154 scripts/deploy-test.sh
```
