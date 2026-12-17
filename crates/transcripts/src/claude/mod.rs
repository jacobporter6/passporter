//! Claude Code: transcripts under `~/.claude/projects/<cwd-slug>/`.
//!
//! A live agent's transcript is found by the session herdr names
//! (`locate.rs`) or, without one, matched by its folder (`folder.rs`); see
//! [`ClaudeAdapter`]. Its lines are parsed by `parse.rs`. Past sessions
//! are listed and described by `sessions.rs`.

pub(crate) mod folder;
pub(crate) mod locate;
pub(crate) mod parse;
pub(crate) mod record;
mod said;
mod sessions;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use protocol::AgentKind;

use self::folder::FolderLookup;
pub use self::locate::project_slug;
use self::locate::{Locator, Lookup};
use crate::adapter::{AgentAdapter, LiveLookup, LiveWant, Located, PastSession, SessionFile};
use crate::error::Result;
use crate::session::ResumableId;
use crate::thread::{Parser, Scope, Thread};

/// An empty thread that reads Claude Code transcript lines of the
/// conversation `scope`, with default [`Limits`](crate::Limits) and
/// [`Window`](crate::Window).
#[must_use]
pub fn thread(scope: Scope) -> Thread {
    Thread::with_parser(Parser::Claude(parse::State::new(scope)))
}

/// The [`AgentAdapter`] for Claude Code.
///
/// A named session is `<projects>/<cwd-slug>/<session>.jsonl` (found by
/// scanning when the slug is too long to be stored verbatim). Without a
/// session, the transcript is matched by folder:
///
/// - **First match:** the most recently modified session file in the cwd's
///   project directory, modified within the last 24 hours and, when the
///   agent's start is known, since then. A file created since the agent
///   started wins over one that was not.
/// - **Stable:** the match is kept while it lives, so it never flips
///   between the files of two agents in one cwd.
/// - **Replaced:** it is given up for a newer file created after the match
///   was last written, once the match has stopped growing (what `/clear` or
///   a restart in the same pane leaves behind), or for a file created since
///   the agent started when the match was not.
///
/// A session the agent was started to resume ([`LiveWant::resumed`]) is
/// matched by folder too, not looked up by its id: whether `claude
/// --resume` goes on in the original file or forks a new one depends on
/// its version, and either is written to after the agent starts.
///
/// Only regular files directly inside a real (not symlinked) project
/// directory are considered, and the cwd must be absolute without `..`.
#[derive(Debug, Clone)]
pub struct ClaudeAdapter {
    locator: Arc<Locator>,
}

impl ClaudeAdapter {
    /// An adapter over an explicit projects directory (e.g. a test fixture).
    #[must_use]
    pub fn new(projects_dir: impl Into<PathBuf>) -> Self {
        Self {
            locator: Arc::new(Locator::new(projects_dir)),
        }
    }

    /// An adapter over the projects directory Claude Code itself uses:
    /// `$CLAUDE_CONFIG_DIR/projects`, else `$HOME/.claude/projects`.
    pub fn from_env() -> Result<Self> {
        Ok(Self {
            locator: Arc::new(Locator::from_env()?),
        })
    }
}

impl AgentAdapter for ClaudeAdapter {
    fn kind(&self) -> AgentKind {
        AgentKind::Claude
    }

    fn root(&self) -> &Path {
        self.locator.projects_dir()
    }

    fn thread(&self) -> Thread {
        thread(Scope::Main)
    }

    fn live(&self, want: LiveWant) -> Box<dyn LiveLookup> {
        let locator = Arc::clone(&self.locator);
        if let Some(session) = want.session {
            return Box::new(Named {
                lookup: Lookup::new(want.cwd, session).with_interval(want.scan_every),
                locator,
            });
        }
        let not_before = want
            .not_before
            .map(|at| UNIX_EPOCH + Duration::from_millis(at.unix_millis()));
        Box::new(Folder {
            lookup: FolderLookup::new(want.cwd, not_before).with_interval(want.scan_every),
            locator,
        })
    }

    fn session_files(&self) -> Result<Vec<SessionFile>> {
        sessions::session_files(self.root())
    }

    fn describe(&self, file: &SessionFile) -> Result<Option<PastSession>> {
        sessions::describe(file)
    }

    fn resume_args(&self, id: &ResumableId) -> Vec<String> {
        vec!["--resume".to_owned(), id.to_string()]
    }
}

/// A session named by herdr.
#[derive(Debug)]
struct Named {
    lookup: Lookup,
    locator: Arc<Locator>,
}

impl LiveLookup for Named {
    fn poll(&mut self, now: Instant, _wall: SystemTime) -> Result<Option<Located>> {
        Ok(self.lookup.poll(&self.locator, now)?.map(|path| Located {
            path,
            inferred: false,
            session: None,
        }))
    }
}

/// A session matched by folder.
#[derive(Debug)]
struct Folder {
    lookup: FolderLookup,
    locator: Arc<Locator>,
}

impl LiveLookup for Folder {
    fn poll(&mut self, now: Instant, wall: SystemTime) -> Result<Option<Located>> {
        Ok(self
            .lookup
            .poll(&self.locator, now, wall)?
            .map(|found| Located {
                path: found.path,
                inferred: true,
                session: Some(found.session),
            }))
    }
}
