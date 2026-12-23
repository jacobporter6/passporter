//! The extras module's upload of a video: declared (`POST /v1/videos`),
//! sent in chunks sliced off the file as they are needed (a video does not
//! fit in memory), then polled until the bridge has taken it apart.
//!
//! The bridge's answer to every request is where the video is, and the
//! next request follows from it ([`next`]), so a dropped connection, a lost
//! answer, a locked phone or a restart of either side only means asking
//! again. It gives up after waiting [`STALLED_MS`] in vain.

use protocol::{AttachmentId, FileName, NewVideo, VideoFailure, VideoState, VideoStatus};
use wasm_bindgen::JsValue;
use web_sys::File;

use super::claims;
use super::state::{Outcome, Phase, failure_text};
use crate::api::{HttpResponse, RawRequest, TokenSource, fetch_raw};
use crate::extras::mount::{self, HostToken};
use crate::pair::scanner::sleep;
use crate::voice::wake;

/// Bytes sent at a time: the most the bridge takes.
const CHUNK: u64 = 4 * 1024 * 1024;
/// How long a chunk may take: the bridge's own limit, and a little.
const CHUNK_TIMEOUT_MS: u32 = 130_000;
/// How long any other request may take.
const TIMEOUT_MS: u32 = 20_000;
/// How often to ask whether the bridge is done with it.
const POLL_MS: i32 = 2_000;
/// Waits after requests that got nowhere, the last one repeated.
const RETRY_MS: [i32; 5] = [1_000, 2_000, 4_000, 8_000, 15_000];
/// How long to wait in all, between requests that get nowhere, before
/// giving up. Not by the clock: a locked phone's time does not count.
const STALLED_MS: i32 = 10 * 60 * 1000;

/// What to do about a video.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Step {
    /// Send the chunk from byte `from` up to `to`.
    Send { from: u64, to: u64 },
    /// Ask again in a while.
    Wait,
    /// A prompt may carry it.
    Done { said: Option<String> },
    /// It could not be used; whether trying again may help.
    Fail { why: &'static str, again: bool },
}

/// What follows from `status`.
fn next(status: &VideoStatus) -> Step {
    match status.state {
        VideoState::Uploading if status.offset < status.total_bytes => Step::Send {
            from: status.offset,
            to: status.total_bytes.min(status.offset + CHUNK),
        },
        VideoState::Uploading | VideoState::Processing => Step::Wait,
        VideoState::Ready => Step::Done {
            said: status.summary.as_ref().and_then(|s| s.transcript.clone()),
        },
        VideoState::Failed => {
            let (why, again) = match status.failure {
                Some(VideoFailure::Unsupported) => {
                    ("That isn't a video the bridge can read.", false)
                }
                Some(VideoFailure::TooLong) => ("That video is too long: an hour at most.", false),
                Some(VideoFailure::Unavailable) => (
                    "The bridge can't read videos: ffmpeg isn't installed there.",
                    true,
                ),
                _ => (
                    "The bridge couldn't read the video. Attach it again to retry.",
                    true,
                ),
            };
            Step::Fail { why, again }
        }
        VideoState::Unknown => Step::Fail {
            why: "This app is older than the bridge. Reload it.",
            again: true,
        },
    }
}

/// How the preview shows `status`.
fn phase(status: &VideoStatus) -> Phase {
    if status.state != VideoState::Uploading {
        return Phase::Reading;
    }
    let percent = status.offset.saturating_mul(100) / status.total_bytes.max(1);
    Phase::Sending(u8::try_from(percent).unwrap_or(100))
}

/// What an answer with HTTP `status` that isn't a video's status means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refusal {
    /// Worth asking again.
    Transient,
    /// The bridge no longer has it: declare it again.
    Gone,
    /// What to tell the user.
    Final(&'static str),
}

const fn refusal(status: u16) -> Refusal {
    match status {
        404 => Refusal::Gone,
        // The session renews by itself; the rest passes.
        401 | 408 | 429 | 500 | 502..=504 => Refusal::Transient,
        409 => Refusal::Final("The bridge has another video by that id. Attach it again."),
        413 => Refusal::Final("That video is too large for the bridge."),
        507 => Refusal::Final("The bridge has no room for more videos right now."),
        other => Refusal::Final(failure_text(Some(other), false)),
    }
}

/// Keeps the screen on until dropped: a phone that locks stops the upload.
struct Awake;

impl Awake {
    fn new() -> Self {
        wake::keep_on(true);
        Self
    }
}

impl Drop for Awake {
    fn drop(&mut self) {
        wake::keep_on(false);
    }
}

/// Uploads `file` as video `id` and waits until the bridge is done with
/// it, telling `show` how far it is. Stops, whatever it answers, once `show`
/// says nobody wants it any more.
///
/// # Errors
///
/// What to tell the user: it could not be uploaded or used.
pub async fn upload(id: &AttachmentId, file: &File, show: impl Fn(Phase) -> bool) -> Outcome {
    // Whole bytes, far below 2^53.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let bytes = file.size() as u64;
    let name = FileName::from_upload(&file.name()).map_err(|e| e.to_string())?;
    let new =
        NewVideo::new(id.clone(), name, bytes).map_err(|_| "That video is empty.".to_owned())?;
    let declaration = serde_json::to_string(&new).map_err(|e| e.to_string())?;
    let one = format!("/v1/videos/{id}");
    let mut awake = Some(Awake::new());
    // The last answer; `None` to declare it (again).
    let mut known: Option<VideoStatus> = None;
    let mut waited = 0;
    let mut retries = 0;
    loop {
        let step = known.as_ref().map(next);
        let answer = match step {
            None => {
                let body = JsValue::from_str(&declaration);
                let headers = [("Content-Type", "application/json")];
                request("POST", "/v1/videos", &headers, Some(&body), TIMEOUT_MS).await
            }
            Some(Step::Send { from, to }) => send(&one, file, from, to).await,
            Some(Step::Wait) => {
                // The rest is the bridge's work.
                drop(awake.take());
                sleep(POLL_MS).await;
                request("GET", &one, &[], None, TIMEOUT_MS).await
            }
            Some(Step::Done { said }) => {
                if said.is_none() {
                    mount::toast("That video's speech couldn't be transcribed. Type what to do.");
                }
                return Ok(said);
            }
            Some(Step::Fail { why, again }) => {
                if !again {
                    // It would only take up room there.
                    claims::forget(id);
                    discard(id).await;
                }
                return Err(why.to_owned());
            }
        };
        let status = answer
            .as_ref()
            .and_then(|a| a.body.as_deref())
            .and_then(|body| serde_json::from_str::<VideoStatus>(body).ok());
        let mut got_nowhere = true;
        if let Some(status) = status {
            let before = known.as_ref().map(|k| (k.state, k.offset));
            // Waiting for the bridge is not a stall: it answers.
            got_nowhere = before == Some((status.state, status.offset))
                && status.state == VideoState::Uploading;
            if !show(phase(&status)) {
                return Ok(None);
            }
            known = Some(status);
        } else if let Some(answer) = answer {
            match refusal(answer.status) {
                Refusal::Transient => {}
                Refusal::Gone => known = None,
                Refusal::Final(why) => {
                    // Picked again, it starts over under another id: this
                    // one may be a phone's that was since paired anew.
                    claims::forget(id);
                    return Err(why.to_owned());
                }
            }
        }
        if !got_nowhere {
            waited = 0;
            retries = 0;
            continue;
        }
        if waited > STALLED_MS {
            return Err(
                "The upload stopped: no connection to the bridge. Attach it again to carry on."
                    .to_owned(),
            );
        }
        sleep(RETRY_MS[retries]).await;
        waited += RETRY_MS[retries];
        retries = (retries + 1).min(RETRY_MS.len() - 1);
        if !show(known.as_ref().map_or(Phase::Uploading, phase)) {
            return Ok(None);
        }
    }
}

/// Sends bytes `from` up to `to` of `file` to `path`.
async fn send(path: &str, file: &File, from: u64, to: u64) -> Option<HttpResponse> {
    // Far below 2^53, so exact.
    #[allow(clippy::cast_precision_loss)]
    let chunk = file.slice_with_f64_and_f64(from as f64, to as f64).ok()?;
    let offset = from.to_string();
    let headers = [
        ("Content-Type", "application/octet-stream"),
        ("Upload-Offset", offset.as_str()),
    ];
    request("PATCH", path, &headers, Some(&chunk), CHUNK_TIMEOUT_MS).await
}

/// The bridge has no more use for video `id`: it was taken off its message.
/// One attempt; the bridge forgets it in time anyway.
pub async fn discard(id: &AttachmentId) {
    request("DELETE", &format!("/v1/videos/{id}"), &[], None, TIMEOUT_MS).await;
}

/// One request with the session's token; `None` when no answer came.
async fn request(
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&JsValue>,
    timeout_ms: u32,
) -> Option<HttpResponse> {
    let token = HostToken.current();
    let answer = fetch_raw(RawRequest {
        method,
        path,
        headers,
        auth: token.as_ref(),
        body,
        timeout_ms: Some(timeout_ms),
    })
    .await
    .ok()?;
    if let (401, Some(token)) = (answer.status, &token) {
        HostToken.unauthorized(token);
    }
    Some(answer)
}

#[cfg(test)]
mod tests {
    use protocol::VideoSummary;

    use super::*;

    fn at(state: VideoState, offset: u64) -> VideoStatus {
        VideoStatus {
            video_id: AttachmentId::new("00000000-0000-4000-8000-0000000000a1").unwrap(),
            offset,
            total_bytes: CHUNK + 10,
            state,
            failure: None,
            summary: None,
        }
    }

    #[test]
    fn the_next_chunk_starts_where_the_bridge_says() {
        let send = |from, to| Step::Send { from, to };
        assert_eq!(next(&at(VideoState::Uploading, 0)), send(0, CHUNK));
        assert_eq!(next(&at(VideoState::Uploading, 7)), send(7, CHUNK + 7));
        assert_eq!(
            next(&at(VideoState::Uploading, CHUNK)),
            send(CHUNK, CHUNK + 10)
        );
        assert_eq!(next(&at(VideoState::Processing, CHUNK + 10)), Step::Wait);
    }

    #[test]
    fn a_finished_video_says_what_was_said_or_why_not() {
        let mut ready = at(VideoState::Ready, CHUNK + 10);
        ready.summary = Some(VideoSummary {
            duration_ms: 1,
            frames: 1,
            transcript: Some("Hello.".into()),
        });
        let said = Some("Hello.".to_owned());
        assert_eq!(next(&ready), Step::Done { said });
        for (failure, retry) in [
            (None, true),
            (Some(VideoFailure::Unsupported), false),
            (Some(VideoFailure::TooLong), false),
            (Some(VideoFailure::Unavailable), true),
            (Some(VideoFailure::Processing), true),
        ] {
            let mut failed = at(VideoState::Failed, 0);
            failed.failure = failure;
            let Step::Fail { why, again } = next(&failed) else {
                panic!("{failure:?} is a failure");
            };
            assert!(why.ends_with('.'));
            assert_eq!(again, retry, "{failure:?}");
        }
        assert!(matches!(
            next(&at(VideoState::Unknown, 0)),
            Step::Fail { .. }
        ));
    }

    #[test]
    fn the_preview_counts_up_then_reads() {
        assert_eq!(phase(&at(VideoState::Uploading, 0)), Phase::Sending(0));
        assert_eq!(phase(&at(VideoState::Uploading, CHUNK)), Phase::Sending(99));
        assert_eq!(phase(&at(VideoState::Processing, 0)), Phase::Reading);
    }

    #[test]
    fn only_what_may_pass_is_asked_again() {
        for status in [401, 429, 500, 502, 503] {
            assert_eq!(refusal(status), Refusal::Transient);
        }
        assert_eq!(refusal(404), Refusal::Gone);
        for status in [400, 403, 409, 413, 507] {
            assert!(matches!(refusal(status), Refusal::Final(why) if why.ends_with('.')));
        }
    }
}
