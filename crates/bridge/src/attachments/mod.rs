//! Attachments (design §5, protocol `attachment`): `POST /v1/attachments`
//! stores one photo or file for the device that sent it, and a prompt
//! naming it gets a line pointing the agent at the file.
//!
//! # Upload
//!
//! The body is the raw bytes, its id the `Idempotency-Key` header (a UUID
//! the phone picks). In order: the id (400) → what it is: a photo if the
//! declared type is JPEG, PNG or WebP; otherwise a file, which must name
//! itself in the `Attachment-Name` header (415 without one, 400 if nothing
//! of the name is usable) → the idempotency check (the same device and
//! bytes replay `200` with the stored receipt; another device's id, or
//! other bytes under the same id, are `409`; an upload of the id still
//! under way is `429`) → the store cap (507) → the per-device rate limit
//! (429 with `Retry-After`; replays never count) → for a photo, a decode
//! slot, waited for ([`AttachmentSettings::max_decodes`] at once; 503 with
//! `Retry-After` after [`AttachmentSettings::decode_wait`]) → the bytes
//! are sniffed (415 unless they *are* a JPEG, PNG or WebP, whatever the
//! header said) and decoded under limits (422) and re-encoded
//! ([`image::clean`]), so
//! EXIF, GPS and every other metadata block is gone before anything
//! reaches the disk → stored `0600` under a `0700` directory (503 if the
//! disk fails) → `201` with the [`AttachmentReceipt`]. The body limit
//! ([`AttachmentSettings::max_upload_bytes`]) is enforced before the
//! handler runs (413).
//!
//! A file skips the decode: its bytes are stored as sent, under
//! `<id>--<name>`, the name made safe ([`FileName::from_upload`]: one path
//! component of letters, digits, `.`, `-` and `_`), so its extension tells
//! the agent what it is.
//!
//! Nothing is ever served back: there is no `GET`. An attachment is
//! untrusted input that only ever reaches the agent as a file path.
//!
//! # Prompts
//!
//! A prompt's `attachments` must all belong to the sending device and
//! still exist ([`Attachments::resolve`]; otherwise `unknown_attachment`).
//! Each adds one line before the text ([`prompt_text`]), naming the file by
//! its absolute path (`Attached image:` for a photo, `Attached video:` for
//! the page of a video ([`crate::videos`]), `Attached file:` for anything
//! else):
//!
//! - Claude Code: `Attached image: @/abs/path.jpg`. An `@` mention attaches
//!   the image to the message itself, with no tool call and no permission
//!   prompt, wherever the file lives (checked with Claude Code 2.1.317).
//!   Other files work the same way: a text file is read in, a PDF read
//!   page by page, and anything else (a zip) is left to the agent's tools.
//! - Codex and anything else: `Attached image: /abs/path.jpg`. Codex
//!   (0.166) opens an image with its `view_image` tool and other files
//!   with its shell; its sandbox reads the whole disk.
//!
//! The lines go first so the typed prompt never ends in an `@` mention:
//! Claude Code opens its file completion on one, and the Enter that should
//! submit the prompt picks a completion instead, leaving the prompt unsent
//! in the input box while herdr reports it delivered.
//!
//! The files live in the bridge's state dir, which agents running as the
//! bridge's user can read.
//!
//! # Retention
//!
//! An attachment is deleted [`AttachmentSettings::retention`] after it was
//! stored (7 days by default); a prompt naming it after that is refused.

mod image;
mod store;

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use protocol::{
    ATTACHMENT_NAME_HEADER, AgentKind, AttachmentContent, AttachmentId, AttachmentReceipt,
    FileName, IDEMPOTENCY_KEY_HEADER, ImageType,
};
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;

use self::store::{Record, Store};
use crate::actions::{Budget, retry_after_secs};
use crate::auth::{RateLimit, RateLimiter};
use crate::server::{AppState, ClientAddr, Principal};
use crate::shutdown::Shutdown;
use crate::videos::Videos;

/// The attachments directory's name in the state dir.
pub const DIR: &str = "attachments";

/// The `Retry-After` of an upload refused for want of a decode slot.
const BUSY_RETRY: Duration = Duration::from_secs(5);

/// Settings for attachments.
#[derive(Debug, Clone)]
pub struct AttachmentSettings {
    /// Where attachments and their records live (`<state dir>/attachments`).
    pub dir: PathBuf,
    /// Largest upload, in bytes (the route's body limit).
    pub max_upload_bytes: usize,
    /// How long one upload may take (the route's timeout).
    pub upload_timeout: Duration,
    /// Most attachments stored at once, across devices.
    pub max_stored: usize,
    /// Uploads each device may make (static-token clients: per address).
    pub rate: RateLimit,
    /// How long an attachment is kept.
    pub retention: Duration,
    /// How often retention runs.
    pub sweep_every: Duration,
    /// Images decoded at once, across devices: each decode may take up to
    /// 256 MiB, so this bounds the bridge's peak memory.
    pub max_decodes: usize,
    /// How long an upload waits for a decode slot before it is refused
    /// (503 with `Retry-After`).
    pub decode_wait: Duration,
}

impl AttachmentSettings {
    /// Defaults for `dir`: 25 MiB per upload with two minutes to send it,
    /// 512 stored, 60 uploads per device per 10 minutes, kept 7 days and
    /// swept every 10 minutes; two decodes at a time, waited for up to 30
    /// seconds.
    #[must_use]
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            max_upload_bytes: 25 * 1024 * 1024,
            upload_timeout: Duration::from_mins(2),
            max_stored: 512,
            rate: RateLimit {
                requests: 60,
                window: Duration::from_mins(10),
            },
            retention: Duration::from_hours(7 * 24),
            sweep_every: Duration::from_mins(10),
            max_decodes: 2,
            decode_wait: Duration::from_secs(30),
        }
    }
}

/// An attachment a prompt may carry, resolved for one device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Attached {
    pub(crate) id: AttachmentId,
    /// The stored file's absolute path.
    pub(crate) path: PathBuf,
    pub(crate) content: Content,
    pub(crate) bytes: u64,
}

/// What a prompt carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Content {
    /// A photo, re-encoded by the bridge.
    Image(ImageType),
    /// A file, stored as sent.
    File,
    /// A video, taken apart by [`crate::videos`]: the path is its page.
    Video,
}

impl From<&AttachmentContent> for Content {
    fn from(content: &AttachmentContent) -> Self {
        match content {
            AttachmentContent::Image { media_type, .. } => Self::Image(*media_type),
            AttachmentContent::File { .. } => Self::File,
        }
    }
}

/// One stored attachment, in memory.
#[derive(Debug)]
struct Held {
    record: Record,
    /// SHA-256 of the upload as received, to tell a replay from another
    /// image under the same id. Memory only: after a restart a replay by
    /// the owner is answered from the record.
    upload: Option<[u8; 32]>,
}

#[derive(Debug, Default)]
struct Inner {
    stored: HashMap<AttachmentId, Held>,
    uploading: HashSet<AttachmentId>,
}

/// The attachments store, its index and the upload rate limit.
#[derive(Debug)]
pub struct Attachments {
    settings: AttachmentSettings,
    store: Store,
    /// Videos, which prompts carry the same way.
    videos: Arc<Videos>,
    inner: Mutex<Inner>,
    limit: RateLimiter<Budget>,
    /// [`AttachmentSettings::max_decodes`] permits; one is held for each
    /// decode, until it ends.
    decodes: Arc<Semaphore>,
}

/// What an upload says it is.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Kind {
    /// A photo: decoded and re-encoded.
    Photo,
    /// Any other file, stored as sent under this name.
    File(FileName),
}

/// What an upload came to.
#[derive(Debug, PartialEq, Eq)]
enum Uploaded {
    New(AttachmentReceipt),
    Replay(AttachmentReceipt),
}

/// Why an upload was refused.
#[derive(Debug, thiserror::Error)]
enum UploadError {
    #[error("the Idempotency-Key header must be a lowercase UUID")]
    BadId,
    #[error("the image is not a JPEG, PNG or WebP")]
    NotAnImage,
    #[error("declare a JPEG, PNG or WebP photo, or name the file in the Attachment-Name header")]
    Unnamed,
    #[error("the Attachment-Name header must be a percent-encoded file name")]
    BadName,
    #[error("this id belongs to another upload; choose another")]
    Conflict,
    #[error("this upload is still being stored; retry shortly")]
    InFlight,
    #[error("too many attachments are stored; try again later")]
    Full,
    #[error("too many uploads from this device; retry shortly")]
    RateLimited(Duration),
    #[error("the bridge is busy with other images; retry shortly")]
    Busy,
    #[error("the image does not decode")]
    Undecodable,
    #[error("the attachment could not be stored")]
    Io(#[source] io::Error),
}

impl UploadError {
    fn status(&self) -> StatusCode {
        match self {
            Self::BadId | Self::BadName => StatusCode::BAD_REQUEST,
            Self::NotAnImage | Self::Unnamed => StatusCode::UNSUPPORTED_MEDIA_TYPE,
            Self::Conflict => StatusCode::CONFLICT,
            Self::InFlight | Self::RateLimited(_) => StatusCode::TOO_MANY_REQUESTS,
            Self::Full => StatusCode::INSUFFICIENT_STORAGE,
            Self::Undecodable => StatusCode::UNPROCESSABLE_ENTITY,
            Self::Busy | Self::Io(_) => StatusCode::SERVICE_UNAVAILABLE,
        }
    }
}

impl IntoResponse for UploadError {
    fn into_response(self) -> Response {
        let mut response = (self.status(), self.to_string()).into_response();
        let wait = match self {
            Self::RateLimited(wait) => Some(wait),
            Self::Busy => Some(BUSY_RETRY),
            _ => None,
        };
        if let Some(wait) = wait {
            response.headers_mut().insert(
                header::RETRY_AFTER,
                HeaderValue::from(retry_after_secs(wait)),
            );
        }
        response
    }
}

/// Takes `id` out of the upload set when dropped, however the upload ends.
struct Uploading<'a> {
    attachments: &'a Attachments,
    id: AttachmentId,
}

impl Drop for Uploading<'_> {
    fn drop(&mut self) {
        self.attachments.lock().uploading.remove(&self.id);
    }
}

impl Attachments {
    /// Opens the directory (creating it `0700`) and indexes what is
    /// stored, deleting leftovers. A prompt may carry `videos` too.
    /// Blocking.
    pub fn open(settings: AttachmentSettings, videos: Arc<Videos>) -> io::Result<Self> {
        let store = Store::open(&settings.dir)?;
        let stored = store
            .load()?
            .into_iter()
            .map(|(id, record)| {
                (
                    id,
                    Held {
                        record,
                        upload: None,
                    },
                )
            })
            .collect();
        Ok(Self {
            limit: RateLimiter::new(settings.rate),
            decodes: Arc::new(Semaphore::new(settings.max_decodes)),
            settings,
            store,
            videos,
            inner: Mutex::new(Inner {
                stored,
                uploading: HashSet::new(),
            }),
        })
    }

    /// The settings it was opened with.
    #[must_use]
    pub fn settings(&self) -> &AttachmentSettings {
        &self.settings
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Stores `body`, a `kind`, as `id` for `device` (see the module docs).
    async fn upload(
        self: &Arc<Self>,
        device: &str,
        budget: &Budget,
        id: AttachmentId,
        kind: Kind,
        body: Bytes,
    ) -> Result<Uploaded, UploadError> {
        let digest: [u8; 32] = Sha256::digest(&body).into();
        let guard = {
            let mut inner = self.lock();
            if let Some(held) = inner.stored.get(&id) {
                let same = held.record.owner == device
                    && held.upload.is_none_or(|upload| upload == digest);
                return if same {
                    Ok(Uploaded::Replay(held.record.receipt(&id)))
                } else {
                    Err(UploadError::Conflict)
                };
            }
            if inner.uploading.contains(&id) {
                return Err(UploadError::InFlight);
            }
            if inner.stored.len() + inner.uploading.len() >= self.settings.max_stored {
                return Err(UploadError::Full);
            }
            inner.uploading.insert(id.clone());
            Uploading {
                attachments: self,
                id: id.clone(),
            }
        };
        self.limit.check(budget).map_err(UploadError::RateLimited)?;
        let slot = match kind {
            Kind::Photo => Some(
                tokio::time::timeout(
                    self.settings.decode_wait,
                    Arc::clone(&self.decodes).acquire_owned(),
                )
                .await
                .map_err(|_| UploadError::Busy)?
                .map_err(|_| UploadError::Busy)?,
            ),
            Kind::File(_) => None,
        };
        let this = Arc::clone(self);
        let owner = device.to_owned();
        let stored_id = id.clone();
        let record = tokio::task::spawn_blocking(move || {
            // Held until the decode is over, even if the upload is dropped.
            let _slot = slot;
            match kind {
                Kind::Photo => this.clean_and_save(&stored_id, owner, &body),
                Kind::File(name) => this.save_file(&stored_id, owner, name, &body),
            }
        })
        .await
        .map_err(|error| UploadError::Io(io::Error::other(error)))??;
        let receipt = record.receipt(&id);
        self.lock().stored.insert(
            id,
            Held {
                record,
                upload: Some(digest),
            },
        );
        drop(guard);
        Ok(Uploaded::New(receipt))
    }

    /// Makes `upload` safe ([`image::clean`]) and stores it. Blocking.
    fn clean_and_save(
        &self,
        id: &AttachmentId,
        owner: String,
        upload: &[u8],
    ) -> Result<Record, UploadError> {
        let clean = image::clean(upload).map_err(|error| match error {
            image::CleanError::NotAnImage => UploadError::NotAnImage,
            image::CleanError::Undecodable(_) => UploadError::Undecodable,
            image::CleanError::Encode(error) => UploadError::Io(io::Error::other(error)),
        })?;
        let record = Record {
            owner,
            bytes: clean.bytes.len() as u64,
            created_ms: unix_ms(SystemTime::now()),
            content: AttachmentContent::Image {
                media_type: clean.kind,
                width: clean.width,
                height: clean.height,
            },
        };
        self.store
            .save(id, &record, &clean.bytes)
            .map_err(UploadError::Io)?;
        Ok(record)
    }

    /// Stores `upload` as file `name`, its bytes as sent. Blocking.
    fn save_file(
        &self,
        id: &AttachmentId,
        owner: String,
        name: FileName,
        upload: &[u8],
    ) -> Result<Record, UploadError> {
        let record = Record {
            owner,
            bytes: upload.len() as u64,
            created_ms: unix_ms(SystemTime::now()),
            content: AttachmentContent::File { name },
        };
        self.store
            .save(id, &record, upload)
            .map_err(UploadError::Io)?;
        Ok(record)
    }

    /// The attachments `ids` names, if every one is `device`'s and still
    /// stored; otherwise the first that is not (another device's upload is
    /// as unknown as one that never existed).
    pub(crate) fn resolve(
        &self,
        device: &str,
        ids: &[AttachmentId],
    ) -> Result<Vec<Attached>, AttachmentId> {
        let inner = self.lock();
        ids.iter()
            .map(|id| match inner.stored.get(id) {
                Some(held) if held.record.owner == device => Ok(Attached {
                    id: id.clone(),
                    path: self.store.data_path(id, &held.record.content),
                    content: Content::from(&held.record.content),
                    bytes: held.record.bytes,
                }),
                Some(_) => Err(id.clone()),
                None => self.videos.resolve(device, id).ok_or_else(|| id.clone()),
            })
            .collect()
    }

    /// A prompt carrying `attached` is on its way to an agent.
    pub(crate) fn sent(&self, attached: &[Attached]) {
        for video in attached.iter().filter(|a| a.content == Content::Video) {
            self.videos.sent(&video.id);
        }
    }

    /// Runs [`Self::sweep`] every [`AttachmentSettings::sweep_every`] until
    /// `shutdown`.
    pub fn spawn_sweeper(self: &Arc<Self>, mut shutdown: Shutdown) -> JoinHandle<()> {
        let this = Arc::clone(self);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(this.settings.sweep_every);
            tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = tick.tick() => {}
                    () = shutdown.wait() => break,
                }
                let this = Arc::clone(&this);
                let swept = tokio::task::spawn_blocking(move || this.sweep(SystemTime::now()))
                    .await
                    .unwrap_or_default();
                if swept > 0 {
                    tracing::info!(attachments = swept, "attachment retention");
                }
            }
        })
    }

    /// Deletes every attachment stored [`AttachmentSettings::retention`]
    /// or longer before `now`; returns how many. Blocking.
    pub fn sweep(&self, now: SystemTime) -> usize {
        let cutoff = unix_ms(now)
            .saturating_sub(u64::try_from(self.settings.retention.as_millis()).unwrap_or(u64::MAX));
        let expired: Vec<(AttachmentId, AttachmentContent)> = {
            let mut inner = self.lock();
            let ids: Vec<AttachmentId> = inner
                .stored
                .iter()
                .filter(|(_, held)| held.record.created_ms <= cutoff)
                .map(|(id, _)| id.clone())
                .collect();
            ids.into_iter()
                .filter_map(|id| {
                    let held = inner.stored.remove(&id)?;
                    Some((id, held.record.content))
                })
                .collect()
        };
        for (id, content) in &expired {
            if let Err(error) = self.store.remove(id, content) {
                tracing::warn!(%id, %error, "cannot delete an expired attachment");
            }
        }
        expired.len()
    }
}

fn unix_ms(at: SystemTime) -> u64 {
    at.duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// The text typed into the agent for a prompt of `text` with `attached`:
/// one line per attachment, a blank line, then the text (see the module docs
/// for why Claude gets an `@` mention, and why the text comes last).
pub(crate) fn prompt_text(text: &str, kind: AgentKind, attached: &[Attached]) -> String {
    let at_mentions = crate::agents::profile(kind).at_mentions;
    let mut out = String::new();
    for attachment in attached {
        let path = attachment.path.display().to_string();
        // An `@` mention ends at whitespace, so a path with any falls back
        // to the plain form (which Claude reads with its Read tool).
        let mention = at_mentions && !path.contains(char::is_whitespace);
        let at = if mention { "@" } else { "" };
        let what = match attachment.content {
            Content::Image(_) => "image",
            Content::File => "file",
            Content::Video => "video",
        };
        let _ = writeln!(out, "Attached {what}: {at}{path}");
    }
    if !out.is_empty() {
        out.push('\n');
    }
    out.push_str(text);
    out
}

/// `POST /v1/attachments`.
pub(crate) async fn post(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Extension(client): Extension<ClientAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let id = headers
        .get(IDEMPOTENCY_KEY_HEADER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| AttachmentId::new(v).ok());
    let Some(id) = id else {
        return UploadError::BadId.into_response();
    };
    let kind = match kind_of(&headers) {
        Ok(kind) => kind,
        Err(error) => return error.into_response(),
    };
    let budget = Budget::of(&principal, client);
    let attachments = Arc::clone(&state.attachments);
    // In its own task, so a client hanging up cannot leave a half-stored
    // upload behind.
    let work = tokio::spawn(async move {
        attachments
            .upload(&principal.device, &budget, id, kind, body)
            .await
    });
    match work.await {
        Ok(Ok(Uploaded::New(receipt))) => {
            let kind = match &receipt.content {
                AttachmentContent::Image { media_type, .. } => media_type.media_type(),
                AttachmentContent::File { .. } => "file",
            };
            tracing::info!(
                id = %receipt.attachment_id,
                bytes = receipt.bytes,
                kind,
                "attachment stored"
            );
            (StatusCode::CREATED, Json(receipt)).into_response()
        }
        Ok(Ok(Uploaded::Replay(receipt))) => Json(receipt).into_response(),
        Ok(Err(error)) => {
            if let UploadError::Io(source) = &error {
                tracing::error!(error = %source, "storing an attachment failed");
            }
            error.into_response()
        }
        Err(error) => {
            tracing::error!(%error, "attachment task failed");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// What the upload's headers say it is: a photo if its declared type is
/// one, otherwise the file its `Attachment-Name` names.
fn kind_of(headers: &HeaderMap) -> Result<Kind, UploadError> {
    let declared = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    if image::declared_ok(declared) {
        return Ok(Kind::Photo);
    }
    let raw = headers
        .get(ATTACHMENT_NAME_HEADER)
        .ok_or(UploadError::Unnamed)?
        .to_str()
        .map_err(|_| UploadError::BadName)?;
    let name = percent_encoding::percent_decode_str(raw)
        .decode_utf8()
        .map_err(|_| UploadError::BadName)?;
    FileName::from_upload(&name)
        .map(Kind::File)
        .map_err(|_| UploadError::BadName)
}

#[cfg(test)]
mod tests {
    use protocol::ImageType;

    use super::image::fixtures;
    use super::*;
    use crate::audio::{TranscribeFuture, Transcriber};
    use crate::videos::VideoSettings;

    const A: &str = "00000000-0000-4000-8000-0000000000a1";
    const B: &str = "00000000-0000-4000-8000-0000000000b2";
    const PHONE: &str = "dev-00000000000000aa";
    const TABLET: &str = "dev-00000000000000bb";

    fn id(s: &str) -> AttachmentId {
        AttachmentId::new(s).expect("id")
    }

    /// Nothing here is transcribed.
    #[derive(Debug)]
    struct NoWhisper;

    impl Transcriber for NoWhisper {
        fn transcribe(&self, _: Bytes) -> TranscribeFuture<'_> {
            unreachable!("no video is processed")
        }
    }

    fn budget(device: &str) -> Budget {
        Budget::Device(device.to_owned())
    }

    fn open(
        dir: &std::path::Path,
        adjust: impl FnOnce(&mut AttachmentSettings),
    ) -> Arc<Attachments> {
        let mut settings = AttachmentSettings::new(dir.join("attachments"));
        adjust(&mut settings);
        let videos = VideoSettings::new(dir.with_extension("videos"), Arc::new(NoWhisper));
        let videos = Arc::new(Videos::open(videos).expect("videos"));
        Arc::new(Attachments::open(settings, videos).expect("open"))
    }

    fn photo() -> Bytes {
        Bytes::from(fixtures::with_exif(&fixtures::jpeg(32, 24), 1))
    }

    async fn upload(
        attachments: &Arc<Attachments>,
        device: &str,
        key: &str,
        body: Bytes,
    ) -> Result<Uploaded, UploadError> {
        attachments
            .upload(device, &budget(device), id(key), Kind::Photo, body)
            .await
    }

    fn named(name: &str) -> Kind {
        Kind::File(FileName::new(name).expect("name"))
    }

    #[tokio::test]
    async fn uploads_replay_and_conflict() {
        let tmp = tempfile::tempdir().expect("tmp");
        let attachments = open(tmp.path(), |_| {});
        let Uploaded::New(receipt) = upload(&attachments, PHONE, A, photo()).await.expect("new")
        else {
            panic!("a new upload");
        };
        assert_eq!(
            receipt.content,
            AttachmentContent::Image {
                media_type: ImageType::Jpeg,
                width: 32,
                height: 24
            }
        );
        let stored = std::fs::read(tmp.path().join(format!("attachments/{A}.jpg"))).expect("file");
        assert_eq!(stored.len() as u64, receipt.bytes);
        assert!(!fixtures::contains(&stored, fixtures::PLANTED));

        let replay = upload(&attachments, PHONE, A, photo())
            .await
            .expect("replay");
        assert_eq!(replay, Uploaded::Replay(receipt.clone()));
        let other_bytes = Bytes::from(fixtures::jpeg(8, 8));
        assert!(matches!(
            upload(&attachments, PHONE, A, other_bytes).await,
            Err(UploadError::Conflict)
        ));
        assert!(matches!(
            upload(&attachments, TABLET, A, photo()).await,
            Err(UploadError::Conflict)
        ));

        // After a restart the owner's replay is still answered.
        let reopened = open(tmp.path(), |_| {});
        assert_eq!(
            upload(&reopened, PHONE, A, photo()).await.expect("replay"),
            Uploaded::Replay(receipt)
        );
        assert!(matches!(
            upload(&reopened, TABLET, A, photo()).await,
            Err(UploadError::Conflict)
        ));
    }

    #[tokio::test]
    async fn refused_uploads_store_nothing() {
        let tmp = tempfile::tempdir().expect("tmp");
        let attachments = open(tmp.path(), |_| {});
        for (body, want) in [
            (
                &b"<html>not a picture</html>"[..],
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
            ),
            (b"\xFF\xD8\xFF\xE0broken", StatusCode::UNPROCESSABLE_ENTITY),
        ] {
            let error = upload(&attachments, PHONE, A, Bytes::from_static(body))
                .await
                .expect_err("refused");
            assert_eq!(error.status(), want, "{error}");
        }
        let dir: Vec<_> = std::fs::read_dir(tmp.path().join("attachments"))
            .expect("ls")
            .collect();
        assert!(dir.is_empty(), "{dir:?}");
        // The id was not spent.
        assert!(matches!(
            upload(&attachments, PHONE, A, photo()).await,
            Ok(Uploaded::New(_))
        ));
    }

    #[tokio::test]
    async fn files_are_stored_as_sent_without_a_decode_slot() {
        let tmp = tempfile::tempdir().expect("tmp");
        let attachments = open(tmp.path(), |s| s.max_decodes = 1);
        // Every decode slot is taken: a file never waits for one.
        let _held = Arc::clone(&attachments.decodes)
            .acquire_owned()
            .await
            .expect("slot");
        let body = Bytes::from_static(b"%PDF-1.4 not really");
        let new = attachments
            .upload(PHONE, &budget(PHONE), id(A), named("a.pdf"), body.clone())
            .await
            .expect("stored");
        let Uploaded::New(receipt) = new else {
            panic!("a new upload");
        };
        assert_eq!(receipt.bytes, body.len() as u64);
        let path = tmp.path().join(format!("attachments/{A}--a.pdf"));
        assert_eq!(std::fs::read(&path).expect("file"), body);
        let replay = attachments
            .upload(PHONE, &budget(PHONE), id(A), named("a.pdf"), body)
            .await
            .expect("replay");
        assert_eq!(replay, Uploaded::Replay(receipt));

        let attached = attachments.resolve(PHONE, &[id(A)]).expect("resolves");
        assert_eq!(
            attached[0].path,
            std::fs::canonicalize(&path).expect("path")
        );
        let reopened = open(tmp.path(), |_| {});
        assert!(
            reopened.resolve(PHONE, &[id(A)]).is_ok(),
            "survives a restart"
        );
        let later = SystemTime::now() + reopened.settings().retention + Duration::from_secs(1);
        assert_eq!(reopened.sweep(later), 1);
        assert!(!path.exists());
    }

    #[test]
    fn headers_say_photo_or_file() {
        let headers = |pairs: &[(&'static str, &str)]| {
            let mut map = HeaderMap::new();
            for (name, value) in pairs {
                map.insert(*name, HeaderValue::from_str(value).expect("value"));
            }
            map
        };
        let kind = |pairs: &[(&'static str, &str)]| kind_of(&headers(pairs));
        assert_eq!(
            kind(&[("content-type", "image/jpeg")]).expect("photo"),
            Kind::Photo
        );
        assert_eq!(
            kind(&[
                ("content-type", "application/pdf"),
                (ATTACHMENT_NAME_HEADER, "Q3%20report%20(final).pdf"),
            ])
            .expect("file"),
            named("Q3_report_final_.pdf")
        );
        assert_eq!(
            kind(&[(ATTACHMENT_NAME_HEADER, "%C3%9Cbersicht.md")]).expect("utf-8"),
            named("Übersicht.md")
        );
        assert_eq!(
            kind(&[(ATTACHMENT_NAME_HEADER, "..%2F..%2Fetc%2Fpasswd")]).expect("file"),
            named("passwd")
        );
        let status = |pairs: &[(&'static str, &str)]| kind(pairs).expect_err("refused").status();
        assert_eq!(
            status(&[("content-type", "application/pdf")]),
            StatusCode::UNSUPPORTED_MEDIA_TYPE
        );
        assert_eq!(
            status(&[(ATTACHMENT_NAME_HEADER, "..")]),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            status(&[(ATTACHMENT_NAME_HEADER, "%FF.txt")]),
            StatusCode::BAD_REQUEST
        );
    }

    #[tokio::test]
    async fn uploads_are_rate_limited_per_device_but_replays_are_free() {
        let tmp = tempfile::tempdir().expect("tmp");
        let attachments = open(tmp.path(), |s| s.rate = RateLimit::per_minute(1));
        upload(&attachments, PHONE, A, photo())
            .await
            .expect("first");
        upload(&attachments, PHONE, A, photo())
            .await
            .expect("a replay is free");
        let limited = upload(&attachments, PHONE, B, photo()).await;
        assert!(
            matches!(limited, Err(UploadError::RateLimited(_))),
            "{limited:?}"
        );
        upload(&attachments, TABLET, B, photo())
            .await
            .expect("another device has its own budget");
    }

    #[tokio::test]
    async fn decodes_wait_for_a_slot_and_give_up() {
        let tmp = tempfile::tempdir().expect("tmp");
        let attachments = open(tmp.path(), |s| {
            s.max_decodes = 1;
            s.decode_wait = Duration::from_millis(50);
        });
        // Another upload holds the only slot for longer than the wait.
        let held = Arc::clone(&attachments.decodes)
            .acquire_owned()
            .await
            .expect("slot");
        let busy = upload(&attachments, PHONE, A, photo())
            .await
            .expect_err("busy");
        assert!(matches!(busy, UploadError::Busy), "{busy:?}");
        let response = busy.into_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(response.headers().contains_key(header::RETRY_AFTER));

        // Freed within the wait, the queued upload goes ahead; the refused
        // id was not spent.
        let queued = tokio::spawn({
            let attachments = Arc::clone(&attachments);
            async move { upload(&attachments, PHONE, A, photo()).await }
        });
        tokio::time::sleep(Duration::from_millis(10)).await;
        drop(held);
        assert!(matches!(queued.await.expect("task"), Ok(Uploaded::New(_))));
        assert_eq!(attachments.decodes.available_permits(), 1, "slot released");
    }

    #[tokio::test]
    async fn the_store_is_capped() {
        let tmp = tempfile::tempdir().expect("tmp");
        let attachments = open(tmp.path(), |s| s.max_stored = 1);
        upload(&attachments, PHONE, A, photo())
            .await
            .expect("first");
        let full = upload(&attachments, PHONE, B, photo()).await;
        assert!(matches!(full, Err(UploadError::Full)), "{full:?}");
    }

    #[tokio::test]
    async fn only_the_owner_resolves_an_attachment() {
        let tmp = tempfile::tempdir().expect("tmp");
        let attachments = open(tmp.path(), |_| {});
        upload(&attachments, PHONE, A, photo())
            .await
            .expect("stored");
        let attached = attachments.resolve(PHONE, &[id(A)]).expect("resolves");
        assert_eq!(attached.len(), 1);
        assert!(attached[0].path.is_absolute());
        assert!(attached[0].path.ends_with(format!("{A}.jpg")));
        assert_eq!(attachments.resolve(TABLET, &[id(A)]), Err(id(A)));
        assert_eq!(attachments.resolve(PHONE, &[id(A), id(B)]), Err(id(B)));
    }

    #[tokio::test]
    async fn retention_deletes_old_attachments() {
        let tmp = tempfile::tempdir().expect("tmp");
        let attachments = open(tmp.path(), |_| {});
        upload(&attachments, PHONE, A, photo())
            .await
            .expect("stored");
        let now = SystemTime::now();
        assert_eq!(attachments.sweep(now), 0, "fresh ones stay");
        let later = now + attachments.settings().retention + Duration::from_secs(1);
        assert_eq!(attachments.sweep(later), 1);
        assert_eq!(attachments.resolve(PHONE, &[id(A)]), Err(id(A)));
        let left = std::fs::read_dir(tmp.path().join("attachments"))
            .expect("ls")
            .count();
        assert_eq!(left, 0, "image and record are gone");
    }

    #[test]
    fn prompts_name_each_file_the_way_the_agent_reads_it() {
        let attached = |path: &str| Attached {
            id: id(A),
            path: PathBuf::from(path),
            content: Content::Image(ImageType::Jpeg),
            bytes: 1,
        };
        let one = [attached("/state/attachments/a.jpg")];
        assert_eq!(
            prompt_text("What is this?", AgentKind::Claude, &one),
            "Attached image: @/state/attachments/a.jpg\n\nWhat is this?"
        );
        assert_eq!(
            prompt_text("What is this?", AgentKind::Codex, &one),
            "Attached image: /state/attachments/a.jpg\n\nWhat is this?"
        );
        assert_eq!(prompt_text("plain", AgentKind::Claude, &[]), "plain");
        let two = [attached("/s/a.jpg"), attached("/my state/b.png")];
        assert_eq!(
            prompt_text("Compare", AgentKind::Claude, &two),
            "Attached image: @/s/a.jpg\nAttached image: /my state/b.png\n\nCompare"
        );
        assert_eq!(
            prompt_text("x", AgentKind::Unknown, &one),
            "Attached image: /state/attachments/a.jpg\n\nx"
        );
        let pdf = Attached {
            content: Content::File,
            ..attached("/s/x--a.pdf")
        };
        assert_eq!(
            prompt_text("Summarise", AgentKind::Claude, &[pdf]),
            "Attached file: @/s/x--a.pdf\n\nSummarise"
        );
    }
}
