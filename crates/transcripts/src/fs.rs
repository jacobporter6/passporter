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
