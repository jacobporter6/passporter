//! Kind-neutral filesystem helpers: where an agent keeps its files, and
//! which working directories may be joined onto a transcript directory.

use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

use crate::error::{Error, Result};

/// `<$var>/<sub>` when the environment variable `var` is set and not
/// empty, else `<$HOME>/<home_dir>/<sub>`: how Claude Code
/// (`CLAUDE_CONFIG_DIR`, `~/.claude`) and Codex (`CODEX_HOME`, `~/.codex`)
/// find their own directories.
pub(crate) fn config_dir(var: &'static str, home_dir: &str, sub: &str) -> Result<PathBuf> {
    let non_empty = |key| std::env::var_os(key).filter(|v: &OsString| !v.is_empty());
    if let Some(config) = non_empty(var) {
        return Ok(PathBuf::from(config).join(sub));
    }
    let home = non_empty("HOME").ok_or(Error::NoConfigDir { var })?;
    Ok(PathBuf::from(home).join(home_dir).join(sub))
}

/// Fails unless `cwd` is absolute with no `..` component: a working
/// directory herdr reports is both, so anything else was crafted.
pub(crate) fn check_cwd(cwd: &Path) -> Result<()> {
    if !cwd.is_absolute() {
        return Err(Error::RelativeCwd { path: cwd.into() });
    }
    if cwd.components().any(|c| c == Component::ParentDir) {
        return Err(Error::UnsafeCwd { path: cwd.into() });
    }
    Ok(())
}

/// Whether `path` names a regular file (not a symlink) whose canonical path
/// lies under the canonical `root`. A path with a `..` component is never
/// owned, wherever it resolves; so is anything when `root` cannot be
/// resolved.
pub(crate) fn is_owned_file(root: &Path, path: &Path) -> bool {
    if path.components().any(|c| c == Component::ParentDir) {
        return false;
    }
    if !std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file()) {
        return false;
    }
    let (Ok(root), Ok(path)) = (std::fs::canonicalize(root), std::fs::canonicalize(path)) else {
        return false;
    };
    path.starts_with(root)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    #[test]
    fn owned_files_are_regular_files_under_the_root() {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path().join("root");
        let sub = root.join("sub");
        std::fs::create_dir_all(&sub).expect("mkdir");
        let inside = sub.join("s.jsonl");
        std::fs::write(&inside, "").expect("write");
        let outside = dir.path().join("outside.jsonl");
        std::fs::write(&outside, "").expect("write");

        assert!(is_owned_file(&root, &inside));
        assert!(!is_owned_file(&root, &outside), "outside the root");
        assert!(
            !is_owned_file(&root, &sub.join("../sub/s.jsonl")),
            "a `..` component, even one resolving inside"
        );
        assert!(
            !is_owned_file(&root, &root.join("../outside.jsonl")),
            "a `..` escape"
        );
        let link = sub.join("link.jsonl");
        symlink(&outside, &link).expect("symlink");
        assert!(!is_owned_file(&root, &link), "a symlinked file");
        let escape = root.join("escape");
        symlink(dir.path(), &escape).expect("symlink");
        assert!(
            !is_owned_file(&root, &escape.join("outside.jsonl")),
            "a symlinked directory escaping the root"
        );
        assert!(!is_owned_file(&root, &sub), "a directory");
        assert!(!is_owned_file(&root, &sub.join("missing.jsonl")), "missing");
    }
}
