//! The boundary between Passporter and one agent kind's transcripts.
//!
//! Each agent kind that writes transcripts has one module in this crate
//! ([`claude`](crate::claude), [`codex`](crate::codex)) with a type
//! implementing [`AgentAdapter`]: where its files live, how to find a live
//! agent's transcript ([`LiveLookup`]) and how to read it. [`Adapters`] is
//! the one list of the kinds that have transcripts; callers dispatch through
//! it and never match on the kind themselves.
//!
//! The boundary is a trait object because callers hold one adapter and one
//! stateful lookup per live agent and tests register adapters over temporary
//! directories. Parsing, on the per-line hot path, is instead a
//! crate-internal enum matched once per line in `Thread::ingest`.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use protocol::AgentKind;

use crate::error::Result;
use crate::reader::TranscriptReader;
use crate::session::{ResumableId, SessionId};
use crate::thread::Thread;

/// Everything Passporter knows about one agent kind's transcripts.
///
/// # Adding an agent kind
///
/// 1. A [`protocol::AgentKind`] variant with its herdr name, and a
///    `SpawnKind`: history (search, the read-only view and resume) covers
///    spawnable kinds only, so the bridge does not index a kind without one.
/// 2. A `transcripts/src/<kind>/` module implementing this trait, with its
///    parse state, plus one arm in the crate-internal `Parser` enum (in
///    `thread/mod.rs`) and one line in [`Adapters::builtin`].
/// 3. A `bridge/src/agents/<kind>.rs` profile and its arm in `profile()`.
/// 4. A config root key, if the kind needs one: a `Config` field and its
///    `(AgentKind, dir)` line in the overrides of `Settings::from_config`.
pub trait AgentAdapter: Send + Sync + fmt::Debug {
    /// The agent kind whose transcripts this reads.
    fn kind(&self) -> AgentKind;

    /// The directory every path this adapter returns lies under.
    fn root(&self) -> &Path;

    /// An empty thread that parses this kind's lines (its main
    /// conversation).
    fn thread(&self) -> Thread;

    /// A stateful, throttled lookup for one live agent's transcript.
    fn live(&self, want: LiveWant) -> Box<dyn LiveLookup>;

    /// A reader for the main conversation of the transcript at `path`.
    fn reader(&self, path: PathBuf) -> TranscriptReader {
        TranscriptReader::with_thread(path, self.thread())
    }

    /// Every transcript under [`root`](Self::root) that may hold a main
    /// session, past or live, at any age. Directories are listed and
    /// entries `lstat`ed, never read; symlinks are never followed. A
    /// missing root has none.
    ///
    /// Files a kind tells apart by name (Claude Code's subagent and
    /// sidechain transcripts) are left out. Others can only be told apart
    /// by their content (a Codex subagent's rollout), so the list may hold
    /// files [`describe`](Self::describe) turns down: only a file it
    /// describes is a main session.
    fn session_files(&self) -> Result<Vec<SessionFile>>;

    /// The id, working directory and start of the session in `file`, from
    /// a bounded read of its start; `None` when it is not a resumable main
    /// session (a subagent's, for one) or no longer a regular file. The
    /// file is opened without following a symlink or waiting on a FIFO put
    /// in its place since it was listed.
    fn describe(&self, file: &SessionFile) -> Result<Option<PastSession>>;

    /// The arguments to start this kind's CLI with so it resumes session
    /// `id` (herdr's `agent.start`). Only a UUID is taken, so no id can
    /// read as a flag.
    fn resume_args(&self, id: &ResumableId) -> Vec<String>;

    /// Whether `path` is a regular, non-symlink file whose canonical path
    /// lies under the canonical [`root`](Self::root): the check a path
    /// from anywhere but this adapter (e.g. an index) must pass before it
    /// is opened.
    fn owns(&self, path: &Path) -> bool {
        crate::fs::is_owned_file(self.root(), path)
    }
}

/// One transcript file, as listed (`lstat`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionFile {
    /// The file.
    pub path: PathBuf,
    /// Its length in bytes.
    pub len: u64,
    /// When it was last written.
    pub modified: SystemTime,
}

impl SessionFile {
    /// `path` as it is now: `None` unless it is a regular file (symlinks
    /// are not followed).
    pub(crate) fn stat(path: PathBuf) -> Option<Self> {
        let meta = std::fs::symlink_metadata(&path)
            .ok()
            .filter(|m| m.file_type().is_file())?;
        Some(Self {
            len: meta.len(),
            modified: meta.modified().ok()?,
            path,
        })
    }
}

/// A main session described by [`AgentAdapter::describe`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PastSession {
    /// The agent kind that wrote it.
    pub kind: AgentKind,
    /// Its session id, as [`AgentAdapter::resume_args`] takes it.
    pub id: ResumableId,
    /// Its transcript.
    pub file: SessionFile,
    /// The working directory it ran in: absolute without `..`, when known.
    pub cwd: Option<PathBuf>,
    /// When it started, when known.
    pub started: Option<protocol::Timestamp>,
}

/// What a live agent's transcript is looked up by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveWant {
    /// The agent's working directory (absolute).
    pub cwd: PathBuf,
    /// The session herdr names, if any. Without one, the transcript is
    /// matched by folder.
    pub session: Option<SessionId>,
    /// The session the agent was started to resume, when herdr names none
    /// (a resume the bridge started). An adapter whose CLI continues a
    /// resumed session in its original transcript, however old, looks
    /// that up instead of matching by folder (Codex); one whose folder
    /// match already finds it ignores this (Claude).
    pub resumed: Option<SessionId>,
    /// When the agent started, if known: a folder match is never a file
    /// last written (Claude) or started (Codex) before then.
    pub not_before: Option<protocol::Timestamp>,
    /// The minimum time between directory scans.
    pub scan_every: Duration,
}

/// Finds one live agent's transcript, as it may appear later.
pub trait LiveLookup: Send + fmt::Debug {
    /// The transcript, as found so far. Blocking. Scans are throttled, and
    /// once found a match is kept (see
    /// [`ClaudeAdapter`](crate::claude::ClaudeAdapter) and
    /// [`CodexAdapter`](crate::codex::CodexAdapter) for when a folder match
    /// is replaced).
    /// `now` and `wall` are the same moment, monotonic and wall-clock.
    fn poll(&mut self, now: Instant, wall: SystemTime) -> Result<Option<Located>>;
}

/// Where a live agent's transcript was found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Located {
    /// The transcript.
    pub path: PathBuf,
    /// Matched by folder: herdr named no session.
    pub inferred: bool,
    /// The session found (from the file name) when herdr named none: the
    /// one matched by folder, or [`LiveWant::resumed`].
    pub session: Option<SessionId>,
}

/// The configured adapters: the one list of agent kinds that have
/// transcripts, at most one adapter per kind.
#[derive(Clone, Default, Debug)]
pub struct Adapters(Vec<Arc<dyn AgentAdapter>>);

impl Adapters {
    /// The built-in adapters. Each root is its override in `overrides`, if
    /// given, else resolved from the environment the way the agent itself
    /// does; a kind whose root resolves nowhere is left out.
    #[must_use]
    pub fn builtin(overrides: &[(AgentKind, PathBuf)]) -> Self {
        let root = |kind| {
            overrides
                .iter()
                .find(|(k, _)| *k == kind)
                .map(|(_, dir)| dir.clone())
        };
        let claude = root(AgentKind::Claude).map_or_else(
            || crate::claude::ClaudeAdapter::from_env().ok(),
            |dir| Some(crate::claude::ClaudeAdapter::new(dir)),
        );
        let codex = root(AgentKind::Codex).map_or_else(
            || crate::codex::CodexAdapter::from_env().ok(),
            |dir| Some(crate::codex::CodexAdapter::new(dir)),
        );
        let mut adapters = Self::default();
        if let Some(claude) = claude {
            adapters = adapters.with(Arc::new(claude));
        }
        if let Some(codex) = codex {
            adapters = adapters.with(Arc::new(codex));
        }
        adapters
    }

    /// Adds `adapter`, replacing one of the same kind.
    #[must_use]
    pub fn with(mut self, adapter: Arc<dyn AgentAdapter>) -> Self {
        let kind = adapter.kind();
        match self.0.iter_mut().find(|a| a.kind() == kind) {
            Some(slot) => *slot = adapter,
            None => self.0.push(adapter),
        }
        self
    }

    /// The adapter for `kind`, if one is configured.
    #[must_use]
    pub fn get(&self, kind: AgentKind) -> Option<&Arc<dyn AgentAdapter>> {
        self.0.iter().find(|a| a.kind() == kind)
    }

    /// Every configured adapter.
    pub fn iter(&self) -> impl Iterator<Item = &Arc<dyn AgentAdapter>> {
        self.0.iter()
    }

    /// The kinds that have an adapter.
    pub fn kinds(&self) -> impl Iterator<Item = AgentKind> + '_ {
        self.0.iter().map(|a| a.kind())
    }
}
