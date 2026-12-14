//! SQLite index. Same file and `activity` schema as the Python version
//! (`~/.local/share/hypomnema/history.sqlite3`, `user_version` 2).

use crate::{expand_home, record::Record};
use anyhow::{Result, bail};
pub use rusqlite::Connection;
use rusqlite::{Row, params};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

pub fn data_dir() -> PathBuf {
    match std::env::var("HYPOMNEMA_DATA_DIR") {
        Ok(dir) if !dir.is_empty() => expand_home(&dir),
        _ => expand_home("~/.local/share/hypomnema"),
    }
}

pub fn open() -> Result<Connection> {
    let dir = data_dir();
    fs::create_dir_all(&dir)?;
    let path = dir.join("history.sqlite3");
    let conn = open_at(&path)?;
    // Transcripts are private; best effort, as in the Python version.
    let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
    let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    Ok(conn)
}

/// Open (creating if needed) the database at `path`; `":memory:"` works for tests.
pub fn open_at(path: &Path) -> Result<Connection> {
    let conn = Connection::open(path)?;
    let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if !(0..=2).contains(&version) {
        bail!("unsupported history database version: {version}");
    }
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS activity (
            id TEXT PRIMARY KEY,
            day TEXT NOT NULL,
            source TEXT NOT NULL,
            project TEXT NOT NULL,
            folder TEXT NOT NULL,
            role TEXT NOT NULL,
            text TEXT NOT NULL,
            session TEXT NOT NULL DEFAULT '',
            stored_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
        );",
    )?;
    let has_session = {
        let mut columns = conn.prepare("PRAGMA table_info(activity)")?;
        columns
            .query_map([], |row| row.get::<_, String>(1))?
            .flatten()
            .any(|name| name == "session")
    };
    if !has_session {
        conn.execute(
            "ALTER TABLE activity ADD COLUMN session TEXT NOT NULL DEFAULT ''",
            [],
        )?;
    }
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS activity_day ON activity(day);
         CREATE INDEX IF NOT EXISTS activity_session ON activity(session);
         PRAGMA user_version = 2;",
    )?;
    create_fts(&conn)?;
    Ok(conn)
}

/// Full-text index over `activity.text`, kept in sync by triggers so rows
/// inserted by the Python tool are indexed too. Not part of the shared schema
/// version: the Python side ignores it.
fn create_fts(conn: &Connection) -> Result<()> {
    let exists: bool = conn.query_row(
        "SELECT count(*) FROM sqlite_master WHERE name = 'activity_fts'",
        [],
        |row| row.get(0),
    )?;
    let tx = conn.unchecked_transaction()?;
    tx.execute_batch(
        "CREATE VIRTUAL TABLE IF NOT EXISTS activity_fts USING fts5(
            text, content='activity', content_rowid='rowid',
            tokenize='porter unicode61 remove_diacritics 2');
        CREATE TRIGGER IF NOT EXISTS activity_fts_insert AFTER INSERT ON activity BEGIN
            INSERT INTO activity_fts(rowid, text) VALUES (new.rowid, new.text);
        END;
        CREATE TRIGGER IF NOT EXISTS activity_fts_delete AFTER DELETE ON activity BEGIN
            INSERT INTO activity_fts(activity_fts, rowid, text) VALUES ('delete', old.rowid, old.text);
        END;
        CREATE TRIGGER IF NOT EXISTS activity_fts_update AFTER UPDATE OF text ON activity BEGIN
            INSERT INTO activity_fts(activity_fts, rowid, text) VALUES ('delete', old.rowid, old.text);
            INSERT INTO activity_fts(rowid, text) VALUES (new.rowid, new.text);
        END;",
    )?;
    if !exists {
        tx.execute(
            "INSERT INTO activity_fts(activity_fts) VALUES ('rebuild')",
            [],
        )?;
    }
    tx.commit()?;
    Ok(())
}

/// Insert new records; fill in a missing session on existing rows. Returns rows changed.
pub fn store(conn: &mut Connection, records: &[Record]) -> Result<usize> {
    let before = conn.total_changes();
    let tx = conn.transaction()?;
    {
        let mut insert = tx.prepare(
            "INSERT INTO activity (id, source, project, folder, role, text, day, session)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(id) DO UPDATE SET session = excluded.session
             WHERE activity.session = '' AND excluded.session != ''",
        )?;
        for r in records {
            insert.execute(params![
                r.id(),
                r.source,
                r.project,
                r.folder,
                r.role,
                r.text,
                r.day,
                r.session
            ])?;
        }
    }
    tx.commit()?;
    Ok((conn.total_changes() - before) as usize)
}

const COLUMNS: &str = "source, project, folder, role, text, day, session";

fn record(row: &Row) -> rusqlite::Result<Record> {
    Ok(Record {
        source: row.get(0)?,
        project: row.get(1)?,
        folder: row.get(2)?,
        role: row.get(3)?,
        text: row.get(4)?,
        day: row.get(5)?,
        session: row.get(6)?,
    })
}

/// Everything, oldest first.
pub fn load_all(conn: &Connection) -> Result<Vec<Record>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {COLUMNS} FROM activity ORDER BY day, rowid"
    ))?;
    Ok(stmt
        .query_map([], record)?
        .collect::<rusqlite::Result<_>>()?)
}

/// Records whose folder is `folder` or inside it (absolute paths only).
pub fn load_folder(conn: &Connection, folder: &str) -> Result<Vec<Record>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {COLUMNS} FROM activity
         WHERE folder = ?1 OR substr(folder, 1, length(?1) + 1) = ?1 || '/'
         ORDER BY day, rowid"
    ))?;
    Ok(stmt
        .query_map([folder], record)?
        .collect::<rusqlite::Result<_>>()?)
}

/// Resolve a full session id or unique prefix to `(source, folder, session)`.
pub fn find_session(conn: &Connection, prefix: &str) -> Result<(String, String, String)> {
    let mut stmt = conn.prepare(
        "SELECT source, folder, session, max(rowid) FROM activity
         WHERE session != '' AND substr(session, 1, length(?1)) = ?1
         GROUP BY session LIMIT 2",
    )?;
    let mut found: Vec<_> = stmt
        .query_map([prefix], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    match found.len() {
        0 => bail!("no indexed session starts with '{prefix}'; run `hypo sync` first"),
        1 => Ok(found.remove(0)),
        _ => bail!("'{prefix}' matches more than one session; use a longer prefix"),
    }
}
