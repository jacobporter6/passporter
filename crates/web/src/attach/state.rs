//! The composer's attachment, pure so it is tested on the host: whether it
//! is a photo or a file, where its upload is, whether Send may go, and
//! what the prompt carries.

use protocol::{Action, ActionKind, AttachmentId, Attachments, PromptText, ValidationError};

/// Longest edge of the image the phone uploads, in pixels: plenty for an
/// agent to read a screenshot or see a board, small over mobile data.
pub const MAX_EDGE: u32 = 2048;
/// JPEG quality of the upload (0 to 1).
pub const JPEG_QUALITY: f64 = 0.85;
/// Longest edge of the thumbnail drawn in the composer, in CSS pixels.
pub const THUMB_EDGE: u32 = 56;
/// What a photo sent without words says, so the agent knows to look.
pub const PHOTO_ONLY_TEXT: &str = "Please look at the attached image.";
/// What a file sent without words says.
pub const FILE_ONLY_TEXT: &str = "Please look at the attached file.";
/// Declared types the browser decodes, so they go as photos: shrunk to
/// [`MAX_EDGE`] and re-encoded as JPEG. Anything else goes as a file.
const PHOTO_TYPES: [&str; 6] = [
    "image/jpeg",
    "image/png",
    "image/webp",
    "image/gif",
    "image/bmp",
    "image/avif",
];

/// What the user picked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    /// A photo: shrunk and re-encoded here, re-encoded again by the bridge.
    Photo,
    /// Any other file, sent as it is under its name.
    File {
        /// Its name on the phone (the bridge makes it safe).
        name: String,
    },
}

impl Kind {
    /// What a picked file declared `media_type` and called `name` is.
    #[must_use]
    pub fn of(media_type: &str, name: &str) -> Self {
        if PHOTO_TYPES.contains(&media_type.to_ascii_lowercase().as_str()) {
            Self::Photo
        } else {
            let name = if name.trim().is_empty() { "file" } else { name };
            Self::File {
                name: name.to_owned(),
            }
        }
    }

    /// Whether this is a photo.
    #[must_use]
    pub const fn is_photo(&self) -> bool {
        matches!(self, Self::Photo)
    }
}

/// Where a photo's upload is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Phase {
    /// Being shrunk and sent to the bridge.
    Uploading,
    /// On the bridge: a prompt may carry it.
    Ready,
    /// It could not be sent; the text says why.
    Failed(String),
}

impl Phase {
    /// The preview's classes.
    #[must_use]
    pub const fn class(&self) -> &'static str {
        match self {
            Self::Uploading => "attach-preview attach-uploading",
            Self::Ready => "attach-preview",
            Self::Failed(_) => "attach-preview attach-failed",
        }
    }

    /// The preview's status line for an attachment of `kind`.
    #[must_use]
    pub fn status(&self, kind: &Kind) -> String {
        match (self, kind) {
            (Self::Uploading, Kind::Photo) => "Uploading photo…".to_owned(),
            (Self::Uploading, Kind::File { name }) => format!("Uploading {name}…"),
            (Self::Ready, Kind::Photo) => "Photo attached".to_owned(),
            (Self::Ready, Kind::File { name }) => format!("{name} attached"),
            (Self::Failed(why), _) => why.clone(),
        }
    }
}

/// The photo or file attached to the composer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    /// Its id, picked here: also the upload's idempotency key.
    pub id: AttachmentId,
    /// A photo or a file.
    pub kind: Kind,
    /// Its upload.
    pub phase: Phase,
}

impl Attachment {
    /// An attachment just picked, uploading.
    #[must_use]
    pub const fn new(id: AttachmentId, kind: Kind) -> Self {
        Self {
            id,
            kind,
            phase: Phase::Uploading,
        }
    }

    /// The upload of attachment `id` ended with `outcome` (a failure's text).
    /// Ignored unless this is still that photo: a removed or replaced
    /// photo's late answer changes nothing.
    pub fn settle(&mut self, id: &AttachmentId, outcome: Result<(), String>) {
        if &self.id == id {
            self.phase = outcome.map_or_else(Phase::Failed, |()| Phase::Ready);
        }
    }

    /// The failure's text, if the upload failed.
    #[must_use]
    pub fn failure(&self) -> Option<&str> {
        match &self.phase {
            Phase::Failed(why) => Some(why),
            Phase::Uploading | Phase::Ready => None,
        }
    }
}

/// An uploaded attachment as it is handed between the page and the extras
/// module, or kept for later: what a prompt needs, and what its preview
/// says.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Kept {
    /// Its id on the bridge.
    pub id: AttachmentId,
    /// A file's name; `None` for a photo.
    pub name: Option<String>,
}

impl Kept {
    /// `attached`, if it is on the bridge.
    #[must_use]
    pub fn of(attached: &Attachment) -> Option<Self> {
        (attached.phase == Phase::Ready).then(|| Self {
            id: attached.id.clone(),
            name: match &attached.kind {
                Kind::Photo => None,
                Kind::File { name } => Some(name.clone()),
            },
        })
    }
}

impl From<Kept> for Attachment {
    fn from(kept: Kept) -> Self {
        Self {
            id: kept.id,
            kind: kept.name.map_or(Kind::Photo, |name| Kind::File { name }),
            phase: Phase::Ready,
        }
    }
}

/// What the Send button may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    /// Nothing to send.
    Empty,
    /// The attachment is still uploading.
    Waiting,
    /// The attachment failed: remove it (or attach it again) first.
    Blocked,
    /// Send.
    Ready,
}

/// Whether the composer's `text` and `attached` may be sent now.
#[must_use]
pub fn gate(text: &str, attached: Option<&Attachment>) -> Gate {
    match attached.map(|attached| &attached.phase) {
        None if text.trim().is_empty() => Gate::Empty,
        None | Some(Phase::Ready) => Gate::Ready,
        Some(Phase::Uploading) => Gate::Waiting,
        Some(Phase::Failed(_)) => Gate::Blocked,
    }
}

/// The prompt text for the composer's `text`: as typed, or
/// [`PHOTO_ONLY_TEXT`] or [`FILE_ONLY_TEXT`] when only an attachment of
/// `kind` goes.
///
/// # Errors
///
/// The text is not a valid prompt (too long, a control character), or
/// empty without an attachment.
pub fn prompt_text(text: &str, kind: Option<&Kind>) -> Result<PromptText, ValidationError> {
    let text = text.trim_end();
    match kind {
        Some(Kind::Photo) if text.trim().is_empty() => PromptText::new(PHOTO_ONLY_TEXT),
        Some(Kind::File { .. }) if text.trim().is_empty() => PromptText::new(FILE_ONLY_TEXT),
        _ => PromptText::new(text),
    }
}

/// `action` carrying `attached`, if it is a prompt and the attachment is
/// on the bridge; otherwise `action` as it was.
#[must_use]
pub fn attach(mut action: Action, attached: Option<&Attachment>) -> Action {
    if let (ActionKind::Prompt(prompt), Some(attached)) = (&mut action.kind, attached)
        && attached.phase == Phase::Ready
        && let Ok(attachments) = Attachments::new(vec![attached.id.clone()])
    {
        prompt.attachments = attachments;
    }
    action
}

/// `width` x `height` shrunk to fit within `max` on its longest edge, the
/// aspect ratio kept (each edge at least 1); never enlarged.
#[must_use]
pub fn fit(width: u32, height: u32, max: u32) -> (u32, u32) {
    let longest = width.max(height);
    if longest <= max || longest == 0 {
        return (width.max(1), height.max(1));
    }
    let scale = |edge: u32| {
        let scaled = u64::from(edge) * u64::from(max) / u64::from(longest);
        u32::try_from(scaled).unwrap_or(max).max(1)
    };
    (scale(width), scale(height))
}

/// What to tell the user when the bridge answered the upload of a photo
/// (`photo`) or file with `status` (`None`: no answer at all).
#[must_use]
pub const fn failure_text(status: Option<u16>, photo: bool) -> &'static str {
    match (status, photo) {
        (None, _) => "Couldn't reach the bridge. Remove it and try again.",
        (Some(401 | 403), _) => "This phone isn't signed in to the bridge.",
        (Some(413), true) => "That photo is too large.",
        (Some(413), false) => "That file is too large for the bridge.",
        (Some(415 | 422), true) => "That file isn't a photo the bridge can read.",
        (Some(429), _) => "Too many uploads at once. Try again in a minute.",
        (Some(507), _) => "The bridge has no room for more attachments right now.",
        (Some(_), true) => "The bridge couldn't take the photo.",
        (Some(_), false) => "The bridge couldn't take the file.",
    }
}

#[cfg(test)]
mod tests {
    use protocol::{AgentId, IdempotencyKey, Origin, PromptPayload, Seq, Timestamp};

    use super::*;

    const A: &str = "00000000-0000-4000-8000-0000000000a1";
    const B: &str = "00000000-0000-4000-8000-0000000000b2";

    fn id(s: &str) -> AttachmentId {
        AttachmentId::new(s).unwrap()
    }

    fn ready(s: &str) -> Attachment {
        Attachment {
            id: id(s),
            kind: Kind::Photo,
            phase: Phase::Ready,
        }
    }

    fn pdf() -> Kind {
        Kind::File {
            name: "notes.pdf".to_owned(),
        }
    }

    fn prompt(text: &str) -> Action {
        Action {
            idempotency_key: IdempotencyKey::new("9ca09978-ef89-46fd-9a85-118b84bee7b4").unwrap(),
            agent_id: "w1:p1".parse::<AgentId>().unwrap(),
            expected_seq: Seq(3),
            created_at: Timestamp::from_unix_millis(1),
            kind: ActionKind::Prompt(PromptPayload::text(PromptText::new(text).unwrap())),
            origin: Origin::App,
        }
    }

    #[test]
    fn send_waits_for_the_upload() {
        assert_eq!(gate("", None), Gate::Empty);
        assert_eq!(gate("  \n", None), Gate::Empty);
        assert_eq!(gate("hi", None), Gate::Ready);
        let mut photo = Attachment::new(id(A), Kind::Photo);
        assert_eq!(gate("", Some(&photo)), Gate::Waiting);
        assert_eq!(gate("hi", Some(&photo)), Gate::Waiting);
        photo.settle(&id(A), Ok(()));
        assert_eq!(gate("", Some(&photo)), Gate::Ready);
        photo.settle(&id(A), Err("no".into()));
        assert_eq!(gate("hi", Some(&photo)), Gate::Blocked);
        assert_eq!(photo.failure(), Some("no"));
    }

    #[test]
    fn the_preview_says_where_the_upload_is() {
        assert_eq!(Phase::Uploading.status(&Kind::Photo), "Uploading photo…");
        assert_eq!(Phase::Uploading.status(&pdf()), "Uploading notes.pdf…");
        assert_eq!(Phase::Ready.status(&Kind::Photo), "Photo attached");
        assert_eq!(Phase::Ready.status(&pdf()), "notes.pdf attached");
        assert!(Phase::Uploading.class().contains("attach-uploading"));
        assert_eq!(Phase::Ready.class(), "attach-preview");
        let failed = Phase::Failed("Too big.".into());
        assert_eq!(failed.status(&pdf()), "Too big.");
        assert!(failed.class().contains("attach-failed"));
    }

    #[test]
    fn photos_the_browser_decodes_shrink_and_the_rest_go_as_files() {
        assert_eq!(Kind::of("image/jpeg", "IMG_1.jpg"), Kind::Photo);
        assert_eq!(Kind::of("IMAGE/PNG", "s.png"), Kind::Photo);
        assert_eq!(Kind::of("application/pdf", "notes.pdf"), pdf());
        // Not decodable everywhere, or not pixels: sent as they are.
        assert!(!Kind::of("image/heic", "IMG_2.heic").is_photo());
        assert!(!Kind::of("image/svg+xml", "logo.svg").is_photo());
        assert_eq!(
            Kind::of("", " "),
            Kind::File {
                name: "file".to_owned()
            }
        );
    }

    #[test]
    fn a_late_answer_for_another_photo_changes_nothing() {
        let mut photo = Attachment::new(id(B), Kind::Photo);
        photo.settle(&id(A), Ok(()));
        assert_eq!(photo.phase, Phase::Uploading);
        assert_eq!(photo.failure(), None);
    }

    #[test]
    fn only_an_uploaded_attachment_is_kept_and_comes_back_ready() {
        assert_eq!(Kept::of(&Attachment::new(id(A), pdf())), None);
        for kind in [Kind::Photo, pdf()] {
            let attached = Attachment { kind, ..ready(A) };
            let kept = Kept::of(&attached).expect("uploaded");
            let json = serde_json::to_string(&kept).unwrap();
            let back: Kept = serde_json::from_str(&json).unwrap();
            assert_eq!(Attachment::from(back), attached);
        }
    }

    #[test]
    fn an_attachment_alone_says_to_look_at_it() {
        let photo = Some(&Kind::Photo);
        assert_eq!(prompt_text("", photo).unwrap().as_str(), PHOTO_ONLY_TEXT);
        assert_eq!(prompt_text("  ", photo).unwrap().as_str(), PHOTO_ONLY_TEXT);
        assert_eq!(
            prompt_text("", Some(&pdf())).unwrap().as_str(),
            FILE_ONLY_TEXT
        );
        assert_eq!(prompt_text("why?\n", photo).unwrap().as_str(), "why?");
        assert_eq!(prompt_text("why?  ", None).unwrap().as_str(), "why?");
        assert!(prompt_text("", None).is_err());
        assert!(prompt_text("\u{1b}[A", photo).is_err());
    }

    #[test]
    fn only_a_ready_photo_rides_on_a_prompt() {
        let carried = attach(prompt("see"), Some(&ready(A)));
        let ActionKind::Prompt(payload) = &carried.kind else {
            panic!("a prompt");
        };
        assert_eq!(payload.attachments.as_slice(), [id(A)]);
        let uploading = attach(prompt("see"), Some(&Attachment::new(id(A), pdf())));
        assert_eq!(uploading, prompt("see"));
        assert_eq!(attach(prompt("see"), None), prompt("see"));
        let mut interrupt = prompt("x");
        interrupt.kind = ActionKind::Interrupt(protocol::InterruptPayload {});
        assert_eq!(attach(interrupt.clone(), Some(&ready(A))), interrupt);
    }

    #[test]
    fn images_shrink_to_fit_and_never_grow() {
        assert_eq!(fit(4032, 3024, MAX_EDGE), (2048, 1536));
        assert_eq!(fit(3024, 4032, MAX_EDGE), (1536, 2048));
        assert_eq!(fit(800, 600, MAX_EDGE), (800, 600));
        assert_eq!(fit(10_000, 3, 100), (100, 1));
        assert_eq!(fit(0, 0, 100), (1, 1));
    }

    #[test]
    fn failures_read_as_sentences() {
        for status in [
            None,
            Some(401),
            Some(413),
            Some(415),
            Some(429),
            Some(500),
            Some(507),
        ] {
            for photo in [true, false] {
                let text = failure_text(status, photo);
                assert!(text.ends_with('.'), "{text}");
            }
        }
        assert_ne!(failure_text(Some(413), true), failure_text(Some(415), true));
        assert!(failure_text(Some(413), false).contains("file"));
    }
}
