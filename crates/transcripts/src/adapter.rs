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
use crate::session::SessionId;
use crate::thread::Thread;

/// Everything Passporter knows about one agent kind's transcripts.
///
/// # Adding an agent kind
///
/// 1. A [`protocol::AgentKind`] variant with its herdr name (plus a
///    `SpawnKind` if it is spawnable).
/// 2. A `transcripts/src/<kind>/` module implementing this trait, with its
///    parse state, plus one arm in the crate-internal `Parser` enum (in
///    `thread/mod.rs`) and one line in [`Adapters::builtin`].
/// 3. A `bridge/src/agents/<kind>.rs` profile and its arm in `profile()`.
/// 4. A config root key, if the kind needs one.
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
}

/// What a live agent's transcript is looked up by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveWant {
    /// The agent's working directory (absolute).
    pub cwd: PathBuf,
    /// The session herdr names, if any. Without one, the transcript is
    /// matched by folder.
    pub session: Option<SessionId>,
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
    /// The matched session (from the file name); set only for a folder
    /// match.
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
