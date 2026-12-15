//! The Codex CLI's TUI.

use super::Profile;
use crate::pending::parse::Dialect;

/// Codex: its own dialect, and plain paths (it has no `@` mentions).
pub(crate) const PROFILE: Profile = Profile {
    dialect: Dialect::Codex,
    at_mentions: false,
};
