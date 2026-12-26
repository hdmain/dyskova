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

- **FTP prefers TLS 1.2.** Servers want data connections to resume the TLS session of the
  login. A TLS 1.3 session is used up after one or two uploads, so there was a new login for
  every one or two chunks, and providers limit those. A TLS 1.2 session can be resumed any
  number of times: 15 chunks now need 3 logins, one per connection. TLS 1.3 is used when the
  server refuses 1.2. The rule "TLS 1.3 only" is about transfers between devices and server.
- **A provider that does not answer pauses as a whole**, not every chunk for itself: 5 seconds,
  doubled up to 5 minutes, a little random. A single request then tries first. A refused login
  pauses at once, because more attempts could lock the account. Refused commands do not pause,
  since the server does answer. This applies to FTP, S3, WebDAV and Google Drive. It is kept
  per storage, so two storages on the same host pause separately.
- **The reason travels in existing error messages**, so older clients work with it.
- **The retry layer of OpenDAL is not used.** It marks every error as repeated without
  success, even "not found", so an outage could not be told apart.

## Upload cache

- **An upload counts as confirmed when it is safely on the disk of the server** (written and
  synced), not at the provider. The user asked for this. The price: if that disk dies first, the
  data is lost although the device may have removed it from its own cache. `upload_cache=0`
  gives the old behaviour.
- **It lies below all layers**, directly above each provider, so it only holds encrypted
  objects, and every part of a mirror has its own.
- **It is on by default** with 10 GB, and the server always keeps 1 GB of the disk free. When it
  is full, uploads go directly to the provider, so nothing is refused because of the cache.
- **At most half of the FTP connections send from it**, so reading does not wait for them.
- **Metadata backups bypass it** and first send everything that waits. Otherwise a restore could
  find files whose data never left the old server.

## Proxmox

- **The protocol of Proxmox Backup Server instead of a plug-in.** Proxmox VE then needs nothing
  new, and backups are incremental. The protocol was taken from its manual and checked against
  the behaviour of its programs. No code of Proxmox is used, because it has another licence.
- **Blocks of backups are objects of the disk, not files on it.** A machine of 1 TB has 250 000
  blocks. As files they would slow down every device that syncs the disk. As objects below
  `data/DISK/pbs` they use the same cache, layers and encryption, and go away with the disk.
- **API tokens only.** A sign-in with the password of the panel would go around the second factor.
- **Anyone with access to a disk may continue its backups.** Proxmox Backup Server binds a group
  to one token. Here a new token would make all following backups fail.
- **The list of blocks of a backup is stored as differences of numbers**, packed with zstd. A disk
  of 1 TB takes about 1 KB instead of 8 MB when its blocks were stored in order, which matters
  because every metadata backup copies the database.
- **A backup exists only once it is finished.** Until then it is in memory, so an interrupted one
  leaves nothing behind but blocks that the next cleaning removes.
- **The service has its own port and speaks only HTTP/1.1 there**, because clients switch to
  HTTP/2 inside the connection. A port that is in use does not stop the server, the panel shows it.
- **No tasks.** Proxmox VE does not need them. Programs that ask for a task get "not offered".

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

- **A folder with the Cloud Files API of Windows instead of a drive.** It needs no driver, and
  Explorer shows the state of every file. The WinFsp drive was removed: two ways to do the
  same would both need tests, and the drive was never tested with its driver.
- **The content is only in the files of the folder**, not also in the chunk cache. Uploads
  read the file, and downloads write into it. The engine keeps the file tree, the queue of
  changes and the conflict rules, as on Linux.
- **Three states are compared:** the folder, the file tree, and `folder.db`, the state in which
  both agreed last. A difference to the folder came from the user, a difference to the tree
  from another device. This also finds what changed while Dyskova did not run. Events only
  say where to look first.
- **Before a file is replaced, removed or freed, it is opened in a way that keeps writers out**
  and compared with the last state. A change always wins over a deletion.
- **Windows' own mark "in sync" is not trusted alone.** It stays set after some changes, and
  Windows refuses to check its change number (USN) while setting it. The client compares the
  number itself while it holds the file open.
- **Confirming an upload also sets the new size.** Windows keeps the size on the server apart
  from the size of the file. Without this, a file that had grown came back with zeros at its
  end after it was freed. Downloads are refused if size and version do not match.
- **New content appears for others only when all of it is on the server.** A file is created
  together with its content, and a killed upload leaves the old version.
- **Whole files are downloaded.** Windows documents partial downloads
  (`CF_HYDRATION_POLICY_PARTIAL`) as not supported, and tests confirmed it: with every
  setting it asked for the whole file before the first read returned.
- **Windows must not free space on its own** (no "auto dehydration"). The client keeps the
  limit itself and frees the longest unused files, but never one that is pinned, open or not
  uploaded.
- **The client runs as a normal program of the signed-in user**, not as a service, because
  cloud folders belong to an account. Nothing needs an administrator after the installation.
- **The taskbar program is separate and small.** It starts the client, starts it again after a
  crash, and uses the same commands as a terminal. The client stops when it ends.
- **`native-windows-gui` (MIT)** draws the icon and the windows with the controls of Windows.
- **A folder that disappears is not a deletion of its files.** It is created again. Neither is
  a folder that was removed from Dyskova: what was known about it is forgotten first.
- **Files of programs are not synced:** `desktop.ini`, `Thumbs.db`, and names that begin with
  `~$` or `.~lock.`.
- **Folders are marked as synced by the client**, once no change of them waits for the server.
  Windows clears the mark whenever a folder is renamed or moved.
- **Folders are registered one after the other.** On a Windows that never had a cloud folder,
  some of several registrations at the same time are lost. Measured on fresh GitHub machines:
  3 of 3 failed, with the lock 0 of 3.
- **Characters Windows forbids** (`:`, `?`, a dot at the end and others) are shown as
  characters of a private Unicode range, the same way WSL does it. Device names like `CON` get
  a `_` in front. Names that differ only in upper and lower case get a number.
- **Symbolic links** made on Linux are not shown, because Windows allows creating links only
  to administrators.

## Through HTTPS proxies

- **A WebSocket carries the usual connection.** Cloudflare Tunnel passes only HTTP and WebSocket for
  a public hostname, not QUIC and not the protocol switch of Proxmox. `/tunnel/transfer` and
  `/tunnel/proxmox` on the web port therefore carry the bytes of the normal connections.
- **The connection inside keeps its own TLS 1.3 and the pinned certificate.** The proxy sees
  neither data nor tokens. The certificate outside must be trusted by the system, or be the one
  of the server itself.
- **A ping every 25 seconds**, because Cloudflare ends quiet connections after about 100 seconds.
- **`CF-Connecting-IP` counts only from `trusted_proxies`.** From others it could be used to get
  around the limits for wrong sign-ins.
- **Proxmox gets a helper on its own host.** Its programs only speak to a host and a port, and check
  the fingerprint of the server through the helper.
- **Another address of the same server does not need a remount**, so open files stay open.

## Upload links

- **HTTP and not scp.** An SSH server inside Dyskova would be a second way to sign in on another port,
  and would not pass a Cloudflare Tunnel. `curl`, `tar` and a browser are already there on the
  systems that have `scp`.
- **The secret is part of the address**, so that the link alone is enough. It has 160 random bits, only
  its hash is stored, and it can only add files.
- **A folder is a `tar` stream** that the server unpacks. That is one command and one request, keeps
  times and rights, and works from Windows as well. An archive without its end marker is refused,
  because it was cut off.
- **The page sends pieces of 16 MiB.** Cloudflare refuses requests above 100 MB, and an interruption
  costs only one piece. Chunks of unfinished files are kept for two days.
- **`curl` checks the public key of the server** (`--pinnedpubkey`), because `-k` alone would accept
  anybody.
- **Links are removed when a metadata backup is restored**, or a used one would work again.

## Packages

- **The APT repository is signed** with a key made only for it and read from a secret of GitHub.
  Only the last three releases are kept, and the branch `gh-pages` always has one commit, so that it
  does not grow.
- **The mount is ended by force after 3 seconds** if something else holds it. A container that got a
  folder above the mount keeps a copy of it, and `umount` then never finished.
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
  format of WiX 3. `scripts/package-msi.sh` adds the steps that wixl does not support: end the
  client before an update, take the folder out of Explorer on removal, start it at the end.
- **A disk that cannot be mounted is shown in `dyskova status`** with the reason and tried
  again every 30 seconds.

## Tests

- **No password login.** The scripts use SSH keys only and never ask for a password.
- **Substitute for the test server:** see `PROGRESS.md`.
