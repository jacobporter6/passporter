//! Bringing the index up to date with the transcripts on disk.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior};
use transcripts::{Adapters, AgentAdapter, Harvested, Role, SessionFile};

use crate::error::{Error, Result};
use crate::{int, millis};

/// A file written more recently than this is left for a later sync: it is
/// probably a live session, still growing.
const SETTLE: Duration = Duration::from_secs(60);

/// Most bytes of one message indexed.
pub(crate) const MAX_ITEM_BYTES: usize = 8 * 1024;

/// The private-use characters [`snippet`](crate::search) marks matches
/// with. They are stripped from indexed text, so a transcript cannot fake
/// a mark.
pub(crate) const MARK_OPEN: char = '\u{E000}';
/// See [`MARK_OPEN`].
pub(crate) const MARK_CLOSE: char = '\u{E001}';

/// How much one [`Index::sync`](crate::Index::sync) may do. Files that are
/// unchanged, deferred or vanished cost nothing. A file is only started
/// before the deadline, and at most its first `max_file_bytes` are read, so
/// a sync ends at most one such read past the deadline. At least one
/// changed file is indexed when the deadline allows, even past `max_bytes`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budget {
    /// Most changed files read.
    pub max_files: usize,
    /// Most transcript bytes read, summed over the files.
    pub max_bytes: u64,
    /// Most bytes read from one file. Only the messages in a longer
    /// file's first `max_file_bytes` are indexed, and it is not read again
    /// until it changes.
    pub max_file_bytes: u64,
    /// No file is started after this.
    pub deadline: Instant,
}

/// What one [`Index::sync`](crate::Index::sync) did, in files.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SyncStats {
    /// (Re)indexed.
    pub indexed: usize,
    /// Unchanged since they were last read, or read and not indexed: not
    /// a resumable session, a copy of one indexed from a newer file, or
    /// unreadable. Either way, not read again until they change.
    pub skipped: usize,
    /// Gone from disk, so dropped from the index.
    pub removed: usize,
    /// Written too recently; left for a later sync.
    pub deferred: usize,
    /// The budget ran out with changed files left: sync again soon.
    pub more: bool,
}

/// What the index holds about one transcript file.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Known {
    kind: String,
    stamp: Stamp,
}

/// What tells whether a file changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    len: i64,
    mtime_ns: i64,
}

impl Stamp {
    fn of(file: &SessionFile) -> Self {
        let mtime_ns = file
            .modified
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX));
        Self {
            len: int(file.len),
            mtime_ns,
        }
    }
}

/// A changed file, to index.
struct Changed {
    adapter: Arc<dyn AgentAdapter>,
    kind: &'static str,
    path: String,
    file: SessionFile,
    /// Messages are read up to this byte: the file's length, at most
    /// [`Budget::max_file_bytes`].
    read_to: u64,
}

/// What became of one changed file.
enum Outcome {
    Indexed,
    /// Not indexed (not a resumable session, a copy of a session another
    /// file holds, or unreadable), and remembered as such until it changes.
    Passed,
}

/// [`Index::sync`](crate::Index::sync) at wall-clock time `now`.
pub(crate) fn sync(
    conn: &mut Connection,
    adapters: &Adapters,
    budget: &Budget,
    now: SystemTime,
) -> Result<SyncStats> {
    let mut stats = SyncStats::default();
    let mut listed = HashSet::new();
    let mut unlisted = HashSet::new();
    let mut found = Vec::new();
    for adapter in adapters.iter() {
        let Some(kind) = adapter.kind().herdr_name() else {
            continue;
        };
        match adapter.session_files() {
            Ok(files) => found.push((adapter, kind, files)),
            Err(err) => {
                // Keep what is indexed: the listing, not the files, failed.
                tracing::warn!(kind, %err, "history index: cannot list sessions");
                unlisted.insert(kind);
            }
        }
    }
    for (_, _, files) in &found {
        listed.extend(
            files
                .iter()
                .filter_map(|f| f.path.to_str().map(str::to_owned)),
        );
    }

    let tx = transaction(conn)?;
    for (path, row) in known(&tx)? {
        if !listed.contains(&path) && !unlisted.contains(row.kind.as_str()) {
            drop_path(&tx, &path)?;
            forget(&tx, &path)?;
            stats.removed += 1;
        }
    }
    // A copy passed over for a session no longer indexed gets its turn.
    tx.execute(
        "DELETE FROM unindexed WHERE id IS NOT NULL AND NOT EXISTS
         (SELECT 1 FROM sessions s WHERE s.kind = unindexed.kind AND s.id = unindexed.id)",
        [],
    )
    .map_err(|e| Error::sqlite("updating", e))?;
    commit(tx)?;

    let known = known(conn)?;
    let mut changed = Vec::new();
    for (adapter, kind, files) in found {
        for file in files {
            // Every id and path stored is text.
            let Some(path) = file.path.to_str().map(str::to_owned) else {
                stats.skipped += 1;
                continue;
            };
            if known
                .get(&path)
                .is_some_and(|k| k.stamp == Stamp::of(&file))
            {
                stats.skipped += 1;
            } else if now
                .duration_since(file.modified)
                .map_or(true, |age| age < SETTLE)
            {
                stats.deferred += 1;
            } else {
                changed.push(Changed {
                    adapter: Arc::clone(adapter),
                    kind,
                    path,
                    read_to: file.len.min(budget.max_file_bytes),
                    file,
                });
            }
        }
    }

    changed.sort_by_key(|c| std::cmp::Reverse(c.file.modified));
    let mut bytes = 0u64;
    for (files, next) in changed.into_iter().enumerate() {
        let over = files >= budget.max_files
            || (files > 0 && bytes.saturating_add(next.read_to) > budget.max_bytes)
            || Instant::now() >= budget.deadline;
        if over {
            stats.more = true;
            break;
        }
        bytes = bytes.saturating_add(next.read_to);
        match index_file(conn, &next)? {
            Outcome::Indexed => stats.indexed += 1,
            Outcome::Passed => stats.skipped += 1,
        }
    }
    Ok(stats)
}

/// What the index holds, by path: the stamp a file was indexed or passed
/// over at (the latter when both, as after a failed reread).
fn known(conn: &Connection) -> Result<HashMap<String, Known>> {
    let read = |e| Error::sqlite("reading", e);
    let mut known = HashMap::new();
    for table in ["sessions", "unindexed"] {
        let mut statement = conn
            .prepare(&format!("SELECT path, kind, len, mtime_ns FROM {table}"))
            .map_err(read)?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    Known {
                        kind: row.get(1)?,
                        stamp: Stamp {
                            len: row.get(2)?,
                            mtime_ns: row.get(3)?,
                        },
                    },
                ))
            })
            .map_err(read)?;
        for row in rows {
            let (path, row): (String, Known) = row.map_err(read)?;
            known.insert(path, row);
        }
    }
    Ok(known)
}

/// Replaces what the index holds for one changed file, in one transaction.
/// A file that is not indexed is remembered by its stamp, so it is not
/// read again until it changes. One that could not be read keeps what the
/// index had for it.
fn index_file(conn: &mut Connection, next: &Changed) -> Result<Outcome> {
    let adapter = next.adapter.as_ref();
    let session = match adapter.describe(&next.file) {
        Ok(session) => session,
        Err(err) => {
            tracing::warn!(kind = next.kind, %err, "history index: cannot describe a session");
            return pass_over(conn, next);
        }
    };
    let tx = transaction(conn)?;
    drop_path(&tx, &next.path)?;
    let Some(session) = session else {
        pass(&tx, next, None)?;
        commit(tx)?;
        return Ok(Outcome::Passed);
    };
    let write = |e| Error::sqlite("updating", e);
    let stamp = Stamp::of(&next.file);
    // The same session in two files (a copied transcript): the newer file
    // wins, and on a tie the one indexed already, so syncs never alternate.
    let other: Option<(i64, i64)> = tx
        .query_row(
            "SELECT rowid, mtime_ns FROM sessions WHERE kind = ?1 AND id = ?2",
            (next.kind, session.id.as_str()),
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(write)?;
    if let Some((rowid, other_mtime)) = other {
        if other_mtime >= stamp.mtime_ns {
            pass(&tx, next, Some(session.id.as_str()))?;
            commit(tx)?;
            return Ok(Outcome::Passed);
        }
        tx.execute(
            "INSERT OR REPLACE INTO unindexed (path, kind, id, len, mtime_ns)
             SELECT path, kind, id, len, mtime_ns FROM sessions WHERE rowid = ?1",
            [rowid],
        )
        .map_err(write)?;
        drop_session(&tx, rowid)?;
    }
    forget(&tx, &next.path)?;
    tx.execute(
        "INSERT INTO sessions (kind, id, path, cwd, started, updated, len, mtime_ns)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        (
            next.kind,
            session.id.as_str(),
            &next.path,
            session.cwd.as_deref().and_then(|cwd| cwd.to_str()),
            session.started.map(|at| int(at.unix_millis())),
            millis(next.file.modified),
            stamp.len,
            stamp.mtime_ns,
        ),
    )
    .map_err(write)?;
    let rowid = tx.last_insert_rowid();
    let mut failed = None;
    let read = {
        let mut insert = tx
            .prepare(
                "INSERT INTO items (session, cursor, turn, role, at, text)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )
            .map_err(write)?;
        // Up to the length listed (matching the stamp stored), or the
        // per-file cap: a longer file's head is indexed, its rest never.
        transcripts::each_item(adapter, &next.file.path, next.read_to, |item| {
            if failed.is_none()
                && let Err(err) = insert_item(&mut insert, rowid, &item)
            {
                failed = Some(err);
            }
        })
    };
    if let Some(err) = failed {
        return Err(write(err));
    }
    if let Err(err) = read {
        tracing::warn!(kind = next.kind, %err, "history index: cannot read a session");
        drop(tx);
        // Without the id: an unreadable file stays passed over until it
        // changes, not only while its session is indexed from a copy.
        return pass_over(conn, next);
    }
    commit(tx)?;
    Ok(Outcome::Indexed)
}

/// Remembers `next` as passed over (unreadable) at its current stamp, in a
/// transaction of its own, leaving any rows indexed from it before.
fn pass_over(conn: &mut Connection, next: &Changed) -> Result<Outcome> {
    let tx = transaction(conn)?;
    pass(&tx, next, None)?;
    commit(tx)?;
    Ok(Outcome::Passed)
}

/// Records `next` as not indexed at its current stamp; `id` is the session
/// it holds, when it is a copy of one indexed from another file.
fn pass(tx: &Transaction<'_>, next: &Changed, id: Option<&str>) -> Result<()> {
    let stamp = Stamp::of(&next.file);
    tx.execute(
        "INSERT OR REPLACE INTO unindexed (path, kind, id, len, mtime_ns)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        (&next.path, next.kind, id, stamp.len, stamp.mtime_ns),
    )
    .map_err(|e| Error::sqlite("updating", e))?;
    Ok(())
}

/// Forgets that `path` was passed over.
fn forget(tx: &Transaction<'_>, path: &str) -> Result<()> {
    tx.execute("DELETE FROM unindexed WHERE path = ?1", [path])
        .map_err(|e| Error::sqlite("updating", e))?;
    Ok(())
}

/// Stores one message, cleaned (see [`clean`]); an empty one is not
/// stored.
fn insert_item(
    insert: &mut rusqlite::Statement<'_>,
    session: i64,
    item: &Harvested,
) -> rusqlite::Result<()> {
    let text = clean(&item.text);
    if text.trim().is_empty() {
        return Ok(());
    }
    let role = match item.role {
        Role::User => "user",
        Role::Assistant => "assistant",
    };
    insert.execute((
        session,
        int(item.cursor.0),
        i64::from(item.turn.0),
        role,
        item.at.map(|at| int(at.unix_millis())),
        text,
    ))?;
    Ok(())
}

/// `text` without the mark characters, cut to at most [`MAX_ITEM_BYTES`]
/// on a character boundary.
pub(crate) fn clean(text: &str) -> String {
    let mut out = String::with_capacity(text.len().min(MAX_ITEM_BYTES));
    for c in text.chars().filter(|&c| c != MARK_OPEN && c != MARK_CLOSE) {
        if out.len() + c.len_utf8() > MAX_ITEM_BYTES {
            break;
        }
        out.push(c);
    }
    out
}

/// Starts a write transaction. It takes the write lock up front
/// (`IMMEDIATE`), so waiting for another connection's write goes through
/// the busy timeout: a deferred one that read first could not upgrade to
/// a write once that other write committed (`SQLITE_BUSY_SNAPSHOT`).
fn transaction(conn: &mut Connection) -> Result<Transaction<'_>> {
    conn.transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| Error::sqlite("starting a transaction on", e))
}

fn commit(tx: Transaction<'_>) -> Result<()> {
    tx.commit().map_err(|e| Error::sqlite("updating", e))
}

/// Drops the session indexed from `path`, if any, with its messages.
fn drop_path(tx: &Transaction<'_>, path: &str) -> Result<()> {
    let rowid: Option<i64> = tx
        .query_row(
            "SELECT rowid FROM sessions WHERE path = ?1",
            [path],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| Error::sqlite("updating", e))?;
    match rowid {
        Some(rowid) => drop_session(tx, rowid),
        None => Ok(()),
    }
}

/// Drops session `rowid` and its messages (the trigger drops them from
/// the full-text index).
fn drop_session(tx: &Transaction<'_>, rowid: i64) -> Result<()> {
    let write = |e| Error::sqlite("updating", e);
    tx.execute("DELETE FROM items WHERE session = ?1", [rowid])
        .map_err(write)?;
    tx.execute("DELETE FROM sessions WHERE rowid = ?1", [rowid])
        .map_err(write)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleaning_strips_marks_and_caps_on_a_char_boundary() {
        assert_eq!(clean("a\u{E000}b\u{E001}c"), "abc");
        let long = "é".repeat(MAX_ITEM_BYTES);
        let cleaned = clean(&long);
        assert_eq!(cleaned.len(), MAX_ITEM_BYTES);
        assert_eq!(clean(&format!("x{long}")).len(), MAX_ITEM_BYTES - 1);
    }
}
