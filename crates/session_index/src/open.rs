//! Opening the index file, and throwing it away when it is not one this
//! build can use. Only a file that carries the index's own mark (its
//! SQLite `application_id`) is ever deleted: `[history] index` is any
//! path the operator typed, and a slip must not cost another file.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read as _};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, ErrorCode, TransactionBehavior};
use transcripts::PARSER_VERSION;

use crate::error::{Error, Result};

/// The version of the tables below. Bump it with any change to them: an
/// index of another version is rebuilt.
const SCHEMA: u32 = 3;

/// The `user_version`s that the unmarked builds before [`APPLICATION_ID`]
/// wrote (schemas 1 and 2): such a file is rebuilt like any other version.
const UNMARKED_VERSIONS: Range<i32> = 1000..3000;

/// The SQLite `application_id` that marks a file as a Passporter history
/// index (`PPhi` in ASCII).
const APPLICATION_ID: i32 = 0x5050_6869;

/// The first bytes of every SQLite database file.
const SQLITE_MAGIC: &[u8; 16] = b"SQLite format 3\0";

/// The size of the SQLite database header.
const HEADER_LEN: usize = 100;

/// How long a write waits for another connection's (a second bridge's).
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// The tables. `unindexed` remembers the files read and not indexed (not
/// a session, unreadable, or a copy of session `id` indexed from another
/// file), so they are not read again until they change. `items_fts` indexes `items.text` without a copy of it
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
CREATE TABLE unindexed (
    path TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    id TEXT,
    len INTEGER NOT NULL,
    mtime_ns INTEGER NOT NULL
);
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
/// of another version. A file that is not marked as an index is left
/// alone ([`Error::NotAnIndex`]). Any other error (a busy or unreadable
/// file) is passed on: the file may be fine, and another bridge may be
/// using it.
pub(crate) fn open(path: &Path) -> Result<Connection> {
    match reuse(path)? {
        Opened::Ready(conn) => return Ok(conn),
        Opened::Discard(why) => {
            tracing::info!(path = %path.display(), why, "history index: rebuilding");
        }
    }
    remove(path)?;
    // Only another process writing the new file at once can make it unusable.
    match reuse(path)? {
        Opened::Ready(conn) => Ok(conn),
        Opened::Discard(_) => Err(Error::Stale {
            path: path.to_path_buf(),
        }),
    }
}

/// What [`reuse`] found.
enum Opened {
    /// The index, ready (with its tables created, if the file was new).
    Ready(Connection),
    /// The file is not an index this build can use, for the reason given.
    Discard(&'static str),
}

/// Whether `err` says the file is damaged or not a database at all.
fn is_corrupt(err: &rusqlite::Error) -> bool {
    matches!(
        err.sqlite_error_code(),
        Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
    )
}

/// The index at `path`, created empty if missing. An existing file is
/// opened (and its mode tightened) only once its header shows it is ours.
fn reuse(path: &Path) -> Result<Opened> {
    if !create_private(path)? {
        match header(path)? {
            Header::Empty | Header::Ours => restrict(path)?,
            Header::Legacy => return Ok(Opened::Discard("another version")),
            Header::Foreign => {
                return Err(Error::NotAnIndex {
                    path: path.to_path_buf(),
                });
            }
        }
    }
    let mut conn = Connection::open(path).map_err(|e| Error::sqlite("opening", e))?;
    conn.busy_timeout(BUSY_TIMEOUT)
        .map_err(|e| Error::sqlite("opening", e))?;
    match check(&mut conn) {
        Ok(None) => Ok(Opened::Ready(conn)),
        Ok(Some(why)) => Ok(Opened::Discard(why)),
        Err((_, err)) if is_corrupt(&err) => Ok(Opened::Discard("corrupt")),
        Err((action, err)) => Err(Error::sqlite(action, err)),
    }
}

/// What the first bytes of an existing file say about it.
#[derive(Debug, PartialEq, Eq)]
enum Header {
    /// Nothing written yet: a file this module (or another bridge) just
    /// created.
    Empty,
    /// A SQLite file marked with [`APPLICATION_ID`].
    Ours,
    /// An unmarked SQLite file an earlier build of this index wrote.
    Legacy,
    /// Anything else: not ours to change or delete.
    Foreign,
}

/// Reads the header of the file at `path` without SQLite, and without
/// changing the file.
fn header(path: &Path) -> Result<Header> {
    let io_err = |source| Error::Io {
        action: "reading",
        path: path.to_path_buf(),
        source,
    };
    let mut bytes = Vec::with_capacity(HEADER_LEN);
    File::open(path)
        .and_then(|file| file.take(HEADER_LEN as u64).read_to_end(&mut bytes))
        .map_err(io_err)?;
    Ok(classify(&bytes))
}

/// [`header`]'s verdict on a file's first (at most [`HEADER_LEN`]) bytes.
fn classify(bytes: &[u8]) -> Header {
    if bytes.is_empty() {
        return Header::Empty;
    }
    if bytes.len() < HEADER_LEN || !bytes.starts_with(SQLITE_MAGIC) {
        return Header::Foreign;
    }
    let field = |at: usize| {
        let mut word = [0; 4];
        word.copy_from_slice(&bytes[at..at + 4]);
        i32::from_be_bytes(word)
    };
    let user_version = field(60);
    match field(68) {
        APPLICATION_ID => Header::Ours,
        0 if UNMARKED_VERSIONS.contains(&user_version) => Header::Legacy,
        _ => Header::Foreign,
    }
}

/// Configures `conn` and creates its tables if the file is new; `Some`
/// reason when the file is not an index this build can use.
fn check(conn: &mut Connection) -> Result<Option<&'static str>, (&'static str, rusqlite::Error)> {
    let fail = |action| move |e| (action, e);
    // The first read of the file: fails on one that is not a database.
    match version(conn).map_err(fail("reading the version of"))? {
        Some(v) if v != user_version() => return Ok(Some("another version")),
        Some(_) => {}
        // Marked before WAL mode is on, so the mark is in the file itself
        // from the start, not in a WAL a crash could leave unmerged.
        None => conn
            .pragma_update(None, "application_id", APPLICATION_ID)
            .map_err(fail("marking"))?,
    }
    let mode: String = conn
        .pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))
        .map_err(fail("switching to WAL"))?;
    if !mode.eq_ignore_ascii_case("wal") {
        tracing::warn!(%mode, "history index: WAL unavailable");
    }
    // A lost write costs a reindex, never data.
    conn.pragma_update(None, "synchronous", "NORMAL")
        .map_err(fail("configuring"))?;
    // Under a write lock, so that two bridges opening a new file at once
    // do not both create the tables.
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(fail("locking"))?;
    match version(&tx).map_err(fail("reading the version of"))? {
        None => {
            tx.execute_batch(&format!(
                "{TABLES} PRAGMA user_version = {};",
                user_version()
            ))
            .map_err(fail("creating the tables of"))?;
        }
        Some(v) if v != user_version() => return Ok(Some("another version")),
        Some(_) => {}
    }
    tx.commit().map_err(fail("creating the tables of"))?;
    // A file with a sound header can still have damaged pages.
    let integrity: String = conn
        .query_row("PRAGMA quick_check(1)", [], |row| row.get(0))
        .map_err(fail("checking"))?;
    if integrity != "ok" {
        return Ok(Some("corrupt"));
    }
    Ok(None)
}

/// The `user_version` of the file `conn` has open, or `None` when it is
/// new (no version and no tables).
fn version(conn: &Connection) -> rusqlite::Result<Option<i64>> {
    let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    let tables: i64 = conn.query_row("SELECT count(*) FROM sqlite_schema", [], |row| row.get(0))?;
    Ok((version != 0 || tables != 0).then_some(version))
}

/// Creates `path` if missing, readable by its owner only (SQLite gives its
/// WAL and shared-memory files the same mode); `false` when it existed.
fn create_private(path: &Path) -> Result<bool> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match options.open(path) {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(source) => Err(Error::Io {
            action: "creating",
            path: path.to_path_buf(),
            source,
        }),
    }
}

/// Makes the index at `path` readable by its owner only: an older file may
/// predate the mode.
fn restrict(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(|source| {
            Error::Io {
                action: "restricting",
                path: path.to_path_buf(),
                source,
            }
        })?;
    }
    #[cfg(not(unix))]
    let _ = path;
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

    /// A 100-byte SQLite header with the given `user_version` and
    /// `application_id`.
    fn sqlite_header(user_version: i32, application_id: i32) -> Vec<u8> {
        let mut bytes = vec![0; HEADER_LEN];
        bytes[..16].copy_from_slice(SQLITE_MAGIC);
        bytes[60..64].copy_from_slice(&user_version.to_be_bytes());
        bytes[68..72].copy_from_slice(&application_id.to_be_bytes());
        bytes
    }

    #[test]
    fn only_a_marked_or_earlier_index_header_is_ours() {
        assert_eq!(classify(b""), Header::Empty);
        assert_eq!(classify(&sqlite_header(0, APPLICATION_ID)), Header::Ours);
        assert_eq!(classify(&sqlite_header(3001, APPLICATION_ID)), Header::Ours);
        assert_eq!(classify(&sqlite_header(2001, 0)), Header::Legacy);
        assert_eq!(classify(&sqlite_header(1003, 0)), Header::Legacy);
        // Unmarked, of no schema an earlier build wrote.
        assert_eq!(classify(&sqlite_header(0, 0)), Header::Foreign);
        assert_eq!(classify(&sqlite_header(3001, 0)), Header::Foreign);
        assert_eq!(classify(&sqlite_header(7, 0)), Header::Foreign);
        // Another application's mark.
        assert_eq!(classify(&sqlite_header(2001, 0x0f05_5112)), Header::Foreign);
        // Not SQLite, or too short to tell.
        assert_eq!(classify(&[b'{'; HEADER_LEN]), Header::Foreign);
        assert_eq!(classify(&SQLITE_MAGIC[..]), Header::Foreign);
    }
}
