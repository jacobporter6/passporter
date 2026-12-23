//! The composer's attachments, pure so they are tested on the host: whether
//! each is a photo or a file, where its upload is, whether Send may go, and
//! what the prompt carries.

use protocol::{
    Action, ActionKind, AttachmentId, Attachments, MAX_ATTACHMENTS, PromptText, ValidationError,
};

use crate::voice::phase::append_transcript;

/// Longest edge of the image the phone uploads, in pixels: plenty for an
/// agent to read a screenshot or see a board, small over mobile data.
pub const MAX_EDGE: u32 = 2048;
/// JPEG quality of the upload (0 to 1).
pub const JPEG_QUALITY: f64 = 0.85;
/// Longest edge of the thumbnail drawn in the composer, in CSS pixels.
pub const THUMB_EDGE: u32 = 56;
/// What a photo sent without words says, so the agent knows to look.
pub const PHOTO_ONLY_TEXT: &str = "Please look at the attached image.";
/// What several photos sent without words say.
pub const PHOTOS_ONLY_TEXT: &str = "Please look at the attached images.";
/// What a file sent without words says.
pub const FILE_ONLY_TEXT: &str = "Please look at the attached file.";
/// What several attachments, not all photos, sent without words say.
pub const FILES_ONLY_TEXT: &str = "Please look at the attached files.";
/// What a video without speech, sent without words, says.
pub const VIDEO_ONLY_TEXT: &str = "Please watch the attached video.";
/// Most bytes a video's words may bring the composer's text to: the
/// composer takes 16,000 characters, a prompt a little more.
const MAX_TEXT: usize = 16_000;
/// Declared types the bridge takes apart as videos.
const VIDEO_TYPES: [&str; 6] = [
    "video/mp4",
    "video/quicktime",
    "video/webm",
    "video/3gpp",
    "video/3gpp2",
    "video/x-matroska",
];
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
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Kind {
    /// A photo: shrunk and re-encoded here, re-encoded again by the bridge.
    Photo,
    /// A video, sent in chunks; the bridge takes frames and speech from it.
    Video {
        /// Its name on the phone.
        name: String,
    },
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
        let media_type = media_type.to_ascii_lowercase();
        // `video/webm;codecs=vp8`: only the type counts.
        let media_type = media_type.split(';').next().unwrap_or_default();
        let named = |fallback: &str| {
            let name = if name.trim().is_empty() {
                fallback
            } else {
                name
            };
            name.to_owned()
        };
        if PHOTO_TYPES.contains(&media_type) {
            Self::Photo
        } else if VIDEO_TYPES.contains(&media_type) {
            Self::Video {
                name: named("video"),
            }
        } else {
            Self::File {
                name: named("file"),
            }
        }
    }

    /// Whether this is a photo.
    #[must_use]
    pub const fn is_photo(&self) -> bool {
        matches!(self, Self::Photo)
    }

    /// Whether this is a video.
    #[must_use]
    pub const fn is_video(&self) -> bool {
        matches!(self, Self::Video { .. })
    }
}

/// Where an attachment's upload is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Phase {
    /// Being shrunk and sent to the bridge.
    Uploading,
    /// A video, this many percent of it on the bridge. Only its preview
    /// knows.
    Sending(u8),
    /// A video the bridge is taking apart. Only its preview knows.
    Reading,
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
            Self::Uploading | Self::Sending(_) | Self::Reading => "attach-preview attach-uploading",
            Self::Ready => "attach-preview",
            Self::Failed(_) => "attach-preview attach-failed",
        }
    }

    /// The preview's status line for an attachment of `kind`.
    #[must_use]
    pub fn status(&self, kind: &Kind) -> String {
        match (self, kind) {
            (Self::Sending(percent), Kind::File { name } | Kind::Video { name }) => {
                format!("Uploading {name}… {percent}%")
            }
            (Self::Uploading | Self::Sending(_), Kind::Photo) => "Uploading photo…".to_owned(),
            (Self::Uploading, Kind::File { name } | Kind::Video { name }) => {
                format!("Uploading {name}…")
            }
            (Self::Reading, _) => "Reading the video…".to_owned(),
            (Self::Ready, Kind::Photo) => "Photo attached".to_owned(),
            (Self::Ready, Kind::File { name } | Kind::Video { name }) => {
                format!("{name} attached")
            }
            (Self::Failed(why), _) => why.clone(),
        }
    }
}

/// A photo, video or file attached to the composer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    /// Its id, picked here: also the upload's idempotency key.
    pub id: AttachmentId,
    /// A photo or a file.
    pub kind: Kind,
    /// Its upload.
    pub phase: Phase,
    /// What a video says, until it is added to the composer's text
    /// ([`take_said`]).
    pub said: Option<String>,
}

impl Attachment {
    /// An attachment just picked, uploading.
    #[must_use]
    pub const fn new(id: AttachmentId, kind: Kind) -> Self {
        Self {
            id,
            kind,
            phase: Phase::Uploading,
            said: None,
        }
    }

    /// The failure's text, if the upload failed.
    #[must_use]
    pub fn failure(&self) -> Option<&str> {
        match &self.phase {
            Phase::Failed(why) => Some(why),
            _ => None,
        }
    }
}

/// What to say when more is picked than [`has_room`] allows.
#[must_use]
pub fn full_text() -> String {
    format!("A message takes at most {MAX_ATTACHMENTS} attachments.")
}

/// Whether a message carrying `attached` may take one more.
#[must_use]
pub const fn has_room(attached: &[Attachment]) -> bool {
    attached.len() < MAX_ATTACHMENTS
}

/// How an upload ended: what a video says (if anything), or a failure's
/// text.
pub type Outcome = Result<Option<String>, String>;

/// The upload of attachment `id` ended with `outcome`. Ignored unless it
/// is still among `attached`: a removed one's late answer changes nothing.
pub fn settle(attached: &mut [Attachment], id: &AttachmentId, outcome: Outcome) {
    if let Some(attachment) = attached.iter_mut().find(|a| &a.id == id) {
        match outcome {
            Ok(said) => {
                attachment.phase = Phase::Ready;
                attachment.said = said.filter(|said| !said.trim().is_empty());
            }
            Err(why) => attachment.phase = Phase::Failed(why),
        }
    }
}

/// Adds what the videos among `attached` say, once each, to the composer's
/// `text`. False if some of it did not fit (the agent has it all in the
/// video's notes anyway).
pub fn take_said(attached: &mut [Attachment], text: &mut String) -> bool {
    let mut fits = true;
    for said in attached.iter_mut().filter_map(|a| a.said.take()) {
        let longer = append_transcript(text, &said);
        if longer.len() <= MAX_TEXT {
            *text = longer;
        } else {
            fits = false;
        }
    }
    fits
}

/// What to say when [`take_said`] could not add everything.
pub const TOO_LONG_TEXT: &str =
    "That video says too much for one message. The agent gets a transcript with it.";

/// An attachment as it is handed between the page and the extras module:
/// what a prompt needs, and what its preview says.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Kept {
    /// Its id on the bridge.
    pub id: AttachmentId,
    /// What it is.
    pub kind: Kind,
    /// Why its upload failed, if it did.
    #[serde(default)]
    pub failed: Option<String>,
}

impl Kept {
    /// `attached`, if it is on the bridge.
    #[must_use]
    pub fn of(attached: &Attachment) -> Option<Self> {
        (attached.phase == Phase::Ready).then(|| attached.into())
    }
}

impl From<&Attachment> for Kept {
    fn from(attached: &Attachment) -> Self {
        Self {
            id: attached.id.clone(),
            kind: attached.kind.clone(),
            failed: attached.failure().map(str::to_owned),
        }
    }
}

impl From<Kept> for Attachment {
    fn from(kept: Kept) -> Self {
        Self {
            id: kept.id,
            kind: kept.kind,
            phase: kept.failed.map_or(Phase::Ready, Phase::Failed),
            said: None,
        }
    }
}

/// What the Send button may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    /// Nothing to send.
    Empty,
    /// An attachment is still uploading.
    Waiting,
    /// An attachment failed: remove it (or attach it again) first.
    Blocked,
    /// Send.
    Ready,
}

/// Whether the composer's `text` and `attached` may be sent now.
#[must_use]
pub fn gate(text: &str, attached: &[Attachment]) -> Gate {
    if attached.is_empty() && text.trim().is_empty() {
        Gate::Empty
    } else if attached.iter().any(|a| a.failure().is_some()) {
        Gate::Blocked
    } else if attached.iter().any(|a| a.phase != Phase::Ready) {
        Gate::Waiting
    } else {
        Gate::Ready
    }
}

/// The prompt text for the composer's `text`: as typed, or words asking
/// to look at what is `attached` when only that goes.
///
/// # Errors
///
/// The text is not a valid prompt (too long, a control character), or
/// empty without an attachment.
pub fn prompt_text(text: &str, attached: &[Attachment]) -> Result<PromptText, ValidationError> {
    let text = text.trim_end();
    if !text.is_empty() {
        return PromptText::new(text);
    }
    PromptText::new(match attached {
        [] => text,
        [one] if one.kind.is_photo() => PHOTO_ONLY_TEXT,
        [one] if one.kind.is_video() => VIDEO_ONLY_TEXT,
        [_] => FILE_ONLY_TEXT,
        many if many.iter().all(|a| a.kind.is_photo()) => PHOTOS_ONLY_TEXT,
        _ => FILES_ONLY_TEXT,
    })
}

/// `action` carrying `attached` in order, if it is a prompt and they are
/// all on the bridge; otherwise `action` as it was.
#[must_use]
pub fn attach(mut action: Action, attached: &[Attachment]) -> Action {
    if let ActionKind::Prompt(prompt) = &mut action.kind
        && attached.iter().all(|a| a.phase == Phase::Ready)
        && let Ok(attachments) = Attachments::new(attached.iter().map(|a| a.id.clone()).collect())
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
            said: None,
        }
    }

    fn clip() -> Kind {
        Kind::Video {
            name: "kitchen.mp4".to_owned(),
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
        assert_eq!(gate("", &[]), Gate::Empty);
        assert_eq!(gate("  \n", &[]), Gate::Empty);
        assert_eq!(gate("hi", &[]), Gate::Ready);
        let mut photo = [Attachment::new(id(A), Kind::Photo)];
        assert_eq!(gate("", &photo), Gate::Waiting);
        assert_eq!(gate("hi", &photo), Gate::Waiting);
        settle(&mut photo, &id(A), Ok(None));
        assert_eq!(gate("", &photo), Gate::Ready);
        settle(&mut photo, &id(A), Err("no".into()));
        assert_eq!(gate("hi", &photo), Gate::Blocked);
        assert_eq!(photo[0].failure(), Some("no"));
    }

    #[test]
    fn send_waits_for_every_upload_and_one_failure_blocks_it() {
        let mut two = [
            Attachment::new(id(A), Kind::Photo),
            Attachment::new(id(B), pdf()),
        ];
        settle(&mut two, &id(B), Ok(None));
        assert_eq!(two[0].phase, Phase::Uploading);
        assert_eq!(gate("hi", &two), Gate::Waiting);
        settle(&mut two, &id(A), Ok(None));
        assert_eq!(gate("hi", &two), Gate::Ready);
        settle(&mut two, &id(B), Err("no".into()));
        assert_eq!(gate("hi", &two), Gate::Blocked);
        assert_eq!(attach(prompt("see"), &two), prompt("see"));
    }

    #[test]
    fn a_message_has_room_for_as_many_as_a_prompt_may_carry() {
        let mut attached = vec![ready(A); MAX_ATTACHMENTS - 1];
        assert!(has_room(&attached));
        attached.push(ready(B));
        assert!(!has_room(&attached));
        assert!(full_text().contains(&MAX_ATTACHMENTS.to_string()));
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
    fn videos_the_bridge_reads_go_as_videos() {
        assert_eq!(Kind::of("video/mp4", "kitchen.mp4"), clip());
        assert!(Kind::of("video/webm;codecs=vp8", "a.webm").is_video());
        assert!(!Kind::of("video/x-msvideo", "a.avi").is_video());
        assert_eq!(
            Phase::Sending(42).status(&clip()),
            "Uploading kitchen.mp4… 42%"
        );
        assert_eq!(Phase::Reading.status(&clip()), "Reading the video…");
        assert!(Phase::Reading.class().contains("attach-uploading"));
        assert_eq!(Phase::Ready.status(&clip()), "kitchen.mp4 attached");
    }

    #[test]
    fn what_a_video_says_joins_the_text_once() {
        let mut videos = [
            Attachment::new(id(A), clip()),
            Attachment::new(id(B), clip()),
        ];
        let mut text = "In the kitchen:".to_owned();
        settle(&mut videos, &id(A), Ok(Some("The wall is 4 m.".into())));
        assert!(take_said(&mut videos, &mut text));
        assert!(take_said(&mut videos, &mut text));
        assert_eq!(text, "In the kitchen: The wall is 4 m.");
        // Silence adds nothing; what would not fit is left out, whole.
        settle(&mut videos, &id(B), Ok(Some(" ".into())));
        assert_eq!(videos[1].said, None);
        settle(&mut videos, &id(B), Ok(Some("a ".repeat(MAX_TEXT / 2))));
        assert!(!take_said(&mut videos, &mut text));
        assert_eq!(text, "In the kitchen: The wall is 4 m.");
        assert_eq!(gate(&text, &videos), Gate::Ready);
    }

    #[test]
    fn a_late_answer_for_another_photo_changes_nothing() {
        let mut photo = [Attachment::new(id(B), Kind::Photo)];
        settle(&mut photo, &id(A), Ok(None));
        assert_eq!(photo[0].phase, Phase::Uploading);
        assert_eq!(photo[0].failure(), None);
    }

    #[test]
    fn only_an_uploaded_attachment_is_kept_and_comes_back_ready() {
        assert_eq!(Kept::of(&Attachment::new(id(A), pdf())), None);
        for kind in [Kind::Photo, pdf(), clip()] {
            let attached = Attachment { kind, ..ready(A) };
            let kept = Kept::of(&attached).expect("uploaded");
            let json = serde_json::to_string(&kept).unwrap();
            let back: Kept = serde_json::from_str(&json).unwrap();
            assert_eq!(Attachment::from(back), attached);
        }
    }

    #[test]
    fn a_failed_one_comes_back_failed() {
        let mut failed = [Attachment::new(id(A), pdf())];
        settle(&mut failed, &id(A), Err("No.".into()));
        assert_eq!(Attachment::from(Kept::from(&failed[0])), failed[0]);
    }

    #[test]
    fn an_attachment_alone_says_to_look_at_it() {
        let said = |text, attached: &[Attachment]| {
            prompt_text(text, attached).map(|said| said.as_str().to_owned())
        };
        let photo = [ready(A)];
        let file = Attachment {
            kind: pdf(),
            ..ready(B)
        };
        assert_eq!(said("", &photo).unwrap(), PHOTO_ONLY_TEXT);
        assert_eq!(said("  ", &photo).unwrap(), PHOTO_ONLY_TEXT);
        assert_eq!(
            said("", std::slice::from_ref(&file)).unwrap(),
            FILE_ONLY_TEXT
        );
        assert_eq!(said("", &[ready(A), ready(B)]).unwrap(), PHOTOS_ONLY_TEXT);
        assert_eq!(said("", &[ready(A), file]).unwrap(), FILES_ONLY_TEXT);
        assert_eq!(said("why?\n", &photo).unwrap(), "why?");
        assert_eq!(said("why?  ", &[]).unwrap(), "why?");
        let video = Attachment {
            kind: clip(),
            ..ready(A)
        };
        assert_eq!(said("", &[video]).unwrap(), VIDEO_ONLY_TEXT);
        assert!(said("", &[]).is_err());
        assert!(said("\u{1b}[A", &photo).is_err());
    }

    #[test]
    fn only_ready_attachments_ride_on_a_prompt_in_order() {
        let carried = attach(prompt("see"), &[ready(B), ready(A)]);
        let ActionKind::Prompt(payload) = &carried.kind else {
            panic!("a prompt");
        };
        assert_eq!(payload.attachments.as_slice(), [id(B), id(A)]);
        let uploading = attach(prompt("see"), &[ready(B), Attachment::new(id(A), pdf())]);
        assert_eq!(uploading, prompt("see"));
        assert_eq!(attach(prompt("see"), &[]), prompt("see"));
        let mut interrupt = prompt("x");
        interrupt.kind = ActionKind::Interrupt(protocol::InterruptPayload {});
        assert_eq!(attach(interrupt.clone(), &[ready(A)]), interrupt);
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
