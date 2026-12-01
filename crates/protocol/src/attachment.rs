//! Attachments (design §5): `POST /v1/attachments` uploads one photo or
//! file, and a prompt names the uploads it carries ([`Attachments`],
//! inbound: strict). The upload answers with an [`AttachmentReceipt`]
//! (outbound: tolerant):
//!
//! ```json
//! { "attachmentId": "9ca09978-ef89-46fd-9a85-118b84bee7b4", "bytes": 48213, "mediaType": "image/jpeg", "width": 2048, "height": 1536 }
//! { "attachmentId": "0b5e3f5c-7d21-4c39-9a51-2f1c8e0d6a44", "bytes": 912004, "name": "invoice_2026.pdf" }
//! ```
//!
//! The upload's body is the raw bytes and its id travels in the
//! `Idempotency-Key` header, so a retry after a lost reply is harmless.
//!
//! - A **photo** is declared `image/jpeg`, `image/png` or `image/webp`. The
//!   bridge sniffs the bytes, never trusting the declared type, and
//!   re-encodes the pixels, so metadata (EXIF, GPS) never reaches its disk.
//! - Any other **file** names itself in the [`ATTACHMENT_NAME_HEADER`]
//!   (percent-encoded UTF-8). The bridge stores its bytes as sent, under
//!   the name made safe ([`FileName`]); it is untrusted data for the agent
//!   like anything else it reads.

use serde::{Deserialize, Serialize};

use crate::error::ValidationError;
use crate::ids::AttachmentId;

/// Most attachments one prompt may carry.
pub const MAX_ATTACHMENTS: usize = 4;

/// The header carrying an upload's [`AttachmentId`].
pub const IDEMPOTENCY_KEY_HEADER: &str = "idempotency-key";

/// The header naming an uploaded file (not a photo): its name on the
/// phone, percent-encoded UTF-8 (`encodeURIComponent`).
pub const ATTACHMENT_NAME_HEADER: &str = "attachment-name";

/// Longest [`FileName`], in bytes.
pub const MAX_FILE_NAME_BYTES: usize = 96;
/// Longest extension [`FileName::from_upload`] keeps when it shortens a
/// name, in bytes (dot included).
const MAX_KEPT_EXTENSION_BYTES: usize = 16;

/// The uploads a prompt carries: at most [`MAX_ATTACHMENTS`], each once.
/// Empty (the default) for a plain prompt.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(try_from = "Vec<AttachmentId>", into = "Vec<AttachmentId>")]
pub struct Attachments(Vec<AttachmentId>);

impl Attachments {
    /// Validates `ids`: at most [`MAX_ATTACHMENTS`], no id twice.
    pub fn new(ids: Vec<AttachmentId>) -> Result<Self, ValidationError> {
        if ids.len() > MAX_ATTACHMENTS {
            return Err(ValidationError::TooLong {
                field: "attachments",
                max: MAX_ATTACHMENTS,
                actual: ids.len(),
            });
        }
        if ids.iter().enumerate().any(|(i, id)| ids[..i].contains(id)) {
            return Err(ValidationError::Duplicate {
                field: "attachments",
            });
        }
        Ok(Self(ids))
    }

    /// The ids, in the order the prompt lists them.
    #[must_use]
    pub fn as_slice(&self) -> &[AttachmentId] {
        &self.0
    }

    /// Whether there are none.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl TryFrom<Vec<AttachmentId>> for Attachments {
    type Error = ValidationError;

    fn try_from(ids: Vec<AttachmentId>) -> Result<Self, Self::Error> {
        Self::new(ids)
    }
}

impl From<Attachments> for Vec<AttachmentId> {
    fn from(attachments: Attachments) -> Self {
        attachments.0
    }
}

/// The format an attachment is stored in, after the bridge re-encoded it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ImageType {
    /// `image/jpeg` (photos, and any lossy upload).
    #[serde(rename = "image/jpeg")]
    Jpeg,
    /// `image/png` (screenshots stay lossless).
    #[serde(rename = "image/png")]
    Png,
}

impl ImageType {
    /// The media type, e.g. `image/jpeg`.
    #[must_use]
    pub const fn media_type(self) -> &'static str {
        match self {
            Self::Jpeg => "image/jpeg",
            Self::Png => "image/png",
        }
    }

    /// The file extension, without the dot.
    #[must_use]
    pub const fn extension(self) -> &'static str {
        match self {
            Self::Jpeg => "jpg",
            Self::Png => "png",
        }
    }
}

/// An uploaded file's name, made safe to be a file name on the bridge and
/// an `@` mention in a prompt: one path component of letters, digits,
/// `.`, `-` and `_`, not starting with a dot, at most
/// [`MAX_FILE_NAME_BYTES`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct FileName(String);

impl FileName {
    /// The safe form of `raw`, a name as the phone gave it: the last path
    /// component, every other character as `_` (runs of them as one),
    /// leading dots and underscores dropped, shortened to
    /// [`MAX_FILE_NAME_BYTES`] keeping a short extension.
    ///
    /// # Errors
    ///
    /// Nothing usable is left (`Empty`).
    pub fn from_upload(raw: &str) -> Result<Self, ValidationError> {
        let base = raw.rsplit(['/', '\\']).next().unwrap_or_default();
        let mut name = String::with_capacity(base.len());
        for c in base.chars() {
            let c = if allowed(c) { c } else { '_' };
            if !(c == '_' && name.ends_with('_')) {
                name.push(c);
            }
        }
        let name = name.trim_start_matches(['.', '_']);
        let name = shorten(name);
        Self::new(name)
    }

    /// Validates an already safe `name` (as [`Self::from_upload`] makes).
    ///
    /// # Errors
    ///
    /// It is empty, too long, or not in the safe form.
    pub fn new(name: impl Into<String>) -> Result<Self, ValidationError> {
        let name = name.into();
        if name.is_empty() {
            return Err(ValidationError::Empty { field: "name" });
        }
        if name.len() > MAX_FILE_NAME_BYTES {
            return Err(ValidationError::TooLong {
                field: "name",
                max: MAX_FILE_NAME_BYTES,
                actual: name.len(),
            });
        }
        if name.starts_with('.') || !name.chars().all(allowed) {
            return Err(ValidationError::InvalidCharacter { field: "name" });
        }
        Ok(Self(name))
    }

    /// The name.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Whether `c` may stay in a [`FileName`].
fn allowed(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '.' | '-' | '_')
}

/// `name` within [`MAX_FILE_NAME_BYTES`], keeping its extension if short.
fn shorten(name: &str) -> String {
    if name.len() <= MAX_FILE_NAME_BYTES {
        return name.to_owned();
    }
    let extension = name
        .rfind('.')
        .map(|dot| &name[dot..])
        .filter(|ext| ext.len() <= MAX_KEPT_EXTENSION_BYTES)
        .unwrap_or_default();
    let mut stem_end = MAX_FILE_NAME_BYTES - extension.len();
    while !name.is_char_boundary(stem_end) {
        stem_end -= 1;
    }
    format!("{}{extension}", &name[..stem_end])
}

impl TryFrom<String> for FileName {
    type Error = ValidationError;

    fn try_from(name: String) -> Result<Self, Self::Error> {
        Self::new(name)
    }
}

impl From<FileName> for String {
    fn from(name: FileName) -> Self {
        name.0
    }
}

impl core::fmt::Display for FileName {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(&self.0)
    }
}

/// What an attachment is, once stored. Untagged: the fields tell a photo
/// from a file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AttachmentContent {
    /// A photo, re-encoded by the bridge.
    #[serde(rename_all = "camelCase")]
    Image {
        /// The stored format.
        media_type: ImageType,
        /// Stored width in pixels.
        width: u32,
        /// Stored height in pixels.
        height: u32,
    },
    /// Any other file, stored as sent.
    File {
        /// Its name, made safe.
        name: FileName,
    },
}

/// What `POST /v1/attachments` answers: the stored attachment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentReceipt {
    /// The id to name in a prompt's `attachments`.
    pub attachment_id: AttachmentId,
    /// The stored size in bytes.
    pub bytes: u64,
    /// A photo or a file.
    #[serde(flatten)]
    pub content: AttachmentContent,
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "00000000-0000-4000-8000-0000000000a1";
    const B: &str = "00000000-0000-4000-8000-0000000000b2";

    fn id(s: &str) -> AttachmentId {
        AttachmentId::new(s).unwrap()
    }

    #[test]
    fn attachments_are_bounded_and_unique() {
        assert!(Attachments::new(Vec::new()).unwrap().is_empty());
        let two = Attachments::new(vec![id(A), id(B)]).unwrap();
        assert_eq!(two.as_slice(), [id(A), id(B)]);
        assert_eq!(
            Attachments::new(vec![id(A), id(A)]),
            Err(ValidationError::Duplicate {
                field: "attachments"
            })
        );
        let many: Vec<_> = (0..=MAX_ATTACHMENTS)
            .map(|i| id(&format!("00000000-0000-4000-8000-00000000000{i}")))
            .collect();
        assert!(matches!(
            Attachments::new(many),
            Err(ValidationError::TooLong { .. })
        ));
    }

    #[test]
    fn attachments_deserialize_strictly() {
        let ok: Attachments = serde_json::from_str(&format!(r#"["{A}"]"#)).unwrap();
        assert_eq!(ok.as_slice(), [id(A)]);
        assert!(serde_json::from_str::<Attachments>(&format!(r#"["{A}","{A}"]"#)).is_err());
        assert!(serde_json::from_str::<Attachments>(r#"["../etc/passwd"]"#).is_err());
        assert!(
            serde_json::from_str::<Attachments>(r#"["A0000000-0000-4000-8000-000000000000"]"#)
                .is_err()
        );
    }

    #[test]
    fn receipts_use_media_types() {
        let receipt = AttachmentReceipt {
            attachment_id: id(A),
            bytes: 10,
            content: AttachmentContent::Image {
                media_type: ImageType::Png,
                width: 3,
                height: 2,
            },
        };
        let json = serde_json::to_string(&receipt).unwrap();
        assert!(json.contains(r#""mediaType":"image/png""#), "{json}");
        assert!(json.contains(r#""width":3"#), "{json}");
        assert_eq!(
            serde_json::from_str::<AttachmentReceipt>(&json).unwrap(),
            receipt
        );
        assert_eq!(ImageType::Jpeg.extension(), "jpg");
        assert_eq!(ImageType::Jpeg.media_type(), "image/jpeg");
    }

    #[test]
    fn file_receipts_carry_the_name() {
        let receipt = AttachmentReceipt {
            attachment_id: id(B),
            bytes: 7,
            content: AttachmentContent::File {
                name: FileName::new("notes.pdf").unwrap(),
            },
        };
        let json = serde_json::to_string(&receipt).unwrap();
        assert!(json.contains(r#""name":"notes.pdf""#), "{json}");
        assert_eq!(
            serde_json::from_str::<AttachmentReceipt>(&json).unwrap(),
            receipt
        );
    }

    #[test]
    fn file_names_are_made_safe() {
        let safe = |raw: &str| FileName::from_upload(raw).map(|n| n.as_str().to_owned());
        assert_eq!(safe("report.pdf").unwrap(), "report.pdf");
        assert_eq!(safe("../../etc/passwd").unwrap(), "passwd");
        assert_eq!(safe("C:\\Users\\me\\a b.txt").unwrap(), "a_b.txt");
        assert_eq!(
            safe("my report (final).pdf").unwrap(),
            "my_report_final_.pdf"
        );
        assert_eq!(safe(".bashrc").unwrap(), "bashrc");
        assert_eq!(safe("Übersicht.md").unwrap(), "Übersicht.md");
        assert_eq!(safe("@x\u{0}\n.csv").unwrap(), "x_.csv");
        assert!(safe("").is_err());
        assert!(safe("../..").is_err());
        assert!(safe("///").is_err());
        let long = format!("{}.pdf", "é".repeat(100));
        let kept = safe(&long).unwrap();
        assert!(kept.len() <= MAX_FILE_NAME_BYTES, "{kept}");
        assert_eq!(
            kept.rsplit_once('.').map(|(_, ext)| ext),
            Some("pdf"),
            "{kept}"
        );
    }

    #[test]
    fn stored_names_must_already_be_safe() {
        assert!(FileName::new("ok-1_2.txt").is_ok());
        for bad in ["", ".hidden", "a/b", "a b", "a\u{7}", &"x".repeat(97)] {
            assert!(FileName::new(bad).is_err(), "{bad:?}");
            assert!(serde_json::from_str::<FileName>(&format!("{bad:?}")).is_err());
        }
    }
}
