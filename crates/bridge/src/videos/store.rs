//! The videos directory on disk: one `0700` directory per video, named by
//! its id, holding
//!
//! - `.record.json`, the [`Record`];
//! - `.source`, the bytes received so far. Its length is the upload's
//!   offset, never stored, so a crash cannot make the two disagree;
//! - `.work/` while the video is being taken apart;
//! - `<name>/`, the folder an agent is given, once it is ready. A
//!   [`FileName`] never starts with a dot, so it cannot be one of the
//!   others.

use std::fs::{DirBuilder, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use protocol::{AttachmentId, FileName, VideoFailure, VideoSummary};
use serde::{Deserialize, Serialize};

use super::process::remove_dir;

const RECORD: &str = ".record.json";
const SOURCE: &str = ".source";
const WORK: &str = ".work";
/// The folder of a video whose name has nothing before its extension.
const NAMELESS: &str = "video";

/// Where a video is in its life.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "camelCase")]
pub(super) enum Phase {
    /// Waiting for more bytes.
    Uploading,
    /// Complete, waiting to be taken apart or being so.
    Processing,
    /// A prompt may carry it.
    Ready { summary: VideoSummary },
    /// It could not be used.
    Failed { failure: VideoFailure },
}

/// What is kept about a video.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Record {
    /// The device that declared it, the only one that sees it.
    pub(super) owner: String,
    pub(super) name: FileName,
    pub(super) total_bytes: u64,
    pub(super) created_ms: u64,
    /// A prompt has carried it: an agent may be reading it, so removing it
    /// from a message no longer deletes it.
    pub(super) used: bool,
    pub(super) state: Phase,
}

/// A video found at startup.
#[derive(Debug)]
pub(super) struct Loaded {
    pub(super) id: AttachmentId,
    pub(super) record: Record,
    /// Bytes received.
    pub(super) offset: u64,
    /// When the last of them came, if they are still there.
    pub(super) touched: Option<SystemTime>,
}

#[derive(Debug, Clone)]
pub(super) struct Store {
    dir: PathBuf,
}

impl Store {
    /// Creates `dir` (`0700`) if needed and resolves it to an absolute
    /// path, the form agents are given.
    pub(super) fn open(dir: &Path) -> io::Result<Self> {
        DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        Ok(Self {
            dir: std::fs::canonicalize(dir)?,
        })
    }

    /// `AttachmentId` is a validated UUID, so this never leaves the
    /// directory.
    fn home(&self, id: &AttachmentId) -> PathBuf {
        self.dir.join(id.as_str())
    }

    pub(super) fn source(&self, id: &AttachmentId) -> PathBuf {
        self.home(id).join(SOURCE)
    }

    pub(super) fn work(&self, id: &AttachmentId) -> PathBuf {
        self.home(id).join(WORK)
    }

    /// The folder an agent is given for video `id` called `name`.
    pub(super) fn folder(&self, id: &AttachmentId, name: &FileName) -> PathBuf {
        let name = name.as_str();
        let stem = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
        let stem = if stem.is_empty() { NAMELESS } else { stem };
        self.home(id).join(stem)
    }

    /// Every video. One without a readable record, or whose folder is gone,
    /// is deleted.
    pub(super) fn load(&self) -> io::Result<Vec<Loaded>> {
        let mut loaded = Vec::new();
        for entry in std::fs::read_dir(&self.dir)? {
            let entry = entry?;
            let Some(id) = entry
                .file_name()
                .to_str()
                .and_then(|name| AttachmentId::new(name).ok())
            else {
                continue;
            };
            let record = std::fs::read(self.home(&id).join(RECORD))
                .ok()
                .and_then(|json| serde_json::from_slice::<Record>(&json).ok())
                .filter(|record| {
                    !matches!(record.state, Phase::Ready { .. })
                        || self.folder(&id, &record.name).is_dir()
                });
            let Some(record) = record else {
                tracing::warn!(%id, "dropping a video without a readable record or its files");
                self.remove(&id)?;
                continue;
            };
            let source = std::fs::metadata(self.source(&id)).ok();
            loaded.push(Loaded {
                offset: source.as_ref().map_or(0, std::fs::Metadata::len),
                touched: source.and_then(|m| m.modified().ok()),
                id,
                record,
            });
        }
        Ok(loaded)
    }

    /// Writes the record durably (making the video's directory).
    pub(super) fn save(&self, id: &AttachmentId, record: &Record) -> io::Result<()> {
        let json = serde_json::to_vec(record).map_err(io::Error::other)?;
        crate::private::write_atomically(&self.home(id).join(RECORD), &json)
    }

    /// Deletes the record of a video still being worked on: should the
    /// bridge stop before the rest is deleted, [`Self::load`] does it.
    pub(super) fn unrecord(&self, id: &AttachmentId) -> io::Result<()> {
        match std::fs::remove_file(self.home(id).join(RECORD)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }

    /// Writes `chunk` at byte `offset` of the source, cutting off whatever
    /// a chunk that failed half-way left there.
    pub(super) fn write_at(&self, id: &AttachmentId, offset: u64, chunk: &[u8]) -> io::Result<()> {
        let path = self.source(id);
        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .mode(0o600)
            .open(&path)?;
        crate::private::tighten(&file, &path)?;
        let len = file.metadata()?.len();
        if offset > len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("a chunk at {offset} would leave a hole after byte {len}"),
            ));
        }
        file.set_len(offset)?;
        file.seek(SeekFrom::Start(offset))?;
        file.write_all(chunk)?;
        file.sync_data()
    }

    /// Deletes what a finished video no longer needs.
    pub(super) fn tidy(&self, id: &AttachmentId, keep_source: bool) -> io::Result<()> {
        remove_dir(&self.work(id))?;
        if keep_source {
            return Ok(());
        }
        match std::fs::remove_file(self.source(id)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }

    /// Deletes everything of video `id`.
    pub(super) fn remove(&self, id: &AttachmentId) -> io::Result<()> {
        remove_dir(&self.home(id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_video_removed_while_it_was_worked_on_does_not_come_back() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(&tmp.path().join("videos")).unwrap();
        let id = AttachmentId::new("00000000-0000-4000-8000-0000000000a1").unwrap();
        let record = Record {
            owner: "phone".to_owned(),
            name: FileName::new("a.mp4").unwrap(),
            total_bytes: 3,
            created_ms: 1,
            used: false,
            state: Phase::Processing,
        };
        store.save(&id, &record).unwrap();
        store.write_at(&id, 0, b"abc").unwrap();
        let loaded = store.load().unwrap();
        assert_eq!((loaded[0].offset, &loaded[0].record), (3, &record));
        assert!(store.write_at(&id, 4, b"a hole").is_err());

        store.unrecord(&id).unwrap();
        assert_eq!(store.load().unwrap().len(), 0);
        assert!(!store.source(&id).exists());
    }
}
