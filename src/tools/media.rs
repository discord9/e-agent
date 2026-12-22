//! `read_video` and `read_audio`: media inspection behind [`crate::media`],
//! returning structured attachments.
//!
//! Boundaries kept on purpose:
//! - `read_video` only produces image attachments (`requires_vision`); it
//!   NEVER analyzes audio — the result only states whether an audio track
//!   exists and points at `read_audio`.
//! - `read_audio` only produces one `audio/wav` attachment (`requires_audio`);
//!   it never attaches frames.
//! - The source is EITHER a workspace `path` (capability read through
//!   [`Workspace::read_media`], bounded to 64 MiB) OR a 1-based `video`
//!   reference into the fixed video slice of THIS request. No arbitrary hash
//!   argument exists; an unknown argument is rejected outright.
//! - Outputs are bounded: at most 4 frames per `read_video` call (default 3),
//!   at most 120 seconds per `read_audio` call (default 120), one audio
//!   attachment per call, and every stored frame/audio is size-checked and
//!   content-addressed in the existing image/audio stores.
//! - Errors are reported as-is (probe/frame/extraction errors are never
//!   swallowed), and every audio range statement names the actual segment and
//!   what was not covered.

use super::*;

use super::images;

use std::path::{Path, PathBuf};

use async_trait::async_trait;

use crate::agent::{AudioPart, ImagePart};
use crate::media::Info;
use crate::video::{self, VideoPart};

/// Max frames one `read_video` call attaches.
const MAX_FRAMES: usize = 4;
/// Default number of evenly sampled frames when `timestamps` is omitted.
const DEFAULT_FRAMES: usize = 3;
/// Longest audio segment one `read_audio` call extracts (also the default).
const MAX_AUDIO_SEGMENT_SECS: f64 = 120.0;
/// Tolerance for comparing a decoded WAV's measured duration with the
/// container duration (sample rounding, never a coverage claim).
const COVERAGE_EPSILON_SECS: f64 = 0.01;

/// Media decoding exists only on Linux (bwrap + ffmpeg + ffprobe). Non-Linux
/// fails clearly BEFORE any source or cache entry is read.
fn require_linux(tool: &str) -> Result<(), String> {
    if cfg!(target_os = "linux") {
        Ok(())
    } else {
        Err(format!(
            "{tool} is unavailable: media decoding is only supported on Linux with bwrap, ffmpeg, and ffprobe"
        ))
    }
}

/// Friendly `read_file` guidance for paths with an explicit video/audio
/// extension: these are binary containers that must go through `read_video`
/// or `read_audio` instead of being lossily decoded as text.
pub(super) fn read_file_guidance(path: &str) -> Option<String> {
    if video::video_mime_from_extension(path).is_some() {
        return Some(format!(
            "`{path}` looks like a video file; use `read_video` to inspect its frames (and `read_audio` for its audio track) instead of reading raw bytes"
        ));
    }
    let extension = std::path::Path::new(path)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase);
    match extension.as_deref() {
        Some("wav" | "mp3" | "m4a" | "ogg" | "oga" | "opus") => Some(format!(
            "`{path}` looks like an audio file; use `read_audio` to extract a WAV segment instead of reading raw bytes"
        )),
        _ => None,
    }
}

/// One media source: a workspace path or a 1-based reference into the video
/// slice of the request that produced this call.
enum Source<'a> {
    Path(&'a str),
    Video(usize),
}

/// Parse exactly one of `path` (string) or `video` (positive integer). An
/// arbitrary hash is not a source and is rejected by [`images::reject_unknown`]
/// before this runs.
fn parse_source(arguments: &Value) -> Result<Source<'_>, String> {
    let object = arguments
        .as_object()
        .ok_or("tool arguments must be a JSON object")?;
    let path = match object.get("path") {
        Some(value) => Some(value.as_str().ok_or("`path` must be a string")?),
        None => None,
    };
    let video = match object.get("video") {
        Some(value) => {
            let index = value.as_u64().ok_or(
                "`video` must be a positive integer: 1 is the first video reference of THIS request (numbered in message order, see the request's video attachment list)",
            )?;
            if index == 0 {
                return Err(
                    "`video` must be >= 1 (1 is the first video reference of THIS request)".into(),
                );
            }
            Some(usize::try_from(index).map_err(|_| "`video` is too large".to_owned())?)
        }
        None => None,
    };
    match (path, video) {
        (Some(path), None) => {
            if path.trim().is_empty() {
                return Err("`path` must not be empty".into());
            }
            Ok(Source::Path(path))
        }
        (None, Some(index)) => Ok(Source::Video(index)),
        (Some(_), Some(_)) => Err("give exactly one of `path` or `video`, not both".into()),
        (None, None) => Err(
            "missing source: pass exactly one of `path` (a workspace media file) or `video` (1-based reference into THIS request's video attachments)"
                .into(),
        ),
    }
}

/// The `index`-th video reference of the request: 1-based in message order,
/// the same numbering as the request-copy video attachment hint.
fn select_video(videos: &[VideoPart], index: usize) -> Result<&VideoPart, String> {
    if videos.is_empty() {
        return Err(
            "this request carries no video references: attach a video in THIS turn or pass a `path` instead; numbering covers only the video attachments of the current request"
                .into(),
        );
    }
    videos.get(index - 1).ok_or_else(|| {
        format!(
            "`video` {index} is out of range: this request carries {} video reference(s), numbered 1..={} in message order",
            videos.len(),
            videos.len()
        )
    })
}

/// Load a `video:N` reference's bytes from the video cache: the MIME
/// whitelist, the 64-char lowercase hash, the bounded regular-file read
/// (symlinks refused), and the hash re-verification all happen in
/// [`video::load_video_bytes`].
fn load_video_part(
    store: Option<&std::path::Path>,
    part: &VideoPart,
    index: usize,
) -> Result<Vec<u8>, String> {
    if !video::is_supported_mime(&part.mime) {
        return Err(format!(
            "video #{index} has unsupported MIME `{}`: expected one of {:?}",
            part.mime,
            video::VIDEO_MIMES
        ));
    }
    video::load_video_bytes(store, &part.hash)
        .map_err(|error| format!("video #{index} cannot be read: {error}"))
}

/// Load the source bytes for either tool: a capability workspace read, or the
/// validated content-addressed cache entry behind a `video` reference.
fn load_source(
    workspace: &Workspace,
    video_store: Option<&Path>,
    source: &Source<'_>,
    videos: &[VideoPart],
) -> Result<(String, Vec<u8>), String> {
    match source {
        Source::Path(path) => {
            let bytes = workspace.read_media(path)?;
            Ok(((*path).to_owned(), bytes))
        }
        Source::Video(index) => {
            let part = select_video(videos, *index)?;
            let bytes = load_video_part(video_store, part, *index)?;
            Ok((format!("video #{index}"), bytes))
        }
    }
}

/// The single load → probe → duration-validation path both tools share.
async fn load_and_probe(
    workspace: &Workspace,
    video_store: Option<&Path>,
    source: &Source<'_>,
    videos: &[VideoPart],
) -> Result<(String, Vec<u8>, Info), String> {
    let (label, bytes) = load_source(workspace, video_store, source, videos)?;
    let info = crate::media::probe(&bytes)
        .await
        .map_err(|error| format!("cannot probe {label}: {error}"))?;
    if !info.duration_secs.is_finite() || info.duration_secs <= 0.0 {
        return Err(format!(
            "{label} reports an invalid duration ({}s)",
            info.duration_secs
        ));
    }
    Ok((label, bytes, info))
}

/// The optional finite non-negative number-of-seconds argument `name`.
fn optional_secs(arguments: &Value, name: &str) -> Result<Option<f64>, String> {
    match arguments
        .as_object()
        .ok_or("tool arguments must be a JSON object")?
        .get(name)
    {
        Some(value) => {
            let seconds = value
                .as_f64()
                .ok_or_else(|| format!("`{name}` must be a number of seconds"))?;
            if !seconds.is_finite() || seconds < 0.0 {
                return Err(format!(
                    "`{name}` must be a finite number of seconds >= 0 (got {seconds})"
                ));
            }
            Ok(Some(seconds))
        }
        None => Ok(None),
    }
}

/// Parse the optional `timestamps`: 1..=MAX_FRAMES finite non-negative
/// numbers of seconds.
fn parse_timestamps(arguments: &Value) -> Result<Option<Vec<f64>>, String> {
    let Some(value) = arguments
        .as_object()
        .ok_or("tool arguments must be a JSON object")?
        .get("timestamps")
    else {
        return Ok(None);
    };
    let entries = value
        .as_array()
        .ok_or("`timestamps` must be an array of seconds")?;
    if entries.is_empty() {
        return Err(format!(
            "`timestamps` must contain 1 to {MAX_FRAMES} timestamps (seconds)"
        ));
    }
    if entries.len() > MAX_FRAMES {
        return Err(format!(
            "`timestamps` has {} entries; at most {MAX_FRAMES} frames are extracted per call",
            entries.len()
        ));
    }
    let mut timestamps = Vec::with_capacity(entries.len());
    for entry in entries {
        let seconds = entry
            .as_f64()
            .ok_or("`timestamps` entries must be numbers of seconds")?;
        if !seconds.is_finite() || seconds < 0.0 {
            return Err(format!(
                "`timestamps` entry {seconds} must be a finite number of seconds >= 0"
            ));
        }
        timestamps.push(seconds);
    }
    Ok(Some(timestamps))
}

/// `read_video`: probe a video and attach sampled PNG frames. Vision-gated
/// (`requires_vision`); audio is never analyzed here.
pub(super) struct ReadVideo {
    workspace: Workspace,
    image_store: Option<PathBuf>,
    video_store: Option<PathBuf>,
}

impl ReadVideo {
    pub(super) fn new(workspace: Workspace) -> Self {
        Self {
            workspace,
            image_store: crate::agent::image_store_dir(),
            video_store: video::video_store_dir(),
        }
    }

    #[cfg(test)]
    pub(super) fn with_stores(
        workspace: Workspace,
        image_store: PathBuf,
        video_store: PathBuf,
    ) -> Self {
        Self {
            workspace,
            image_store: Some(image_store),
            video_store: Some(video_store),
        }
    }
}

#[async_trait]
impl Tool for ReadVideo {
    fn spec(&self) -> ToolSpec {
        spec(
            "read_video",
            "Inspect a video (MP4/MOV/WebM/MKV, up to 64 MiB) and attach sampled frames as PNG images so the model can see them. The video is EITHER a `path` (workspace-relative, an absolute path inside the workspace, or an authorized external absolute path) OR a `video` reference: 1-based, numbered in message order across THIS request's video attachments (see the request's video attachment list; the numbering is fixed for the whole tool batch and can change on the next turn or after compaction). No arbitrary hash is accepted. `metadata_only: true` reports the duration, dimensions, and whether an audio track exists without extracting or attaching any frame. Otherwise up to 4 `timestamps` (seconds, each satisfying 0 <= t < duration) pick the frames to extract; without `timestamps` a few frames are sampled evenly across the video. Each result line names the REQUESTED sampling time; the actual decoded frame timestamps (PTS) are not reported or claimed. Extracted frames are stored once in the global content-addressed image cache and attached to the result so the provider sees them on the next model call; the source video is never modified. Audio is NOT analyzed here: the result only states whether an audio track exists — use `read_audio` to extract it.",
            json!({
                "path": {"type": "string", "description": "workspace-relative or authorized external absolute path to a video file; XOR with `video`"},
                "video": {"type": "integer", "description": "1-based reference into THIS request's video attachments, numbered in message order from 1 (see the request's video attachment list); XOR with `path`; not stable across turns"},
                "metadata_only": {"type": "boolean", "description": "report metadata only (duration, dimensions, audio-track presence); no frames are extracted or attached"},
                "timestamps": {"type": "array", "items": {"type": "number"}, "description": "1 to 4 requested sampling times in seconds, each >= 0 and strictly less than the video duration; default: a few times sampled evenly across the video"}
            }),
            &[],
        )
    }

    fn requires_vision(&self) -> bool {
        true
    }

    async fn execute(&self, arguments: Value) -> Result<ToolOutput, String> {
        self.execute_with_media(arguments, &[], &[]).await
    }

    async fn execute_with_media(
        &self,
        arguments: Value,
        _images: &[ImagePart],
        videos: &[VideoPart],
    ) -> Result<ToolOutput, String> {
        require_linux("read_video")?;
        images::reject_unknown(
            &arguments,
            &["path", "video", "metadata_only", "timestamps"],
        )?;
        let source = parse_source(&arguments)?;
        let metadata_only = optional_bool(&arguments, "metadata_only")?;
        let requested = parse_timestamps(&arguments)?;
        if metadata_only && requested.is_some() {
            return Err(
                "`timestamps` cannot be combined with `metadata_only` (metadata_only extracts no frames)"
                    .into(),
            );
        }
        let (label, bytes, info) = load_and_probe(
            &self.workspace,
            self.video_store.as_deref(),
            &source,
            videos,
        )
        .await?;
        if info.width == 0 || info.height == 0 {
            return Err(format!(
                "{label} has no video stream (probe reported {}x{}); use `read_audio` for audio-only files",
                info.width, info.height
            ));
        }
        let audio_note = if info.has_audio {
            "yes (audio was NOT analyzed here; use `read_audio` to extract it)"
        } else {
            "none"
        };
        let facts = format!(
            "{}x{}, duration {:.3}s, audio track: {audio_note}",
            info.width, info.height, info.duration_secs
        );
        if metadata_only {
            return Ok(ToolOutput::text(format!(
                "[video read: {label}] {facts}; metadata_only: true, no frames extracted"
            )));
        }
        let duration = info.duration_secs;
        let timestamps = match requested {
            Some(timestamps) => {
                for &seconds in &timestamps {
                    // Must be strictly before the duration: sampling at or
                    // past the end has no valid input position.
                    if seconds >= duration {
                        return Err(format!(
                            "`timestamps` entry {seconds:.3}s must be less than the duration of {label} ({duration:.3}s): 0 <= t < duration"
                        ));
                    }
                }
                timestamps
            }
            None => (0..DEFAULT_FRAMES)
                .map(|step| duration * (2 * step + 1) as f64 / (2 * DEFAULT_FRAMES) as f64)
                .collect(),
        };
        let store = self
            .image_store
            .as_deref()
            .ok_or("no image store: XDG_STATE_HOME or HOME is not set")?;
        let mut images = Vec::new();
        let mut lines = Vec::with_capacity(timestamps.len());
        let mut first_error = None;
        // Frame by frame: `media::frame` already validates and bounds the PNG
        // (signature, side length, 8 MiB cap), so each frame goes straight to
        // the image cache and is dropped before the next one is decoded —
        // only one decoded frame is ever held at a time.
        for &seconds in &timestamps {
            match crate::media::frame(&bytes, seconds).await {
                Ok(png) => {
                    let hash = crate::agent::store_image_bytes(store, &png)?;
                    let image = ImagePart {
                        hash,
                        mime: "image/png".into(),
                    };
                    lines.push(format!(
                        "- requested t={seconds:.3}s: attached image {} (hash {}, image/png, {} bytes)",
                        images.len() + 1,
                        image.hash,
                        png.len()
                    ));
                    images.push(image);
                }
                Err(error) => {
                    first_error.get_or_insert_with(|| error.clone());
                    lines.push(format!(
                        "- requested t={seconds:.3}s: no frame attached: {error}"
                    ));
                }
            }
        }
        drop(bytes);
        if images.is_empty() {
            let error = first_error.unwrap_or_else(|| "no frame was requested".into());
            return Err(format!("no frame could be extracted from {label}: {error}"));
        }
        Ok(ToolOutput {
            content: format!("[video read: {label}] {facts}\n{}", lines.join("\n")),
            images,
            audios: Vec::new(),
            background_started: false,
        })
    }
}

/// `read_audio`: extract up to 120 seconds of audio as a 16 kHz mono 16-bit
/// PCM WAV attachment. Audio-gated (`requires_audio`); frames are never
/// attached here.
pub(super) struct ReadAudio {
    workspace: Workspace,
    audio_store: Option<PathBuf>,
    video_store: Option<PathBuf>,
}

impl ReadAudio {
    pub(super) fn new(workspace: Workspace) -> Self {
        Self {
            workspace,
            audio_store: crate::agent::audio_store_dir(),
            video_store: video::video_store_dir(),
        }
    }

    #[cfg(test)]
    pub(super) fn with_stores(
        workspace: Workspace,
        audio_store: PathBuf,
        video_store: PathBuf,
    ) -> Self {
        Self {
            workspace,
            audio_store: Some(audio_store),
            video_store: Some(video_store),
        }
    }
}

#[async_trait]
impl Tool for ReadAudio {
    fn spec(&self) -> ToolSpec {
        spec(
            "read_audio",
            "Extract audio as a WAV attachment (16 kHz mono 16-bit PCM) from an audio file or a video's audio track, up to 120 seconds per call. The source is EITHER a `path` (a workspace audio or video file, capability-checked and up to 64 MiB) OR a `video` reference: 1-based, numbered in message order across THIS request's video attachments (see the request's video attachment list; fixed for the whole tool batch, not stable across turns). No arbitrary hash is accepted. `metadata_only: true` reports the duration and audio-track presence without decoding or attaching anything. Otherwise `start_secs` (default 0) picks the segment start and `duration_secs` (default and maximum 120) the segment length; the result states the REQUESTED range against the container duration AND the ACTUAL decoded WAV duration (an audio track shorter than the container is reported as such), plus which parts were not covered. The produced WAV is validated and stored once in the global content-addressed audio cache; the source file is never modified. Video frames are NOT analyzed here — use `read_video` for that.",
            json!({
                "path": {"type": "string", "description": "workspace-relative or authorized external absolute path to an audio file or a video file; XOR with `video`"},
                "video": {"type": "integer", "description": "1-based reference into THIS request's video attachments whose audio track is extracted, numbered in message order from 1 (see the request's video attachment list); XOR with `path`; not stable across turns"},
                "metadata_only": {"type": "boolean", "description": "report duration and audio-track presence only; no audio is decoded or attached"},
                "start_secs": {"type": "number", "description": "segment start in seconds (default 0); must be >= 0 and before the end of the source"},
                "duration_secs": {"type": "number", "description": "segment length in seconds (default 120, maximum 120); clamped to the remaining duration and reported"}
            }),
            &[],
        )
    }

    fn requires_audio(&self) -> bool {
        true
    }

    async fn execute(&self, arguments: Value) -> Result<ToolOutput, String> {
        self.execute_with_media(arguments, &[], &[]).await
    }

    async fn execute_with_media(
        &self,
        arguments: Value,
        _images: &[ImagePart],
        videos: &[VideoPart],
    ) -> Result<ToolOutput, String> {
        require_linux("read_audio")?;
        images::reject_unknown(
            &arguments,
            &[
                "path",
                "video",
                "metadata_only",
                "start_secs",
                "duration_secs",
            ],
        )?;
        let source = parse_source(&arguments)?;
        let metadata_only = optional_bool(&arguments, "metadata_only")?;
        let start = optional_secs(&arguments, "start_secs")?.unwrap_or(0.0);
        let requested = match optional_secs(&arguments, "duration_secs")? {
            Some(duration) => {
                if duration <= 0.0 {
                    return Err(format!(
                        "`duration_secs` must be greater than 0 (got {duration})"
                    ));
                }
                if duration > MAX_AUDIO_SEGMENT_SECS {
                    return Err(format!(
                        "`duration_secs` {duration} exceeds the {MAX_AUDIO_SEGMENT_SECS:.0}-second limit per call; read a shorter segment and call again with a later `start_secs` for the rest"
                    ));
                }
                duration
            }
            None => MAX_AUDIO_SEGMENT_SECS,
        };
        let (label, bytes, info) = load_and_probe(
            &self.workspace,
            self.video_store.as_deref(),
            &source,
            videos,
        )
        .await?;
        let is_video = info.width > 0 && info.height > 0;
        if !info.has_audio {
            return Err(format!(
                "{label} has no audio track: nothing for read_audio to extract{}",
                if is_video {
                    " (it is a video without audio; use `read_video` for its frames)"
                } else {
                    ""
                }
            ));
        }
        let duration = info.duration_secs;
        let kind = if is_video {
            " (audio track of a video; frames are NOT analyzed here — use `read_video`)"
        } else {
            ""
        };
        if metadata_only {
            return Ok(ToolOutput::text(format!(
                "[audio read: {label}] duration {duration:.3}s, audio track: yes{kind}; metadata_only: true, no audio decoded or attached"
            )));
        }
        if start >= duration {
            return Err(format!(
                "`start_secs` {start:.3}s is at or past the end of {label} ({duration:.3}s)"
            ));
        }
        let remaining = duration - start;
        let span = requested.min(remaining);
        let end = start + span;
        let wav = crate::media::audio(&bytes, start, span)
            .await
            .map_err(|error| {
                format!("cannot extract audio {start:.3}s..{end:.3}s from {label}: {error}")
            })?;
        drop(bytes);
        // `media::audio` already bounds the clip (≤120 s of 16 kHz mono
        // 16-bit PCM) and validates its WAV; `inspect_audio` measures the
        // ACTUAL decoded WAV duration, so coverage is never inferred from the
        // requested range (a container may hold a shorter audio track).
        let wav_info = crate::agent::inspect_audio(&wav, "audio/wav")
            .map_err(|error| format!("extracted WAV from {label} failed validation: {error}"))?;
        let wav_secs = wav_info.duration_secs;
        let store = self
            .audio_store
            .as_deref()
            .ok_or("no audio store: XDG_STATE_HOME or HOME is not set")?;
        let hash = crate::agent::store_audio_bytes(store, &wav)?;
        let part = AudioPart {
            hash,
            mime: "audio/wav".into(),
            format: crate::agent::audio_wire_format("audio/wav").map(str::to_owned),
        };
        // Coverage is reported from facts only: the requested range, the
        // container duration, and the MEASURED decoded WAV duration. Nothing
        // is inferred about where inside the track the decoded audio sat (a
        // container may hold a shorter, delayed, or silent-tail track), and
        // full coverage is never claimed from the requested range.
        let shortfall = (span - wav_secs).max(0.0);
        let mut uncovered = Vec::new();
        if start > 0.0 {
            uncovered.push(format!("0.000s..{start:.3}s before the requested segment"));
        }
        if end + COVERAGE_EPSILON_SECS < duration {
            uncovered.push(format!(
                "{end:.3}s..{duration:.3}s after the requested segment"
            ));
        }
        if shortfall > COVERAGE_EPSILON_SECS {
            uncovered.push(format!(
                "the decoded WAV is {wav_secs:.3}s, {shortfall:.3}s shorter than the requested {span:.3}s"
            ));
        }
        let uncovered = if uncovered.is_empty() {
            format!("none reported (requested {start:.3}s..{end:.3}s; decoded WAV {wav_secs:.3}s)")
        } else {
            uncovered.join("; ")
        };
        let clamped = if span < requested {
            format!(
                "; requested {requested:.3}s, clamped to the {remaining:.3}s remaining in the source"
            )
        } else {
            String::new()
        };
        Ok(ToolOutput {
            content: format!(
                "[audio read: {label}] requested {start:.3}s..{end:.3}s of container duration {duration:.3}s, decoded WAV {wav_secs:.3}s, audio track: yes{kind}; uncovered: {uncovered}{clamped}; attached audio 1 (hash {}, audio/wav, {} bytes)",
                part.hash,
                wav.len()
            ),
            images: Vec::new(),
            audios: vec![part],
            background_started: false,
        })
    }
}

#[cfg(test)]
#[path = "media/tests.rs"]
mod tests;
