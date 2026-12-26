//! Engine tests without a server: everything here must work offline.

use crate::config::ServerConfig;
use crate::engine::Engine;
use crate::error::FsError;
use crate::remote::Remote;
use crate::store::{Loc, OpKind, ROOT_INO};
use dyskova_common::CHUNK_SIZE;
use dyskova_common::ids::Id;
use dyskova_common::proto::Kind;
use dyskova_common::tls::CipherSuite;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub fn engine(dir: &Path) -> Arc<Engine> {
    let server = ServerConfig {
        address: "127.0.0.1:9".into(),
        fingerprint: [0; 32],
        device: Id::ROOT,
        token: [0; 32],
        device_name: "test".into(),
        transport: Default::default(),
        cipher_suites: CipherSuite::ALL.to_vec(),
        access: None,
    };
    let remote = Arc::new(Remote::new(server, 0, 0));
    let stall = Duration::from_millis(200);
    Engine::open(Id::ROOT, dir, 32 << 20, stall, remote, CancellationToken::new()).unwrap()
}

async fn put(e: &Arc<Engine>, name: &str, offset: u64, data: &[u8]) -> Result<i64, FsError> {
    let ino = match e.lookup(ROOT_INO, name) {
        Ok(n) => n.ino,
        Err(_) => e.create(ROOT_INO, name, Kind::File, 0o644, None)?.ino,
    };
    let fh = e.open_file(ino)?;
    let result = e.write(fh, offset, data).await;
    e.release(fh)?;
    result.map(|()| ino)
}

async fn get(e: &Arc<Engine>, name: &str) -> Vec<u8> {
    let node = e.lookup(ROOT_INO, name).unwrap();
    let fh = e.open_file(node.ino).unwrap();
    let data = e.read(fh, 0, node.size as usize + 100).await.unwrap();
    e.release(fh).unwrap();
    data
}

fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len).map(|i| (i as u32).wrapping_mul(2_654_435_761).to_le_bytes()[3] ^ seed).collect()
}

fn queue(e: &Engine) -> Vec<OpKind> {
    e.store.lock().first_ops(100).unwrap().iter().map(|o| o.kind).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn writes_across_chunks_and_holes_survive_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path());
    let at = CHUNK_SIZE - 1000;
    let data = pattern(5000, 1);
    put(&e, "f", at as u64, &data).await.unwrap();
    put(&e, "f", 10, b"hello").await.unwrap();
    put(&e, "f", (2 * CHUNK_SIZE + 7) as u64, b"tail").await.unwrap();
    let mut want = vec![0u8; 2 * CHUNK_SIZE + 11];
    want[at..at + 5000].copy_from_slice(&data);
    want[10..15].copy_from_slice(b"hello");
    want[2 * CHUNK_SIZE + 7..].copy_from_slice(b"tail");
    assert!(get(&e, "f").await == want);
    drop(e);
    let e = engine(dir.path());
    assert!(get(&e, "f").await == want);
    assert_eq!(queue(&e), [OpKind::Create, OpKind::Content]);
}

#[tokio::test(flavor = "multi_thread")]
async fn truncated_bytes_read_as_zeros_after_growing() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path());
    let ino = put(&e, "f", 0, &pattern(CHUNK_SIZE + 500, 2)).await.unwrap();
    e.truncate(ino, 100).await.unwrap();
    e.truncate(ino, CHUNK_SIZE as u64 + 9).await.unwrap();
    let mut want = pattern(100, 2);
    want.resize(CHUNK_SIZE + 9, 0);
    assert!(get(&e, "f").await == want);
    assert_eq!(e.space().used, CHUNK_SIZE as u64 + 9);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cache_full_of_pending_data_returns_no_space_and_keeps_data() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path());
    let mut stored = Vec::new();
    let error = loop {
        let name = format!("f{}", stored.len());
        let data = pattern(CHUNK_SIZE, stored.len() as u8);
        match put(&e, &name, 0, &data).await {
            Ok(_) => stored.push((name, data)),
            Err(error) => break error,
        }
    };
    assert!(matches!(error, FsError::NoSpace));
    assert!(stored.len() >= 6, "{}", stored.len());
    assert!(e.store.lock().used <= 32 << 20);
    for (name, data) in stored {
        assert!(get(&e, &name).await == data, "{name}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn files_deleted_before_the_upload_leave_no_trace() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path());
    put(&e, "tmp", 0, b"x").await.unwrap();
    e.remove(ROOT_INO, "tmp", false).unwrap();
    assert!(queue(&e).is_empty());
    assert_eq!(e.store.lock().used, 0);
    assert_eq!(e.space().used, 0);

    // An open file stays readable until it is closed.
    let ino = put(&e, "open", 0, b"still here").await.unwrap();
    let fh = e.open_file(ino).unwrap();
    e.remove(ROOT_INO, "open", false).unwrap();
    assert_eq!(e.read(fh, 0, 100).await.unwrap(), b"still here");
    e.release(fh).unwrap();
    assert!(e.getattr(ino).is_err());
    assert_eq!(e.store.lock().used, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn saving_through_a_temporary_file_replaces_the_original() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path());
    put(&e, "doc", 0, b"old").await.unwrap();
    // Pretend that the server knows the first version.
    e.store.lock().started_op = 100;
    put(&e, "doc.tmp", 0, b"new").await.unwrap();
    e.rename(ROOT_INO, "doc.tmp", ROOT_INO, "doc", false).unwrap();
    assert_eq!(get(&e, "doc").await, b"new");
    assert!(matches!(e.lookup(ROOT_INO, "doc.tmp"), Err(FsError::NotFound)));
    let ops = e.store.lock().first_ops(100).unwrap();
    assert!(ops.last().is_some_and(|o| o.kind == OpKind::Rename && o.other.is_some()));
}

#[tokio::test(flavor = "multi_thread")]
async fn folder_rules_are_enforced() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path());
    let a = e.create(ROOT_INO, "a", Kind::Dir, 0o755, None).unwrap().ino;
    let b = e.create(a, "b", Kind::Dir, 0o755, None).unwrap().ino;
    let is = |r: Result<(), FsError>, want: &str| assert_eq!(format!("{:?}", r.unwrap_err()), want);
    is(e.remove(ROOT_INO, "a", true), "NotEmpty");
    is(e.remove(ROOT_INO, "a", false), "IsDir");
    is(e.rename(ROOT_INO, "a", b, "a", false), "Invalid");
    is(e.create(ROOT_INO, "a", Kind::File, 0, None).map(drop), "Exists");
    is(e.create(ROOT_INO, "x/y", Kind::File, 0, None).map(drop), "Invalid");
    is(e.create(ROOT_INO, &"x".repeat(300), Kind::File, 0, None).map(drop), "NameTooLong");
    e.rename(a, "b", ROOT_INO, "c", false).unwrap();
    e.remove(ROOT_INO, "a", true).unwrap();
    assert_eq!(e.readdir(ROOT_INO).unwrap().1.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn data_missing_offline_is_an_error_not_wrong_data() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path());
    let ino = put(&e, "f", 0, b"data").await.unwrap();
    let hash = dyskova_common::ids::ChunkHash::of(b"gone");
    e.store.lock().set_manifest(ino, &vec![Some(hash)]).unwrap();
    assert_eq!(e.store.lock().locate(ino, 0).unwrap(), Loc::Remote(hash));
    let fh = e.open_file(ino).unwrap();
    assert!(matches!(e.read(fh, 0, 4).await, Err(FsError::Offline(_))));
    // Replacing a part needs the old data, so it must fail as well.
    assert!(matches!(e.write(fh, 1, b"x").await, Err(FsError::Offline(_))));
}
