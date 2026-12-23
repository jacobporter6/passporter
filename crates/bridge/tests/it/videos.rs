//! `/v1/videos` and prompts that carry a video: resumable uploads, whose
//! they are, what survives a removal, and, with a real `ffmpeg`, what an
//! agent is handed.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bridge::Settings;
use bridge::audio::{Recognized, Segment, TranscribeFuture, Transcriber};
use protocol::{ActionResult, RefusalReason, VideoFailure, VideoState, VideoStatus, VideoSummary};
use serde_json::json;

use crate::attachments::{Fixture, KEY1, KEY2, PHONE, TABLET, fixture, mode};
use crate::harness::{HttpResponse, PATIENCE};

const CLIP: &str = "00000000-0000-4000-8000-0000000c11f0";
const JSON: (&str, &str) = ("content-type", "application/json");
/// Planted in the video's metadata: where it was filmed.
const PLACE: &str = "+51.5007-000.1246/";

/// Hears the same two sentences in every clip, or nothing at all.
#[derive(Debug)]
struct Hears {
    fails: bool,
    clips: Mutex<Vec<usize>>,
}

impl Hears {
    fn new(fails: bool) -> Arc<Self> {
        Arc::new(Self {
            fails,
            clips: Mutex::default(),
        })
    }
}

impl Transcriber for Hears {
    fn transcribe(&self, audio: axum::body::Bytes) -> TranscribeFuture<'_> {
        assert!(audio.starts_with(b"RIFF"), "a WAV file");
        self.clips.lock().expect("lock").push(audio.len());
        let fails = self.fails;
        Box::pin(async move {
            if fails {
                return Err(bridge::audio::TranscribeError::Server("no".to_owned()));
            }
            let segment = |start, text: &str| Segment {
                start: Duration::from_secs(start),
                text: text.to_owned(),
            };
            Ok(Recognized {
                text: " This wall is four metres.\n The light goes here.\n".to_owned(),
                duration: None,
                segments: vec![
                    segment(0, " This wall is four metres."),
                    segment(3, " The light goes here."),
                ],
            })
        })
    }
}

async fn videos(adjust: impl FnOnce(&mut Settings)) -> Fixture {
    fixture("claude", adjust).await
}

fn status(response: &HttpResponse) -> VideoStatus {
    serde_json::from_str(&response.body).unwrap_or_else(|e| panic!("{e}: {}", response.body))
}

async fn declare(f: &Fixture, device: &str, name: &str, bytes: usize) -> HttpResponse {
    let body = json!({"videoId": CLIP, "name": name, "totalBytes": bytes}).to_string();
    f.send(device, "POST", "/v1/videos", &[JSON], body.as_bytes())
        .await
}

async fn chunk(f: &Fixture, device: &str, offset: usize, bytes: &[u8]) -> HttpResponse {
    let offset = offset.to_string();
    let headers = [("upload-offset", offset.as_str())];
    f.send(
        device,
        "PATCH",
        &format!("/v1/videos/{CLIP}"),
        &headers,
        bytes,
    )
    .await
}

async fn get(f: &Fixture, device: &str) -> HttpResponse {
    f.send(device, "GET", &format!("/v1/videos/{CLIP}"), &[], b"")
        .await
}

async fn delete(f: &Fixture, device: &str) -> HttpResponse {
    f.send(device, "DELETE", &format!("/v1/videos/{CLIP}"), &[], b"")
        .await
}

/// Uploads `video` as the phone does and waits until it is ready or failed.
async fn upload(f: &Fixture, name: &str, video: &[u8]) -> VideoStatus {
    let declared = declare(f, PHONE, name, video.len()).await;
    assert_eq!(declared.status, 201, "{}", declared.body);
    for (i, part) in video.chunks(100_000).enumerate() {
        let sent = chunk(f, PHONE, i * 100_000, part).await;
        assert_eq!(sent.status, 200, "{}", sent.body);
    }
    settled(f).await
}

async fn settled(f: &Fixture) -> VideoStatus {
    tokio::time::timeout(PATIENCE, async {
        loop {
            let now = status(&get(f, PHONE).await);
            if matches!(now.state, VideoState::Ready | VideoState::Failed) {
                return now;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the video is processed in time")
}

/// Whether `ffmpeg` is here; without it the tests that need it pass
/// untried. CI must have it: there its absence fails.
fn has_ffmpeg() -> bool {
    let found = Command::new("ffmpeg")
        .arg("-version")
        .output()
        .is_ok_and(|out| out.status.success());
    assert!(
        found || std::env::var_os("CI").is_none(),
        "CI must install ffmpeg"
    );
    found
}

/// A six-second video with a tone, filmed at [`PLACE`].
fn filmed(dir: &Path, name: &str, sound: bool) -> Vec<u8> {
    let path: PathBuf = dir.join(name);
    let mut command = Command::new("ffmpeg");
    command.args(["-nostdin", "-v", "error", "-y"]).args([
        "-f",
        "lavfi",
        "-i",
        "testsrc2=s=640x360:r=10:d=6",
    ]);
    if sound {
        command.args(["-f", "lavfi", "-i", "sine=f=300:d=6"]);
    }
    let made = command
        .args(["-metadata", &format!("location={PLACE}")])
        .args(["-metadata", &format!("comment={PLACE}")])
        .arg(&path)
        .status()
        .expect("ffmpeg runs");
    assert!(made.success());
    std::fs::read(path).expect("the video")
}

fn contains(haystack: &[u8], needle: &str) -> bool {
    haystack
        .windows(needle.len())
        .any(|w| w == needle.as_bytes())
}

#[tokio::test]
async fn an_upload_resumes_where_it_stopped() {
    let f = videos(|_| {}).await;
    assert_eq!(get(&f, PHONE).await.status, 404);
    let declared = declare(&f, PHONE, "a.mp4", 10).await;
    assert_eq!(declared.status, 201, "{}", declared.body);
    assert_eq!(chunk(&f, PHONE, 0, b"0123").await.status, 200);

    // A lost reply, then a gap: both are told where to carry on.
    for offset in [0, 7] {
        let refused = chunk(&f, PHONE, offset, b"456").await;
        assert_eq!(refused.status, 409);
        assert_eq!(status(&refused).offset, 4);
    }
    // So is a phone that starts over.
    let again = declare(&f, PHONE, "a.mp4", 10).await;
    assert_eq!((again.status, status(&again).offset), (200, 4));
    assert_eq!(chunk(&f, PHONE, 4, b"too much!").await.status, 400);
    assert_eq!(declare(&f, PHONE, "b.mp4", 11).await.status, 409);

    assert_eq!(chunk(&f, PHONE, 4, b"456789").await.status, 200);
    let done = settled(&f).await;
    assert_eq!(done.failure, Some(VideoFailure::Unsupported));
    assert_eq!(done.offset, 10);
}

#[tokio::test]
async fn a_video_is_its_devices_alone() {
    let f = videos(|_| {}).await;
    assert_eq!(declare(&f, PHONE, "a.mp4", 10).await.status, 201);
    assert_eq!(get(&f, TABLET).await.status, 404);
    assert_eq!(chunk(&f, TABLET, 0, b"0").await.status, 404);
    assert_eq!(delete(&f, TABLET).await.status, 404);
    assert_eq!(declare(&f, TABLET, "a.mp4", 10).await.status, 409);
    assert_eq!(get(&f, PHONE).await.status, 200);
}

#[tokio::test]
async fn what_is_declared_is_capped() {
    let f = videos(|settings| {
        settings.videos.max_bytes = 100;
        settings.videos.max_total_bytes = 120;
        settings.videos.max_chunk_bytes = 10;
    })
    .await;
    assert_eq!(declare(&f, PHONE, "a.mp4", 101).await.status, 413);
    assert_eq!(declare(&f, PHONE, "../a.mp4", 10).await.status, 400);
    assert_eq!(declare(&f, PHONE, "a.mp4", 0).await.status, 400);
    assert_eq!(declare(&f, PHONE, "a.mp4", 100).await.status, 201);
    assert_eq!(chunk(&f, PHONE, 0, &[0; 11]).await.status, 413);
    let other = json!({"videoId": KEY1, "name": "b.mp4", "totalBytes": 21}).to_string();
    let full = f
        .send(PHONE, "POST", "/v1/videos", &[JSON], other.as_bytes())
        .await;
    assert_eq!(full.status, 507);
}

#[tokio::test]
async fn removing_an_unsent_video_deletes_it() {
    let f = videos(|_| {}).await;
    assert_eq!(declare(&f, PHONE, "a.mp4", 10).await.status, 201);
    assert_eq!(chunk(&f, PHONE, 0, b"0123").await.status, 200);
    assert_eq!(delete(&f, PHONE).await.status, 204);
    assert_eq!(get(&f, PHONE).await.status, 404);
    // The id is free again, from nothing.
    let again = declare(&f, PHONE, "a.mp4", 10).await;
    assert_eq!((again.status, status(&again).offset), (201, 0));
}

#[tokio::test]
async fn an_unfinished_video_is_not_for_a_prompt() {
    let f = videos(|_| {}).await;
    assert_eq!(declare(&f, PHONE, "a.mp4", 10).await.status, 201);
    let (code, result) = f.prompt(PHONE, KEY1, "look", &[CLIP], "app").await;
    assert_eq!(code, 422);
    assert!(
        matches!(
            result,
            ActionResult::Refused {
                reason: RefusalReason::UnknownAttachment,
                ..
            }
        ),
        "{result:?}"
    );
    assert_eq!(f.prompts(), [] as [String; 0]);
}

#[tokio::test]
async fn a_refused_prompt_does_not_keep_its_video() {
    if !has_ffmpeg() {
        return;
    }
    let tmp = tempfile::tempdir().expect("tmp");
    let f = videos(|settings| settings.videos.transcriber = Hears::new(false)).await;
    let done = upload(&f, "a.mp4", &filmed(tmp.path(), "a.mp4", false)).await;
    assert_eq!(done.state, VideoState::Ready);
    // The other attachment is gone, so nothing is sent.
    let (code, _) = f.prompt(PHONE, KEY1, "look", &[CLIP, KEY2], "app").await;
    assert_eq!(code, 422);
    assert_eq!(delete(&f, PHONE).await.status, 204);
    assert_eq!(get(&f, PHONE).await.status, 404);
}

/// Codecs MP4 cannot hold (as in many a 3GP), and a recording that never
/// says how long it is (as browsers make).
#[tokio::test]
async fn unusual_recordings_are_read_too() {
    if !has_ffmpeg() {
        return;
    }
    let old = ["-c:v", "h263", "-c:a", "adpcm_ima_qt", "-ar", "8000"];
    let live = ["-c:v", "libvpx", "-an"];
    let formats = [
        ("old.3gp", old.as_slice(), "mov"),
        ("live.webm", &live, "webm"),
    ];
    for (name, codecs, format) in formats {
        let tmp = tempfile::tempdir().expect("tmp");
        let path = tmp.path().join(name);
        let mut command = Command::new("ffmpeg");
        command
            .args(["-nostdin", "-v", "error"])
            .args(["-f", "lavfi", "-i", "testsrc2=s=352x288:r=10:d=6"])
            .args(["-f", "lavfi", "-i", "sine=f=300:d=6"])
            .args(codecs)
            .args(["-f", format]);
        // Through a pipe, it cannot go back to write the length.
        let video = if format == "webm" {
            command.arg("-").output().expect("ffmpeg runs").stdout
        } else {
            assert!(command.arg(&path).status().expect("ffmpeg runs").success());
            std::fs::read(&path).expect("the video")
        };
        let f = videos(|settings| settings.videos.transcriber = Hears::new(false)).await;
        let done = upload(&f, name, &video).await;
        let summary = done
            .summary
            .unwrap_or_else(|| panic!("{name}: {:?}", done.failure));
        assert_eq!(summary.frames, 3, "{name}");
        assert!((5_900..=6_200).contains(&summary.duration_ms), "{name}");
    }
}

/// Playlists make `ffmpeg` open the files they name; one called a video
/// never gets that far.
#[tokio::test]
async fn a_playlist_is_not_a_video() {
    let f = videos(|_| {}).await;
    let playlist = b"#EXTM3U\n#EXTINF:1,\n/etc/hostname\n";
    let done = upload(&f, "a.mp4", playlist).await;
    assert_eq!(done.failure, Some(VideoFailure::Unsupported));
}

#[tokio::test]
async fn without_ffmpeg_the_phone_is_told_and_can_try_again() {
    let f = videos(|settings| settings.videos.ffprobe = "/nonexistent/ffprobe".into()).await;
    let video = b"\0\0\0\x18ftypmp42 and so on";
    let done = upload(&f, "a.mp4", video).await;
    assert_eq!(done.failure, Some(VideoFailure::Unavailable));
    let again = declare(&f, PHONE, "a.mp4", video.len()).await;
    assert_eq!(again.status, 200);
    assert_eq!(status(&again).state, VideoState::Processing);
    assert_eq!(settled(&f).await.failure, Some(VideoFailure::Unavailable));
}

#[tokio::test]
async fn an_agent_is_handed_frames_a_transcript_and_a_clean_copy() {
    if !has_ffmpeg() {
        return;
    }
    let tmp = tempfile::tempdir().expect("tmp");
    for name in ["my kitchen.mp4", "hall.mkv"] {
        let video = filmed(tmp.path(), name, true);
        assert!(contains(&video, PLACE), "the phone says where");
        let whisper = Hears::new(false);
        let dir = tmp
            .path()
            .join(name.replace(' ', "_"))
            .with_extension("videos");
        let (hears, held) = (Arc::clone(&whisper), dir.clone());
        let f = videos(move |settings| {
            settings.videos.transcriber = hears;
            settings.videos.dir = held;
        })
        .await;
        let safe = name.replace(' ', "_");
        let done = upload(&f, &safe, &video).await;
        let Some(VideoSummary {
            duration_ms,
            frames,
            transcript,
        }) = done.summary
        else {
            panic!("{done:?}");
        };
        assert!((5_900..=6_200).contains(&duration_ms), "{duration_ms}");
        assert_eq!(frames, 3, "one for every two seconds");
        assert_eq!(
            transcript.as_deref(),
            Some("This wall is four metres. The light goes here.")
        );
        assert_eq!(whisper.clips.lock().expect("lock").len(), 1);

        let (code, result) = f.prompt(PHONE, KEY1, "Model it", &[CLIP], "app").await;
        assert_eq!(code, 200, "{result:?}");
        let prompt = f.prompts().remove(0);
        let (line, words) = prompt.split_once("\n\n").expect("a line, then the words");
        assert_eq!(words, "Model it");
        let page = Path::new(line.strip_prefix("Attached video: @").expect("a mention"));
        let folder = page.parent().expect("a folder");
        let stem = safe.rsplit_once('.').expect("extension").0;
        assert!(folder.ends_with(Path::new(CLIP).join(stem)), "{line}");

        let text = std::fs::read_to_string(page).expect("the page");
        assert!(text.contains("\"This wall is four metres.\""), "{text}");
        let stills: Vec<_> = std::fs::read_dir(folder.join("frames"))
            .expect("frames")
            .map(|entry| entry.expect("entry").path())
            .collect();
        assert_eq!(stills.len(), 3);
        for still in stills {
            let file = still.file_name().and_then(|n| n.to_str()).expect("name");
            assert!(text.contains(&format!("`frames/{file}`")), "{text}");
            assert_eq!(mode(&still), 0o600);
            let still = image::open(&still).expect("a JPEG");
            assert_eq!((still.width(), still.height()), (640, 360));
        }
        let copy = std::fs::read_dir(folder)
            .expect("folder")
            .map(|entry| entry.expect("entry").path())
            .find(|path| path.file_stem().is_some_and(|stem| stem == "video"))
            .expect("the video");
        assert_eq!(
            (mode(&copy), mode(page), mode(folder)),
            (0o600, 0o600, 0o700)
        );
        assert!(!contains(&std::fs::read(copy).expect("copy"), PLACE));
        // Only the folder and the record are left.
        let home = folder.parent().expect("home");
        assert_eq!(std::fs::read_dir(home).expect("home").count(), 2);
        assert!(f.audit_lines().iter().any(|line| {
            line["attachments"][0]["mediaType"] == "video" && line["attachments"][0]["id"] == CLIP
        }));

        // Sent, it outlives its removal from another message.
        assert_eq!(delete(&f, PHONE).await.status, 204);
        assert!(page.is_file());
        let (code, _) = f.prompt(PHONE, KEY2, "And again", &[CLIP], "app").await;
        assert_eq!(code, 200);
    }
}

#[tokio::test]
async fn a_video_is_worth_having_without_its_speech() {
    if !has_ffmpeg() {
        return;
    }
    let tmp = tempfile::tempdir().expect("tmp");
    let whisper = Hears::new(true);
    let hears = Arc::clone(&whisper);
    let f = videos(move |settings| settings.videos.transcriber = hears).await;
    let summary = upload(&f, "a.mp4", &filmed(tmp.path(), "a.mp4", true))
        .await
        .summary
        .expect("ready");
    assert_eq!((summary.frames, summary.transcript), (3, None));

    // One with no sound never bothers whisper.
    let whisper = Hears::new(true);
    let hears = Arc::clone(&whisper);
    let f = videos(move |settings| settings.videos.transcriber = hears).await;
    let summary = upload(&f, "b.mp4", &filmed(tmp.path(), "b.mp4", false))
        .await
        .summary
        .expect("ready");
    assert_eq!(summary.transcript.as_deref(), Some(""));
    assert!(whisper.clips.lock().expect("lock").is_empty());
}
