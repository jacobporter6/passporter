//! The attachments directory on disk: one data file and one `<id>.json`
//! [`Record`] per upload. The data file is a photo's re-encoded pixels
//! (`<id>.jpg` or `<id>.png`) or a file's bytes as sent (`<id>--<name>`,
//! the [`FileName`] keeping its extension, which agents go by). The
//! directory is `0700` and every file `0600`.
//!
//! The data file is written first (a fresh temp file, synced, then renamed)
//! and the record second, so a record always has its data. A data file
//! without a record, or a temp file, is a leftover from a crash and is
//! deleted at startup.

use std::fs::{DirBuilder, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use protocol::{AttachmentContent, AttachmentId, AttachmentReceipt};
use serde::{Deserialize, Serialize};

const RECORD_EXT: &str = "json";
const TMP_SUFFIX: &str = ".tmp";
/// Between a file's id and its name.
const NAME_SEPARATOR: &str = "--";
/// Length of an [`AttachmentId`] (a UUID).
const ID_LEN: usize = 36;

/// What is kept about an upload: never its pixels or the upload's
/// metadata, only what the bridge itself produced.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Record {
    pub(crate) owner: String,
    pub(crate) bytes: u64,
    pub(crate) created_ms: u64,
    /// A photo or a file. Flattened, so records written before files
    /// existed (`mediaType`, `width`, `height`) still load as photos.
    #[serde(flatten)]
    pub(crate) content: AttachmentContent,
}

impl Record {
    pub(crate) fn receipt(&self, id: &AttachmentId) -> AttachmentReceipt {
        AttachmentReceipt {
            attachment_id: id.clone(),
            bytes: self.bytes,
            content: self.content.clone(),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Store {
    dir: PathBuf,
}

impl Store {
    /// Creates `dir` (`0700`) if needed and resolves it to an absolute
    /// path, the form agents are given.
    pub(crate) fn open(dir: &Path) -> io::Result<Self> {
        DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        Ok(Self {
            dir: std::fs::canonicalize(dir)?,
        })
    }

    /// Where `id`'s image lives. `AttachmentId` is a validated UUID, so
    /// this never leaves the directory.
    /// Where the data of attachment `id` holding `content` lives.
    pub(crate) fn data_path(&self, id: &AttachmentId, content: &AttachmentContent) -> PathBuf {
        self.dir.join(data_name(id, content))
    }

    fn record_path(&self, id: &AttachmentId) -> PathBuf {
        self.dir.join(format!("{id}.{RECORD_EXT}"))
    }

    /// Every stored upload. Deletes leftovers (temp files, images without
    /// a record) and records whose image is gone or that do not parse.
    pub(crate) fn load(&self) -> io::Result<Vec<(AttachmentId, Record)>> {
        let mut records = Vec::new();
        let mut data = Vec::new();
        for entry in std::fs::read_dir(&self.dir)? {
            let path = entry?.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.ends_with(TMP_SUFFIX) {
                remove_quietly(&path);
                continue;
            }
            let Some(id) = name
                .get(..ID_LEN)
                .and_then(|stem| AttachmentId::new(stem).ok())
            else {
                continue;
            };
            let rest = &name[ID_LEN..];
            if rest == format!(".{RECORD_EXT}") {
                records.push(id);
            } else if rest.starts_with('.') || rest.starts_with(NAME_SEPARATOR) {
                data.push(path);
            }
        }
        let mut loaded = Vec::new();
        for id in records {
            let path = self.record_path(&id);
            let record = std::fs::read(&path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Record>(&bytes).ok());
            match record {
                Some(record) if self.data_path(&id, &record.content).is_file() => {
                    loaded.push((id, record));
                }
                _ => {
                    tracing::warn!(path = %path.display(), "dropping an attachment record without readable data");
                    remove_quietly(&path);
                }
            }
        }
        for file in data {
            let kept = loaded
                .iter()
                .any(|(id, record)| self.data_path(id, &record.content) == file);
            if !kept {
                remove_quietly(&file);
            }
        }
        Ok(loaded)
    }

    pub(crate) fn save(&self, id: &AttachmentId, record: &Record, data: &[u8]) -> io::Result<()> {
        let path = self.data_path(id, &record.content);
        let mut tmp_name = path.clone().into_os_string();
        tmp_name.push(TMP_SUFFIX);
        let tmp = PathBuf::from(tmp_name);
        remove_if_present(&tmp)?;
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(data)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, &path)?;
        let json = serde_json::to_vec(record).map_err(io::Error::other)?;
        crate::private::write_atomically(&self.record_path(id), &json)
    }

    /// Deletes `id`'s image, then its record.
    pub(crate) fn remove(&self, id: &AttachmentId, content: &AttachmentContent) -> io::Result<()> {
        remove_if_present(&self.data_path(id, content))?;
        remove_if_present(&self.record_path(id))
    }
}

/// The data file's name for attachment `id` holding `content`.
fn data_name(id: &AttachmentId, content: &AttachmentContent) -> String {
    match content {
        AttachmentContent::Image { media_type, .. } => format!("{id}.{}", media_type.extension()),
        AttachmentContent::File { name } => format!("{id}{NAME_SEPARATOR}{}", name.as_str()),
    }
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

fn remove_quietly(path: &Path) {
    if let Err(error) = remove_if_present(path) {
        tracing::warn!(path = %path.display(), %error, "cannot delete a leftover attachment file");
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use protocol::{FileName, ImageType};

    use super::*;

    fn file(name: &str) -> AttachmentContent {
        AttachmentContent::File {
            name: FileName::new(name).expect("a safe name"),
        }
    }

    const ID: &str = "00000000-0000-4000-8000-0000000000a1";

    fn id() -> AttachmentId {
        AttachmentId::new(ID).expect("id")
    }

    fn jpeg() -> AttachmentContent {
        AttachmentContent::Image {
            media_type: ImageType::Jpeg,
            width: 1,
            height: 1,
        }
    }

    fn record() -> Record {
        Record {
            owner: "dev-0000000000000001".to_owned(),
            bytes: 3,
            created_ms: 5,
            content: jpeg(),
        }
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).expect("meta").permissions().mode() & 0o777
    }

    #[test]
    fn saves_privately_and_loads_again() {
        let tmp = tempfile::tempdir().expect("tmp");
        let store = Store::open(&tmp.path().join("attachments")).expect("open");
        assert_eq!(store.load().expect("load").len(), 0);
        store.save(&id(), &record(), b"jpg").expect("save");
        let image = store.data_path(&id(), &jpeg());
        assert!(image.is_absolute());
        assert_eq!(mode(&tmp.path().join("attachments")), 0o700);
        assert_eq!(mode(&image), 0o600);
        assert_eq!(mode(&store.record_path(&id())), 0o600);
        assert_eq!(std::fs::read(&image).expect("read"), b"jpg");
        assert_eq!(store.load().expect("load"), [(id(), record())]);
        store.remove(&id(), &jpeg()).expect("remove");
        store.remove(&id(), &jpeg()).expect("idempotent");
        assert_eq!(store.load().expect("load").len(), 0);
    }

    #[test]
    fn files_keep_their_name_and_load_again() {
        let tmp = tempfile::tempdir().expect("tmp");
        let store = Store::open(tmp.path()).expect("open");
        let record = Record {
            content: file("notes.pdf"),
            ..record()
        };
        store.save(&id(), &record, b"%PDF").expect("save");
        let path = store.data_path(&id(), &record.content);
        assert_eq!(
            path.file_name().and_then(|n| n.to_str()),
            Some(format!("{ID}--notes.pdf").as_str())
        );
        assert_eq!(mode(&path), 0o600);
        assert_eq!(store.load().expect("load"), [(id(), record.clone())]);
        store.remove(&id(), &record.content).expect("remove");
        assert_eq!(std::fs::read_dir(tmp.path()).expect("ls").count(), 0);
    }

    #[test]
    fn records_from_before_files_still_load() {
        let tmp = tempfile::tempdir().expect("tmp");
        let store = Store::open(tmp.path()).expect("open");
        std::fs::write(tmp.path().join(format!("{ID}.jpg")), b"jpg").expect("image");
        let old = r#"{"owner":"dev-0000000000000001","mediaType":"image/jpeg","bytes":3,"width":1,"height":1,"createdMs":5}"#;
        std::fs::write(tmp.path().join(format!("{ID}.json")), old).expect("record");
        assert_eq!(store.load().expect("load"), [(id(), record())]);
    }

    #[test]
    fn load_deletes_leftovers() {
        let tmp = tempfile::tempdir().expect("tmp");
        let store = Store::open(tmp.path()).expect("open");
        let orphan = "00000000-0000-4000-8000-0000000000b2";
        let lost = "00000000-0000-4000-8000-0000000000c3";
        std::fs::write(tmp.path().join(format!("{orphan}.jpg")), b"x").expect("orphan");
        std::fs::write(tmp.path().join(format!("{orphan}--a.pdf")), b"x").expect("orphan file");
        std::fs::write(tmp.path().join(format!("{ID}.jpg.tmp")), b"x").expect("tmp");
        std::fs::write(
            tmp.path().join(format!("{lost}.json")),
            serde_json::to_vec(&record()).expect("json"),
        )
        .expect("record without image");
        std::fs::write(tmp.path().join(format!("{ID}.json")), b"{broken").expect("bad");
        std::fs::write(tmp.path().join("notes.txt"), b"keep").expect("other");
        assert_eq!(store.load().expect("load").len(), 0);
        let left: Vec<_> = std::fs::read_dir(tmp.path())
            .expect("ls")
            .map(|e| e.expect("entry").file_name().into_string().expect("utf-8"))
            .collect();
        assert_eq!(left, ["notes.txt"]);
    }
}
