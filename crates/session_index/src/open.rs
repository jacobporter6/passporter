//! Opening the index file, and throwing it away when it is not one this
//! build can use.

use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::Connection;
use transcripts::PARSER_VERSION;

use crate::error::{Error, Result};

/// The version of the tables below. Bump it with any change to them: an
/// index of another version is rebuilt.
const SCHEMA: u32 = 1;

/// How long a write waits for another connection's (a second bridge's).
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// The tables. `items_fts` indexes `items.text` without a copy of it
/// (external content), kept in step by the triggers.
const TABLES: &str = "
CREATE TABLE sessions (
    rowid INTEGER PRIMARY KEY,
    kind TEXT NOT NULL,
    id TEXT NOT NULL,
    path TEXT NOT NULL UNIQUE,
    cwd TEXT,
    started INTEGER,
    updated INTEGER NOT NULL,
    len INTEGER NOT NULL,
    mtime_ns INTEGER NOT NULL,
    UNIQUE (kind, id)
);
CREATE TABLE items (
    rowid INTEGER PRIMARY KEY,
    session INTEGER NOT NULL REFERENCES sessions (rowid),
    cursor INTEGER NOT NULL,
    turn INTEGER NOT NULL,
    role TEXT NOT NULL,
    at INTEGER,
    text TEXT NOT NULL
);
CREATE INDEX items_session ON items (session);
CREATE VIRTUAL TABLE items_fts USING fts5 (
    text,
    content = 'items',
    content_rowid = 'rowid',
    tokenize = 'unicode61 remove_diacritics 2'
);
CREATE TRIGGER items_insert AFTER INSERT ON items BEGIN
    INSERT INTO items_fts (rowid, text) VALUES (new.rowid, new.text);
END;
CREATE TRIGGER items_delete AFTER DELETE ON items BEGIN
    INSERT INTO items_fts (items_fts, rowid, text) VALUES ('delete', old.rowid, old.text);
END;
";

/// The `user_version` an index this build can use carries.
pub(crate) fn user_version() -> i64 {
    i64::from(SCHEMA * 1000 + PARSER_VERSION)
}

/// Opens the index at `path`, recreating it when it is missing, corrupt or
/// of another version.
pub(crate) fn open(path: &Path) -> Result<Connection> {
    match reuse(path) {
        Ok(Some(conn)) => return Ok(conn),
        Ok(None) => {
            tracing::info!(path = %path.display(), "history index: other version, rebuilding");
        }
        Err(err) => {
            tracing::warn!(path = %path.display(), %err, "history index: unusable, rebuilding");
        }
    }
    remove(path)?;
    // Only another process writing the new file at once can make it stale.
    reuse(path)?.ok_or_else(|| Error::Stale {
        path: path.to_path_buf(),
    })
}

/// The index at `path` (created empty if missing), or `None` when it holds
/// another version's tables.
fn reuse(path: &Path) -> Result<Option<Connection>> {
    create_private(path)?;
    let conn = Connection::open(path).map_err(|e| Error::sqlite("opening", e))?;
    conn.busy_timeout(BUSY_TIMEOUT)
        .map_err(|e| Error::sqlite("opening", e))?;
    // The first read of the file: fails on one that is not a database.
    let version: i64 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(|e| Error::sqlite("reading the version of", e))?;
    let tables: i64 = conn
        .query_row("SELECT count(*) FROM sqlite_schema", [], |row| row.get(0))
        .map_err(|e| Error::sqlite("reading the schema of", e))?;
    let fresh = version == 0 && tables == 0;
    if !fresh && version != user_version() {
        return Ok(None);
    }
    let mode: String = conn
        .pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))
        .map_err(|e| Error::sqlite("switching to WAL", e))?;
    if !mode.eq_ignore_ascii_case("wal") {
        tracing::warn!(%mode, "history index: WAL unavailable");
    }
    // A lost write costs a reindex, never data.
    conn.pragma_update(None, "synchronous", "NORMAL")
        .map_err(|e| Error::sqlite("configuring", e))?;
    if fresh {
        conn.execute_batch(&format!(
            "BEGIN; {TABLES} PRAGMA user_version = {}; COMMIT;",
            user_version()
        ))
        .map_err(|e| Error::sqlite("creating the tables of", e))?;
    }
    Ok(Some(conn))
}

/// Creates `path` if missing, readable by its owner only (SQLite gives its
/// WAL and shared-memory files the same mode).
fn create_private(path: &Path) -> Result<()> {
    let io_err = |action| {
        move |source| Error::Io {
            action,
            path: path.to_path_buf(),
            source,
        }
    };
    let mut options = OpenOptions::new();
    options.append(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        options.mode(0o600);
        options.open(path).map_err(io_err("creating"))?;
        // An older file may predate the mode.
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
            .map_err(io_err("restricting"))?;
    }
    #[cfg(not(unix))]
    options.open(path).map_err(io_err("creating"))?;
    Ok(())
}

/// Deletes the index at `path` with its WAL and shared-memory files.
fn remove(path: &Path) -> Result<()> {
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    let mut shm = path.as_os_str().to_owned();
    shm.push("-shm");
    for file in [path.to_path_buf(), PathBuf::from(wal), PathBuf::from(shm)] {
        match fs::remove_file(&file) {
            Err(err) if err.kind() != io::ErrorKind::NotFound => {
                return Err(Error::Io {
                    action: "deleting",
                    path: file,
                    source: err,
                });
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fts5_is_compiled_in() {
        let conn = Connection::open_in_memory().expect("open");
        let used: bool = conn
            .query_row(
                "SELECT sqlite_compileoption_used('ENABLE_FTS5')",
                [],
                |row| row.get(0),
            )
            .expect("query");
        assert!(used);
        conn.execute_batch(TABLES).expect("the tables");
    }
}
