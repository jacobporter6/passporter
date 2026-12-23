//! Taking a video apart with `ffmpeg`, which reads bytes a phone sent and
//! so is given as little as possible:
//!
//! - the container is sniffed ([`Container::of`]) and forced (`-f`), never
//!   guessed: a playlist dressed up as a video would otherwise have
//!   `ffmpeg` open other files on this machine;
//! - only the `file` protocol, no stdin, a bare environment, and a time
//!   limit on every run, killed when it is over;
//! - lengths are cut to what was probed and allowed, whatever the
//!   container claims.
//!
//! The copy kept for the agent ([`Tools::clean`]) has only the picture and
//! the sound, as recorded: where and with what it was filmed is left out.

use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::Deserialize;
use tokio::process::Command;

/// Samples per second of the audio whisper takes.
pub(super) const SAMPLE_RATE: u32 = 16_000;
/// Longest edge of a frame, in pixels: what a model looks at.
const FRAME_EDGE: u32 = 1600;
/// Widest or tallest picture decoded, in pixels (8K).
const MAX_EDGE: u32 = 8192;
/// Most of `ffmpeg`'s complaint that is logged, in characters.
const MAX_COMPLAINT_CHARS: usize = 300;

/// Why a run failed.
#[derive(Debug, thiserror::Error)]
pub(super) enum ToolError {
    /// It is not installed (or not on the bridge's `PATH`).
    #[error("{0} is not installed")]
    Missing(String),
    #[error("running {tool}: {source}")]
    Io { tool: String, source: io::Error },
    #[error("{tool} took longer than {limit:?}")]
    Timeout { tool: String, limit: Duration },
    #[error("{tool} failed: {complaint}")]
    Failed { tool: String, complaint: String },
}

/// The containers phones record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Container {
    /// MP4, MOV and 3GP.
    Mov,
    /// `WebM` and MKV.
    Matroska,
}

impl Container {
    /// The container of a file starting with `head`, whatever it is named.
    pub(super) fn of(head: &[u8]) -> Option<Self> {
        if head.get(4..8) == Some(b"ftyp") {
            Some(Self::Mov)
        } else if head.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
            Some(Self::Matroska)
        } else {
            None
        }
    }

    /// Its `ffmpeg` demuxer.
    const fn demuxer(self) -> &'static str {
        match self {
            Self::Mov => "mov",
            Self::Matroska => "matroska",
        }
    }

    /// The names a clean copy may have, the preferred first: MP4 holds
    /// less than MOV does (not the sound of many a 3GP).
    pub(super) const fn copies(self) -> &'static [&'static str] {
        match self {
            Self::Mov => &["video.mp4", "video.mov"],
            Self::Matroska => &["video.mkv"],
        }
    }
}

/// What a video holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Probed {
    /// `None` if it does not say, as one written while it was streamed.
    pub(super) duration: Option<Duration>,
    pub(super) has_audio: bool,
}

/// The two programs.
#[derive(Debug, Clone)]
pub(super) struct Tools {
    pub(super) ffmpeg: PathBuf,
    pub(super) ffprobe: PathBuf,
    /// Limit on each run.
    pub(super) timeout: Duration,
}

#[derive(Debug, Deserialize)]
struct Probe {
    #[serde(default)]
    streams: Vec<Stream>,
    format: Option<Format>,
}

#[derive(Debug, Deserialize)]
struct Stream {
    codec_type: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct Format {
    duration: Option<String>,
}

/// What `ffprobe`'s JSON says, if it is a video of a sane size.
fn parse_probe(json: &[u8]) -> Option<Probed> {
    let probe: Probe = serde_json::from_slice(json).ok()?;
    let of = |kind: &str| {
        probe
            .streams
            .iter()
            .find(|s| s.codec_type.as_deref() == Some(kind))
    };
    let picture = of("video")?;
    let sane = |edge: Option<u32>| edge.is_some_and(|edge| (1..=MAX_EDGE).contains(&edge));
    if !sane(picture.width) || !sane(picture.height) {
        return None;
    }
    let said = probe.format.as_ref().and_then(|f| f.duration.as_ref());
    let duration = said
        .and_then(|seconds| Duration::try_from_secs_f64(seconds.parse().ok()?).ok())
        .filter(|duration| !duration.is_zero());
    Some(Probed {
        duration,
        has_audio: of("audio").is_some(),
    })
}

/// `path` as an `ffmpeg` input or output: `file:` so nothing in it is
/// taken for a protocol or an option.
fn file_url(path: &Path) -> std::ffi::OsString {
    let mut url = std::ffi::OsString::from("file:");
    url.push(path);
    url
}

impl Tools {
    async fn run(&self, tool: &Path, command: &mut Command) -> Result<Vec<u8>, ToolError> {
        let name = || tool.display().to_string();
        let running = command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .output();
        let output = tokio::time::timeout(self.timeout, running)
            .await
            .map_err(|_| ToolError::Timeout {
                tool: name(),
                limit: self.timeout,
            })?
            .map_err(|source| match source.kind() {
                io::ErrorKind::NotFound => ToolError::Missing(name()),
                _ => ToolError::Io {
                    tool: name(),
                    source,
                },
            })?;
        if output.status.success() {
            return Ok(output.stdout);
        }
        let complaint = String::from_utf8_lossy(&output.stderr);
        Err(ToolError::Failed {
            tool: name(),
            complaint: crate::audio::clean_text(&complaint)
                .chars()
                .take(MAX_COMPLAINT_CHARS)
                .collect(),
        })
    }

    /// An `ffmpeg` command reading at most `limit` of `input`.
    fn reading(&self, input: &Path, container: Container, limit: Duration) -> Command {
        let mut command = Command::new(&self.ffmpeg);
        command
            .args(["-nostdin", "-v", "fatal", "-y"])
            .args(["-protocol_whitelist", "file"])
            .args(["-f", container.demuxer()])
            .args(["-t", &format!("{:.3}", limit.as_secs_f64())])
            .arg("-i")
            .arg(file_url(input));
        command
    }

    /// What `input` holds; `None` if it is not a video that can be used.
    pub(super) async fn probe(
        &self,
        input: &Path,
        container: Container,
    ) -> Result<Option<Probed>, ToolError> {
        let mut command = Command::new(&self.ffprobe);
        command
            .args(["-v", "fatal", "-protocol_whitelist", "file"])
            .args(["-f", container.demuxer()])
            .args([
                "-show_entries",
                "format=duration:stream=codec_type,width,height",
            ])
            .args(["-of", "json"])
            .arg(file_url(input));
        match self.run(&self.ffprobe, &mut command).await {
            Ok(json) => Ok(parse_probe(&json)),
            Err(ToolError::Failed { complaint, .. }) => {
                tracing::info!(%complaint, "ffprobe cannot read an upload");
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    /// Copies the picture and sound of `input` to `output` as they are,
    /// without any metadata (place, device, chapters, timed tracks).
    pub(super) async fn clean(
        &self,
        input: &Path,
        container: Container,
        limit: Duration,
        output: &Path,
    ) -> Result<(), ToolError> {
        let mut command = self.reading(input, container, limit);
        command
            .args(["-map", "0:v:0", "-map", "0:a:0?", "-c", "copy"])
            .args(["-map_metadata", "-1", "-map_metadata:s", "-1"])
            .args(["-map_chapters", "-1"]);
        if container == Container::Mov {
            command.args(["-movflags", "+faststart"]);
        }
        command.arg(file_url(output));
        self.run(&self.ffmpeg, &mut command).await.map(drop)
    }

    /// Writes `per_window` JPEGs for every `window` seconds of `input` to
    /// `dir`, numbered in order from `000001.jpg`.
    pub(super) async fn frames(
        &self,
        input: &Path,
        container: Container,
        limit: Duration,
        (per_window, window): (u32, u32),
        dir: &Path,
    ) -> Result<(), ToolError> {
        let mut command = self.reading(input, container, limit);
        command
            .arg("-an")
            .arg("-vf")
            .arg(format!(
                "fps={per_window}/{window}:round=near,\
                 scale=w='min({FRAME_EDGE},iw)':h='min({FRAME_EDGE},ih)'\
                 :force_original_aspect_ratio=decrease:force_divisible_by=2"
            ))
            .args(["-map_metadata", "-1", "-q:v", "3"])
            .arg(file_url(&dir.join("%06d.jpg")));
        self.run(&self.ffmpeg, &mut command).await.map(drop)
    }

    /// Writes the sound of `input` to `output`: raw 16-bit mono samples at
    /// [`SAMPLE_RATE`].
    pub(super) async fn sound(
        &self,
        input: &Path,
        container: Container,
        limit: Duration,
        output: &Path,
    ) -> Result<(), ToolError> {
        let mut command = self.reading(input, container, limit);
        command
            .args(["-vn", "-ac", "1", "-ar", &SAMPLE_RATE.to_string()])
            .args(["-f", "s16le"])
            .arg(file_url(output));
        self.run(&self.ffmpeg, &mut command).await.map(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn containers_are_told_by_their_bytes() {
        assert_eq!(
            Container::of(b"\0\0\0\x18ftypmp42...."),
            Some(Container::Mov)
        );
        assert_eq!(
            Container::of(&[0x1A, 0x45, 0xDF, 0xA3, 1]),
            Some(Container::Matroska)
        );
        for other in [
            b"#EXTM3U\n#EXTINF".as_slice(),
            b"ffconcat version",
            b"RIFF",
            b"",
        ] {
            assert_eq!(Container::of(other), None);
        }
    }

    #[test]
    fn a_probe_needs_a_picture_of_a_sane_size() {
        let probe = |streams: &str, duration: &str| {
            parse_probe(
                format!(r#"{{"streams":[{streams}],"format":{{"duration":"{duration}"}}}}"#)
                    .as_bytes(),
            )
        };
        let picture = r#"{"codec_type":"video","width":1920,"height":1080}"#;
        let sound = r#"{"codec_type":"audio"}"#;
        assert_eq!(
            probe(&format!("{sound},{picture}"), "2.500000"),
            Some(Probed {
                duration: Some(Duration::from_millis(2500)),
                has_audio: true
            })
        );
        assert!(!probe(picture, "1").unwrap().has_audio);
        assert_eq!(probe(sound, "2"), None);
        for length in ["0", "-1", "N/A", "inf"] {
            assert_eq!(probe(picture, length).unwrap().duration, None, "{length}");
        }
        let vast = r#"{"codec_type":"video","width":100000,"height":10}"#;
        assert_eq!(probe(vast, "2"), None);
        assert_eq!(parse_probe(b"{}"), None);
    }
}
