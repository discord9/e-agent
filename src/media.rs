//! On-demand, sandboxed media inspection and decoding for media bytes.
//!
//! Boundaries kept on purpose:
//! - Linux only. Every decoder invocation runs inside bubblewrap with a
//!   cleared environment, disabled network, isolated PID namespace, only the
//!   decoder binary plus its runtime libraries mounted read-only, and no
//!   workspace, home, or host `/tmp` mount.
//! - The decoder never sees the original path: bytes are copied into a sealed
//!   memfd and mounted as a read-only snapshot (`--ro-bind-data`) at a fixed
//!   path inside the sandbox.
//! - Source bytes are sniffed in Rust first: only MP4/MOV/M4A, WebM/MKV, WAV,
//!   MP3, and OGG containers are accepted; playlists, links, and attached
//!   images are rejected before any decoder starts.
//! - Outputs are bounded (PNG longest side <= 1280, 16 kHz mono PCM WAV of at
//!   most 120 seconds), validated again in Rust, and assembled into WAV here.
//! - This module is stateless: it knows nothing about video caching,
//!   transcription, or transport.

/// Largest accepted source media byte slice (64 MiB).
pub const MAX_SOURCE_BYTES: usize = 64 * 1024 * 1024;

/// Metadata returned by [`probe`].
///
/// `width == 0` and `height == 0` mean the input has no real video stream;
/// cover art (an attached picture, e.g. an MP3 APIC frame) never counts as
/// video.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Info {
    /// Container duration in seconds (always finite and non-negative).
    pub duration_secs: f64,
    /// Width of the first non-cover-art video stream, or `0` for no video.
    pub width: u32,
    /// Height of the first non-cover-art video stream, or `0` for no video.
    pub height: u32,
    /// Whether at least one audio stream is present.
    pub has_audio: bool,
}

/// Classify `bytes` as a video container for callers that only need the
/// container MIME (the video cache). Pure byte inspection and available on
/// every platform: audio M4A, images, playlists, audio formats, and
/// short/malformed inputs return `None`.
pub(crate) fn video_mime(bytes: &[u8]) -> Option<&'static str> {
    if let Some(kind) = iso_ftyp_kind(bytes) {
        return match kind {
            IsoFtypKind::Mp4 => Some("video/mp4"),
            IsoFtypKind::QuickTime => Some("video/quicktime"),
            IsoFtypKind::AudioM4a | IsoFtypKind::Rejected => None,
        };
    }
    ebml_video_mime(bytes).ok().flatten()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IsoFtypKind {
    Mp4,
    QuickTime,
    AudioM4a,
    Rejected,
}

/// Shared ISO BMFF `ftyp` parser for [`video_mime`] and the Linux decoder's
/// [`sniff`]. Keeps extended (`size == 1`, 64-bit largesize; `size == 0`)
/// headers and the capped compatible-brand scan, and treats short or
/// malformed boxes as non-media instead of panicking.
fn iso_ftyp_kind(bytes: &[u8]) -> Option<IsoFtypKind> {
    const VIDEO_BRANDS: &[&str] = &[
        "isom", "iso2", "iso3", "iso4", "iso5", "iso6", "iso7", "iso8", "mp41", "mp42", "mp71",
        "avc1", "m4v ", "M4V ", "MSNV", "3gp4", "3gp5", "3gp6", "3gp7", "3g2a", "dash", "mp4v",
        "f4v ", "kddi",
    ];
    const AUDIO_BRANDS: &[&str] = &["m4a ", "M4A "];
    const QUICKTIME_BRANDS: &[&str] = &["qt  "];
    const IMAGES: &[&str] = &[
        "heic", "heix", "hevc", "heim", "heis", "hevm", "hevs", "mif1", "msf1", "avif", "avis",
        "jp2 ", "jpx ", "jpm ", "mjp2", "miaf",
    ];
    if bytes.len() < 12 || &bytes[4..8] != b"ftyp" {
        return None;
    }
    let size = u32::from_be_bytes(bytes[0..4].try_into().unwrap()) as usize;
    let (brand_start, box_end) = match size {
        0 => (8usize, bytes.len()),
        1 => {
            if bytes.len() < 20 {
                return Some(IsoFtypKind::Rejected);
            }
            let large = u64::from_be_bytes(bytes[8..16].try_into().unwrap());
            let Ok(end) = usize::try_from(large) else {
                return Some(IsoFtypKind::Rejected);
            };
            (16usize, end)
        }
        other => (8usize, other),
    };
    if box_end > bytes.len() || box_end < brand_start + 8 {
        return Some(IsoFtypKind::Rejected);
    }
    // A sane ftyp box is tiny; cap the compatible-brand scan so a crafted
    // size cannot make this loop touch the whole input.
    if box_end - brand_start > 8 + 4 * 64 {
        return Some(IsoFtypKind::Rejected);
    }
    let brands = &bytes[brand_start..box_end];
    let matches = |chunk: &[u8], list: &[&str]| {
        std::str::from_utf8(chunk)
            .ok()
            .is_some_and(|brand| list.contains(&brand))
    };
    let major = &brands[0..4];
    if matches(major, IMAGES) {
        return Some(IsoFtypKind::Rejected);
    }
    if matches(major, AUDIO_BRANDS) {
        return Some(IsoFtypKind::AudioM4a);
    }
    if matches(major, QUICKTIME_BRANDS) {
        return Some(IsoFtypKind::QuickTime);
    }
    if matches(major, VIDEO_BRANDS) {
        return Some(IsoFtypKind::Mp4);
    }
    let mut saw_video = false;
    let mut saw_quicktime = false;
    let mut saw_audio = false;
    let (compatible, _) = brands[8..].as_chunks::<4>();
    for chunk in compatible {
        if matches(chunk, IMAGES) {
            return Some(IsoFtypKind::Rejected);
        }
        saw_video |= matches(chunk, VIDEO_BRANDS);
        saw_quicktime |= matches(chunk, QUICKTIME_BRANDS);
        saw_audio |= matches(chunk, AUDIO_BRANDS);
    }
    if saw_audio {
        Some(IsoFtypKind::AudioM4a)
    } else if saw_video {
        Some(IsoFtypKind::Mp4)
    } else if saw_quicktime {
        Some(IsoFtypKind::QuickTime)
    } else {
        Some(IsoFtypKind::Rejected)
    }
}

/// Shared EBML header parser: returns the video MIME for WebM/Matroska
/// documents, `None` for other/unknown EBML documents or non-EBML input, and
/// an error only for a truncated/malformed EBML header. Short inputs are
/// rejected before indexing.
fn ebml_video_mime(bytes: &[u8]) -> Result<Option<&'static str>, String> {
    if !bytes.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return Ok(None);
    }
    let mut position = 4usize;
    let size = ebml_vint(bytes, &mut position, false)?;
    let Ok(size) = usize::try_from(size) else {
        return Err("EBML header is too large".into());
    };
    let end = position
        .checked_add(size)
        .filter(|end| *end <= bytes.len() && *end <= 1024 * 1024)
        .ok_or("truncated or oversized EBML header")?;
    while position < end {
        let id = ebml_vint(bytes, &mut position, true)?;
        let size = ebml_vint(bytes, &mut position, false)?;
        let Ok(size) = usize::try_from(size) else {
            return Err("EBML element is too large".into());
        };
        let child_end = position
            .checked_add(size)
            .filter(|child_end| *child_end <= end)
            .ok_or("truncated EBML header element")?;
        if id == 0x4282 {
            let doctype = &bytes[position..child_end];
            if doctype == b"webm" {
                return Ok(Some("video/webm"));
            }
            if doctype == b"matroska" {
                return Ok(Some("video/x-matroska"));
            }
            return Ok(None);
        }
        position = child_end;
    }
    Ok(None)
}

fn ebml_vint(bytes: &[u8], position: &mut usize, keep_marker: bool) -> Result<u64, String> {
    let first = *bytes
        .get(*position)
        .ok_or("truncated EBML variable-length integer")?;
    let length = first.leading_zeros() as usize + 1;
    if length > 8 || *position + length > bytes.len() || (keep_marker && length > 4) {
        return Err("malformed EBML variable-length integer".into());
    }
    let mut value = if keep_marker {
        u64::from(first)
    } else if length == 8 {
        0
    } else {
        u64::from(first & (0xFFu8 >> length))
    };
    for byte in &bytes[*position + 1..*position + length] {
        value = (value << 8) | u64::from(*byte);
    }
    *position += length;
    if !keep_marker && value == (1u64 << (7 * length)) - 1 {
        return Err("unknown-size EBML element is not supported".into());
    }
    Ok(value)
}

#[cfg(not(target_os = "linux"))]
const NON_LINUX: &str = "media decoding is only supported on Linux with bwrap, ffmpeg, and ffprobe";

/// Inspect container metadata without decoding frames.
pub async fn probe(bytes: &[u8]) -> Result<Info, String> {
    #[cfg(target_os = "linux")]
    {
        linux::probe(bytes).await
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = bytes;
        Err(NON_LINUX.to_owned())
    }
}

/// Decode one video frame at `at_secs` as a bounded PNG (longest side <= 1280).
pub async fn frame(bytes: &[u8], at_secs: f64) -> Result<Vec<u8>, String> {
    #[cfg(target_os = "linux")]
    {
        linux::frame(bytes, at_secs).await
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (bytes, at_secs);
        Err(NON_LINUX.to_owned())
    }
}

/// Extract up to 120 seconds of audio starting at `start_secs` as a 16 kHz
/// mono 16-bit PCM WAV.
pub async fn audio(bytes: &[u8], start_secs: f64, duration_secs: f64) -> Result<Vec<u8>, String> {
    #[cfg(target_os = "linux")]
    {
        linux::audio(bytes, start_secs, duration_secs).await
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (bytes, start_secs, duration_secs);
        Err(NON_LINUX.to_owned())
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::collections::BTreeSet;
    use std::io::{Seek, SeekFrom, Write};
    use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
    use std::path::Path;
    use std::process::Stdio;
    use std::time::Duration;

    use serde_json::Value;
    use tokio::io::{AsyncRead, AsyncReadExt};
    use tokio::process::{Child, Command};
    use tokio::sync::{OnceCell, Semaphore};

    use super::{Info, IsoFtypKind, MAX_SOURCE_BYTES, ebml_video_mime, iso_ftyp_kind};

    const BWRAP: &str = "/usr/bin/bwrap";
    const FFMPEG: &str = "/usr/bin/ffmpeg";
    const FFPROBE: &str = "/usr/bin/ffprobe";
    const LDD: &str = "/usr/bin/ldd";
    const INPUT_INSIDE: &str = "/media/input";
    const MAX_PROBE_BYTES: usize = 256 * 1024;
    const MAX_PNG_BYTES: usize = 8 * 1024 * 1024;
    const MAX_STDERR_BYTES: usize = 64 * 1024;
    const MAX_FRAME_SIDE: u32 = 1280;
    const MAX_FRAME_SCAN_BYTES: usize = 512 * 1024;
    /// Scan window before the target when locating the displayed frame; a
    /// frame-rate >= 0.5 fps always has its displayed frame inside it.
    const FRAME_SCAN_WINDOW_SECS: f64 = 2.0;
    /// Exclusive `trim=end` margin so a frame exactly at `at_secs` is kept
    /// while the display-order scan still stops immediately after the target.
    const FRAME_SCAN_MARGIN_SECS: f64 = 0.001;
    /// Accurate-seek backoff used only when no previous frame timestamp is
    /// known (first frame); neighbours use their midpoint instead.
    const FRAME_SEEK_BACKOFF_SECS: f64 = 0.001;
    const AUDIO_RATE: u32 = 16_000;
    const MAX_AUDIO_SECS: f64 = 120.0;
    const MAX_AUDIO_BYTES: usize = 120 * AUDIO_RATE as usize * 2;
    const WALL_TIMEOUT: Duration = Duration::from_secs(15);
    const CPU_LIMIT_SECS: u64 = 10;
    const MEMORY_LIMIT_BYTES: u64 = 512 * 1024 * 1024;
    const MAX_OPEN_FILES: u64 = 64;
    const MAX_DECODERS: usize = 4;
    const MAX_LDD_BYTES: usize = 512 * 1024;
    const LDD_TIMEOUT: Duration = Duration::from_secs(10);

    static DECODER_SLOTS: Semaphore = Semaphore::const_new(MAX_DECODERS);

    pub(super) async fn probe(bytes: &[u8]) -> Result<Info, String> {
        let demuxer = sniff(bytes)?;
        let args = vec![
            "-v".to_owned(),
            "error".to_owned(),
            "-hide_banner".to_owned(),
            "-f".to_owned(),
            demuxer.to_owned(),
            "-format_whitelist".to_owned(),
            demuxer.to_owned(),
            "-protocol_whitelist".to_owned(),
            "file".to_owned(),
            "-print_format".to_owned(),
            "json".to_owned(),
            "-show_format".to_owned(),
            "-show_streams".to_owned(),
            "-i".to_owned(),
            INPUT_INSIDE.to_owned(),
        ];
        let output = run_decoder(FFPROBE, &args, bytes, MAX_PROBE_BYTES).await?;
        parse_probe(&output)
    }

    pub(super) async fn frame(bytes: &[u8], at_secs: f64) -> Result<Vec<u8>, String> {
        let demuxer = sniff(bytes)?;
        if !at_secs.is_finite() || at_secs < 0.0 {
            return Err("at_secs must be a finite non-negative number".into());
        }
        let info = probe(bytes).await?;
        if info.width == 0 || info.height == 0 {
            return Err("media has no video stream".into());
        }
        if info.duration_secs > 0.0 && at_secs >= info.duration_secs {
            return Err(format!(
                "at_secs {at_secs:.3} must be less than the media duration {:.3}s",
                info.duration_secs
            ));
        }
        // Fixed-memory selection: an ffmpeg decode pass in display order
        // (showinfo after trim=end) reports exact integer PTS values near the
        // target; then accurate seek to the midpoint between the selected
        // frame and its display predecessor outputs exactly that frame.
        // Neither pass buffers a GOP or relies on packet order/CSV output.
        let (frame_time, previous_time) = if at_secs == 0.0 {
            (0.0, None)
        } else {
            displayed_frame_time(bytes, demuxer, at_secs).await?
        };
        let seek_to = previous_time
            .map(|previous| (previous + frame_time) / 2.0)
            .unwrap_or_else(|| (frame_time - FRAME_SEEK_BACKOFF_SECS).max(0.0));
        let args = vec![
            "-nostdin".to_owned(),
            "-hide_banner".to_owned(),
            "-loglevel".to_owned(),
            "error".to_owned(),
            "-f".to_owned(),
            demuxer.to_owned(),
            "-format_whitelist".to_owned(),
            demuxer.to_owned(),
            "-protocol_whitelist".to_owned(),
            "file".to_owned(),
            "-threads".to_owned(),
            "1".to_owned(),
            "-filter_threads".to_owned(),
            "1".to_owned(),
            "-copyts".to_owned(),
            "-start_at_zero".to_owned(),
            "-ss".to_owned(),
            format!("{seek_to:.6}"),
            "-i".to_owned(),
            INPUT_INSIDE.to_owned(),
            "-map".to_owned(),
            "0:V:0".to_owned(),
            "-an".to_owned(),
            "-sn".to_owned(),
            "-dn".to_owned(),
            "-frames:v".to_owned(),
            "1".to_owned(),
            "-vf".to_owned(),
            format!(
                "scale=w='min(iw,{MAX_FRAME_SIDE})':h='min(ih,{MAX_FRAME_SIDE})':force_original_aspect_ratio=decrease"
            ),
            "-threads".to_owned(),
            "1".to_owned(),
            "-f".to_owned(),
            "image2pipe".to_owned(),
            "-vcodec".to_owned(),
            "png".to_owned(),
            "-".to_owned(),
        ];
        let output = run_decoder(FFMPEG, &args, bytes, MAX_PNG_BYTES).await?;
        if output.is_empty() {
            return Err(format!("no video frame is displayed at {at_secs:.3}s"));
        }
        validate_png(&output)?;
        Ok(output)
    }

    /// Find the display timestamp of the frame shown at `at_secs` (last
    /// display-order PTS <= `at_secs`) and the PTS of the frame before it, if
    /// any. Decoding is bounded: `trim=end` stops right after the target, a
    /// window near the target keeps the decoded prefix short, and only the
    /// selected neighbour timestamps are kept (no frame buffering).
    async fn displayed_frame_time(
        bytes: &[u8],
        demuxer: &str,
        at_secs: f64,
    ) -> Result<(f64, Option<f64>), String> {
        let end = at_secs + FRAME_SCAN_MARGIN_SECS;
        let window_start = (at_secs - FRAME_SCAN_WINDOW_SECS).max(0.0);
        let mut selected = pick_displayed(
            &frame_timestamps(bytes, demuxer, window_start, end).await?,
            at_secs,
        );
        if selected.is_none() && window_start > 0.0 {
            selected = pick_displayed(&frame_timestamps(bytes, demuxer, 0.0, end).await?, at_secs);
        }
        selected.ok_or_else(|| format!("no video frame is displayed at {at_secs:.3}s"))
    }

    fn pick_displayed(timestamps: &[f64], at_secs: f64) -> Option<(f64, Option<f64>)> {
        let selected = timestamps
            .iter()
            .copied()
            .filter(|timestamp| *timestamp <= at_secs)
            .max_by(|left, right| left.total_cmp(right))?;
        let previous = timestamps
            .iter()
            .copied()
            .filter(|timestamp| *timestamp < selected)
            .max_by(|left, right| left.total_cmp(right));
        Some((selected, previous))
    }

    /// Decode in display order only up to `end_secs` and return the PTS of
    /// every emitted frame. `showinfo` integer `pts` times the filter
    /// time_base avoids float text rounding; the parser tolerates log lines
    /// with trailing punctuation and ignores non-frame lines (empty/N/A).
    async fn frame_timestamps(
        bytes: &[u8],
        demuxer: &str,
        start_secs: f64,
        end_secs: f64,
    ) -> Result<Vec<f64>, String> {
        let args = vec![
            "-nostdin".to_owned(),
            "-hide_banner".to_owned(),
            "-loglevel".to_owned(),
            "info".to_owned(),
            "-f".to_owned(),
            demuxer.to_owned(),
            "-format_whitelist".to_owned(),
            demuxer.to_owned(),
            "-protocol_whitelist".to_owned(),
            "file".to_owned(),
            "-threads".to_owned(),
            "1".to_owned(),
            "-filter_threads".to_owned(),
            "1".to_owned(),
            "-copyts".to_owned(),
            "-start_at_zero".to_owned(),
            "-noaccurate_seek".to_owned(),
            "-ss".to_owned(),
            format!("{start_secs:.6}"),
            "-i".to_owned(),
            INPUT_INSIDE.to_owned(),
            "-map".to_owned(),
            "0:V:0".to_owned(),
            "-an".to_owned(),
            "-sn".to_owned(),
            "-dn".to_owned(),
            "-vf".to_owned(),
            format!("trim=end={end_secs:.6},showinfo"),
            "-threads".to_owned(),
            "1".to_owned(),
            "-f".to_owned(),
            "null".to_owned(),
            "-".to_owned(),
        ];
        let (_stdout, stderr) = run_command(
            FFMPEG,
            &args,
            bytes,
            MAX_FRAME_SCAN_BYTES,
            MAX_FRAME_SCAN_BYTES,
        )
        .await?;
        Ok(parse_showinfo_timestamps(&String::from_utf8_lossy(&stderr)))
    }

    fn parse_showinfo_timestamps(text: &str) -> Vec<f64> {
        // Keep the numerator/denominator pair and divide only after
        // multiplying by pts: pre-dividing (1/10240) rounds up 0.3 to
        // 0.30000000000000004 and would select the previous frame.
        let mut time_base: Option<(f64, f64)> = None;
        let mut timestamps = Vec::new();
        for line in text.lines() {
            if let Some((_, rest)) = line.split_once("config in time_base:") {
                let token = rest.split_whitespace().next().unwrap_or("");
                let token = token.trim_end_matches(',');
                if let Some((numerator, denominator)) = token.split_once('/')
                    && let (Ok(numerator), Ok(denominator)) =
                        (numerator.parse::<f64>(), denominator.parse::<f64>())
                    && numerator.is_finite()
                    && denominator.is_finite()
                    && numerator > 0.0
                    && denominator > 0.0
                {
                    time_base = Some((numerator, denominator));
                }
            } else if let Some(index) = line.find("] n:") {
                let Some((numerator, denominator)) = time_base else {
                    continue;
                };
                let rest = &line[index + 4..];
                let Some((_, after_pts)) = rest.split_once("pts:") else {
                    continue;
                };
                let token = after_pts.split_whitespace().next().unwrap_or("");
                let Ok(pts) = token.parse::<i64>() else {
                    continue;
                };
                let timestamp = pts as f64 * numerator / denominator;
                if timestamp.is_finite() && timestamp >= 0.0 {
                    timestamps.push(timestamp);
                }
            }
        }
        timestamps
    }

    pub(super) async fn audio(
        bytes: &[u8],
        start_secs: f64,
        duration_secs: f64,
    ) -> Result<Vec<u8>, String> {
        let demuxer = sniff(bytes)?;
        if !start_secs.is_finite() || start_secs < 0.0 {
            return Err("start_secs must be a finite non-negative number".into());
        }
        if !duration_secs.is_finite() || duration_secs < 0.0 {
            return Err("duration_secs must be a finite non-negative number".into());
        }
        let duration_secs = duration_secs.min(MAX_AUDIO_SECS);
        if duration_secs <= 0.0 {
            return Err("duration_secs must be greater than 0".into());
        }
        let args = vec![
            "-nostdin".to_owned(),
            "-hide_banner".to_owned(),
            "-loglevel".to_owned(),
            "error".to_owned(),
            "-f".to_owned(),
            demuxer.to_owned(),
            "-format_whitelist".to_owned(),
            demuxer.to_owned(),
            "-protocol_whitelist".to_owned(),
            "file".to_owned(),
            "-threads".to_owned(),
            "1".to_owned(),
            "-ss".to_owned(),
            format!("{start_secs:.6}"),
            "-i".to_owned(),
            INPUT_INSIDE.to_owned(),
            "-map".to_owned(),
            "0:a:0".to_owned(),
            "-vn".to_owned(),
            "-sn".to_owned(),
            "-dn".to_owned(),
            "-t".to_owned(),
            format!("{duration_secs:.6}"),
            "-ac".to_owned(),
            "1".to_owned(),
            "-ar".to_owned(),
            AUDIO_RATE.to_string(),
            "-threads".to_owned(),
            "1".to_owned(),
            "-f".to_owned(),
            "s16le".to_owned(),
            "-acodec".to_owned(),
            "pcm_s16le".to_owned(),
            "-".to_owned(),
        ];
        let pcm = run_decoder(FFMPEG, &args, bytes, MAX_AUDIO_BYTES).await?;
        if pcm.is_empty() {
            return Err("no audio decoded in the requested range".into());
        }
        let wav = build_wav(&pcm)?;
        crate::agent::inspect_audio(&wav, "audio/wav")
            .map_err(|error| format!("decoded audio failed validation: {error}"))?;
        Ok(wav)
    }

    fn sniff(bytes: &[u8]) -> Result<&'static str, String> {
        if bytes.is_empty() {
            return Err("media input is empty".into());
        }
        if bytes.len() > MAX_SOURCE_BYTES {
            return Err(format!(
                "media input is {} bytes, exceeding the {} MiB limit",
                bytes.len(),
                MAX_SOURCE_BYTES / (1024 * 1024)
            ));
        }
        if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
            return Ok("wav");
        }
        if bytes.len() >= 4 && &bytes[0..4] == b"OggS" {
            return Ok("ogg");
        }
        if bytes.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
            return match ebml_video_mime(bytes)? {
                Some(_) => Ok("matroska,webm"),
                None => Err("unsupported EBML document type; expected WebM or Matroska".into()),
            };
        }
        if let Some(kind) = iso_ftyp_kind(bytes) {
            return match kind {
                IsoFtypKind::Mp4 | IsoFtypKind::QuickTime | IsoFtypKind::AudioM4a => Ok("mov"),
                IsoFtypKind::Rejected => Err(
                    "unsupported MP4/MOV brand (images such as HEIC/AVIF are not accepted)".into(),
                ),
            };
        }
        if bytes.len() >= 10 && &bytes[0..3] == b"ID3" {
            return Ok("mp3");
        }
        if bytes.len() >= 2
            && bytes[0] == 0xFF
            && (bytes[1] & 0xE0) == 0xE0
            && (bytes[1] & 0x06) != 0
            && (bytes[1] & 0x18) != 0x08
        {
            return Ok("mp3");
        }
        Err("unsupported media format: only MP4/MOV/M4A, WebM/MKV, WAV, MP3, and OGG are accepted (playlists, links, and images are not)".into())
    }

    fn parse_probe(bytes: &[u8]) -> Result<Info, String> {
        let json: Value = serde_json::from_slice(bytes)
            .map_err(|error| format!("invalid media metadata: {error}"))?;
        let streams = json
            .get("streams")
            .and_then(Value::as_array)
            .ok_or("media metadata contains no streams")?;
        let format = json.get("format");
        let origin = format
            .and_then(|format| format.get("start_time"))
            .and_then(time_value)
            .unwrap_or(0.0);
        let mut duration_secs = format
            .and_then(|format| format.get("duration"))
            .and_then(duration_value)
            .map(|duration| (duration - origin).max(0.0))
            .unwrap_or(0.0);
        let mut width = 0u32;
        let mut height = 0u32;
        let mut has_audio = false;
        for stream in streams {
            let kind = stream
                .get("codec_type")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if let Some(stream_duration) = stream.get("duration").and_then(duration_value) {
                let stream_start = stream
                    .get("start_time")
                    .and_then(time_value)
                    .unwrap_or(origin);
                let relative_end = stream_start - origin + stream_duration;
                if relative_end.is_finite() && relative_end >= 0.0 {
                    duration_secs = duration_secs.max(relative_end);
                }
            }
            match kind {
                "audio" => has_audio = true,
                "video" => {
                    let attached_pic = stream
                        .get("disposition")
                        .and_then(|disposition| disposition.get("attached_pic"))
                        .and_then(Value::as_u64)
                        .unwrap_or(0)
                        != 0;
                    if attached_pic {
                        continue;
                    }
                    if width == 0 || height == 0 {
                        let dimensions = stream
                            .get("width")
                            .and_then(Value::as_u64)
                            .zip(stream.get("height").and_then(Value::as_u64));
                        if let Some((stream_width, stream_height)) = dimensions
                            && stream_width > 0
                            && stream_height > 0
                        {
                            width = u32::try_from(stream_width)
                                .map_err(|_| "media video width is out of range")?;
                            height = u32::try_from(stream_height)
                                .map_err(|_| "media video height is out of range")?;
                        }
                    }
                }
                _ => {}
            }
        }
        if width == 0 || height == 0 {
            width = 0;
            height = 0;
        }
        if !has_audio && width == 0 {
            return Err("media contains no audio or video streams".into());
        }
        if !duration_secs.is_finite() || duration_secs < 0.0 {
            return Err("media has an invalid duration".into());
        }
        Ok(Info {
            duration_secs,
            width,
            height,
            has_audio,
        })
    }

    fn time_value(value: &Value) -> Option<f64> {
        let time = match value {
            Value::String(text) => text.parse::<f64>().ok()?,
            Value::Number(number) => number.as_f64()?,
            _ => return None,
        };
        time.is_finite().then_some(time)
    }

    fn duration_value(value: &Value) -> Option<f64> {
        time_value(value).filter(|duration| *duration >= 0.0)
    }

    fn validate_png(bytes: &[u8]) -> Result<(), String> {
        const SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
        if bytes.len() < 8 + 25 + 12 || &bytes[..8] != SIGNATURE {
            return Err("decoder produced an invalid PNG frame".into());
        }
        let mut offset = 8usize;
        let mut found_header = false;
        let mut found_end = false;
        while offset + 12 <= bytes.len() {
            let length = u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap()) as usize;
            let Some(end) = offset
                .checked_add(12)
                .and_then(|end| end.checked_add(length))
                .filter(|end| *end <= bytes.len())
            else {
                return Err("decoder produced a truncated PNG frame".into());
            };
            let kind = &bytes[offset + 4..offset + 8];
            if !found_header {
                if kind != b"IHDR" || length != 13 {
                    return Err("decoder produced a malformed PNG frame".into());
                }
                let width = u32::from_be_bytes(bytes[offset + 8..offset + 12].try_into().unwrap());
                let height =
                    u32::from_be_bytes(bytes[offset + 12..offset + 16].try_into().unwrap());
                if width == 0 || height == 0 || width > MAX_FRAME_SIDE || height > MAX_FRAME_SIDE {
                    return Err(format!(
                        "decoded frame {width}x{height} is outside the {MAX_FRAME_SIDE}px bound"
                    ));
                }
                found_header = true;
            } else if kind == b"IHDR" {
                return Err("decoder produced a malformed PNG frame".into());
            }
            offset = end;
            if kind == b"IEND" {
                if length != 0 || offset != bytes.len() {
                    return Err("decoder produced a malformed PNG frame".into());
                }
                found_end = true;
                break;
            }
        }
        if !found_header || !found_end {
            return Err("decoder produced a truncated PNG frame".into());
        }
        Ok(())
    }

    pub(super) fn build_wav(pcm: &[u8]) -> Result<Vec<u8>, String> {
        if !pcm.len().is_multiple_of(2) {
            return Err(format!(
                "decoded PCM is {} bytes, not a whole number of 16-bit samples",
                pcm.len()
            ));
        }
        let data_len =
            u32::try_from(pcm.len()).map_err(|_| "audio clip is too large".to_owned())?;
        let riff_len = data_len
            .checked_add(36)
            .ok_or_else(|| "audio clip is too large".to_owned())?;
        let mut wav = Vec::with_capacity(44 + pcm.len());
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&riff_len.to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&AUDIO_RATE.to_le_bytes());
        wav.extend_from_slice(&(AUDIO_RATE * 2).to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_len.to_le_bytes());
        wav.extend_from_slice(pcm);
        Ok(wav)
    }

    struct Snapshot {
        fd: OwnedFd,
    }

    impl Snapshot {
        fn new(bytes: &[u8]) -> Result<Self, String> {
            let fd = rustix::fs::memfd_create(
                "e-agent-media",
                rustix::fs::MemfdFlags::CLOEXEC | rustix::fs::MemfdFlags::ALLOW_SEALING,
            )
            .map_err(|error| format!("cannot create media snapshot: {}", io_error(error)))?;
            let mut file = std::fs::File::from(fd);
            file.write_all(bytes)
                .map_err(|error| format!("cannot write media snapshot: {error}"))?;
            file.seek(SeekFrom::Start(0))
                .map_err(|error| format!("cannot rewind media snapshot: {error}"))?;
            rustix::fs::fcntl_add_seals(
                file.as_fd(),
                rustix::fs::SealFlags::SEAL
                    | rustix::fs::SealFlags::SHRINK
                    | rustix::fs::SealFlags::GROW
                    | rustix::fs::SealFlags::WRITE,
            )
            .map_err(|error| format!("cannot seal media snapshot: {}", io_error(error)))?;
            let fd: OwnedFd = file.into();
            Ok(Self { fd })
        }
    }

    async fn runtime_libs() -> Result<&'static [String], String> {
        static LIBS: OnceCell<Result<Vec<String>, String>> = OnceCell::const_new();
        match LIBS.get_or_init(load_runtime_libs).await {
            Ok(libs) => Ok(libs.as_slice()),
            Err(error) => Err(error.clone()),
        }
    }

    async fn load_runtime_libs() -> Result<Vec<String>, String> {
        if !Path::new(LDD).is_file() {
            return Err(format!("media decoding requires {LDD} on Linux"));
        }
        let mut libs = BTreeSet::new();
        for binary in [FFMPEG, FFPROBE] {
            let label = format!("{LDD} {binary}");
            let mut command = Command::new(LDD);
            command
                .arg(binary)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .env_clear()
                .kill_on_drop(true)
                .process_group(0);
            let child = command
                .spawn()
                .map_err(|error| format!("cannot inspect decoder runtime libraries: {error}"))?;
            let (output, _errors) =
                run_child_capped(child, MAX_LDD_BYTES, MAX_STDERR_BYTES, LDD_TIMEOUT, &label)
                    .await?;
            let text = String::from_utf8_lossy(&output);
            for line in text.lines() {
                if line.contains("not found") {
                    return Err(format!(
                        "decoder runtime library is missing: {}",
                        line.trim()
                    ));
                }
                let candidate = match line.split_once("=>") {
                    Some((_, rest)) => rest.split_whitespace().next(),
                    None => line.split_whitespace().next(),
                };
                let Some(path) = candidate.filter(|path| path.starts_with('/')) else {
                    continue;
                };
                if !Path::new(path).is_file() {
                    return Err(format!("decoder runtime library is not a file: {path}"));
                }
                libs.insert(path.to_owned());
            }
        }
        if libs.is_empty() {
            return Err("could not resolve decoder runtime libraries".into());
        }
        Ok(libs.into_iter().collect())
    }

    fn io_error(error: rustix::io::Errno) -> std::io::Error {
        std::io::Error::from_raw_os_error(error.raw_os_error())
    }

    fn configure_child(input_fd: RawFd) -> std::io::Result<()> {
        // SAFETY: `input_fd` is a valid memfd kept open by `Snapshot` until
        // after the spawn call; `pre_exec` runs before exec in the child.
        let borrowed = unsafe { BorrowedFd::borrow_raw(input_fd) };
        rustix::io::fcntl_setfd(borrowed, rustix::io::FdFlags::empty()).map_err(io_error)?;
        for (resource, limit) in [
            (rustix::process::Resource::As, MEMORY_LIMIT_BYTES),
            (rustix::process::Resource::Cpu, CPU_LIMIT_SECS),
            (rustix::process::Resource::Fsize, MAX_SOURCE_BYTES as u64),
            (rustix::process::Resource::Core, 0),
            (rustix::process::Resource::Nofile, MAX_OPEN_FILES),
        ] {
            rustix::process::setrlimit(
                resource,
                rustix::process::Rlimit {
                    current: Some(limit),
                    maximum: Some(limit),
                },
            )
            .map_err(io_error)?;
        }
        Ok(())
    }

    struct ProcessGroupGuard {
        pid: Option<rustix::process::Pid>,
    }

    impl ProcessGroupGuard {
        fn disarm(&mut self) {
            self.pid = None;
        }

        fn kill_now(&self) {
            if let Some(pid) = self.pid {
                let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
            }
        }
    }

    impl Drop for ProcessGroupGuard {
        fn drop(&mut self) {
            self.kill_now();
        }
    }

    async fn run_decoder(
        program: &'static str,
        args: &[String],
        bytes: &[u8],
        output_limit: usize,
    ) -> Result<Vec<u8>, String> {
        run_command(program, args, bytes, output_limit, MAX_STDERR_BYTES)
            .await
            .map(|(output, _)| output)
    }

    async fn run_command(
        program: &'static str,
        args: &[String],
        bytes: &[u8],
        output_limit: usize,
        stderr_limit: usize,
    ) -> Result<(Vec<u8>, Vec<u8>), String> {
        if !Path::new(BWRAP).is_file() {
            return Err(format!(
                "media decoding requires {BWRAP} (bubblewrap) on Linux"
            ));
        }
        if !Path::new(program).is_file() {
            return Err(format!("media decoding requires {program} on Linux"));
        }
        let libs = runtime_libs().await?;
        let _slot = DECODER_SLOTS
            .acquire()
            .await
            .map_err(|_| "media decoder concurrency limit is closed".to_owned())?;
        let snapshot = Snapshot::new(bytes)?;
        let input_fd = snapshot.fd.as_raw_fd();
        let mut command = Command::new(BWRAP);
        command
            .arg("--unshare-all")
            .arg("--unshare-net")
            .arg("--unshare-pid")
            .arg("--die-with-parent")
            .arg("--new-session")
            .arg("--clearenv")
            .arg("--chdir")
            .arg("/")
            .arg("--dev")
            .arg("/dev")
            .arg("--proc")
            .arg("/proc")
            .arg("--ro-bind-data")
            .arg(input_fd.to_string())
            .arg(INPUT_INSIDE);
        for lib in libs {
            command.arg("--ro-bind").arg(lib).arg(lib);
        }
        command
            .arg("--ro-bind")
            .arg(program)
            .arg(program)
            .arg("--")
            .arg(program)
            .args(args);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env_clear()
            .kill_on_drop(true)
            .process_group(0);
        // SAFETY: the closure only performs async-signal-safe syscalls
        // (fcntl/setrlimit) in the forked child before exec.
        unsafe {
            command.pre_exec(move || configure_child(input_fd));
        }
        let child = command
            .spawn()
            .map_err(|error| format!("cannot start sandboxed media decoder: {error}"))?;
        drop(snapshot);
        run_child_capped(
            child,
            output_limit,
            stderr_limit,
            WALL_TIMEOUT,
            "media decoder",
        )
        .await
    }

    /// Shared bounded process collection for every child this module spawns
    /// (the sandboxed decoder and the fixed ldd probe): read stdout/stderr
    /// with caps, enforce a wall-clock timeout, and kill the process group on
    /// timeout/cancellation before waiting.
    async fn run_child_capped(
        mut child: Child,
        output_limit: usize,
        stderr_limit: usize,
        timeout: Duration,
        label: &str,
    ) -> Result<(Vec<u8>, Vec<u8>), String> {
        let mut group = ProcessGroupGuard {
            pid: child
                .id()
                .and_then(|pid| i32::try_from(pid).ok())
                .and_then(rustix::process::Pid::from_raw),
        };
        let waited = {
            let stdout = child
                .stdout
                .take()
                .ok_or_else(|| format!("{label} stdout is unavailable"))?;
            let stderr = child
                .stderr
                .take()
                .ok_or_else(|| format!("{label} stderr is unavailable"))?;
            let wait = async {
                tokio::join!(
                    read_capped(stdout, output_limit),
                    read_capped(stderr, stderr_limit),
                    child.wait(),
                )
            };
            tokio::time::timeout(timeout, wait).await
        };
        match waited {
            Err(_) => {
                group.kill_now();
                let _ = child.start_kill();
                if tokio::time::timeout(Duration::from_secs(2), child.wait())
                    .await
                    .is_ok()
                {
                    group.disarm();
                }
                Err(format!("{label} timed out"))
            }
            Ok((output, errors, status)) => {
                let exited = status.is_ok();
                if exited {
                    group.disarm();
                } else {
                    group.kill_now();
                    let _ = child.start_kill();
                    let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
                }
                match (output, errors, status) {
                    (Ok(output), Ok(errors), Ok(exit)) if exit.success() => Ok((output, errors)),
                    (Err(error), _, _) => Err(error),
                    (_, Err(error), _) => Err(error),
                    (Ok(_), Ok(errors), Ok(exit)) => Err(format!(
                        "{label} exited with {exit}: {}",
                        stderr_summary(&errors)
                    )),
                    (_, _, Err(error)) => Err(format!("{label} wait failed: {error}")),
                }
            }
        }
    }

    /// Test-only reference decoder: decode every video frame in display
    /// order (no seek/trim/selection) to raw RGB24, using the same sandbox.
    #[cfg(test)]
    pub(super) async fn decode_video_frames_for_test(bytes: &[u8]) -> Result<Vec<u8>, String> {
        let demuxer = sniff(bytes)?;
        let args = vec![
            "-nostdin".to_owned(),
            "-hide_banner".to_owned(),
            "-loglevel".to_owned(),
            "error".to_owned(),
            "-f".to_owned(),
            demuxer.to_owned(),
            "-format_whitelist".to_owned(),
            demuxer.to_owned(),
            "-protocol_whitelist".to_owned(),
            "file".to_owned(),
            "-threads".to_owned(),
            "1".to_owned(),
            "-filter_threads".to_owned(),
            "1".to_owned(),
            "-i".to_owned(),
            INPUT_INSIDE.to_owned(),
            "-map".to_owned(),
            "0:V:0".to_owned(),
            "-an".to_owned(),
            "-sn".to_owned(),
            "-dn".to_owned(),
            "-vsync".to_owned(),
            "0".to_owned(),
            "-vf".to_owned(),
            format!(
                "scale=w='min(iw,{MAX_FRAME_SIDE})':h='min(ih,{MAX_FRAME_SIDE})':force_original_aspect_ratio=decrease"
            ),
            "-threads".to_owned(),
            "1".to_owned(),
            "-f".to_owned(),
            "rawvideo".to_owned(),
            "-pix_fmt".to_owned(),
            "rgb24".to_owned(),
            "-".to_owned(),
        ];
        run_decoder(FFMPEG, &args, bytes, MAX_PNG_BYTES).await
    }

    fn stderr_summary(bytes: &[u8]) -> String {
        let text = String::from_utf8_lossy(bytes);
        let text = text.trim();
        if text.is_empty() {
            return "no diagnostic output".into();
        }
        text.chars().take(500).collect()
    }

    async fn read_capped<R: AsyncRead + Unpin>(
        mut reader: R,
        limit: usize,
    ) -> Result<Vec<u8>, String> {
        let mut data = Vec::new();
        let mut buffer = [0u8; 8192];
        loop {
            let read = reader
                .read(&mut buffer)
                .await
                .map_err(|error| format!("cannot read decoder output: {error}"))?;
            if read == 0 {
                return Ok(data);
            }
            if data.len() + read > limit {
                return Err("process output exceeds the allowed limit".into());
            }
            data.extend_from_slice(&buffer[..read]);
        }
    }
}

#[cfg(test)]
mod tests;
