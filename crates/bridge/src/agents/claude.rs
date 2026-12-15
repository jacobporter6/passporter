//! Claude Code's TUI.

use super::Profile;
use crate::pending::parse::Dialect;

/// Claude Code: its own dialect, and `@` mentions, which it inlines.
pub(crate) const PROFILE: Profile = Profile {
    dialect: Dialect::Claude,
    at_mentions: true,
};
