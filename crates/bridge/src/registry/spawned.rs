//! Which agents the bridge started itself (`POST /v1/agents`), and so may
//! end: the phone's End control and the reaper only ever close those.
//!
//! The test is strict and fails closed. A spawned agent has exactly the
//! name the spawn route gives it, `pp-` and 29 lowercase hex digits (see
//! `spawn::agent_name`), **and** sits in the `[spawn]` workspace. A user's
//! agent that happens to carry such a name elsewhere, an agent whose
//! workspace label is not known, or any agent when `[spawn]` is off, is
//! not spawned.

use super::hub::Placement;

/// The fixed start of every spawned agent's name.
const PREFIX: &str = "pp-";

/// How many lowercase hex digits follow [`PREFIX`].
const KEY_CHARS: usize = 29;

/// Whether `name` is exactly the shape the spawn route names agents:
/// `pp-` followed by 29 lowercase hex digits, nothing more or less.
pub(crate) fn is_spawned_name(name: &str) -> bool {
    name.strip_prefix(PREFIX).is_some_and(|key| {
        key.len() == KEY_CHARS
            && key
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

/// Whether the agent at `placement` is one the bridge started: its name
/// passes [`is_spawned_name`] and its workspace label is `spawn_workspace`
/// (the `[spawn]` workspace; `None` when spawning is off). False whenever
/// either is unknown.
pub(crate) fn is_spawned(placement: &Placement, spawn_workspace: Option<&str>) -> bool {
    let named = placement.name.as_deref().is_some_and(is_spawned_name);
    let placed = spawn_workspace.is_some_and(|spawn| placement.workspace.as_deref() == Some(spawn));
    named && placed
}

#[cfg(test)]
mod tests {
    use super::*;

    const NAME: &str = "pp-09978ef8946fd9a85118b84bee7b4";

    fn at(workspace: Option<&str>, name: Option<&str>) -> Placement {
        Placement {
            workspace: workspace.map(str::to_owned),
            name: name.map(str::to_owned),
            tab: herdr::TabId::new("w1:t1"),
            workspace_id: herdr::WorkspaceId::new("w1"),
        }
    }

    #[test]
    fn spawn_route_names_pass() {
        for key in [
            "9ca09978-ef89-46fd-9a85-118b84bee7b4",
            "00000000-0000-4000-8000-000000000001",
        ] {
            let key = protocol::IdempotencyKey::new(key).expect("key");
            let name = crate::spawn::agent_name(&key).expect("name");
            assert!(is_spawned_name(name.as_str()), "{name}");
        }
    }

    #[test]
    fn only_the_exact_shape_is_a_spawned_name() {
        assert!(is_spawned_name(NAME));
        for name in [
            "pp-x",
            "pp-",
            "pp",
            "pp-09978ef8946fd9a85118b84bee7b",   // one digit short
            "pp-09978ef8946fd9a85118b84bee7b40", // one digit over
            "pp-09978EF8946FD9A85118B84BEE7B4",  // uppercase
            "pp-09978ef8946fd9a85118b84bee7bg",  // not hex
            "xpp-09978ef8946fd9a85118b84bee7b",
            "impl-t1",
        ] {
            assert!(!is_spawned_name(name), "{name}");
        }
    }

    #[test]
    fn needs_the_name_and_the_spawn_workspace() {
        let spawn = Some("passporter");
        assert!(is_spawned(&at(Some("passporter"), Some(NAME)), spawn));
        assert!(
            !is_spawned(&at(Some("gadget"), Some(NAME)), spawn),
            "a user agent with a spawn-shaped name elsewhere"
        );
        assert!(
            !is_spawned(&at(Some("passporter"), Some("pp-x")), spawn),
            "not the spawn shape"
        );
        assert!(!is_spawned(&at(Some("passporter"), None), spawn), "no name");
        assert!(
            !is_spawned(&at(None, Some(NAME)), spawn),
            "an unknown label fails closed"
        );
        assert!(
            !is_spawned(&at(Some("passporter"), Some(NAME)), None),
            "no [spawn] table"
        );
    }
}
