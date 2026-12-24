//! What the folder on this computer looked like when it was last in line with the file tree.
//! Comparing the folder with it shows what the user changed, also while Dyskova was not
//! running; comparing it with the tree shows what other devices changed.

use crate::cfapi::Pin;
use anyhow::{Result, bail};
use dyskova_common::ids::ChunkHash;
use dyskova_common::proto::ChunkList;
use rusqlite::{Connection, OptionalExtension, params};
use std::path::Path;

pub type Version = [u8; 32];
/// Content that the server does not have.
pub const NO_VERSION: Version = [0; 32];

const SCHEMA: &str = "
CREATE TABLE state (key TEXT PRIMARY KEY, value INTEGER NOT NULL) WITHOUT ROWID;
CREATE TABLE placed (
    ino INTEGER PRIMARY KEY, parent INTEGER NOT NULL, name TEXT NOT NULL, fold TEXT NOT NULL,
    node_name TEXT NOT NULL, dir INTEGER NOT NULL, file_id INTEGER NOT NULL,
    size INTEGER NOT NULL, mtime INTEGER NOT NULL, version BLOB NOT NULL, rev INTEGER NOT NULL,
    sent_version BLOB, sent_size INTEGER, sent_mtime INTEGER, sent_usn INTEGER,
    on_disk INTEGER NOT NULL, pin INTEGER NOT NULL, used INTEGER NOT NULL
);
CREATE INDEX placed_name ON placed (parent, fold);
CREATE INDEX placed_node ON placed (parent, node_name);
CREATE INDEX placed_file ON placed (file_id);
CREATE INDEX placed_used ON placed (used) WHERE on_disk > 0;
CREATE TABLE versions (version BLOB PRIMARY KEY, chunks BLOB NOT NULL) WITHOUT ROWID;
";

/// Content that was handed to the queue but is not confirmed yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sent {
    pub version: Version,
    pub size: u64,
    pub mtime: i64,
    pub usn: i64,
}

/// One file or folder that was placed on this computer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    /// Number of the node in the file tree.
    pub ino: i64,
    pub parent: i64,
    /// Name in the folder. Differs from `node_name` when Windows cannot show that one.
    pub name: String,
    pub node_name: String,
    pub dir: bool,
    pub file_id: u64,
    /// Size and time the file had with the content `version`.
    pub size: u64,
    pub mtime: i64,
    pub version: Version,
    /// Revision of the server that local changes are based on.
    pub rev: u64,
    pub sent: Option<Sent>,
    /// Bytes on this computer.
    pub on_disk: u64,
    pub pin: Pin,
    /// Time of the last use in seconds.
    pub used: i64,
}

impl Row {
    /// Whether a file with this size and time has content the row knows about.
    pub fn knows(&self, size: u64, mtime: i64) -> bool {
        (size, mtime) == (self.size, self.mtime) && self.version != NO_VERSION
            || self.sent.is_some_and(|s| (size, mtime) == (s.size, s.mtime))
    }
}

/// Windows compares names without looking at upper and lower case.
pub fn fold(name: &str) -> String {
    name.chars()
        .map(|c| {
            let mut upper = c.to_uppercase();
            // Characters whose upper case has a different length stay as they are.
            match (upper.next(), upper.next()) {
                (Some(u), None) => u,
                _ => c,
            }
        })
        .collect()
}

const COLUMNS: &str = "ino, parent, name, node_name, dir, file_id, size, mtime, version, rev, \
    sent_version, sent_size, sent_mtime, sent_usn, on_disk, pin, used";

fn read(r: &rusqlite::Row<'_>) -> rusqlite::Result<Row> {
    let sent = match r.get::<_, Option<Version>>(10)? {
        Some(version) => Some(Sent {
            version,
            size: r.get::<_, i64>(11)? as u64,
            mtime: r.get(12)?,
            usn: r.get(13)?,
        }),
        None => None,
    };
    Ok(Row {
        ino: r.get(0)?,
        parent: r.get(1)?,
        name: r.get(2)?,
        node_name: r.get(3)?,
        dir: r.get(4)?,
        file_id: r.get::<_, i64>(5)? as u64,
        size: r.get::<_, i64>(6)? as u64,
        mtime: r.get(7)?,
        version: r.get(8)?,
        rev: r.get::<_, i64>(9)? as u64,
        sent,
        on_disk: r.get::<_, i64>(14)? as u64,
        pin: match r.get::<_, i64>(15)? {
            1 => Pin::Pinned,
            2 => Pin::Unpinned,
            _ => Pin::Unspecified,
        },
        used: r.get(16)?,
    })
}

pub struct Placed {
    conn: Connection,
}

impl Placed {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;")?;
        conn.set_prepared_statement_cache_capacity(64);
        match conn.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))? {
            0 => {
                conn.execute_batch(&format!("BEGIN; {SCHEMA} PRAGMA user_version = 1; COMMIT;"))?
            }
            1 => {}
            _ => bail!("the folder was created by a newer version of Dyskova"),
        }
        Ok(Self { conn })
    }

    pub fn state(&self, key: &str) -> rusqlite::Result<Option<i64>> {
        self.conn
            .prepare_cached("SELECT value FROM state WHERE key = ?1")?
            .query_row([key], |r| r.get(0))
            .optional()
    }

    pub fn set_state(&self, key: &str, value: i64) -> rusqlite::Result<()> {
        self.conn
            .prepare_cached("INSERT OR REPLACE INTO state (key, value) VALUES (?1, ?2)")?
            .execute(params![key, value])?;
        Ok(())
    }

    fn select(&self, tail: &str, p: impl rusqlite::Params) -> rusqlite::Result<Vec<Row>> {
        self.conn
            .prepare_cached(&format!("SELECT {COLUMNS} FROM placed {tail}"))?
            .query_map(p, read)?
            .collect()
    }

    pub fn row(&self, ino: i64) -> rusqlite::Result<Option<Row>> {
        Ok(self.select("WHERE ino = ?1", [ino])?.pop())
    }

    pub fn by_file(&self, id: u64) -> rusqlite::Result<Option<Row>> {
        Ok(self.select("WHERE file_id = ?1", [id as i64])?.pop())
    }

    pub fn at(&self, parent: i64, name: &str) -> rusqlite::Result<Option<Row>> {
        Ok(self.select("WHERE parent = ?1 AND fold = ?2", params![parent, fold(name)])?.pop())
    }

    /// The entry for this name of the file tree.
    pub fn at_node(&self, parent: i64, name: &str) -> rusqlite::Result<Option<Row>> {
        Ok(self.select("WHERE parent = ?1 AND node_name = ?2", params![parent, name])?.pop())
    }

    pub fn children(&self, parent: i64) -> rusqlite::Result<Vec<Row>> {
        self.select("WHERE parent = ?1", [parent])
    }

    pub fn all(&self) -> rusqlite::Result<Vec<Row>> {
        self.select("", [])
    }

    pub fn put(&self, r: &Row) -> rusqlite::Result<()> {
        self.conn
            .prepare_cached(
                "INSERT OR REPLACE INTO placed (ino, parent, name, fold, node_name, dir, file_id,
                    size, mtime, version, rev, sent_version, sent_size, sent_mtime, sent_usn,
                    on_disk, pin, used)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16,
                    ?17, ?18)",
            )?
            .execute(params![
                r.ino,
                r.parent,
                r.name,
                fold(&r.name),
                r.node_name,
                r.dir,
                r.file_id as i64,
                r.size as i64,
                r.mtime,
                r.version,
                r.rev as i64,
                r.sent.map(|s| s.version),
                r.sent.map(|s| s.size as i64),
                r.sent.map(|s| s.mtime),
                r.sent.map(|s| s.usn),
                r.on_disk as i64,
                match r.pin {
                    Pin::Pinned => 1,
                    Pin::Unpinned => 2,
                    _ => 0,
                },
                r.used,
            ])?;
        Ok(())
    }

    /// Gives a folder another number.
    pub fn rename_ino(&self, old: i64, new: i64) -> rusqlite::Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute("UPDATE placed SET ino = ?2 WHERE ino = ?1", [old, new])?;
        tx.execute("UPDATE placed SET parent = ?2 WHERE parent = ?1", [old, new])?;
        tx.commit()
    }

    pub fn delete(&self, ino: i64) -> rusqlite::Result<()> {
        self.conn.prepare_cached("DELETE FROM placed WHERE ino = ?1")?.execute([ino])?;
        Ok(())
    }

    pub fn touch(&self, ino: i64, now: i64) -> rusqlite::Result<()> {
        self.conn
            .prepare_cached("UPDATE placed SET used = ?2 WHERE ino = ?1")?
            .execute([ino, now])?;
        Ok(())
    }

    /// Records a finished download, unless the file shows another version by now.
    pub fn downloaded(&self, ino: i64, version: Version, now: i64) -> rusqlite::Result<()> {
        self.conn
            .prepare_cached(
                "UPDATE placed SET on_disk = size, used = ?3 WHERE ino = ?1 AND version = ?2",
            )?
            .execute(params![ino, version, now])?;
        Ok(())
    }

    /// Bytes on this computer: in total and in files that are always kept.
    pub fn space(&self) -> rusqlite::Result<(u64, u64)> {
        self.conn
            .prepare_cached(
                "SELECT COALESCE(SUM(on_disk), 0),
                        COALESCE(SUM(CASE pin WHEN 1 THEN on_disk ELSE 0 END), 0)
                 FROM placed",
            )?
            .query_row([], |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64)))
    }

    /// Whether changes wait for a confirmation of the server.
    pub fn is_waiting(&self) -> rusqlite::Result<bool> {
        self.conn
            .prepare_cached("SELECT EXISTS (SELECT 1 FROM placed WHERE sent_version NOTNULL)")?
            .query_row([], |r| r.get(0))
    }

    /// Files whose content could be removed, the longest unused first.
    pub fn removable(&self) -> rusqlite::Result<Vec<Row>> {
        self.select(
            "WHERE on_disk > 0 AND pin != 1 AND sent_version IS NULL AND version != zeroblob(32)
             ORDER BY used",
            [],
        )
    }

    /// Files that should be here but are not.
    pub fn wanted(&self) -> rusqlite::Result<Vec<Row>> {
        self.select(
            "WHERE pin = 1 AND dir = 0 AND on_disk < size AND version != zeroblob(32) LIMIT 64",
            [],
        )
    }

    /// Remembers which chunks make up a version. Must happen before a file shows it.
    pub fn save_version(&self, version: Version, chunks: &ChunkList) -> rusqlite::Result<()> {
        let mut raw = Vec::with_capacity(chunks.len() * 33);
        for c in chunks {
            raw.push(u8::from(c.is_some()));
            raw.extend_from_slice(&c.map_or([0; 32], |h| h.0));
        }
        self.conn
            .prepare_cached("INSERT OR IGNORE INTO versions (version, chunks) VALUES (?1, ?2)")?
            .execute(params![version, raw])?;
        Ok(())
    }

    pub fn version(&self, version: Version) -> rusqlite::Result<Option<ChunkList>> {
        let raw: Option<Vec<u8>> = self
            .conn
            .prepare_cached("SELECT chunks FROM versions WHERE version = ?1")?
            .query_row([version], |r| r.get(0))
            .optional()?;
        Ok(raw.map(|raw| {
            raw.as_chunks::<33>()
                .0
                .iter()
                .map(|c| (c[0] == 1).then(|| ChunkHash(c[1..].try_into().unwrap_or_default())))
                .collect()
        }))
    }

    /// Forgets versions no file shows anymore.
    pub fn clean_versions(&self) -> rusqlite::Result<usize> {
        self.conn.execute(
            "DELETE FROM versions WHERE version NOT IN (SELECT version FROM placed)
                AND version NOT IN (SELECT sent_version FROM placed WHERE sent_version NOTNULL)",
            [],
        )
    }

    /// Forgets the whole folder.
    pub fn clear(&self) -> rusqlite::Result<()> {
        self.conn.execute_batch("DELETE FROM placed; DELETE FROM versions; DELETE FROM state;")
    }
}

/// Name of a content: the same bytes always get the same version.
pub fn version_of(size: u64, chunks: &ChunkList) -> Version {
    let mut raw = b"dyskova version".to_vec();
    raw.extend_from_slice(&size.to_le_bytes());
    for c in chunks {
        raw.push(u8::from(c.is_some()));
        raw.extend_from_slice(&c.map_or([0; 32], |h| h.0));
    }
    ChunkHash::of(&raw).0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_and_versions_survive() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("folder.db");
        let db = Placed::open(&path).unwrap();
        let chunks = vec![Some(ChunkHash([3; 32])), None];
        let version = version_of(5 << 20, &chunks);
        db.save_version(version, &chunks).unwrap();
        let row = Row {
            ino: 9,
            parent: 1,
            name: "Zażółć.TXT".into(),
            node_name: "Zażółć.TXT".into(),
            dir: false,
            file_id: u64::MAX - 5,
            size: 5 << 20,
            mtime: 7,
            version,
            rev: 3,
            sent: Some(Sent { version: [1; 32], size: 1, mtime: 2, usn: 3 }),
            on_disk: 10,
            pin: Pin::Pinned,
            used: 4,
        };
        db.put(&row).unwrap();
        drop(db);
        let db = Placed::open(&path).unwrap();
        assert_eq!(db.at(1, "zAŻÓŁĆ.txt").unwrap(), Some(row.clone()));
        assert_eq!(db.by_file(u64::MAX - 5).unwrap(), Some(row.clone()));
        assert_eq!(db.version(version).unwrap(), Some(chunks));
        assert_eq!(db.space().unwrap(), (10, 10));
        assert!(row.knows(1, 2) && row.knows(5 << 20, 7) && !row.knows(1, 7));
        assert!(db.removable().unwrap().is_empty(), "pinned and not confirmed");
        assert_eq!(db.wanted().unwrap().len(), 1);
        db.delete(9).unwrap();
        assert_eq!(db.clean_versions().unwrap(), 1);
    }
}
