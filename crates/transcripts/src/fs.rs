//! Kind-neutral filesystem helpers: where an agent keeps its files, and
//! which working directories may be joined onto a transcript directory.

use std::ffi::OsString;
use std::fs::{self, File, FileType, Metadata, OpenOptions};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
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

/// Opens `path` for reading only if it names a regular file, returning the
/// handle with its `fstat` metadata. It is opened with `O_NOFOLLOW` (a
/// symlink in its place is an error, never followed) and `O_NONBLOCK` (a
/// FIFO cannot block the open), then checked with `fstat`, so whatever
/// replaced a listed file since it was `lstat`ed is never read.
/// [`Error::is_no_regular_file`] tells these refusals from other failures.
pub(crate) fn open_regular(path: &Path) -> Result<(File, Metadata)> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| Error::io("opening", path, e))?;
    let meta = file
        .metadata()
        .map_err(|e| Error::io("inspecting", path, e))?;
    if !meta.is_file() {
        return Err(Error::NotRegular { path: path.into() });
    }
    Ok((file, meta))
}

/// The entries of `dir` with their type (symlinks not followed), in no
/// particular order. A missing `dir` is empty; an entry that cannot be
/// read is skipped. Only a `dir` that exists and cannot be listed fails.
pub(crate) fn list_dir(dir: &Path) -> Result<Vec<(PathBuf, FileType)>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(Error::io("listing", dir, err)),
    };
    Ok(entries
        .filter_map(|entry| {
            let entry = entry.ok()?;
            Some((entry.path(), entry.file_type().ok()?))
        })
        .collect())
}

/// Whether `path` names a regular file (not a symlink) whose canonical path
/// lies under the canonical `root`. A path with a `..` component is never
/// owned, wherever it resolves; so is anything when `root` cannot be
/// resolved.
pub(crate) fn is_owned_file(root: &Path, path: &Path) -> bool {
    if path.components().any(|c| c == Component::ParentDir) {
        return false;
    }
    if !fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file()) {
        return false;
    }
    let (Ok(root), Ok(path)) = (fs::canonicalize(root), fs::canonicalize(path)) else {
        return false;
    };
    path.starts_with(root)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::os::unix::fs::symlink;
    use std::sync::mpsc;
    use std::time::Duration;

    use super::*;

    /// Makes a FIFO at `path` (`mkfifo(1)`: the crate has no `unsafe`).
    pub(crate) fn mkfifo(path: &Path) {
        let made = std::process::Command::new("mkfifo")
            .arg(path)
            .status()
            .expect("run mkfifo");
        assert!(made.success(), "mkfifo {}", path.display());
    }

    /// Runs `f` on another thread, failing if it takes over five seconds
    /// (it would block forever on a FIFO opened without `O_NONBLOCK`).
    pub(crate) fn promptly<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        rx.recv_timeout(Duration::from_secs(5))
            .expect("returned promptly, without blocking")
    }

    #[test]
    fn only_regular_files_are_opened() {
        let dir = tempfile::tempdir().expect("temp dir");
        let file = dir.path().join("f");
        fs::write(&file, "x").expect("write");
        let (_, meta) = open_regular(&file).expect("a regular file");
        assert_eq!(meta.len(), 1);

        let link = dir.path().join("link");
        symlink(&file, &link).expect("symlink");
        let refused = open_regular(&link).expect_err("a symlink");
        assert!(refused.is_no_regular_file(), "{refused:?}");

        let fifo = dir.path().join("fifo");
        mkfifo(&fifo);
        let refused = promptly(move || open_regular(&fifo).expect_err("a FIFO"));
        assert!(refused.is_no_regular_file(), "{refused:?}");

        let refused = open_regular(dir.path()).expect_err("a directory");
        assert!(refused.is_no_regular_file(), "{refused:?}");
        let refused = open_regular(&dir.path().join("missing")).expect_err("missing");
        assert!(refused.is_no_regular_file(), "{refused:?}");
    }

    #[test]
    fn listing_skips_nothing_readable_and_follows_no_symlink() {
        let dir = tempfile::tempdir().expect("temp dir");
        fs::write(dir.path().join("f"), "").expect("write");
        fs::create_dir(dir.path().join("d")).expect("mkdir");
        symlink(dir.path().join("d"), dir.path().join("l")).expect("symlink");
        let mut listed: Vec<(String, bool, bool, bool)> = list_dir(dir.path())
            .expect("list")
            .into_iter()
            .map(|(path, kind)| {
                let name = path
                    .file_name()
                    .expect("name")
                    .to_string_lossy()
                    .into_owned();
                (name, kind.is_file(), kind.is_dir(), kind.is_symlink())
            })
            .collect();
        listed.sort();
        assert_eq!(
            listed,
            [
                ("d".to_owned(), false, true, false),
                ("f".to_owned(), true, false, false),
                ("l".to_owned(), false, false, true),
            ]
        );
        assert_eq!(list_dir(&dir.path().join("missing")).expect("missing"), []);
        assert!(list_dir(&dir.path().join("f")).is_err(), "not a directory");
    }

    #[test]
    fn owned_files_are_regular_files_under_the_root() {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path().join("root");
        let sub = root.join("sub");
        fs::create_dir_all(&sub).expect("mkdir");
        let inside = sub.join("s.jsonl");
        fs::write(&inside, "").expect("write");
        let outside = dir.path().join("outside.jsonl");
        fs::write(&outside, "").expect("write");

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
