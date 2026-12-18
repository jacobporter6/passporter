//! Past agent sessions: the search index kept up to date in the
//! background, and the read-only threads of indexed sessions.
//!
//! - [`HistorySettings`]: `[history]` plus test pacing.
//! - `History`: the open [`Index`], the transcript [`Adapters`] of the
//!   spawnable kinds (the only ones the wire can name) and the `archive`
//!   of read-only readers. Built at start when `[history]` is enabled and
//!   the index opens; otherwise the routes answer 404 and the bridge runs
//!   on without it.
//! - The index file has three connections (it is in WAL mode, so readers
//!   never wait for the writer): one syncs, one serves lookups (thread
//!   pages, resume), one searches. A search is bounded by
//!   [`HistorySettings::search_time`] and gives way to a newer one, so
//!   searches typed in quick succession never queue up behind each other
//!   and never hold up a page, a resume or a sync.
//! - The indexer task syncs the index shortly after start, then every
//!   `reindex_secs`, in budgeted batches back to back while one says there
//!   is more. A search never syncs.
//! - `router`: `GET /v1/history?q=&kind=&limit=`,
//!   `GET /v1/history/{kind}/{id}/thread?since=&limit=` and
//!   `GET /v1/history/{kind}/{id}/find?q=`, all app scope only (they are
//!   not car routes).
//!
//! A session's transcript path comes only from [`Index::lookup`] and is
//! opened only when its adapter [`owns`](transcripts::AgentAdapter::owns)
//! it. Paths never go on the wire: a hit names its project by the last
//! component of its folder, sanitized like a live agent's labels.

mod archive;
mod routes;

use std::fs::DirBuilder;
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use protocol::{
    AgentKind, FindWords, HistoryHit, HistoryHits, HistoryQuery, SessionRef, SpawnKind,
    ThreadCursor, ThreadMatches, ThreadPage,
};
use rusqlite::ErrorCode;
use session_index::{Budget, Hit, Index, Indexed, Interrupt};
use tokio::task::JoinHandle;
use transcripts::{Adapters, AgentAdapter, SessionId};

use self::archive::Archive;
use crate::config::HistoryConfig;
use crate::registry::sanitize_label;
use crate::shutdown::Shutdown;

pub(crate) use self::routes::router;

/// How many hits a search returns when it does not say.
const DEFAULT_LIMIT: u16 = 20;

/// The pause between two sync batches when the last one ran out of
/// budget.
const BATCH_PAUSE: Duration = Duration::from_millis(200);

/// How often idle archive readers are dropped.
const SWEEP_EVERY: Duration = Duration::from_mins(1);

/// Past-session search and reading (`[history]`).
#[derive(Debug, Clone)]
pub struct HistorySettings {
    /// The `[history]` table.
    pub config: HistoryConfig,
    /// How long after start the first sync runs.
    pub first_sync_after: Duration,
    /// What one sync batch may do.
    pub batch: SyncBatch,
    /// The longest a search may run (or wait for an earlier one) before it
    /// is stopped and answered 503. Keep it under the server's request
    /// timeout, so a request that times out never leaves a search running.
    pub search_time: Duration,
}

impl HistorySettings {
    /// `config`, with the first sync five seconds after start, the default
    /// [`SyncBatch`] and searches stopped after ten seconds.
    #[must_use]
    pub fn new(config: HistoryConfig) -> Self {
        Self {
            config,
            first_sync_after: Duration::from_secs(5),
            batch: SyncBatch::default(),
            search_time: Duration::from_secs(10),
        }
    }
}

/// The budget of one sync batch. When it runs out the indexer pauses
/// briefly, so lookups and searches see the progress, then runs another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncBatch {
    /// Most changed files read.
    pub max_files: usize,
    /// Most transcript bytes read, summed over the files.
    pub max_bytes: u64,
    /// Most bytes read from one transcript. Only the messages in a longer
    /// transcript's head are searchable.
    pub max_file_bytes: u64,
    /// No file is started after this long.
    pub time: Duration,
}

impl Default for SyncBatch {
    /// 256 files, 64 MiB (also per file), two seconds.
    fn default() -> Self {
        Self {
            max_files: 256,
            max_bytes: 64 * 1024 * 1024,
            max_file_bytes: 64 * 1024 * 1024,
            time: Duration::from_secs(2),
        }
    }
}

/// Where the index stands, as the last sync left it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum SyncState {
    /// Still going through the changed files: searches may miss some.
    Pending,
    /// Every changed file went in at the last sync.
    Current,
    /// The last sync failed: what the index holds may be stale, but no
    /// indexing is going on until the next sync.
    Failed,
}

impl SyncState {
    fn from_u8(raw: u8) -> Self {
        match raw {
            0 => Self::Pending,
            1 => Self::Current,
            _ => Self::Failed,
        }
    }

    /// The state after a batch that left `batch`: a batch with more to do
    /// only makes a failed index pending again, never a current one (a
    /// periodic sync of many changes is not "indexing").
    fn after(self, batch: Self) -> Self {
        match (self, batch) {
            (Self::Current, Self::Pending) => Self::Current,
            (_, next) => next,
        }
    }
}

/// Why a search has no answer.
#[derive(Debug, thiserror::Error)]
pub(crate) enum SearchError {
    /// A newer search came in while this one waited for the index.
    #[error("a newer search replaced it")]
    Superseded,
    /// It ran out of [`HistorySettings::search_time`].
    #[error("it ran out of time")]
    TimedOut,
    /// The index failed.
    #[error(transparent)]
    Index(#[from] session_index::Error),
    /// The blocking task running it failed.
    #[error("its task failed: {0}")]
    Task(#[from] tokio::task::JoinError),
}

/// The history service: the index, the adapters it was built from, and
/// the read-only readers of past sessions.
pub(crate) struct History {
    settings: HistorySettings,
    /// The connection that syncs.
    writer: Mutex<Index>,
    /// The connection that serves [`lookup`](Self::lookup).
    reader: Mutex<Index>,
    /// The connection that searches.
    searcher: Mutex<Index>,
    /// Stops the search running on `searcher`.
    stop_search: Interrupt,
    /// The number of the newest search.
    searches: AtomicU64,
    /// The number of the search running on `searcher`, if any. Held while
    /// interrupting, so only that search is stopped.
    running: Mutex<Option<u64>>,
    adapters: Adapters,
    archive: Archive,
    /// A [`SyncState`].
    sync_state: AtomicU8,
}

impl std::fmt::Debug for History {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("History")
            .field("index", &self.settings.config.index)
            .finish_non_exhaustive()
    }
}

/// Locks `mutex`, through poisoning.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl History {
    /// Opens the index of `settings` over the spawnable kinds of
    /// `adapters`, off the async threads; pages of past threads hold at
    /// most `page_limit` items. `None` when `[history]` is off or the
    /// index cannot be opened (logged: the bridge runs on without
    /// history).
    pub(crate) async fn open(
        settings: HistorySettings,
        adapters: Adapters,
        page_limit: usize,
    ) -> Option<Arc<Self>> {
        if !settings.config.enabled {
            return None;
        }
        let path = settings.config.index.clone();
        let opened = tokio::task::spawn_blocking(move || open_connections(&path)).await;
        let [writer, reader, searcher] = match opened {
            Ok(Ok(connections)) => connections,
            Ok(Err(error)) => {
                tracing::error!(%error, "history index unusable: search and resume are off");
                return None;
            }
            Err(error) => {
                tracing::error!(%error, "history index open task failed");
                return None;
            }
        };
        Some(Arc::new(Self {
            settings,
            stop_search: searcher.interrupt_handle(),
            writer: Mutex::new(writer),
            reader: Mutex::new(reader),
            searcher: Mutex::new(searcher),
            searches: AtomicU64::new(0),
            running: Mutex::new(None),
            adapters: spawnable(&adapters),
            archive: Archive::new(page_limit),
            sync_state: AtomicU8::new(SyncState::Pending as u8),
        }))
    }

    /// The `[history]` table it runs with.
    pub(crate) fn config(&self) -> &HistoryConfig {
        &self.settings.config
    }

    /// The adapter of `kind`'s transcripts, if it has one.
    pub(crate) fn adapter(&self, kind: SpawnKind) -> Option<&Arc<dyn AgentAdapter>> {
        self.adapters.get(AgentKind::from(kind))
    }

    /// Where the index says `session`'s transcript is. `None` when it is
    /// not indexed (or the index fails, which is logged). The path still
    /// has to pass its adapter's `owns` before it is opened. Blocking, but
    /// never behind a search or a sync.
    pub(crate) fn lookup(&self, session: &SessionRef) -> Option<Indexed> {
        let id = SessionId::new(session.id.as_str()).ok()?;
        match lock(&self.reader).lookup(AgentKind::from(session.kind), &id) {
            Ok(found) => found,
            Err(error) => {
                tracing::warn!(%error, "history lookup failed");
                None
            }
        }
    }

    /// Whether a sync is still going through the changed files for the
    /// first time (or again, after a failed one).
    fn indexing(&self) -> bool {
        SyncState::from_u8(self.sync_state.load(Ordering::Acquire)) == SyncState::Pending
    }

    /// The sessions matching `query`, ranked as [`HistoryHits::hits`]
    /// says. A search that a newer one replaces while it waits, or that
    /// runs out of
    /// [`HistorySettings::search_time`], is stopped; so is one whose
    /// caller goes away (e.g. its request timed out).
    pub(crate) async fn search(
        self: Arc<Self>,
        query: HistoryQuery,
    ) -> Result<HistoryHits, SearchError> {
        let ticket = self.searches.fetch_add(1, Ordering::AcqRel) + 1;
        let stop = StopOnDrop {
            history: Arc::clone(&self),
            ticket,
        };
        let this = Arc::clone(&self);
        let run = tokio::task::spawn_blocking(move || this.search_blocking(&query, ticket));
        let answer = match tokio::time::timeout(self.settings.search_time, run).await {
            Ok(Ok(answer)) => answer,
            Ok(Err(error)) => Err(error.into()),
            Err(_) => Err(SearchError::TimedOut),
        };
        drop(stop);
        answer
    }

    /// Search number `ticket`, unless a newer one has come in by the time
    /// it has the index. Blocking.
    fn search_blocking(
        &self,
        query: &HistoryQuery,
        ticket: u64,
    ) -> Result<HistoryHits, SearchError> {
        let index = lock(&self.searcher);
        if self.searches.load(Ordering::Acquire) != ticket {
            return Err(SearchError::Superseded);
        }
        *lock(&self.running) = Some(ticket);
        // Read before searching: a sync that finishes during the search
        // must not mark hits read before it as complete.
        let indexing = self.indexing();
        let limit = query.limit.unwrap_or(DEFAULT_LIMIT);
        let found = index.search(
            query.q.as_str(),
            query.kind.map(AgentKind::from),
            usize::from(limit),
        );
        *lock(&self.running) = None;
        drop(index);
        let found = found.map_err(|error| {
            if interrupted(&error) {
                SearchError::TimedOut
            } else {
                SearchError::Index(error)
            }
        })?;
        Ok(HistoryHits {
            hits: found.into_iter().filter_map(wire_hit).collect(),
            indexing,
        })
    }

    /// Stops search `ticket` if it is running.
    fn stop_search(&self, ticket: u64) {
        let running = lock(&self.running);
        if *running == Some(ticket) {
            self.stop_search.interrupt();
        }
    }

    /// A page of `session`'s thread after `since`: `None` when it is not
    /// indexed, its adapter does not own the indexed path, or it cannot
    /// be read. Blocking.
    pub(crate) fn page(
        &self,
        session: &SessionRef,
        since: ThreadCursor,
        limit: Option<usize>,
    ) -> Option<ThreadPage> {
        let adapter = self.adapter(session.kind)?;
        let indexed = self.lookup(session)?;
        if !adapter.owns(&indexed.path) {
            tracing::warn!(kind = session.kind.as_str(), "indexed transcript refused");
            return None;
        }
        self.archive
            .page(adapter.as_ref(), session, indexed.path, since, limit)
    }

    /// The items of `session`'s thread that `words` match, numbered as its
    /// pages are: `None` when it is not indexed, its adapter does not own
    /// the indexed path, or it cannot be read. Blocking.
    pub(crate) fn find(&self, session: &SessionRef, words: &FindWords) -> Option<ThreadMatches> {
        let adapter = self.adapter(session.kind)?;
        let indexed = self.lookup(session)?;
        if !adapter.owns(&indexed.path) {
            tracing::warn!(kind = session.kind.as_str(), "indexed transcript refused");
            return None;
        }
        self.archive
            .find(adapter.as_ref(), session, indexed.path, words)
    }

    /// One budgeted sync; whether it left changed files for another.
    /// Blocking.
    fn sync_batch(&self) -> bool {
        let batch = self.settings.batch;
        let budget = Budget {
            max_files: batch.max_files,
            max_bytes: batch.max_bytes,
            max_file_bytes: batch.max_file_bytes,
            deadline: Instant::now() + batch.time,
        };
        let synced = lock(&self.writer).sync(&self.adapters, budget);
        match synced {
            Ok(stats) => {
                if stats.indexed + stats.removed > 0 {
                    tracing::info!(
                        indexed = stats.indexed,
                        removed = stats.removed,
                        deferred = stats.deferred,
                        more = stats.more,
                        "history index synced"
                    );
                }
                self.settle(if stats.more {
                    SyncState::Pending
                } else {
                    SyncState::Current
                });
                stats.more
            }
            Err(error) => {
                tracing::warn!(%error, "history index sync failed");
                self.settle(SyncState::Failed);
                false
            }
        }
    }

    /// Records what the last sync batch left (see [`SyncState::after`]).
    fn settle(&self, batch: SyncState) {
        let _ = self
            .sync_state
            .try_update(Ordering::AcqRel, Ordering::Acquire, |raw| {
                Some(SyncState::from_u8(raw).after(batch) as u8)
            });
    }

    /// Keeps the index up to date until `shutdown`: a first sync
    /// [`HistorySettings::first_sync_after`] start, then one every
    /// `reindex_secs`, batches back to back while there is more. Idle
    /// archive readers are dropped every [`SWEEP_EVERY`] in between.
    pub(crate) fn spawn_indexer(self: &Arc<Self>, mut shutdown: Shutdown) -> JoinHandle<()> {
        let this = Arc::clone(self);
        tokio::spawn(async move {
            let mut next = tokio::time::Instant::now() + this.settings.first_sync_after;
            let mut sweep = tokio::time::interval(SWEEP_EVERY);
            sweep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    () = tokio::time::sleep_until(next) => {}
                    _ = sweep.tick() => {
                        this.archive.sweep(Instant::now());
                        continue;
                    }
                    () = shutdown.wait() => break,
                }
                let batch = Arc::clone(&this);
                let more = tokio::task::spawn_blocking(move || batch.sync_batch())
                    .await
                    .unwrap_or(false);
                let wait = if more {
                    BATCH_PAUSE
                } else {
                    this.settings.config.reindex_every
                };
                next = tokio::time::Instant::now() + wait;
            }
        })
    }
}

/// Stops its search when dropped, unless it is over: a search whose
/// caller timed out or went away lets go of the index.
struct StopOnDrop {
    history: Arc<History>,
    ticket: u64,
}

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.history.stop_search(self.ticket);
    }
}

/// Whether `error` is a call stopped by an [`Interrupt`].
fn interrupted(error: &session_index::Error) -> bool {
    matches!(
        error,
        session_index::Error::Sqlite { source, .. }
            if source.sqlite_error_code() == Some(ErrorCode::OperationInterrupted)
    )
}

/// The adapters of `adapters` whose kind is spawnable: history search and
/// resume cover only kinds the wire can name, so no other kind is indexed
/// or takes a search's places.
fn spawnable(adapters: &Adapters) -> Adapters {
    adapters
        .iter()
        .filter(|adapter| spawn_kind(adapter.kind()).is_some())
        .fold(Adapters::default(), |kept, adapter| {
            kept.with(Arc::clone(adapter))
        })
}

/// The spawnable kind `kind` is, if any.
fn spawn_kind(kind: AgentKind) -> Option<SpawnKind> {
    SpawnKind::ALL
        .into_iter()
        .find(|spawn| AgentKind::from(*spawn) == kind)
}

/// Opens the index at `path` three times (see the module docs): once to
/// make (or rebuild) it, in its directory (private), then for lookups and
/// for searches.
fn open_connections(path: &Path) -> session_index::Result<[Index; 3]> {
    let writer = open_index(path)?;
    Ok([writer, Index::open(path)?, Index::open(path)?])
}

/// Opens the index at `path`, making its directory (private) first.
fn open_index(path: &Path) -> session_index::Result<Index> {
    if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(|source: io::Error| session_index::Error::Io {
                action: "creating the directory of",
                path: path.to_path_buf(),
                source,
            })?;
    }
    Index::open(path)
}

/// `hit` as the wire shows it: the project as a display name, never a
/// path. `None` for a kind the phone cannot name (none is indexed).
fn wire_hit(hit: Hit) -> Option<HistoryHit> {
    let kind = spawn_kind(hit.kind)?;
    let id = protocol::SessionId::new(hit.id.as_str()).ok()?;
    Some(HistoryHit {
        session: SessionRef { kind, id },
        project: project_name(hit.cwd.as_deref()),
        started: hit.started,
        updated: hit.updated,
        snippet: hit.snippet,
        marks: hit.marks,
        cursor: hit.cursor,
        turn: hit.turn,
        more: hit.more,
    })
}

/// The last component of `cwd` as a label (untrusted, like any name a
/// repo shapes: sanitized and capped), or nothing when it is unknown.
fn project_name(cwd: Option<&Path>) -> String {
    cwd.and_then(Path::file_name)
        .map(|name| sanitize_label(&name.to_string_lossy()))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::mpsc;
    use std::time::SystemTime;

    use protocol::SearchText;
    use serde_json::json;
    use tempfile::TempDir;
    use transcripts::claude::ClaudeAdapter;
    use transcripts::{LiveLookup, LiveWant, PastSession, ResumableId, SessionFile, Thread};

    use super::*;

    /// A Claude adapter that says it reads another, unspawnable kind.
    #[derive(Debug)]
    struct AsPi(ClaudeAdapter);

    impl AgentAdapter for AsPi {
        fn kind(&self) -> AgentKind {
            AgentKind::Pi
        }

        fn root(&self) -> &Path {
            self.0.root()
        }

        fn thread(&self) -> Thread {
            self.0.thread()
        }

        fn live(&self, want: LiveWant) -> Box<dyn LiveLookup> {
            self.0.live(want)
        }

        fn session_files(&self) -> transcripts::Result<Vec<SessionFile>> {
            self.0.session_files()
        }

        fn describe(&self, file: &SessionFile) -> transcripts::Result<Option<PastSession>> {
            self.0.describe(file)
        }

        fn resume_args(&self, id: &ResumableId) -> Vec<String> {
            self.0.resume_args(id)
        }
    }

    /// Writes a settled Claude session `n` under `root` whose one message
    /// says `text`.
    fn claude_session(root: &Path, n: u32, text: &str) {
        let path = root
            .join("-home-me-git-alpha")
            .join(format!("{}.jsonl", session_id(n)));
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        let line = json!({"type": "user", "cwd": "/home/me/git/alpha",
            "timestamp": "2026-11-08T13:45:33.000Z",
            "message": {"role": "user", "content": text}});
        fs::write(&path, format!("{line}\n")).expect("write");
        let file = fs::File::options().write(true).open(&path).expect("open");
        file.set_modified(SystemTime::now() - Duration::from_hours(1))
            .expect("mtime");
    }

    /// The id of test session `n`.
    fn session_id(n: u32) -> String {
        format!("00000000-0000-4000-8000-{n:012}")
    }

    /// A history over `adapters`, its index in `dir`.
    async fn history(dir: &Path, adapters: Adapters) -> Arc<History> {
        history_with(dir, adapters, |_| {}).await
    }

    /// [`history`], with its settings changed by `tune`.
    async fn history_with(
        dir: &Path,
        adapters: Adapters,
        tune: impl FnOnce(&mut HistorySettings),
    ) -> Arc<History> {
        let mut settings = HistorySettings::new(HistoryConfig {
            enabled: true,
            index: dir.join("state").join("history.sqlite"),
            reindex_every: Duration::from_secs(3600),
            resume: true,
            resume_outside_projects: false,
        });
        tune(&mut settings);
        History::open(settings, adapters, 100).await.expect("opens")
    }

    /// The search connection of `history`, held on another thread until
    /// the sender is dropped (a guard held across an await would block
    /// the runtime).
    fn hold_searcher(history: &Arc<History>) -> (mpsc::Sender<()>, std::thread::JoinHandle<()>) {
        let (held_tx, held_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let holder = Arc::clone(history);
        let thread = std::thread::spawn(move || {
            let _searching = lock(&holder.searcher);
            let _ = held_tx.send(());
            let _ = release_rx.recv();
        });
        held_rx.recv().expect("held");
        (release_tx, thread)
    }

    fn query(q: &str, limit: Option<u16>) -> HistoryQuery {
        HistoryQuery {
            q: SearchText::new(q).expect("text"),
            kind: None,
            limit,
        }
    }

    /// `n` Claude sessions saying `text` under a fresh root in `dir`.
    fn claude_tree(dir: &TempDir, name: &str, sessions: &[(u32, &str)]) -> ClaudeAdapter {
        let root = dir.path().join(name);
        for (n, text) in sessions {
            claude_session(&root, *n, text);
        }
        ClaudeAdapter::new(root)
    }

    #[tokio::test]
    async fn a_failing_sync_stops_claiming_to_index() {
        let dir = tempfile::tempdir().expect("tmp");
        let claude = claude_tree(&dir, "projects", &[(1, "the zebra")]);
        let history = history(dir.path(), Adapters::default().with(Arc::new(claude))).await;
        assert!(history.indexing(), "nothing synced yet");

        // Something else breaks the index under it.
        let broken = rusqlite::Connection::open(&history.settings.config.index).expect("open");
        broken
            .execute_batch("DROP TABLE unindexed; DROP TABLE items; DROP TABLE sessions;")
            .expect("drop");
        drop(broken);
        assert!(!history.sync_batch());
        assert!(!history.indexing(), "a failed sync is not indexing");
    }

    #[test]
    fn the_sync_state_follows_every_batch() {
        use SyncState::{Current, Failed, Pending};
        for (from, batch, want) in [
            (Pending, Pending, Pending),
            (Pending, Current, Current),
            (Pending, Failed, Failed),
            // A periodic sync with much to do is not indexing.
            (Current, Pending, Current),
            (Current, Failed, Failed),
            // Progress again after a failure is.
            (Failed, Pending, Pending),
            (Failed, Current, Current),
        ] {
            assert_eq!(from.after(batch), want, "{from:?} + {batch:?}");
        }
    }

    #[tokio::test]
    async fn lookups_never_wait_for_a_search_or_a_sync() {
        let dir = tempfile::tempdir().expect("tmp");
        let claude = claude_tree(&dir, "projects", &[(1, "the zebra")]);
        let history = history(dir.path(), Adapters::default().with(Arc::new(claude))).await;
        assert!(!history.sync_batch());

        // A long search and a sync hold their connections.
        let searching = lock(&history.searcher);
        let syncing = lock(&history.writer);
        let (tx, rx) = mpsc::channel();
        let looking = Arc::clone(&history);
        std::thread::spawn(move || {
            let session = SessionRef::from_segments("claude", &session_id(1)).expect("ref");
            let _ = tx.send(looking.lookup(&session).is_some());
        });
        let found = rx.recv_timeout(Duration::from_secs(5));
        drop((searching, syncing));
        assert_eq!(found, Ok(true));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_waiting_search_gives_way_to_a_newer_one() {
        let dir = tempfile::tempdir().expect("tmp");
        let claude = claude_tree(&dir, "projects", &[(1, "the zebra")]);
        let history = history(dir.path(), Adapters::default().with(Arc::new(claude))).await;
        assert!(!history.sync_batch());

        let (release, holder) = hold_searcher(&history);
        let older = tokio::spawn(Arc::clone(&history).search(query("zebra", None)));
        while history.searches.load(Ordering::Acquire) < 1 {
            tokio::task::yield_now().await;
        }
        let newer = tokio::spawn(Arc::clone(&history).search(query("zebra", None)));
        while history.searches.load(Ordering::Acquire) < 2 {
            tokio::task::yield_now().await;
        }
        drop(release);
        holder.join().expect("holder");
        assert!(matches!(
            older.await.expect("task"),
            Err(SearchError::Superseded)
        ));
        let hits = newer.await.expect("task").expect("the newest runs");
        assert_eq!(hits.hits.len(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_search_that_cannot_finish_in_time_is_answered_and_stopped() {
        let dir = tempfile::tempdir().expect("tmp");
        let claude = claude_tree(&dir, "projects", &[(1, "the zebra")]);
        let history = history_with(
            dir.path(),
            Adapters::default().with(Arc::new(claude)),
            |settings| settings.search_time = Duration::from_millis(50),
        )
        .await;
        assert!(!history.sync_batch());

        let (release, holder) = hold_searcher(&history);
        let stuck = Arc::clone(&history).search(query("zebra", None)).await;
        assert!(matches!(stuck, Err(SearchError::TimedOut)), "{stuck:?}");
        drop(release);
        holder.join().expect("holder");
        // The stop never reaches a later search.
        let hits = Arc::clone(&history)
            .search(query("zebra", None))
            .await
            .expect("searches");
        assert_eq!(hits.hits.len(), 1);
    }

    #[tokio::test]
    async fn only_spawnable_kinds_are_indexed_so_they_fill_the_limit() {
        let dir = tempfile::tempdir().expect("tmp");
        let claude = claude_tree(&dir, "claude", &[(1, "a zebra went by the river bank")]);
        // Better matches of a kind the wire cannot name.
        let pi = AsPi(claude_tree(
            &dir,
            "pi",
            &[(2, "zebra zebra"), (3, "zebra zebra"), (4, "zebra zebra")],
        ));
        let adapters = Adapters::default()
            .with(Arc::new(claude))
            .with(Arc::new(pi));
        let history = history(dir.path(), adapters).await;
        assert!(history.adapters.get(AgentKind::Pi).is_none());
        assert!(!history.sync_batch());

        let hits = Arc::clone(&history)
            .search(query("zebra", Some(1)))
            .await
            .expect("searches");
        assert_eq!(hits.hits.len(), 1, "{hits:?}");
        assert_eq!(hits.hits[0].session.kind, SpawnKind::Claude);
        let pi_id = SessionId::new(session_id(2)).expect("id");
        assert_eq!(
            lock(&history.reader)
                .lookup(AgentKind::Pi, &pi_id)
                .expect("lookup"),
            None,
            "never indexed"
        );
    }

    #[test]
    fn a_project_is_the_last_folder_name_never_a_path() {
        assert_eq!(project_name(Some(Path::new("/home/me/git/app"))), "app");
        assert_eq!(project_name(Some(Path::new("/home/me/git/app/"))), "app");
        assert_eq!(project_name(Some(Path::new("/"))), "");
        assert_eq!(project_name(None), "");
    }

    #[test]
    fn a_project_name_is_sanitized_and_capped_like_a_label() {
        let reversed = "/home/me/git/ab\u{202e}cd";
        assert_eq!(project_name(Some(Path::new(reversed))), "abcd");
        let bell = "/home/me/git/a\u{7}b\nc";
        assert_eq!(project_name(Some(Path::new(bell))), "ab c");
        let long = format!("/home/me/git/{}", "x".repeat(10_000));
        let capped = project_name(Some(Path::new(&long)));
        assert!(capped.ends_with('…'), "{capped}");
        assert!(capped.chars().count() <= 121, "capped like a label");
        assert_eq!(capped, sanitize_label(&"x".repeat(10_000)));
    }

    #[test]
    fn hits_carry_no_path() {
        let hit = Hit {
            kind: AgentKind::Codex,
            id: SessionId::new("s-1").expect("id"),
            cwd: Some(PathBuf::from("/srv/secret/app")),
            started: None,
            updated: protocol::Timestamp::from_unix_millis(5),
            snippet: "x".into(),
            marks: vec![[0, 1]],
            cursor: ThreadCursor(3),
            turn: protocol::TurnIndex(1),
            more: 2,
        };
        let wire = wire_hit(hit).expect("codex is spawnable");
        assert_eq!(wire.session.kind, SpawnKind::Codex);
        assert_eq!(wire.project, "app");
        let json = serde_json::to_string(&wire).expect("json");
        assert!(!json.contains("/srv"), "{json}");
    }

    #[test]
    fn hits_of_kinds_the_phone_cannot_name_are_dropped() {
        let hit = Hit {
            kind: AgentKind::Pi,
            id: SessionId::new("s-1").expect("id"),
            cwd: None,
            started: None,
            updated: protocol::Timestamp::from_unix_millis(5),
            snippet: String::new(),
            marks: Vec::new(),
            cursor: ThreadCursor(1),
            turn: protocol::TurnIndex(0),
            more: 0,
        };
        assert!(wire_hit(hit).is_none());
    }
}
