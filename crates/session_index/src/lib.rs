//! A search index over past agent sessions: a deletable cache, in one
//! SQLite file with an FTS5 table (bundled SQLite).
//!
//! The index is rebuilt from the transcripts whenever it is missing,
//! corrupt or written by another schema or transcript parser
//! ([`Index::open`]), so nothing in it is ever the only copy of anything.
//!
//! - [`Index::sync`] brings it up to date with what the
//!   [`Adapters`](transcripts::Adapters) list, within a [`Budget`].
//! - [`Index::search`] finds the sessions whose user and assistant
//!   messages match some words, one [`Hit`] per session.
//! - [`Index::lookup`] is the only map from a session id to its
//!   transcript. The path it returns came from an adapter's own listing,
//!   but a caller still checks it with
//!   [`AgentAdapter::owns`](transcripts::AgentAdapter::owns) before opening
//!   it: the file is on disk and could have been edited.
//!
//! Everything here blocks: an async caller runs it on a blocking thread.
//! Indexed text is untrusted agent output (design §8) and comes back as
//! plain text.

mod error;
mod open;
mod search;
mod sync;

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use protocol::{AgentKind, Timestamp};
use rusqlite::{Connection, OptionalExtension};
use transcripts::{Adapters, SessionId};

pub use error::{Error, Result};
pub use search::Hit;
pub use sync::{Budget, SyncStats};

/// An open history index.
#[derive(Debug)]
pub struct Index {
    conn: Connection,
}

/// Where the index says a session's transcript is, as of its last sync.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Indexed {
    /// The transcript, as its adapter listed it.
    pub path: PathBuf,
    /// The working directory the session ran in, when known.
    pub cwd: Option<PathBuf>,
    /// When the session started, when known.
    pub started: Option<Timestamp>,
    /// When its transcript was last written.
    pub updated: Timestamp,
}

impl Index {
    /// Opens the index at `path` in WAL mode, creating it (mode 0600 on
    /// unix) if it is missing. A file that is corrupt, or that was written
    /// by another schema or transcript parser version, is deleted and
    /// recreated empty: it is only a cache.
    pub fn open(path: &Path) -> Result<Self> {
        open::open(path).map(|conn| Self { conn })
    }

    /// Indexes what changed in the transcripts `adapters` list since the
    /// last sync, stopping early when `budget` runs out (see [`Budget`]
    /// and [`SyncStats::more`]).
    pub fn sync(&mut self, adapters: &Adapters, budget: Budget) -> Result<SyncStats> {
        sync::sync(&mut self.conn, adapters, &budget, SystemTime::now())
    }

    /// The sessions whose messages contain every word of `text` (the last
    /// one as a prefix), at most `limit`; only those of `kind` when given.
    /// Sessions with a message holding the words side by side, in order,
    /// come first, then the rest; the most recently written first within
    /// each. Every word is matched literally: query syntax in `text` has
    /// no effect.
    pub fn search(&self, text: &str, kind: Option<AgentKind>, limit: usize) -> Result<Vec<Hit>> {
        search::search(&self.conn, text, kind, limit)
    }

    /// A handle that stops what this index is running from another
    /// thread (see [`Interrupt`]).
    #[must_use]
    pub fn interrupt_handle(&self) -> Interrupt {
        Interrupt(self.conn.get_interrupt_handle())
    }

    /// Where session `id` of `kind` is, if it has been indexed.
    pub fn lookup(&self, kind: AgentKind, id: &SessionId) -> Result<Option<Indexed>> {
        let Some(kind) = kind.herdr_name() else {
            return Ok(None);
        };
        self.conn
            .query_row(
                "SELECT path, cwd, started, updated FROM sessions WHERE kind = ?1 AND id = ?2",
                (kind, id.as_str()),
                |row| {
                    Ok(Indexed {
                        path: PathBuf::from(row.get::<_, String>(0)?),
                        cwd: row.get::<_, Option<String>>(1)?.map(PathBuf::from),
                        started: row.get::<_, Option<i64>>(2)?.map(timestamp),
                        updated: timestamp(row.get(3)?),
                    })
                },
            )
            .optional()
            .map_err(|source| Error::sqlite("looking up a session in", source))
    }
}

/// Stops an [`Index`] call running on another thread, e.g. a search past
/// its deadline: the call fails with an [`Error::Sqlite`] whose source is
/// `SQLITE_INTERRUPT`. A call started after it is not affected.
pub struct Interrupt(rusqlite::InterruptHandle);

impl Interrupt {
    /// Interrupts the index's running call, if any.
    pub fn interrupt(&self) {
        self.0.interrupt();
    }
}

impl fmt::Debug for Interrupt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Interrupt").finish_non_exhaustive()
    }
}

/// `n` as SQLite stores integers, saturating.
fn int(n: u64) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

/// `at` in unix milliseconds (0 before the epoch).
fn millis(at: SystemTime) -> i64 {
    at.duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// A stored millisecond count as a timestamp.
fn timestamp(millis: i64) -> Timestamp {
    Timestamp::from_unix_millis(u64::try_from(millis).unwrap_or(0))
}
