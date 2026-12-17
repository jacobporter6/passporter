//! Codex CLI: rollouts under `~/.codex/sessions/YYYY/MM/DD/`.
//!
//! A live agent's rollout is found by the session herdr names or, without
//! one, by its working directory (`locate.rs`); see [`CodexAdapter`]. Its
//! lines are parsed by `parse.rs`. Past sessions are listed and described
//! by `sessions.rs`.

pub(crate) mod locate;
pub(crate) mod parse;
mod sessions;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Instant, SystemTime};

use protocol::AgentKind;

use self::locate::{CodexLocator, CodexLookup, CodexSession};
use crate::adapter::{AgentAdapter, LiveLookup, LiveWant, Located, PastSession, SessionFile};
use crate::error::Result;
use crate::session::ResumableId;
use crate::thread::{Parser, Thread};

/// An empty thread that reads Codex rollout lines, with default
/// [`Limits`](crate::Limits) and [`Window`](crate::Window).
#[must_use]
pub fn thread() -> Thread {
    Thread::with_parser(Parser::Codex(parse::State::default()))
}

/// The [`AgentAdapter`] for the Codex CLI.
///
/// A rollout is `<sessions>/YYYY/MM/DD/rollout-<start>-<session>.jsonl`,
/// whose first line names the session's cwd. A live agent's rollout is
/// searched for in the last 31 days only, except the one of a session the
/// agent was started to resume ([`LiveWant::resumed`]): `codex resume`
/// appends to the original rollout, so that is searched for at any age.
/// Past sessions are listed from every day.
///
/// Without a session, a rollout started in the agent's cwd is matched: when
/// the agent's start is known, the earliest one started at or after it (the
/// agent's own first session, not one another pane started later in the
/// same cwd), else the most recent. Its session comes from the file name.
/// A folder match is given up only once it has stopped growing and a
/// session started in the same cwd after its last write (what `/new` or a
/// restart in the same pane leaves behind); it never switches to a session
/// that ran alongside it.
#[derive(Debug, Clone)]
pub struct CodexAdapter {
    locator: Arc<CodexLocator>,
}

impl CodexAdapter {
    /// An adapter over an explicit sessions directory (e.g. a test fixture).
    #[must_use]
    pub fn new(sessions_dir: impl Into<PathBuf>) -> Self {
        Self {
            locator: Arc::new(CodexLocator::new(sessions_dir)),
        }
    }

    /// An adapter over the sessions directory Codex itself uses:
    /// `$CODEX_HOME/sessions`, else `$HOME/.codex/sessions`.
    pub fn from_env() -> Result<Self> {
        Ok(Self {
            locator: Arc::new(CodexLocator::from_env()?),
        })
    }
}

impl AgentAdapter for CodexAdapter {
    fn kind(&self) -> AgentKind {
        AgentKind::Codex
    }

    fn root(&self) -> &Path {
        self.locator.sessions_dir()
    }

    fn thread(&self) -> Thread {
        thread()
    }

    fn live(&self, want: LiveWant) -> Box<dyn LiveLookup> {
        let (wanted, found) = match (want.session, want.resumed) {
            (Some(id), _) => (CodexSession::Id(id), Found::Named),
            (None, Some(id)) => (CodexSession::Resumed(id), Found::Resumed),
            (None, None) => (
                CodexSession::LatestIn {
                    cwd: want.cwd,
                    not_before: want.not_before,
                },
                Found::ByFolder,
            ),
        };
        Box::new(Live {
            lookup: CodexLookup::new(wanted).with_interval(want.scan_every),
            locator: Arc::clone(&self.locator),
            found,
        })
    }

    fn session_files(&self) -> Result<Vec<SessionFile>> {
        sessions::session_files(&self.locator)
    }

    fn describe(&self, file: &SessionFile) -> Result<Option<PastSession>> {
        Ok(sessions::describe(file))
    }

    fn resume_args(&self, id: &ResumableId) -> Vec<String> {
        vec!["resume".to_owned(), id.to_string()]
    }
}

/// A rollout, named by herdr, resumed, or matched by folder.
#[derive(Debug)]
struct Live {
    lookup: CodexLookup,
    locator: Arc<CodexLocator>,
    found: Found,
}

/// How a [`Live`] lookup's rollout is found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Found {
    /// By the session herdr names.
    Named,
    /// By the session the agent was started to resume (herdr names none).
    Resumed,
    /// By folder.
    ByFolder,
}

impl LiveLookup for Live {
    fn poll(&mut self, now: Instant, _wall: SystemTime) -> Result<Option<Located>> {
        Ok(self.lookup.poll(&self.locator, now)?.map(|path| Located {
            session: (self.found != Found::Named)
                .then(|| CodexLocator::session_of(&path))
                .flatten(),
            inferred: self.found == Found::ByFolder,
            path,
        }))
    }
}
