//! Read-only readers of past sessions' transcripts.
//!
//! Separate from the live [`Threads`](crate::threads::Threads): these
//! readers are never polled and nothing they read is published. A reader
//! is refreshed when a page is asked of it, kept for
//! [`IDLE_TTL`] after its last use, and at most [`MAX_READERS`] are held,
//! the least recently used going first.

use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use protocol::{FindWords, SessionRef, ThreadCursor, ThreadMatches, ThreadPage};
use transcripts::{AgentAdapter, Thread, TranscriptReader, Window};

use crate::threads::find_in;

/// Most readers held at once.
pub(super) const MAX_READERS: usize = 3;

/// A reader not asked for a page for this long is dropped.
pub(super) const IDLE_TTL: Duration = Duration::from_mins(5);

/// What one reader keeps in memory: more than a live thread, since a
/// past session is read whole.
const WINDOW: Window = Window {
    max_items: 50_000,
    max_bytes: 64 * 1024 * 1024,
    max_pending: 64,
    max_pending_age: 2_000,
};

/// The held readers.
pub(super) struct Archive {
    /// Random per process, so a restart changes every epoch; `-archive`
    /// keeps them apart from live threads' epochs.
    epoch_boot: String,
    page_limit: usize,
    held: Mutex<Vec<Held>>,
}

/// One held reader.
struct Held {
    session: SessionRef,
    /// The file `reader` reads, so finding a held reader never waits on
    /// its lock.
    path: PathBuf,
    reader: Arc<Mutex<TranscriptReader>>,
    used: Instant,
}

impl Archive {
    /// No readers yet; pages of at most `page_limit` items.
    pub(super) fn new(page_limit: usize) -> Self {
        let boot = RandomState::new().hash_one((std::process::id(), SystemTime::now()));
        Self {
            epoch_boot: format!("{boot:016x}-archive"),
            page_limit: page_limit.max(1),
            held: Mutex::new(Vec::new()),
        }
    }

    fn held(&self) -> MutexGuard<'_, Vec<Held>> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The reader of `session` at `path`: the held one if it reads that
    /// file, else a new one (evicting idle and least recently used ones).
    fn reader(
        &self,
        adapter: &dyn AgentAdapter,
        session: &SessionRef,
        path: PathBuf,
        now: Instant,
    ) -> Arc<Mutex<TranscriptReader>> {
        let mut held = self.held();
        retain_fresh(&mut held, now);
        if let Some(found) = held
            .iter_mut()
            .find(|h| h.session == *session && h.path == path)
        {
            found.used = now;
            return Arc::clone(&found.reader);
        }
        held.retain(|h| h.session != *session);
        while held.len() >= MAX_READERS {
            let Some(oldest) = held
                .iter()
                .enumerate()
                .min_by_key(|(_, h)| h.used)
                .map(|(i, _)| i)
            else {
                break;
            };
            held.swap_remove(oldest);
        }
        let reader = Arc::new(Mutex::new(adapter.reader(path.clone()).with_window(WINDOW)));
        held.push(Held {
            session: session.clone(),
            path,
            reader: Arc::clone(&reader),
            used: now,
        });
        reader
    }

    /// Drops the readers idle for [`IDLE_TTL`] at `now`, so their memory
    /// goes back without waiting for the next page.
    pub(super) fn sweep(&self, now: Instant) {
        retain_fresh(&mut self.held(), now);
    }

    /// A page of `session`'s transcript at `path` after `since`, read up to
    /// date first: at most `limit` items (capped). `None` when it cannot be
    /// read (logged). Blocking.
    pub(super) fn page(
        &self,
        adapter: &dyn AgentAdapter,
        session: &SessionRef,
        path: PathBuf,
        since: ThreadCursor,
        limit: Option<usize>,
    ) -> Option<ThreadPage> {
        let limit = limit.unwrap_or(self.page_limit).clamp(1, self.page_limit);
        self.read(adapter, session, path, |thread| ThreadPage {
            inferred: false,
            ..thread.page(thread.epoch(&self.epoch_boot), since, limit)
        })
    }

    /// The items of `session`'s transcript at `path` that `words` match,
    /// read up to date first, numbered as its pages are. `None` when it
    /// cannot be read (logged). Blocking.
    pub(super) fn find(
        &self,
        adapter: &dyn AgentAdapter,
        session: &SessionRef,
        path: PathBuf,
        words: &FindWords,
    ) -> Option<ThreadMatches> {
        self.read(adapter, session, path, |thread| find_in(thread, words))
    }

    /// `read` of `session`'s thread at `path`, read up to date first.
    /// `None` when it cannot be read (logged; its reader is dropped).
    fn read<T>(
        &self,
        adapter: &dyn AgentAdapter,
        session: &SessionRef,
        path: PathBuf,
        read: impl FnOnce(&Thread) -> T,
    ) -> Option<T> {
        let reader = self.reader(adapter, session, path, Instant::now());
        let mut reader = reader.lock().unwrap_or_else(PoisonError::into_inner);
        if let Err(error) = reader.refresh() {
            tracing::warn!(%error, kind = session.kind.as_str(), "past transcript unreadable");
            drop(reader);
            self.held().retain(|h| h.session != *session);
            return None;
        }
        Some(read(reader.thread()))
    }

    /// How many readers are held.
    #[cfg(test)]
    fn len(&self) -> usize {
        self.held().len()
    }
}

/// Keeps the readers of `held` used within [`IDLE_TTL`] of `now`.
fn retain_fresh(held: &mut Vec<Held>, now: Instant) {
    held.retain(|h| now.saturating_duration_since(h.used) < IDLE_TTL);
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use protocol::{SessionId, SpawnKind};
    use transcripts::claude::ClaudeAdapter;

    use super::*;

    fn session(id: &str) -> SessionRef {
        SessionRef {
            kind: SpawnKind::Claude,
            id: SessionId::new(id).expect("id"),
        }
    }

    fn transcript(dir: &Path, id: &str, text: &str) -> PathBuf {
        let path = dir.join(format!("{id}.jsonl"));
        let line = serde_json::json!({
            "type": "user",
            "uuid": format!("u-{id}"),
            "sessionId": id,
            "timestamp": "2026-11-08T13:45:33.000Z",
            "message": {"role": "user", "content": text},
        });
        fs::write(&path, format!("{line}\n")).expect("write");
        path
    }

    #[test]
    fn at_most_three_readers_are_held_least_recent_going_first() {
        let tmp = tempfile::tempdir().expect("tmp");
        let adapter = ClaudeAdapter::new(tmp.path());
        let archive = Archive::new(100);
        let start = Instant::now();
        for (n, id) in ["a", "b", "c", "d"].into_iter().enumerate() {
            let path = transcript(tmp.path(), id, "hello");
            let at = start + Duration::from_secs(u64::try_from(n).expect("n"));
            let _ = archive.reader(&adapter, &session(id), path, at);
        }
        assert_eq!(archive.len(), MAX_READERS);
        assert!(
            !archive.held().iter().any(|h| h.session == session("a")),
            "the least recently used went"
        );
        let later = start + Duration::from_secs(4) + IDLE_TTL;
        let path = transcript(tmp.path(), "e", "hello");
        let _ = archive.reader(&adapter, &session("e"), path, later);
        assert_eq!(archive.len(), 1, "idle readers are dropped");
    }

    #[test]
    fn a_sweep_drops_idle_readers_without_another_page() {
        let tmp = tempfile::tempdir().expect("tmp");
        let adapter = ClaudeAdapter::new(tmp.path());
        let archive = Archive::new(100);
        let start = Instant::now();
        let path = transcript(tmp.path(), "a", "hello");
        let _ = archive.reader(&adapter, &session("a"), path, start);
        archive.sweep(start + IDLE_TTL / 2);
        assert_eq!(archive.len(), 1, "a recently used reader stays");
        archive.sweep(start + IDLE_TTL);
        assert_eq!(archive.len(), 0, "an idle reader goes");
    }

    #[test]
    fn a_held_reader_of_another_file_is_replaced() {
        let tmp = tempfile::tempdir().expect("tmp");
        let adapter = ClaudeAdapter::new(tmp.path());
        let archive = Archive::new(100);
        let start = Instant::now();
        let first = transcript(tmp.path(), "a", "hello");
        let moved = tmp.path().join("moved.jsonl");
        fs::copy(&first, &moved).expect("copy");
        let one = archive.reader(&adapter, &session("a"), first.clone(), start);
        let same = archive.reader(&adapter, &session("a"), first, start);
        assert!(Arc::ptr_eq(&one, &same));
        let other = archive.reader(&adapter, &session("a"), moved, start);
        assert!(!Arc::ptr_eq(&one, &other));
        assert_eq!(archive.len(), 1);
    }

    #[test]
    fn pages_come_from_an_archive_epoch_and_are_never_inferred() {
        let tmp = tempfile::tempdir().expect("tmp");
        let adapter = ClaudeAdapter::new(tmp.path());
        let archive = Archive::new(100);
        let path = transcript(tmp.path(), "a", "the needle");
        let page = archive
            .page(&adapter, &session("a"), path, ThreadCursor(0), None)
            .expect("page");
        assert!(page.epoch.0.contains("-archive"), "{}", page.epoch.0);
        assert!(!page.inferred);
        assert_ne!(page.items, []);
    }
}
