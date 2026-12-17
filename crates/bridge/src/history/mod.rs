//! Past agent sessions: the search index kept up to date in the
//! background, and the read-only threads of indexed sessions.
//!
//! - [`HistorySettings`]: `[history]` plus test pacing.
//! - `History`: the open [`Index`], the transcript [`Adapters`] and the
//!   `archive` of read-only readers. Built at start when `[history]` is
//!   enabled and the index opens; otherwise the routes answer 404 and the
//!   bridge runs on without it.
//! - The indexer task syncs the index shortly after start, then every
//!   `reindex_secs`, in budgeted batches back to back while one says there
//!   is more. A search never syncs.
//! - `router`: `GET /v1/history?q=&kind=&limit=` and
//!   `GET /v1/history/{kind}/{id}/thread?since=&limit=`, both app scope
//!   only (they are not car routes).
//!
//! A session's transcript path comes only from [`Index::lookup`] and is
//! opened only when its adapter [`owns`](transcripts::AgentAdapter::owns)
//! it. Paths never go on the wire: a hit names its project by the last
//! component of its folder.

mod archive;
mod routes;

use std::fs::DirBuilder;
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use protocol::{
    AgentKind, HistoryHit, HistoryHits, HistoryQuery, SessionRef, SpawnKind, ThreadCursor,
    ThreadPage,
};
use session_index::{Budget, Hit, Index, Indexed};
use tokio::task::JoinHandle;
use transcripts::{Adapters, AgentAdapter, SessionId};

use self::archive::Archive;
use crate::config::HistoryConfig;
use crate::shutdown::Shutdown;

pub(crate) use self::routes::router;

/// How many hits a search returns when it does not say.
const DEFAULT_LIMIT: u16 = 20;

/// The pause between two sync batches when the last one ran out of
/// budget: searches get the index in between.
const BATCH_PAUSE: Duration = Duration::from_millis(200);

/// How often idle archive readers are dropped.
const SWEEP_EVERY: Duration = Duration::from_mins(1);

/// What one sync batch may do. A search waits for the index at most about
/// the deadline plus one file's read, of at most [`FILE_BYTES`].
const BATCH_FILES: usize = 256;
/// See [`BATCH_FILES`].
const BATCH_BYTES: u64 = 64 * 1024 * 1024;
/// See [`BATCH_FILES`]. Only the messages in a longer transcript's head are
/// searchable.
const FILE_BYTES: u64 = 64 * 1024 * 1024;
/// See [`BATCH_FILES`].
const BATCH_TIME: Duration = Duration::from_secs(2);

/// Past-session search and reading (`[history]`).
#[derive(Debug, Clone)]
pub struct HistorySettings {
    /// The `[history]` table.
    pub config: HistoryConfig,
    /// How long after start the first sync runs.
    pub first_sync_after: Duration,
}

impl HistorySettings {
    /// `config`, with the first sync five seconds after start.
    #[must_use]
    pub fn new(config: HistoryConfig) -> Self {
        Self {
            config,
            first_sync_after: Duration::from_secs(5),
        }
    }
}

/// The history service: the index, the adapters it was built from, and
/// the read-only readers of past sessions.
pub(crate) struct History {
    settings: HistorySettings,
    index: Mutex<Index>,
    adapters: Adapters,
    archive: Archive,
    /// A sync has gone through every changed file at least once.
    caught_up: AtomicBool,
}

impl std::fmt::Debug for History {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("History")
            .field("index", &self.settings.config.index)
            .finish_non_exhaustive()
    }
}

impl History {
    /// Opens the index of `settings` over `adapters`, off the async
    /// threads; pages of past threads hold at most `page_limit` items.
    /// `None` when `[history]` is off or the index cannot be opened (logged:
    /// the bridge runs on without history).
    pub(crate) async fn open(
        settings: HistorySettings,
        adapters: Adapters,
        page_limit: usize,
    ) -> Option<Arc<Self>> {
        if !settings.config.enabled {
            return None;
        }
        let path = settings.config.index.clone();
        let opened = tokio::task::spawn_blocking(move || open_index(&path)).await;
        let index = match opened {
            Ok(Ok(index)) => index,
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
            index: Mutex::new(index),
            adapters,
            archive: Archive::new(page_limit),
            caught_up: AtomicBool::new(false),
        }))
    }

    fn index(&self) -> MutexGuard<'_, Index> {
        self.index.lock().unwrap_or_else(PoisonError::into_inner)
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
    /// has to pass its adapter's `owns` before it is opened. Blocking.
    pub(crate) fn lookup(&self, session: &SessionRef) -> Option<Indexed> {
        let id = SessionId::new(session.id.as_str()).ok()?;
        match self.index().lookup(AgentKind::from(session.kind), &id) {
            Ok(found) => found,
            Err(error) => {
                tracing::warn!(%error, "history lookup failed");
                None
            }
        }
    }

    /// The sessions matching `query`, best first. Blocking.
    pub(crate) fn search(&self, query: &HistoryQuery) -> session_index::Result<HistoryHits> {
        let limit = query.limit.unwrap_or(DEFAULT_LIMIT);
        let found = self.index().search(
            query.q.as_str(),
            query.kind.map(AgentKind::from),
            usize::from(limit),
        )?;
        Ok(HistoryHits {
            hits: found.into_iter().filter_map(wire_hit).collect(),
            indexing: !self.caught_up.load(Ordering::Acquire),
        })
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

    /// One budgeted sync; whether it left changed files for another.
    /// Blocking.
    fn sync_batch(&self) -> bool {
        let budget = Budget {
            max_files: BATCH_FILES,
            max_bytes: BATCH_BYTES,
            max_file_bytes: FILE_BYTES,
            deadline: Instant::now() + BATCH_TIME,
        };
        let synced = self.index().sync(&self.adapters, budget);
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
                if !stats.more {
                    self.caught_up.store(true, Ordering::Release);
                }
                stats.more
            }
            Err(error) => {
                tracing::warn!(%error, "history index sync failed");
                false
            }
        }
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
/// path. `None` for a kind the phone cannot name.
fn wire_hit(hit: Hit) -> Option<HistoryHit> {
    let kind = SpawnKind::ALL
        .into_iter()
        .find(|kind| AgentKind::from(*kind) == hit.kind)?;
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

/// The last component of `cwd`, or nothing when it is unknown.
fn project_name(cwd: Option<&Path>) -> String {
    cwd.and_then(Path::file_name)
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn a_project_is_the_last_folder_name_never_a_path() {
        assert_eq!(project_name(Some(Path::new("/home/me/git/app"))), "app");
        assert_eq!(project_name(Some(Path::new("/home/me/git/app/"))), "app");
        assert_eq!(project_name(Some(Path::new("/"))), "");
        assert_eq!(project_name(None), "");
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
