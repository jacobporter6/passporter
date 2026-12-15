//! Claude Code: transcripts under `~/.claude/projects/<cwd-slug>/`.
//!
//! A live agent's transcript is found by the session herdr names
//! ([`Lookup`]) or, without one, matched by its folder
//! ([`FolderLookup`]).

pub(crate) mod folder;
pub(crate) mod locate;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use protocol::AgentKind;

use self::folder::FolderLookup;
pub use self::locate::project_slug;
use self::locate::{Locator, Lookup};
use crate::adapter::{AgentAdapter, LiveLookup, LiveWant, Located};
use crate::error::Result;
use crate::thread::Format;

/// The [`AgentAdapter`] for Claude Code.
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

    fn format(&self) -> Format {
        Format::Claude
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
