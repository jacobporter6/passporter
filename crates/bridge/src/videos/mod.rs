//! Videos (design §5, protocol `video`): too big for one request, and
//! nothing an agent can watch, so the bridge takes them in chunks and
//! takes them apart.
//!
//! A video's life: the phone declares it (`POST /v1/videos`: a name and a
//! size, capped), sends its bytes in order (`PATCH`, each chunk at the
//! offset the bridge reports, so an interrupted upload resumes where it
//! stopped, written straight to disk) and, once the last byte is in, polls
//! `GET /v1/videos/:id` while one worker takes videos apart in turn
//! ([`process`]): a copy without metadata, still frames, and a transcript.
//! A prompt then carries it by its id like any other attachment
//! ([`crate::attachments::Attachments::resolve`]), and the agent is pointed
//! at the `index.md` of its folder.
//!
//! A video belongs to the device that declared it: every other device is
//! told it does not exist (and cannot declare its id).
//!
//! `DELETE /v1/videos/:id` (removed from the message) deletes it, unless a
//! prompt has carried it. Anything else goes [`VideoSettings::retention`]
//! after it was declared, or [`VideoSettings::idle`] after its last byte if
//! it never became ready. The agent is told to copy what it needs.
//!
//! Everything is on disk ([`store`]), so uploads and videos waiting for the
//! worker survive a restart.

mod ffmpeg;
pub(crate) mod http;
mod notes;
mod process;
mod store;

use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::Bytes;
use protocol::{AttachmentId, NewVideo, VideoFailure, VideoState, VideoStatus};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;

use self::ffmpeg::Tools;
use self::store::{Phase, Record, Store};
use crate::actions::Budget;
use crate::attachments::{Attached, Content};
use crate::audio::Transcriber;
use crate::auth::{RateLimit, RateLimiter};
use crate::server::detached;
use crate::shutdown::Shutdown;

/// The videos directory's name in the state dir.
pub const DIR: &str = "videos";
/// The page an agent is pointed at, in a video's folder.
const INDEX: &str = "index.md";

const GIB: u64 = 1024 * 1024 * 1024;

/// Settings for videos.
#[derive(Debug, Clone)]
pub struct VideoSettings {
    /// Where videos live (`<state dir>/videos`).
    pub dir: PathBuf,
    /// Largest video, in bytes.
    pub max_bytes: u64,
    /// Longest video.
    pub max_duration: Duration,
    /// Most bytes of video held at once, across devices, as declared.
    pub max_total_bytes: u64,
    /// Most videos held at once, across devices.
    pub max_videos: usize,
    /// Largest chunk, in bytes (the `PATCH` body limit).
    pub max_chunk_bytes: usize,
    /// How long one chunk may take (the `PATCH` timeout).
    pub chunk_timeout: Duration,
    /// Videos each device may declare.
    pub rate: RateLimit,
    /// How long a video is kept.
    pub retention: Duration,
    /// How long one that is not ready is kept after its last byte.
    pub idle: Duration,
    /// How often retention runs.
    pub sweep_every: Duration,
    /// The `ffmpeg` executable.
    pub ffmpeg: PathBuf,
    /// The `ffprobe` executable.
    pub ffprobe: PathBuf,
    /// Limit on each run of either.
    pub tool_timeout: Duration,
    /// Waits between retries while whisper is unreachable; the video goes
    /// without a transcript once they run out.
    pub retry_delays: Vec<Duration>,
    /// The speech-to-text backend, shared with dictation.
    pub transcriber: Arc<dyn Transcriber>,
}

impl VideoSettings {
    /// Defaults for `dir`: 2 GiB and an hour per video, 20 GiB and 64
    /// videos at once, 4 MiB chunks with two minutes each (280 kbit/s), 30
    /// videos per device per 10 minutes, kept 7 days (unfinished ones a day
    /// after their last byte), 15 minutes per `ffmpeg` run.
    #[must_use]
    pub fn new(dir: impl Into<PathBuf>, transcriber: Arc<dyn Transcriber>) -> Self {
        Self {
            dir: dir.into(),
            max_bytes: 2 * GIB,
            max_duration: Duration::from_hours(1),
            max_total_bytes: 20 * GIB,
            max_videos: 64,
            max_chunk_bytes: 4 * 1024 * 1024,
            chunk_timeout: Duration::from_mins(2),
            rate: RateLimit {
                requests: 30,
                window: Duration::from_mins(10),
            },
            retention: Duration::from_hours(7 * 24),
            idle: Duration::from_hours(24),
            sweep_every: Duration::from_mins(10),
            ffmpeg: PathBuf::from("ffmpeg"),
            ffprobe: PathBuf::from("ffprobe"),
            tool_timeout: Duration::from_mins(15),
            retry_delays: [2, 5, 10, 20, 30].map(Duration::from_secs).to_vec(),
            transcriber,
        }
    }

    fn tools(&self) -> Tools {
        Tools {
            ffmpeg: self.ffmpeg.clone(),
            ffprobe: self.ffprobe.clone(),
            timeout: self.tool_timeout,
        }
    }
}

/// Why a video request was refused.
#[derive(Debug, thiserror::Error)]
pub(crate) enum VideoError {
    #[error("no such video")]
    NotFound,
    #[error("a video of {actual} bytes is over the {max}-byte cap")]
    TooLarge { max: u64, actual: u64 },
    #[error("too much video is held already; try again later")]
    Full,
    #[error("too many videos from this device; retry shortly")]
    RateLimited(Duration),
    #[error("the video is being deleted; retry shortly")]
    Busy,
    #[error("this id belongs to another video; choose another")]
    Conflict,
    /// The chunk does not start at the offset, another is being written, or
    /// the upload is complete.
    #[error("the chunk does not start at the upload's offset")]
    OffsetMismatch(Box<VideoStatus>),
    #[error("the chunk runs past the declared size")]
    PastEnd,
    #[error("storing a video: {0}")]
    Io(#[from] io::Error),
}

/// One video, in memory.
#[derive(Debug)]
struct Video {
    record: Record,
    /// Bytes received.
    offset: u64,
    /// Last upload activity.
    touched: SystemTime,
    /// Its files are being written or taken apart; nothing else may.
    busy: bool,
    /// Deleted while busy: gone to everyone, and deleted from disk by
    /// whoever is busy with it.
    doomed: bool,
}

impl Video {
    fn status(&self, id: &AttachmentId) -> VideoStatus {
        let (state, failure, summary) = match &self.record.state {
            Phase::Uploading => (VideoState::Uploading, None, None),
            Phase::Processing => (VideoState::Processing, None, None),
            Phase::Ready { summary } => (VideoState::Ready, None, Some(summary.clone())),
            Phase::Failed { failure } => (VideoState::Failed, Some(*failure), None),
        };
        VideoStatus {
            video_id: id.clone(),
            offset: self.offset,
            total_bytes: self.record.total_bytes,
            state,
            failure,
            summary,
        }
    }

    /// Whether retention deletes it as of `now`.
    fn expired(&self, now: SystemTime, settings: &VideoSettings) -> bool {
        let ready = matches!(self.record.state, Phase::Ready { .. });
        let created = UNIX_EPOCH + Duration::from_millis(self.record.created_ms);
        !self.busy
            && self.record.state != Phase::Processing
            && (now >= created + settings.retention
                || (!ready && now >= self.touched + settings.idle))
    }
}

type Held = HashMap<AttachmentId, Video>;

/// `device`'s video `id`.
fn owned<'a>(
    held: &'a mut Held,
    device: &str,
    id: &AttachmentId,
) -> Result<&'a mut Video, VideoError> {
    held.get_mut(id)
        .filter(|video| video.record.owner == device && !video.doomed)
        .ok_or(VideoError::NotFound)
}

/// The videos: uploads, the worker and retention.
#[derive(Debug)]
pub struct Videos {
    settings: VideoSettings,
    store: Store,
    held: Mutex<Held>,
    limit: RateLimiter<Budget>,
    /// Wakes the worker when a video is complete.
    wake: Notify,
}

impl Videos {
    /// Opens the directory (creating it `0700`) and picks up what is
    /// there. Blocking.
    pub fn open(settings: VideoSettings) -> io::Result<Self> {
        let store = Store::open(&settings.dir)?;
        let mut held = Held::new();
        for found in store.load()? {
            let mut record = found.record;
            let mut offset = found.offset.min(record.total_bytes);
            match record.state {
                // Complete, but stopped before that was recorded.
                Phase::Uploading if offset == record.total_bytes => {
                    record.state = Phase::Processing;
                }
                // Its bytes are gone: they can be sent again.
                Phase::Processing if offset < record.total_bytes => {
                    record.state = Phase::Uploading;
                }
                Phase::Uploading | Phase::Processing => {}
                Phase::Ready { .. } | Phase::Failed { .. } => offset = record.total_bytes,
            }
            let created = UNIX_EPOCH + Duration::from_millis(record.created_ms);
            held.insert(
                found.id,
                Video {
                    record,
                    offset,
                    touched: found.touched.unwrap_or(created),
                    busy: false,
                    doomed: false,
                },
            );
        }
        Ok(Self {
            limit: RateLimiter::new(settings.rate),
            settings,
            store,
            held: Mutex::new(held),
            wake: Notify::new(),
        })
    }

    /// The settings it was opened with.
    #[must_use]
    pub fn settings(&self) -> &VideoSettings {
        &self.settings
    }

    fn lock(&self) -> MutexGuard<'_, Held> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs blocking `work` on the store to its end, even if the request
    /// that wants it is dropped.
    async fn on_disk<T: Send + 'static>(
        self: &Arc<Self>,
        work: impl FnOnce(&Self) -> io::Result<T> + Send + 'static,
    ) -> io::Result<T> {
        let this = Arc::clone(self);
        tokio::task::spawn_blocking(move || work(&this))
            .await
            .map_err(io::Error::other)?
    }

    /// Declares a video for `device`, or finds the one it declared before
    /// (one whose processing failed is tried again). Whether it is new.
    pub(crate) async fn declare(
        self: &Arc<Self>,
        device: &str,
        budget: &Budget,
        new: &NewVideo,
    ) -> Result<(VideoStatus, bool), VideoError> {
        let this = Arc::clone(self);
        let (device, budget, new) = (device.to_owned(), budget.clone(), new.clone());
        detached(async move { this.declare_now(device, &budget, &new).await })
            .await
            .map_err(io::Error::other)?
    }

    async fn declare_now(
        self: &Arc<Self>,
        device: String,
        budget: &Budget,
        new: &NewVideo,
    ) -> Result<(VideoStatus, bool), VideoError> {
        let id = new.video_id();
        if new.total_bytes() > self.settings.max_bytes {
            return Err(VideoError::TooLarge {
                max: self.settings.max_bytes,
                actual: new.total_bytes(),
            });
        }
        let record = {
            let mut held = self.lock();
            if let Some(video) = held.get_mut(id) {
                if video.record.owner != device || video.record.total_bytes != new.total_bytes() {
                    return Err(VideoError::Conflict);
                }
                if video.doomed {
                    return Err(VideoError::Busy);
                }
                let again = matches!(
                    video.record.state,
                    Phase::Failed {
                        failure: VideoFailure::Processing | VideoFailure::Unavailable
                    }
                );
                if again {
                    // Not recorded: a restart finds it failed, and the next
                    // declaration comes back here.
                    video.record.state = Phase::Processing;
                    self.wake.notify_one();
                }
                return Ok((video.status(id), false));
            }
            let bytes: u64 = held.values().map(|v| v.record.total_bytes).sum();
            if held.len() >= self.settings.max_videos
                || bytes.saturating_add(new.total_bytes()) > self.settings.max_total_bytes
            {
                return Err(VideoError::Full);
            }
            self.limit.check(budget).map_err(VideoError::RateLimited)?;
            let now = SystemTime::now();
            let record = Record {
                owner: device,
                name: new.name().clone(),
                total_bytes: new.total_bytes(),
                created_ms: unix_ms(now),
                used: false,
                state: Phase::Uploading,
            };
            held.insert(
                id.clone(),
                Video {
                    record: record.clone(),
                    offset: 0,
                    touched: now,
                    busy: true,
                    doomed: false,
                },
            );
            record
        };
        let saving = id.clone();
        let saved = self
            .on_disk(move |this| this.store.save(&saving, &record))
            .await;
        if let Err(error) = saved {
            self.lock().remove(id);
            return Err(error.into());
        }
        self.release(id).await;
        let mut held = self.lock();
        // Deleted again already: nothing to resume.
        let video = held.get_mut(id).ok_or(VideoError::NotFound)?;
        Ok((video.status(id), true))
    }

    /// The work that kept `id` busy is over: free it, or delete it if that
    /// was asked for meanwhile.
    async fn release(self: &Arc<Self>, id: &AttachmentId) {
        let doomed = {
            let mut held = self.lock();
            let Some(video) = held.get_mut(id) else {
                return;
            };
            // A doomed one stays busy until its files are gone.
            video.busy = video.doomed;
            video.doomed
        };
        if doomed {
            self.delete(id).await;
        }
    }

    /// Deletes video `id`, held busy, from disk and then from memory.
    async fn delete(self: &Arc<Self>, id: &AttachmentId) {
        let gone = id.clone();
        if let Err(error) = self.on_disk(move |this| this.store.remove(&gone)).await {
            tracing::warn!(%id, %error, "cannot delete a video; it goes at the next start");
        }
        self.lock().remove(id);
    }

    /// Appends `chunk` at `offset` to `device`'s video `id`. The last byte
    /// hands it to the worker.
    pub(crate) async fn append(
        self: &Arc<Self>,
        device: &str,
        id: &AttachmentId,
        offset: u64,
        chunk: Bytes,
    ) -> Result<VideoStatus, VideoError> {
        let (end, complete) = {
            let mut held = self.lock();
            let video = owned(&mut held, device, id)?;
            if video.busy || video.record.state != Phase::Uploading || offset != video.offset {
                return Err(VideoError::OffsetMismatch(Box::new(video.status(id))));
            }
            let end = offset.saturating_add(chunk.len() as u64);
            if end > video.record.total_bytes {
                return Err(VideoError::PastEnd);
            }
            video.touched = SystemTime::now();
            if chunk.is_empty() {
                return Ok(video.status(id));
            }
            video.busy = true;
            let complete = (end == video.record.total_bytes).then(|| Record {
                state: Phase::Processing,
                ..video.record.clone()
            });
            (end, complete)
        };
        let this = Arc::clone(self);
        let (device, id) = (device.to_owned(), id.clone());
        detached(async move {
            let writing = id.clone();
            let written = this
                .on_disk(move |this| {
                    this.store.write_at(&writing, offset, &chunk)?;
                    if let Some(record) = &complete {
                        this.store.save(&writing, record)?;
                    }
                    Ok(complete.is_some())
                })
                .await;
            if let (Ok(complete), Some(video)) = (&written, this.lock().get_mut(&id)) {
                video.offset = end;
                if *complete {
                    video.record.state = Phase::Processing;
                }
            }
            this.release(&id).await;
            if written? {
                this.wake.notify_one();
            }
            let mut held = this.lock();
            Ok(owned(&mut held, &device, &id)?.status(&id))
        })
        .await
        .map_err(io::Error::other)?
    }

    /// The progress of `device`'s video `id`.
    pub(crate) fn status(
        &self,
        device: &str,
        id: &AttachmentId,
    ) -> Result<VideoStatus, VideoError> {
        Ok(owned(&mut self.lock(), device, id)?.status(id))
    }

    /// `device` took video `id` off its message: deleted, unless a prompt
    /// has carried it.
    pub(crate) async fn discard(
        self: &Arc<Self>,
        device: &str,
        id: &AttachmentId,
    ) -> Result<(), VideoError> {
        let busy = {
            let mut held = self.lock();
            let video = owned(&mut held, device, id)?;
            if video.record.used {
                return Ok(());
            }
            video.doomed = true;
            std::mem::replace(&mut video.busy, true)
        };
        let this = Arc::clone(self);
        let id = id.clone();
        detached(async move {
            if busy {
                this.on_disk(move |this| this.store.unrecord(&id)).await
            } else {
                this.delete(&id).await;
                Ok(())
            }
        })
        .await
        .map_err(io::Error::other)??;
        Ok(())
    }

    /// `device`'s video `id` for a prompt to carry, if it is ready.
    pub(crate) fn resolve(&self, device: &str, id: &AttachmentId) -> Option<Attached> {
        let mut held = self.lock();
        let video = owned(&mut held, device, id).ok()?;
        if !matches!(video.record.state, Phase::Ready { .. }) {
            return None;
        }
        Some(Attached {
            id: id.clone(),
            path: self.store.folder(id, &video.record.name).join(INDEX),
            content: Content::Video,
            bytes: video.record.total_bytes,
        })
    }

    /// A prompt carrying video `id` is on its way to an agent: from now on
    /// only retention deletes it.
    pub(crate) fn sent(self: &Arc<Self>, id: &AttachmentId) {
        let mut held = self.lock();
        let Some(video) = held.get_mut(id).filter(|v| !v.record.used && !v.doomed) else {
            return;
        };
        video.record.used = true;
        let (this, id, record) = (Arc::clone(self), id.clone(), video.record.clone());
        tokio::task::spawn_blocking(move || {
            if let Err(error) = this.store.save(&id, &record) {
                tracing::warn!(%id, %error, "cannot record that a video was sent");
            }
        });
    }

    /// Starts the worker and retention, until `shutdown`.
    pub fn spawn(self: &Arc<Self>, shutdown: &Shutdown) -> [JoinHandle<()>; 2] {
        [
            self.spawn_worker(shutdown.clone()),
            self.spawn_sweeper(shutdown.clone()),
        ]
    }

    /// The worker: one video at a time, oldest first, until `shutdown`. One
    /// interrupted by that is started over next time.
    fn spawn_worker(self: &Arc<Self>, mut shutdown: Shutdown) -> JoinHandle<()> {
        let this = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                let woken = this.wake.notified();
                let Some((id, record)) = this.next_job() else {
                    tokio::select! {
                        () = woken => continue,
                        () = shutdown.wait() => break,
                    }
                };
                tokio::select! {
                    () = this.process(&id, record) => {}
                    () = shutdown.wait() => break,
                }
            }
        })
    }

    /// Takes the oldest complete video, holding it busy.
    fn next_job(&self) -> Option<(AttachmentId, Record)> {
        let mut held = self.lock();
        let (id, video) = held
            .iter_mut()
            .filter(|(_, v)| v.record.state == Phase::Processing && !v.busy)
            .min_by_key(|(_, v)| v.record.created_ms)?;
        video.busy = true;
        Some((id.clone(), video.record.clone()))
    }

    async fn process(self: &Arc<Self>, id: &AttachmentId, record: Record) {
        let started = std::time::Instant::now();
        let made = process::run(
            &self.settings,
            record.name.as_str(),
            &self.store.source(id),
            &self.store.work(id),
            &self.store.folder(id, &record.name),
        )
        .await;
        let state = match made {
            Ok(summary) => {
                tracing::info!(
                    %id,
                    bytes = record.total_bytes,
                    video_ms = summary.duration_ms,
                    frames = summary.frames,
                    took_ms = started.elapsed().as_millis(),
                    "took a video apart"
                );
                Phase::Ready { summary }
            }
            Err(failure) => {
                tracing::warn!(%id, ?failure, "a video could not be used");
                Phase::Failed { failure }
            }
        };
        // Kept for another try when one may work.
        let keep_source = matches!(
            state,
            Phase::Failed {
                failure: VideoFailure::Processing | VideoFailure::Unavailable
            }
        );
        let record = Record { state, ..record };
        let (saving, saved) = (id.clone(), record.clone());
        let stored = self
            .on_disk(move |this| {
                // Removed meanwhile: [`Self::release`] deletes the rest.
                if this.lock().get(&saving).is_none_or(|v| v.doomed) {
                    return Ok(());
                }
                this.store.save(&saving, &saved)?;
                this.store.tidy(&saving, keep_source)
            })
            .await;
        if let Err(error) = stored {
            tracing::warn!(%id, %error, "cannot record a processed video");
        }
        if let Some(video) = self.lock().get_mut(id) {
            video.record = record;
            video.touched = SystemTime::now();
        }
        self.release(id).await;
    }

    /// Retention: a sweep now, then every
    /// [`VideoSettings::sweep_every`], until `shutdown`.
    fn spawn_sweeper(self: &Arc<Self>, mut shutdown: Shutdown) -> JoinHandle<()> {
        let this = Arc::clone(self);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(this.settings.sweep_every);
            tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = tick.tick() => {}
                    () = shutdown.wait() => break,
                }
                let swept = this.sweep(SystemTime::now()).await;
                if swept > 0 {
                    tracing::info!(videos = swept, "video retention");
                }
            }
        })
    }

    /// Deletes every video retention is over for as of `now`; how many.
    pub async fn sweep(self: &Arc<Self>, now: SystemTime) -> usize {
        let expired: Vec<AttachmentId> = self
            .lock()
            .iter_mut()
            .filter(|(_, video)| video.expired(now, &self.settings))
            .map(|(id, video)| {
                video.busy = true;
                video.doomed = true;
                id.clone()
            })
            .collect();
        for id in &expired {
            self.delete(id).await;
        }
        expired.len()
    }
}

fn unix_ms(at: SystemTime) -> u64 {
    at.duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}
