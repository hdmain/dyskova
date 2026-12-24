//! Keeps recent log messages in their own database for the web panel.

use anyhow::Result;
use rusqlite::{Connection, params};
use serde::Serialize;
use std::fmt::Write;
use std::path::Path;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::{Context, Layer};

const MAX_ROWS: i64 = 50_000;
const MAX_DAYS: i64 = 30;
/// Messages of this target record what people did in the panel.
pub const AUDIT: &str = "audit";

struct Record {
    at_ms: i64,
    level: u8,
    target: String,
    message: String,
}

/// Forwards messages to the writer thread. When it cannot keep up, messages are
/// dropped here; the system journal still has them.
pub struct LogLayer(SyncSender<Record>);

struct Text(String, String);

impl Visit for Text {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        let _ = match field.name() {
            "message" => write!(self.0, "{value:?}"),
            name => write!(self.1, " {name}={value:?}"),
        };
    }
}

fn number(level: Level) -> u8 {
    match level {
        Level::ERROR => 1,
        Level::WARN => 2,
        Level::INFO => 3,
        Level::DEBUG => 4,
        Level::TRACE => 5,
    }
}

impl<S: Subscriber> Layer<S> for LogLayer {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        let level = number(*event.metadata().level());
        if level > 3 {
            return;
        }
        let mut text = Text(String::new(), String::new());
        event.record(&mut text);
        let mut message = text.0 + &text.1;
        if message.len() > 4000 {
            let cut = (0..=4000).rev().find(|i| message.is_char_boundary(*i)).unwrap_or(0);
            message.truncate(cut);
        }
        let _ = self.0.try_send(Record {
            at_ms: dyskova_common::now_ns() / 1_000_000,
            level,
            target: event.metadata().target().to_owned(),
            message,
        });
    }
}

fn open(dir: &Path) -> Result<Connection> {
    let conn = Connection::open(dir.join("logs.db"))?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;
         CREATE TABLE IF NOT EXISTS logs (id INTEGER PRIMARY KEY AUTOINCREMENT,
             at_ms INTEGER NOT NULL, level INTEGER NOT NULL, target TEXT NOT NULL,
             message TEXT NOT NULL);",
    )?;
    Ok(conn)
}

/// Creates the layer and starts its writer.
pub fn start(dir: &Path) -> Result<LogLayer> {
    let conn = open(dir)?;
    let (tx, rx) = sync_channel(4096);
    std::thread::Builder::new().name("logs".into()).spawn(move || write_loop(conn, &rx))?;
    Ok(LogLayer(tx))
}

fn write_loop(mut conn: Connection, rx: &Receiver<Record>) {
    let mut since_cleanup = u32::MAX;
    while let Ok(first) = rx.recv() {
        let mut batch = vec![first];
        batch.extend(rx.try_iter().take(500));
        since_cleanup = since_cleanup.saturating_add(batch.len() as u32);
        let clean = since_cleanup > 1000;
        // Logging must not log about itself, so problems go to standard error.
        if let Err(e) = write(&mut conn, &batch, clean) {
            eprintln!("cannot store log messages: {e:#}");
        } else if clean {
            since_cleanup = 0;
        }
    }
}

fn write(conn: &mut Connection, batch: &[Record], clean: bool) -> Result<()> {
    let tx = conn.transaction()?;
    for r in batch {
        tx.prepare_cached(
            "INSERT INTO logs (at_ms, level, target, message) VALUES (?1, ?2, ?3, ?4)",
        )?
        .execute(params![r.at_ms, r.level, r.target, r.message])?;
    }
    if clean {
        let limit = dyskova_common::now_ns() / 1_000_000 - MAX_DAYS * 86_400_000;
        tx.execute(
            "DELETE FROM logs WHERE at_ms < ?1 OR id <= (SELECT MAX(id) FROM logs) - ?2",
            params![limit, MAX_ROWS],
        )?;
    }
    Ok(tx.commit()?)
}

#[derive(Serialize)]
pub struct Entry {
    id: i64,
    at_ms: i64,
    level: &'static str,
    target: String,
    message: String,
}

/// Newest messages first, older than `before`.
pub fn query(
    dir: &Path,
    max_level: u8,
    search: &str,
    before: Option<i64>,
    limit: u32,
) -> Result<Vec<Entry>> {
    let conn = open(dir)?;
    let mut stmt = conn.prepare(
        "SELECT id, at_ms, level, target, message FROM logs
         WHERE level <= ?1 AND (?2 IS NULL OR id < ?2)
           AND (?3 = '' OR instr(lower(target || ' ' || message), lower(?3)) > 0)
         ORDER BY id DESC LIMIT ?4",
    )?;
    let rows = stmt.query_map(params![max_level, before, search, limit], |r| {
        Ok(Entry {
            id: r.get(0)?,
            at_ms: r.get(1)?,
            level: match r.get::<_, u8>(2)? {
                1 => "error",
                2 => "warning",
                _ => "info",
            },
            target: r.get(3)?,
            message: r.get(4)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing_subscriber::layer::SubscriberExt;

    #[test]
    fn messages_are_stored_and_found() {
        let dir = tempfile::tempdir().unwrap();
        let layer = start(dir.path()).unwrap();
        tracing::subscriber::with_default(tracing_subscriber::registry().with(layer), || {
            tracing::info!(target: AUDIT, user = "ann", "signed in");
            tracing::warn!("disk almost full");
            tracing::debug!("not kept");
        });
        let find = |level, text: &str| query(dir.path(), level, text, None, 10).unwrap();
        for _ in 0..100 {
            if find(3, "").len() == 2 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let all = find(3, "");
        assert_eq!(all.len(), 2);
        assert_eq!(
            (all[1].message.as_str(), all[1].target.as_str()),
            ("signed in user=\"ann\"", AUDIT)
        );
        assert_eq!(find(2, "").len(), 1);
        assert_eq!(find(3, "ANN").len(), 1);
        assert_eq!(query(dir.path(), 3, "", Some(all[0].id), 10).unwrap().len(), 1);
    }
}
