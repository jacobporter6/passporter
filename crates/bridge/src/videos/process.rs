//! From an uploaded video to the folder an agent is given: a clean copy,
//! still frames, the transcript and the page that ties them together
//! ([`super::notes`]).
//!
//! **Frames**: the video is cut into at most [`MAX_FRAMES`] windows of at
//! least [`MIN_WINDOW_SECS`]; of the [`PER_WINDOW`] stills taken in each,
//! the sharpest is kept. At one quality setting the largest JPEG is the
//! one with the most detail, so nothing needs decoding to tell: a phone
//! panning round a room blurs most frames.
//!
//! **Speech** goes to whisper in pieces of [`PIECE_SECS`], so a dictation
//! made meanwhile waits seconds, not minutes. A piece nearly always ends
//! mid-sentence: its last segment is dropped and the next piece starts
//! there. Silent pieces are skipped, since whisper makes words up for them.

use std::fs::DirBuilder;
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::body::Bytes;
use protocol::{VideoFailure, VideoSummary};

use super::VideoSettings;
use super::ffmpeg::{Container, SAMPLE_RATE, ToolError, Tools};
use super::notes::{self, Frame, Notes, Said};
use crate::audio::{Recognized, TranscribeError};

/// Most stills kept from one video.
const MAX_FRAMES: u64 = 150;
/// Fewest seconds between stills.
const MIN_WINDOW_SECS: u64 = 2;
/// Stills taken in each window, to keep the sharpest of.
const PER_WINDOW: u32 = 4;
/// Seconds of sound transcribed at a time.
const PIECE_SECS: usize = 300;
/// A piece whose loudest sample is under this (of 32768) is silent.
const SILENCE: u16 = 200;
const BYTES_PER_SAMPLE: usize = 2;
const BYTES_PER_SEC: usize = SAMPLE_RATE as usize * BYTES_PER_SAMPLE;

/// The seconds each still stands for, in a video `duration` long.
fn window_secs(duration: Duration) -> u64 {
    let secs = duration.as_secs() + u64::from(duration.subsec_nanos() > 0);
    secs.div_ceil(MAX_FRAMES).max(MIN_WINDOW_SECS)
}

/// Why a video did not work out: what the phone is told, logged here.
fn failed(error: &ToolError) -> VideoFailure {
    tracing::warn!(%error, "cannot process a video");
    match error {
        ToolError::Missing(_) => VideoFailure::Unavailable,
        _ => VideoFailure::Processing,
    }
}

fn broken(error: &io::Error) -> VideoFailure {
    tracing::error!(%error, "cannot store a processed video");
    VideoFailure::Processing
}

/// Runs blocking file work off the async threads.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> Result<T, VideoFailure> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(io::Error::other)
        .and_then(|done| done)
        .map_err(|error| broken(&error))
}

/// Takes `source`, called `name`, apart in `work` (made afresh), then
/// moves the result to `folder`.
pub(super) async fn run(
    settings: &VideoSettings,
    name: &str,
    source: &Path,
    work: &Path,
    folder: &Path,
) -> Result<VideoSummary, VideoFailure> {
    let head = {
        let source = source.to_owned();
        blocking(move || {
            let mut head = Vec::new();
            std::fs::File::open(source)?
                .take(16)
                .read_to_end(&mut head)?;
            Ok(head)
        })
        .await?
    };
    let container = Container::of(&head).ok_or(VideoFailure::Unsupported)?;
    let tools = settings.tools();
    let probed = tools
        .probe(source, container)
        .await
        .map_err(|e| failed(&e))?
        .ok_or(VideoFailure::Unsupported)?;
    let too_long = |duration: Option<Duration>| duration.is_some_and(|d| d > settings.max_duration);
    if too_long(probed.duration) {
        return Err(VideoFailure::TooLong);
    }
    // A little over, so the copy of one that did not say shows it.
    let limit = settings.max_duration + Duration::from_secs(2);

    let made = work.join("made");
    let stills = work.join("stills");
    {
        let (work, folder) = (work.to_owned(), folder.to_owned());
        let dirs = [made.join("frames"), stills.clone()];
        blocking(move || {
            // Leftovers of a run the bridge was stopped in.
            remove_dir(&work)?;
            remove_dir(&folder)?;
            for dir in dirs {
                DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
            }
            Ok(())
        })
        .await?;
    }
    let video = copy(&tools, source, container, limit, &made).await?;
    let clean = made.join(video);
    let duration = match probed.duration {
        Some(duration) => duration,
        // The copy was written whole, so it says.
        None => tools
            .probe(&clean, container)
            .await
            .map_err(|e| failed(&e))?
            .and_then(|copy| copy.duration)
            .ok_or(VideoFailure::Unsupported)?,
    };
    if too_long(Some(duration)) {
        return Err(VideoFailure::TooLong);
    }
    let window = window_secs(duration);
    let per_window = (PER_WINDOW, u32::try_from(window).unwrap_or(u32::MAX));
    tools
        .frames(&clean, container, limit, per_window, &stills)
        .await
        .map_err(|e| failed(&e))?;
    let frames = {
        let kept = made.join("frames");
        blocking(move || keep_sharpest(&stills, window, &kept)).await?
    };
    if frames.is_empty() {
        return Err(VideoFailure::Unsupported);
    }
    let speech = if probed.has_audio {
        listen(settings, &clean, container, limit, &work.join("sound")).await
    } else {
        Some(Vec::new())
    };
    let page = Notes {
        name,
        folder,
        video,
        duration,
        frames: &frames,
        speech: speech.as_deref(),
    }
    .page();
    let folder = folder.to_owned();
    blocking(move || {
        crate::private::write_atomically(&made.join(super::INDEX), page.as_bytes())?;
        // `ffmpeg` made the rest, under whatever umask the bridge has.
        make_private(&made)?;
        make_private(&made.join("frames"))?;
        std::fs::rename(&made, &folder)
    })
    .await?;
    Ok(VideoSummary {
        duration_ms: u64::try_from(duration.as_millis()).unwrap_or(u64::MAX),
        frames: u32::try_from(frames.len()).unwrap_or(u32::MAX),
        transcript: speech.as_deref().map(notes::transcript),
    })
}

/// What is said in `video`, its sound put in `sound` on the way. `None`,
/// logged, if that cannot be told: the frames are still worth having.
async fn listen(
    settings: &VideoSettings,
    video: &Path,
    container: Container,
    limit: Duration,
    sound: &Path,
) -> Option<Vec<Said>> {
    let read = settings.tools().sound(video, container, limit, sound).await;
    if let Err(error) = read {
        tracing::warn!(%error, "cannot read the sound of a video");
        return None;
    }
    transcribe(settings, sound)
        .await
        .inspect_err(|error| tracing::warn!(%error, "cannot transcribe a video"))
        .ok()
}

/// Copies `source` without its metadata into `made`, in the first file
/// format that takes it; the copy's name.
async fn copy(
    tools: &Tools,
    source: &Path,
    container: Container,
    limit: Duration,
    made: &Path,
) -> Result<&'static str, VideoFailure> {
    let mut last = VideoFailure::Processing;
    for name in container.copies() {
        let to = made.join(name);
        match tools.clean(source, container, limit, &to).await {
            Ok(()) => return Ok(name),
            Err(error) => last = failed(&error),
        }
        // What it wrote before it gave up; there may be nothing.
        let _ = tokio::fs::remove_file(&to).await;
    }
    Err(last)
}

/// Makes the files in `dir` readable by the bridge's user alone.
fn make_private(dir: &Path) -> io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_file() {
            crate::private::tighten(&std::fs::File::open(&path)?, &path)?;
        }
    }
    Ok(())
}

/// Deletes `dir` and what is in it, if it is there.
pub(super) fn remove_dir(dir: &Path) -> io::Result<()> {
    match std::fs::remove_dir_all(dir) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Moves the largest of each window's stills from `stills` to `kept`, named
/// by when it shows.
fn keep_sharpest(stills: &Path, window: u64, kept: &Path) -> io::Result<Vec<Frame>> {
    let mut taken: Vec<(PathBuf, u64)> = std::fs::read_dir(stills)?
        .map(|entry| {
            let entry = entry?;
            Ok((entry.path(), entry.metadata()?.len()))
        })
        .collect::<io::Result<_>>()?;
    taken.sort();
    let step = Duration::from_secs(window) / PER_WINDOW;
    let mut frames = Vec::new();
    let mut before = Duration::ZERO;
    for stills in taken.chunks(PER_WINDOW as usize) {
        let best = (0..).zip(stills).max_by_key(|(_, (_, bytes))| *bytes);
        if let Some((nth, (path, _))) = best {
            let at = before + step * nth;
            let secs = at.as_secs();
            let file = format!("{:02}m{:02}s.jpg", secs / 60, secs % 60);
            std::fs::rename(path, kept.join(&file))?;
            frames.push(Frame { at, file });
        }
        before += Duration::from_secs(window);
    }
    Ok(frames)
}

/// The speech in the raw samples at `sound`.
async fn transcribe(settings: &VideoSettings, sound: &Path) -> Result<Vec<Said>, TranscribeError> {
    let mut speech = Vec::new();
    let mut start = 0;
    loop {
        let path = sound.to_owned();
        let samples = tokio::task::spawn_blocking(move || read_piece(&path, start))
            .await
            .map_err(io::Error::other)
            .and_then(|read| read)
            .map_err(|error| TranscribeError::Request(format!("reading the sound: {error}")))?;
        let last = samples.len() < PIECE_SECS * BYTES_PER_SEC;
        let mut next = start + samples.len();
        if !is_silent(&samples) {
            let heard = recognize(settings, wav(&samples)).await?;
            let (said, resume) = placed(heard, at(start), last);
            speech.extend(said);
            if let Some(resume) = resume {
                next = start + bytes_in(resume);
            }
        }
        if last {
            return Ok(speech);
        }
        start = next;
    }
}

/// `heard` in a piece starting at `offset`, and, unless it was the `last`
/// piece, where in it the next one starts: at its final segment, which is
/// left out as it was probably cut short.
fn placed(heard: Recognized, offset: Duration, last: bool) -> (Vec<Said>, Option<Duration>) {
    let mut segments = heard.segments;
    if segments.is_empty() && !heard.text.trim().is_empty() {
        segments.push(crate::audio::Segment {
            start: Duration::ZERO,
            text: heard.text,
        });
    }
    let half = Duration::from_secs(PIECE_SECS as u64 / 2);
    // Only from the piece's second half, so every piece gets somewhere.
    let resume = segments
        .last()
        .map(|segment| segment.start)
        .filter(|start| !last && *start >= half);
    if resume.is_some() {
        segments.pop();
    }
    let said = segments
        .into_iter()
        .map(|segment| Said {
            at: offset + segment.start,
            text: segment.text,
        })
        .collect();
    (said, resume)
}

/// Calls whisper, waiting out the retry delays while it is unreachable. A
/// piece it gets stuck on is marked as lost where it is, and the rest of the
/// video is still transcribed.
async fn recognize(settings: &VideoSettings, wav: Bytes) -> Result<Recognized, TranscribeError> {
    let mut delays = settings.retry_delays.iter();
    loop {
        match settings.transcriber.transcribe(wav.clone()).await {
            Err(error) if error.is_transient() => {
                let Some(delay) = delays.next() else {
                    return Err(error);
                };
                tokio::time::sleep(*delay).await;
            }
            Err(TranscribeError::Repeating(heard)) => {
                tracing::warn!("whisper got stuck on part of a video");
                return Ok(heard.without_repeats().unwrap_or_else(|| Recognized {
                    text: crate::audio::whisper::LOST.to_owned(),
                    duration: heard.duration,
                    segments: Vec::new(),
                }));
            }
            outcome => return outcome,
        }
    }
}

/// When byte `offset` of the sound plays.
fn at(offset: usize) -> Duration {
    Duration::from_millis((offset as u64).saturating_mul(1000) / BYTES_PER_SEC as u64)
}

/// The bytes of sound before `at`, on a sample's boundary.
fn bytes_in(at: Duration) -> usize {
    let samples = at.as_millis() * u128::from(SAMPLE_RATE) / 1000;
    usize::try_from(samples).unwrap_or(0) * BYTES_PER_SAMPLE
}

fn read_piece(path: &Path, start: usize) -> io::Result<Vec<u8>> {
    let mut file = std::fs::File::open(path)?;
    file.seek(SeekFrom::Start(start as u64))?;
    let mut samples = Vec::new();
    file.take((PIECE_SECS * BYTES_PER_SEC) as u64)
        .read_to_end(&mut samples)?;
    Ok(samples)
}

fn is_silent(samples: &[u8]) -> bool {
    samples
        .as_chunks::<BYTES_PER_SAMPLE>()
        .0
        .iter()
        .all(|sample| i16::from_le_bytes(*sample).unsigned_abs() < SILENCE)
}

/// `samples` as a WAV file.
fn wav(samples: &[u8]) -> Bytes {
    let len = u32::try_from(samples.len()).unwrap_or(u32::MAX);
    let mut wav = Vec::with_capacity(samples.len() + 44);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&len.saturating_add(36).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    // PCM, one channel.
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
    wav.extend_from_slice(&(SAMPLE_RATE * 2).to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&len.to_le_bytes());
    wav.extend_from_slice(samples);
    wav.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::Segment;

    fn heard(segments: &[(u64, &str)]) -> Recognized {
        Recognized {
            text: segments.iter().map(|(_, text)| *text).collect(),
            duration: None,
            segments: segments
                .iter()
                .map(|(start, text)| Segment {
                    start: Duration::from_secs(*start),
                    text: (*text).to_owned(),
                })
                .collect(),
        }
    }

    fn texts(said: &[Said]) -> Vec<(u64, &str)> {
        said.iter()
            .map(|s| (s.at.as_secs(), s.text.as_str()))
            .collect()
    }

    #[test]
    fn long_videos_space_their_frames_out() {
        let window = |secs| window_secs(Duration::from_secs(secs));
        assert_eq!(window(1), 2);
        assert_eq!(window(300), 2);
        assert_eq!(window(301), 3);
        assert_eq!(window(3600), 24);
        assert_eq!(window_secs(Duration::from_millis(300_001)), 3);
    }

    #[test]
    fn a_piece_cut_mid_sentence_resumes_at_that_sentence() {
        let (said, resume) = placed(
            heard(&[(0, " One."), (290, " Two is cu")]),
            Duration::from_secs(300),
            false,
        );
        assert_eq!(texts(&said), [(300, " One.")]);
        assert_eq!(resume, Some(Duration::from_secs(290)));
        // The last piece keeps everything.
        let (said, resume) = placed(heard(&[(0, " One."), (290, " Two.")]), Duration::ZERO, true);
        assert_eq!(texts(&said), [(0, " One."), (290, " Two.")]);
        assert_eq!(resume, None);
        // Nothing after the start: going back there would never end.
        let (said, resume) = placed(heard(&[(3, " One.")]), Duration::ZERO, false);
        assert_eq!(texts(&said), [(3, " One.")]);
        assert_eq!(resume, None);
    }

    #[test]
    fn text_without_times_is_kept() {
        let mut only_text = heard(&[]);
        only_text.text = " Hello.".to_owned();
        let (said, _) = placed(only_text, Duration::from_secs(5), true);
        assert_eq!(texts(&said), [(5, " Hello.")]);
    }

    /// Gets stuck on its second call, and hears "Fine." on every other.
    #[derive(Debug, Default)]
    struct StuckOnce(std::sync::atomic::AtomicUsize);

    impl crate::audio::Transcriber for StuckOnce {
        fn transcribe(&self, _: Bytes) -> crate::audio::TranscribeFuture<'_> {
            let call = self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async move {
                if call == 1 {
                    let stuck = "I want to walk. ".repeat(9);
                    return Err(TranscribeError::Repeating(heard(&[(0, &stuck)])));
                }
                Ok(heard(&[(0, " Fine.")]))
            })
        }
    }

    #[tokio::test]
    async fn a_stuck_piece_costs_a_long_video_only_itself() {
        let tmp = tempfile::tempdir().unwrap();
        let sound = tmp.path().join("sound");
        // Two whole pieces and a second of a third, none of it silent.
        let seconds = 2 * PIECE_SECS + 1;
        std::fs::write(&sound, vec![0x20; seconds * BYTES_PER_SEC]).unwrap();
        let settings = VideoSettings::new(tmp.path(), std::sync::Arc::new(StuckOnce::default()));
        let said = transcribe(&settings, &sound).await.unwrap();
        assert_eq!(
            texts(&said),
            [
                (0, " Fine."),
                (300, crate::audio::whisper::LOST),
                (600, " Fine.")
            ]
        );
    }

    #[test]
    fn sound_offsets_stay_on_samples() {
        assert_eq!(bytes_in(Duration::from_secs(1)), BYTES_PER_SEC);
        assert_eq!(at(BYTES_PER_SEC * 3 / 2), Duration::from_millis(1500));
        assert_eq!(bytes_in(Duration::from_micros(1_033_300)) % 2, 0);
    }

    #[test]
    fn a_hiss_is_silence_and_a_voice_is_not() {
        let sound = |sample: i16| sample.to_le_bytes().repeat(100);
        assert!(is_silent(&[]));
        assert!(is_silent(&sound(-50)));
        assert!(!is_silent(&[sound(0), sound(i16::MIN)].concat()));
    }

    #[test]
    fn the_sharpest_still_of_each_window_is_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let (stills, kept) = (tmp.path().join("stills"), tmp.path().join("kept"));
        std::fs::create_dir(&stills).unwrap();
        std::fs::create_dir(&kept).unwrap();
        for (i, bytes) in [3, 9, 4, 1, 2, 7].into_iter().enumerate() {
            let file = stills.join(format!("{:06}.jpg", i + 1));
            std::fs::write(file, vec![0; bytes]).unwrap();
        }
        let frames = keep_sharpest(&stills, 60, &kept).unwrap();
        let named: Vec<_> = frames
            .iter()
            .map(|f| (f.at.as_secs(), f.file.as_str()))
            .collect();
        assert_eq!(named, [(15, "00m15s.jpg"), (75, "01m15s.jpg")]);
        assert_eq!(std::fs::read(kept.join("00m15s.jpg")).unwrap().len(), 9);
        assert_eq!(std::fs::read(kept.join("01m15s.jpg")).unwrap().len(), 7);
    }
}
