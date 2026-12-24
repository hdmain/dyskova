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

## Client cache

- **Slot states:** private (being written), sealed (waiting for upload), clean
  (confirmed by the server). Only clean, unpinned slots are evicted.
- **Eviction** ranks slots by a mix of recency and frequency with a half-life of six
  hours, so one large sequential read does not push out files in regular use.
- **A cache full of pending data** first slows writes down. After `write_stall_secs`
  (30 by default) the write fails with ENOSPC.
- **Smallest cache:** 32 MiB. Pins may use up to 90 % of the cache.
- **Conflicts:** the file from the other device keeps its name; the local version
  becomes a copy named after this device.

## Tests

- **No password login.** The scripts use SSH keys only and never ask for a password.
- **Substitute for the test server:** see `PROGRESS.md`.
