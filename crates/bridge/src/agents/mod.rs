//! Per-kind facts about an agent's TUI that are not about its files: how its
//! dialogs are drawn and how a prompt names an attached file.
//!
//! Each kind with facts of its own has a module holding one [`Profile`];
//! [`profile`] is the one place that maps a kind to it. Adding a kind means a
//! module here and an arm in [`profile`].

mod claude;
mod codex;

use protocol::AgentKind;

use crate::pending::parse::Dialect;

/// What the bridge needs to know about one agent kind's TUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Profile {
    /// How its dialogs are drawn, for the screen parser.
    pub dialect: Dialect,
    /// Whether a prompt names an attached file with an `@` mention (which
    /// the agent inlines) rather than a plain path.
    pub at_mentions: bool,
}

/// The profile of `kind`. Kinds without one of their own get Claude's
/// dialect and plain paths.
pub(crate) fn profile(kind: AgentKind) -> Profile {
    match kind {
        AgentKind::Claude => claude::PROFILE,
        AgentKind::Codex => codex::PROFILE,
        AgentKind::Opencode | AgentKind::Pi | AgentKind::Unknown => Profile {
            dialect: Dialect::Claude,
            at_mentions: false,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_without_a_profile_keep_the_claude_dialect_and_plain_paths() {
        for kind in [AgentKind::Opencode, AgentKind::Pi, AgentKind::Unknown] {
            let profile = profile(kind);
            assert_eq!(profile.dialect, Dialect::Claude, "{kind:?}");
            assert!(!profile.at_mentions, "{kind:?}");
        }
    }

    #[test]
    fn codex_has_its_own_dialect_and_no_mentions() {
        let profile = profile(AgentKind::Codex);
        assert_eq!(profile.dialect, Dialect::Codex);
        assert!(!profile.at_mentions);
    }

    #[test]
    fn claude_gets_at_mentions() {
        let profile = profile(AgentKind::Claude);
        assert_eq!(profile.dialect, Dialect::Claude);
        assert!(profile.at_mentions);
    }
}
