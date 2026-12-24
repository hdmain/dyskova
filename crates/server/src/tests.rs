//! Tests of the metadata rules.

use crate::auth::{self, Role};
use crate::db::Db;
use crate::meta;
use anyhow::Result;
use dyskova_common::ids::{ChunkHash, Id};
use dyskova_common::proto::{Kind, NodeInfo, NumberedOp, Op, OpResult};
use rusqlite::{Connection, params};
use std::sync::Arc;

struct Bench {
    db: Arc<Db>,
    disk: Id,
    a: Id,
    b: Id,
    next: std::cell::Cell<u64>,
}

impl Bench {
    fn new() -> Self {
        let db = Db::in_memory();
        let (disk, a, b) = db
            .tx(|c| {
                let user = auth::create_user(c, "ann", "x", Role::User)?;
                c.execute("INSERT INTO storages VALUES ('s', 'local', '{}', 0)", [])?;
                let disk = meta::create_disk(c, "d", user, "s", 100 << 20)?;
                let device = |name: &str| -> Result<Id> {
                    let id = Id::random();
                    c.execute(
                        "INSERT INTO devices (id, user_id, name, platform, token_hash, created_at)
                         VALUES (?1, ?2, ?3, 'linux', x'00', 0)",
                        params![id.0, user.0, name],
                    )?;
                    Ok(id)
                };
                Ok((disk, device("a")?, device("b")?))
            })
            .unwrap();
        Self { db, disk, a, b, next: 1.into() }
    }

    fn op(&self, device: Id, op: Op) -> OpResult {
        let op_id = self.next.replace(self.next.get() + 1);
        self.send(device, &NumberedOp { op_id, op })
    }

    fn send(&self, device: Id, op: &NumberedOp) -> OpResult {
        let name = if device == self.a { "a" } else { "b" };
        self.db.tx(|c| meta::apply_once(c, self.disk, device, name, op)).unwrap()
    }

    fn create(&self, device: Id, parent: Id, name: &str, kind: Kind) -> OpResult {
        let id = Id::random();
        self.op(
            device,
            Op::Create {
                id,
                parent,
                name: name.into(),
                kind,
                mode: 0o644,
                mtime_ns: 0,
                target: None,
            },
        )
    }

    fn commit(&self, device: Id, id: Id, base_rev: u64, text: &str) -> OpResult {
        let hash = ChunkHash::of(text.as_bytes());
        self.db.tx(|c| meta::record_chunk(c, self.disk, hash, text.len(), Some(device))).unwrap();
        let (size, chunks) = (text.len() as u64, vec![Some(hash)]);
        self.op(device, Op::Commit { id, base_rev, size, mtime_ns: 1, chunks })
    }

    fn read<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> T {
        self.db.read(f).unwrap()
    }
}

fn ok(result: OpResult) -> NodeInfo {
    match result {
        OpResult::Applied(n) => n,
        other => panic!("expected success, got {other:?}"),
    }
}

#[test]
fn concurrent_edits_keep_both_versions() {
    let t = Bench::new();
    let file = ok(t.create(t.a, Id::ROOT, "note.txt", Kind::File));
    let first = ok(t.commit(t.a, file.id, 0, "one"));
    let from_b = ok(t.commit(t.b, file.id, first.content_rev, "from b"));
    let OpResult::Conflict { copy, current } = t.commit(t.a, file.id, first.content_rev, "from a")
    else {
        panic!("expected a conflict")
    };
    assert_eq!((current.id, current.content_rev), (file.id, from_b.content_rev));
    assert_eq!(current.chunks, Some(vec![Some(ChunkHash::of(b"from b"))]));
    assert!(copy.name.starts_with("note (conflict a ") && copy.name.ends_with(".txt"));
    let chunks = t.read(|c| meta::chunk_list(c, t.disk, copy.id));
    assert_eq!(chunks, [Some(ChunkHash::of(b"from a"))]);
}

#[test]
fn identical_edits_do_not_conflict() {
    let t = Bench::new();
    let file = ok(t.create(t.a, Id::ROOT, "f", Kind::File));
    ok(t.commit(t.b, file.id, 0, "same"));
    ok(t.commit(t.a, file.id, 0, "same"));
}

#[test]
fn a_repeated_operation_is_applied_once() {
    let t = Bench::new();
    let file = ok(t.create(t.a, Id::ROOT, "f", Kind::File));
    let first = ok(t.commit(t.a, file.id, 0, "v1"));
    let op = NumberedOp {
        op_id: t.next.get() - 1,
        op: Op::Commit { id: file.id, base_rev: 0, size: 0, mtime_ns: 0, chunks: vec![] },
    };
    // The answer got lost and another device changed the file in between.
    ok(t.commit(t.b, file.id, first.content_rev, "v2"));
    assert_eq!(ok(t.send(t.a, &op)), first);
}

#[test]
fn name_collisions_keep_both_files_and_merge_folders() {
    let t = Bench::new();
    ok(t.create(t.a, Id::ROOT, "x", Kind::File));
    let second = ok(t.create(t.b, Id::ROOT, "x", Kind::File));
    assert!(second.name.starts_with("x (conflict b"));
    let dir = ok(t.create(t.a, Id::ROOT, "dir", Kind::Dir));
    assert!(matches!(t.create(t.b, Id::ROOT, "dir", Kind::Dir),
        OpResult::Merged(n) if n.id == dir.id));
}

#[test]
fn an_edit_wins_over_a_delete() {
    let t = Bench::new();
    let dir = ok(t.create(t.a, Id::ROOT, "dir", Kind::Dir));
    let file = ok(t.create(t.a, dir.id, "f", Kind::File));
    let v1 = ok(t.commit(t.a, file.id, 0, "v1"));
    let v2 = ok(t.commit(t.b, file.id, v1.content_rev, "v2"));
    let stale = Op::Delete { id: file.id, base_rev: v1.content_rev };
    assert!(matches!(t.op(t.a, stale), OpResult::Rejected { current: Some(_), .. }));

    ok(t.op(t.a, Op::Delete { id: file.id, base_rev: v2.content_rev }));
    ok(t.op(t.a, Op::Delete { id: dir.id, base_rev: 0 }));
    let back = ok(t.commit(t.b, file.id, v2.content_rev, "v3"));
    assert!(!back.deleted);
    assert!(!t.read(|c| meta::node_full(c, t.disk, dir.id)).unwrap().deleted);
}

#[test]
fn folders_with_new_files_are_not_deleted() {
    let t = Bench::new();
    let dir = ok(t.create(t.a, Id::ROOT, "dir", Kind::Dir));
    ok(t.create(t.b, dir.id, "new", Kind::File));
    let result = t.op(t.a, Op::Delete { id: dir.id, base_rev: 0 });
    assert!(matches!(result, OpResult::Rejected { .. }));
}

#[test]
fn rename_replaces_only_the_expected_file() {
    let t = Bench::new();
    let old = ok(t.create(t.a, Id::ROOT, "doc", Kind::File));
    let tmp = ok(t.create(t.a, Id::ROOT, "tmp", Kind::File));
    let rename = |id, replace| Op::Rename { id, parent: Id::ROOT, name: "doc".into(), replace };
    assert_eq!(ok(t.op(t.a, rename(tmp.id, Some(old.id)))).name, "doc");
    let trash = t.read(|c| meta::trash_list(c, t.disk, 30));
    assert_eq!((trash.len(), trash[0].path.as_str()), (1, "/doc"));
    let other = ok(t.create(t.b, Id::ROOT, "other", Kind::File));
    assert!(ok(t.op(t.b, rename(other.id, None))).name.starts_with("doc (conflict b"));
}

#[test]
fn a_folder_cannot_move_into_itself() {
    let t = Bench::new();
    let a = ok(t.create(t.a, Id::ROOT, "a", Kind::Dir));
    let b = ok(t.create(t.a, a.id, "b", Kind::Dir));
    let op = Op::Rename { id: a.id, parent: b.id, name: "a".into(), replace: None };
    assert!(matches!(t.op(t.a, op), OpResult::Rejected { .. }));
}

#[test]
fn commits_need_all_chunks_and_enough_space() {
    let t = Bench::new();
    let file = ok(t.create(t.a, Id::ROOT, "f", Kind::File));
    let ghost = ChunkHash::of(b"never uploaded");
    let op = |size, chunks| Op::Commit { id: file.id, base_rev: 0, size, mtime_ns: 0, chunks };
    assert_eq!(t.op(t.a, op(5, vec![Some(ghost)])), OpResult::MissingChunks(vec![ghost]));
    let holes = vec![None; 26];
    assert!(matches!(t.op(t.a, op(101 << 20, holes)), OpResult::Retry(_)));
    assert!(matches!(t.op(t.a, op(5, vec![])), OpResult::Rejected { .. }));
}

#[test]
fn trash_expires_and_unused_chunks_are_collected() {
    let t = Bench::new();
    let file = ok(t.create(t.a, Id::ROOT, "f", Kind::File));
    let v1 = ok(t.commit(t.a, file.id, 0, "data"));
    ok(t.op(t.a, Op::Delete { id: file.id, base_rev: v1.content_rev }));
    let gc =
        |grace| t.db.tx(|c| meta::collect_garbage(c, dyskova_common::now_secs() - grace)).unwrap();
    assert_eq!(t.db.tx(|c| meta::purge_expired(c, 30)).unwrap(), 0);
    assert!(gc(0).is_empty(), "trash still needs its chunks");

    t.db.tx(|c| {
        Ok(c.execute(
            "UPDATE nodes SET deleted_at = deleted_at - 31 * 86400
        WHERE deleted_at IS NOT NULL",
            [],
        )?)
    })
    .unwrap();
    assert_eq!(t.db.tx(|c| meta::purge_expired(c, 30)).unwrap(), 1);
    assert!(gc(3600).is_empty(), "the grace period protects the chunk");
    let hash = ChunkHash::of(b"data");
    assert_eq!(gc(0), [(t.disk, hash)]);
    assert!(t.db.tx(|c| meta::forget_orphan(c, t.disk, hash)).unwrap());

    // A chunk uploaded for a file that is not committed yet must survive.
    t.db.tx(|c| meta::record_chunk(c, t.disk, hash, 4, Some(t.b))).unwrap();
    assert!(gc(0).is_empty());
}

#[test]
fn restoring_from_trash_recreates_folders() {
    let t = Bench::new();
    let dir = ok(t.create(t.a, Id::ROOT, "dir", Kind::Dir));
    let file = ok(t.create(t.a, dir.id, "f", Kind::File));
    ok(t.op(t.a, Op::Delete { id: file.id, base_rev: 0 }));
    ok(t.op(t.a, Op::Delete { id: dir.id, base_rev: 0 }));
    assert!(t.db.tx(|c| meta::trash_restore(c, t.disk, file.id)).unwrap());
    assert!(!t.db.tx(|c| meta::trash_restore(c, t.disk, file.id)).unwrap());
    let (nodes, _, _) = t.read(|c| meta::changes(c, t.disk, 0));
    assert!(nodes.iter().all(|n| !n.deleted));
}

#[test]
fn the_change_feed_is_paged_and_complete() {
    let t = Bench::new();
    for i in 0..1500 {
        ok(t.create(t.a, Id::ROOT, &format!("f{i}"), Kind::File));
    }
    let (first, next, more) = t.read(|c| meta::changes(c, t.disk, 0));
    assert!(more && first.len() == 1000);
    let (second, end, more) = t.read(|c| meta::changes(c, t.disk, next));
    assert!(!more && first.len() + second.len() == 1501);
    assert_eq!(end, t.read(|c| meta::disk_seq(c, t.disk)));
}
