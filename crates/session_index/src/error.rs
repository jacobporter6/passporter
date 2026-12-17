//! Errors from the history index.

use std::io;
use std::path::PathBuf;

/// What can go wrong with the index itself. A transcript that cannot be
/// read is not an error: [`Index::sync`](crate::Index::sync) logs it and
/// moves on.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A SQLite call failed.
    #[error("{action} the history index: {source}")]
    Sqlite {
        /// What was being done, e.g. `searching`.
        action: &'static str,
        /// The underlying error.
        source: rusqlite::Error,
    },

    /// The index was recreated, yet holds another version's tables:
    /// something else wrote it meanwhile.
    #[error("the history index {} was rewritten by another version", path.display())]
    Stale {
        /// The index file.
        path: PathBuf,
    },

    /// The file at the index's path is not a history index (no SQLite
    /// file carrying the index's mark), so it was left as it was.
    #[error(
        "{} is not a history index, so it was left alone: point [history] index \
         elsewhere, or delete the file if it is a damaged index",
        path.display()
    )]
    NotAnIndex {
        /// The file.
        path: PathBuf,
    },

    /// Creating or deleting the index file failed.
    #[error("{action} {}: {source}", path.display())]
    Io {
        /// What was being done, e.g. `creating`.
        action: &'static str,
        /// The file involved.
        path: PathBuf,
        /// The underlying error.
        source: io::Error,
    },
}

impl Error {
    pub(crate) fn sqlite(action: &'static str, source: rusqlite::Error) -> Self {
        Self::Sqlite { action, source }
    }
}

/// A result with the index's [`Error`].
pub type Result<T, E = Error> = std::result::Result<T, E>;
