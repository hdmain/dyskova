# Decisions

## General

- **Cryptography library: aws-lc-rs** through rustls. The ring provider is deprecated
  in rustls.
- **Metadata lives in SQLite on the server** (WAL, `synchronous = FULL`). Storage
  providers only hold objects.
- **Chunks are 4 MiB, named by their BLAKE3 hash, separate for each disk.** Identical
  chunks of one disk are stored once. Disks share nothing, so access to one disk
  reveals nothing about another.

## Transfer

- **One port (7443) for QUIC (UDP) and TCP.** Clients choose; the server can switch
  either off. Both use TLS 1.3 only.
- **The certificate is self-signed and pinned.** The pairing code contains a one-time
  secret and the first 16 bytes of the certificate fingerprint. It is valid for 15
  minutes and works once.
- **AES-128-GCM in QUIC.** QUIC protects its first packets with AES-128-GCM and keys
  derived from public values (RFC 9001), so rustls insists on having the suite. If it
  is disabled, the server refuses every handshake that would select it, and a client
  that must not use it says so with its ALPN name.
- **An upload is confirmed only after the storage has made it durable.**
- **Every change has a number per device.** Repeating it after a lost connection has no
  second effect.

- **A restarted server can end old QUIC connections.** The keys for stateless resets and
  connection ids are derived from the TLS key, so clients reconnect at once instead of
  waiting for a timeout.

## Encryption

- **The encryption password is separate from the login passwords.** It protects the
  random master key with Argon2id (128 MiB, 4 passes). A second copy of the master key is
  wrapped with the recovery key (256 random bits).
- **Every object has its own key.** Key and nonce are derived with HKDF-SHA256 from the
  master key and 32 fresh random bytes, so no key and nonce pair occurs twice. The object
  name is authenticated, so a provider cannot swap objects unnoticed.
- **Names are encrypted with AES-256-SIV**, one path level at a time and bound to the
  folder. This is deterministic, otherwise objects could not be found again.
- **External providers need a crypt layer.** The server refuses a disk whose data would
  reach S3 without one. Local storage may be used with or without it.
- **Credentials of providers are encrypted in the database.**
- **`http://` is accepted only for addresses on the server itself**, for example a
  storage container on the same machine.
- **Automatic unlock is the default.** The plain master key is then in `unlock.key`,
  readable only by the service user, so the server starts without a person. The
  alternative asks for the password after every start.

## Layers

- **The order chunker, compress, crypt, storage is enforced** whenever a storage is saved.
  Union, combine and alias only arrange storages and may stand anywhere.
- **Keys contain the hash of the data**, so the same key always means the same data. Union
  and chunker rely on this: no copy can be out of date.
- **Chunker:** parts are written before the main object, which holds their number and a
  hash. An object with missing parts counts as absent and is uploaded again. Parts have
  64 KiB to 4 MiB, because no object is larger than a 4 MiB chunk.
- **Compress** uses Zstandard and keeps the original when that is not larger.
- **Union:** `mfs` (most free space, the default), `ff` (first with room) and `all`
  (mirror). A mirror confirms an upload only when every copy exists, so uploads wait while
  one member is offline. Reading works as long as one copy can be reached.
- **Combine** puts storages into folders. A disk uses one folder through an alias.
- **An external storage anywhere below a disk needs encryption above it.** This is checked
  for the whole tree, so an alias to a local folder next to an external one is refused too.
- **WebDAV and Google Drive folders are created one at a time.** Parallel creation fails
  with WebDAV and would make duplicate folders in Google Drive.
- **FTP needs TLS**, like every other provider: plain `ftp://` would send the password
  readable, so it is only accepted for the server's own machine. `ftps://host` upgrades the
  connection on port 21, and port 990 is encrypted from the start.
- **FTP does not use OpenDAL.** Its FTP service takes every refused read for a missing
  file, opens up to 64 connections, leaves interrupted uploads behind and cannot replace
  files on some servers. Ours is built on `suppaftp`, the library OpenDAL uses too. Uploads
  get their final name only when they are complete, at most four connections are open, and
  a missing file is confirmed with a listing. FTP cannot confirm that data is on the disk
  of the server, only that it arrived.
- **Google Drive uses an OAuth client of the user.** Dyskova ships no shared client.

## Backup and restore

- **Backups go to every provider that holds data of a disk**, by default every 15 minutes
  if something changed. The newest 10 and one per day for a week are kept.
- **A backup contains** the database and the TLS certificate with its key, so devices
  keep working after a restore without pairing again.
- **Unused chunks are deleted only after a newer backup exists**, so the newest backup
  never refers to missing data. Older copies may.
- **After a restore the server gets a new epoch.** Devices compare all their files and
  send changes again that the backup did not have. A file that was deleted after the
  backup comes back, which is safer than losing one.

## Client cache

- **No thread of the runtime waits for the kernel.** Announcing a change makes the kernel
  wait for reads of the file that are under way. If such a read needed a download and the
  waiting thread had the next step of the connection in its queue, both waited forever.
- **Slot states:** private (being written), sealed (waiting for upload), clean
  (confirmed by the server). Only clean, unpinned slots are evicted.
- **Eviction** ranks slots by a mix of recency and frequency with a half-life of six
  hours, so one large sequential read does not push out files in regular use.
- **A cache full of pending data** first slows writes down. After `write_stall_secs`
  (30 by default) the write fails with ENOSPC.
- **Smallest cache:** 32 MiB. Pins may use up to 90 % of the cache.
- **Conflicts:** the file from the other device keeps its name; the local version
  becomes a copy named after this device.

## Web panel

- **Plain JavaScript, embedded in the server.** No build step, no external files. Text
  is written through DOM nodes only, and the content security policy forbids inline code.
- **First setup needs a code from the server's command line**, so nobody on the network
  can claim a new server. There is no default password.
- **The encryption password must differ from the sign-in password**, and setup ends only
  after the recovery key was typed in.
- **Sessions live in memory:** one hour without use, twelve hours at most. A restart of
  the server signs everybody out. Role and state are read for every request, so taking
  rights away works at once.
- **Sign-in limits within five minutes:** 5 failures per address and name, 20 per
  address, 60 per name. A right password without the code counts as an attempt too.
- **The secret of the second factor is stored readable in the database**, which only the
  service user can read. An administrator must be able to sign in while the encryption
  key is locked. Backups of the database are encrypted.
- **A code of the second factor works once.**
- **Deleting a disk** removes its metadata at once and its data in the background.

## Windows client

- **Binding `winfsp_wrs` (MIT)** instead of `winfsp` (LGPL), so the client can keep its
  license. `vendor/winfsp_wrs_sys` is a changed copy that links WinFsp by the name of its
  DLL. The client builds without WinFsp and starts without it; only mounting needs it.
- **The service runs as LocalSystem**, so drives are visible in every session. Its data
  folder is readable only for the system and administrators, because it holds the access
  token. That is why commands need a terminal opened as administrator.
- **The person who adds a disk owns it.** Others get access with `--allow-other`.
- **Upper and lower case do not matter**, but are kept. If a folder made on Linux holds two
  names that differ only in case, the exact spelling wins.
- **Characters Windows forbids** (`:`, `?`, a dot at the end and others) are shown as
  characters of a private Unicode range, the same way WSL does it.
- **Symbolic links** appear as small read-only files with the target as their content.
- **Read-only** on Windows means that the owner has no write permission on Linux.

## Packages

- **Programs are built on Ubuntu 22.04** (glibc 2.35), so they run there, on Debian 12 and
  on anything newer.
- **ARM64 is cross-compiled.** The final Docker stage runs no commands, so no emulation is
  needed to build the image.
- **The image has no shell** and runs as user 10001 with a read-only root.
- **Removing a package never deletes data**, not even `apt purge`. A client cache can hold
  the only copy of a change.
- **The client package brings a service per user** (`dyskova-client@USER`), because FUSE
  mounts belong to a user. The service starts the program as that user, not as root.
- **The MSI is built with wixl**, which runs on Linux and in CI. The `.wxs` file is in the
  format of WiX 3.
- **A disk that cannot be mounted is shown in `dyskova status`** with the reason and tried
  again every 30 seconds.

## Tests

- **No password login.** The scripts use SSH keys only and never ask for a password.
- **Substitute for the test server:** see `PROGRESS.md`.
