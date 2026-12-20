//! Content-addressed video cache for user video attachments.
//!
//! Boundaries kept on purpose:
//! - Only four container types are accepted: `video/mp4`, `video/quicktime`
//!   (MOV), `video/webm`, and `video/x-matroska` (MKV). The declared MIME must
//!   MATCH the container magic sniffed from the bytes, never the file name.
//! - One source is at most [`MAX_VIDEO_BYTES`] (64 MiB), and `media::probe`
//!   must confirm a real video stream (width and height > 0; cover art never
//!   counts) before anything is cached.
//! - The cache is an independent global namespace
//!   (`$XDG_STATE_HOME/e-agent/videos`, falling back to
//!   `~/.config/e-agent/videos`), addressed only by the SHA-256 hex digest of
//!   the bytes — the same flat `<store>/<hash>` layout as the image and audio
//!   stores in `crate::agent`.
//! - The shared cache helpers [`publish_media`] and [`read_media_entry`] are
//!   used by every media kind:
//!   - reads are restricted: a 64-character lowercase hex hash only, opened
//!     with `NOFOLLOW | NONBLOCK`, the OPENED file's metadata must say
//!     regular file (a symlink, FIFO, or directory is refused and never
//!     read), at most `limit + 1` bytes are read, and the bytes must still
//!     hash to the hash;
//!   - publishes are atomic: a private temp file in the same directory is
//!     written completely and renamed over the target. The target is never
//!     truncated, opened, or written directly; a symlink/hardlink at the
//!     target is replaced (never followed), a failure leaves any old content
//!     untouched, and a concurrent reader sees either the old entry or the
//!     whole new file.
//! - There is NO download/fetch interface here: nothing in this module reaches
//!   the network or reads a path outside the cache it was handed.

use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

/// One video attachment reference: content hash + whitelisted MIME type.
///
/// Only this reference is persisted; the bytes live once in the global
/// content-addressed video cache.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoPart {
    /// Content SHA-256 hex digest; the file lives at `<video store>/<hash>`.
    pub hash: String,
    /// Whitelisted container MIME type: `video/mp4`, `video/quicktime`,
    /// `video/webm`, or `video/x-matroska`.
    pub mime: String,
}

/// Largest accepted source video: the same 64 MiB source bound as media
/// probing and frame/audio extraction (`crate::media::MAX_SOURCE_BYTES`).
pub const MAX_VIDEO_BYTES: usize = crate::media::MAX_SOURCE_BYTES;

/// Whitelisted video container MIME types.
pub const VIDEO_MIMES: &[&str] = &[
    "video/mp4",
    "video/quicktime",
    "video/webm",
    "video/x-matroska",
];

/// Global content-addressed video store: `$XDG_STATE_HOME/e-agent/videos`,
/// falling back to `~/.config/e-agent/videos` — an independent namespace from
/// the image and audio stores. None when neither variable is set.
pub fn video_store_dir() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_STATE_HOME").filter(|x| !x.is_empty()) {
        Some(PathBuf::from(xdg).join("e-agent/videos"))
    } else {
        crate::home_dir().map(|home| home.join(".config/e-agent/videos"))
    }
}

/// SHA-256 hex digest of video bytes (the content address / file name).
pub fn video_sha256(bytes: &[u8]) -> String {
    crate::agent::image_sha256(bytes)
}

/// Container MIME from the lowercase extension whitelist: mp4, m4v, mov,
/// webm, mkv. None for anything else. Only ever a hint (`read_file` guidance,
/// display): the container magic is the authority for what is accepted.
pub fn video_mime_from_extension(path: &str) -> Option<&'static str> {
    let extension = Path::new(path)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase);
    match extension.as_deref() {
        Some("mp4" | "m4v") => Some("video/mp4"),
        Some("mov") => Some("video/quicktime"),
        Some("webm") => Some("video/webm"),
        Some("mkv") => Some("video/x-matroska"),
        _ => None,
    }
}

/// Whether `mime` is one of the four supported video container MIME types.
pub fn is_supported_mime(mime: &str) -> bool {
    VIDEO_MIMES.contains(&mime)
}

/// Sniff the video container MIME from the bytes alone: ISO BMFF (`ftyp`
/// major brand; `qt  ` is MOV, audio-only `m4a` is not a video container) or
/// an EBML header whose DocType is `webm` / `matroska`. None for anything
/// else (images such as HEIC/AVIF, audio-only files, other containers).
///
/// Container recognition is shared with the media pipeline through
/// [`crate::media::video_mime`]; this module keeps the MIME whitelist/match
/// checks and the probe-verified real-video-stream requirement.
pub fn sniff_mime(bytes: &[u8]) -> Option<&'static str> {
    crate::media::video_mime(bytes)
}

/// Validate the size cap, MIME whitelist, and container magic: the declared
/// `mime` must be supported AND equal the container magic sniffed from
/// `bytes`.
pub fn validate_container(bytes: &[u8], mime: &str) -> Result<(), String> {
    if bytes.is_empty() {
        return Err("video is empty".into());
    }
    if bytes.len() > MAX_VIDEO_BYTES {
        return Err(format!(
            "video is {} bytes, exceeding the {} MiB limit",
            bytes.len(),
            MAX_VIDEO_BYTES / (1024 * 1024)
        ));
    }
    if !is_supported_mime(mime) {
        return Err(format!(
            "unsupported video MIME `{mime}`: expected one of {VIDEO_MIMES:?}"
        ));
    }
    let sniffed = sniff_mime(bytes).ok_or_else(|| {
        format!(
            "video bytes are not a supported MP4/MOV/WebM/MKV container (declared MIME `{mime}`)"
        )
    })?;
    if sniffed != mime {
        return Err(format!(
            "declared video MIME `{mime}` does not match the container magic (`{sniffed}`)"
        ));
    }
    Ok(())
}

/// Validate and store one video attachment in the global content-addressed
/// video cache, returning its reference.
///
/// Validation order: size cap → MIME whitelist → container magic matching the
/// declared MIME → `media::probe` confirming a real video stream (width and
/// height > 0) with a positive finite duration. The cache is written only
/// after every check passed, through the shared atomic [`publish_media`].
pub async fn store_video(bytes: &[u8], mime: &str) -> Result<VideoPart, String> {
    store_video_at(video_store_dir().as_deref(), bytes, mime).await
}

/// [`store_video`] against an explicit store directory. Production passes
/// [`video_store_dir`]; tests inject a temporary store.
pub(crate) async fn store_video_at(
    store: Option<&Path>,
    bytes: &[u8],
    mime: &str,
) -> Result<VideoPart, String> {
    validate_container(bytes, mime)?;
    let info = crate::media::probe(bytes)
        .await
        .map_err(|error| format!("video probe failed: {error}"))?;
    if info.width == 0 || info.height == 0 {
        return Err(format!(
            "video has no real video stream (probe reported {}x{}); cover art and audio-only files are not videos",
            info.width, info.height
        ));
    }
    if !info.duration_secs.is_finite() || info.duration_secs <= 0.0 {
        return Err(format!(
            "video probe reported an invalid duration ({}s)",
            info.duration_secs
        ));
    }
    let store = store.ok_or("no video store: XDG_STATE_HOME or HOME is not set")?;
    let hash = video_sha256(bytes);
    publish_media(store, &hash, bytes)?;
    Ok(VideoPart {
        hash,
        mime: mime.to_owned(),
    })
}

/// Read one cached video by hash: the same restricted read as every media
/// kind ([`read_media_entry`]), bounded to [`MAX_VIDEO_BYTES`].
pub fn load_video_bytes(store: Option<&Path>, hash: &str) -> Result<Vec<u8>, String> {
    let store = store.ok_or("no video store: XDG_STATE_HOME or HOME is not set")?;
    read_media_entry(store, hash, MAX_VIDEO_BYTES)
}

/// Atomically publish `bytes` under `hash` in `store` (shared by every media
/// kind; the store layout is the flat `<store>/<64-hex-hash>` used by the
/// image and audio stores in `crate::agent`).
///
/// - The hash must be a 64-character lowercase hex digest and MUST equal the
///   SHA-256 of `bytes`.
/// - A private temp file (`.tmp-<hash>-<pid>-<seq>`, exclusive create, 0600 on
///   Unix) in the same directory is written completely and renamed over the
///   target. The target is never truncated, opened, or written directly: a
///   symlink/hardlink/FIFO at the target is replaced as a directory entry
///   (never followed, never opened), a failure leaves any old content
///   untouched, and a concurrent reader sees either the old entry or the
///   complete new file.
pub(crate) fn publish_media(store: &Path, hash: &str, bytes: &[u8]) -> Result<(), String> {
    validate_media_hash(hash)?;
    if crate::agent::image_sha256(bytes) != hash {
        return Err(format!(
            "refusing to publish media whose bytes do not hash to the content address {hash}"
        ));
    }
    std::fs::create_dir_all(store)
        .map_err(|error| format!("create media store {}: {error}", store.display()))?;
    let target = store.join(hash);
    let (temp, mut file) = create_private_temp(store, hash)?;
    if let Err(error) = file.write_all(bytes).and_then(|()| file.flush()) {
        drop(file);
        let _ = std::fs::remove_file(&temp);
        return Err(format!("write media {hash}: {error}"));
    }
    drop(file);
    match std::fs::rename(&temp, &target) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = std::fs::remove_file(&temp);
            // A concurrent publisher may have placed the identical bytes
            // first (Windows rename cannot replace an existing destination).
            if read_media_entry(store, hash, bytes.len()).is_ok_and(|existing| existing == bytes) {
                return Ok(());
            }
            Err(format!("publish media {hash}: {error}"))
        }
    }
}

/// Read one content-addressed media entry (shared by every media kind).
///
/// - The hash must be a 64-character lowercase hex digest, so no supplied
///   name or hash can address anything else in the store.
/// - The file is opened with `NOFOLLOW | NONBLOCK` on Unix (a symlink fails
///   with ELOOP instead of being followed, a FIFO opens without blocking);
///   the OPENED file's metadata must be a regular file, so a symlink, FIFO,
///   or directory is refused before any byte is read.
/// - At most `limit + 1` bytes are read (an oversize entry fails without
///   being loaded whole), and the bytes must still hash to `hash`.
pub(crate) fn read_media_entry(store: &Path, hash: &str, limit: usize) -> Result<Vec<u8>, String> {
    validate_media_hash(hash)?;
    let path = store.join(hash);
    #[cfg(not(unix))]
    {
        // No O_NOFOLLOW on this platform: refuse an obvious symlink up front;
        // the opened-file metadata check below still gates the read.
        let metadata = std::fs::symlink_metadata(&path).map_err(|error| {
            format!("media entry {hash} is missing from the media cache: {error}")
        })?;
        if metadata.file_type().is_symlink() {
            return Err(format!(
                "media cache entry {hash} is a symlink; refusing to read it"
            ));
        }
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(
            (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32,
        );
    }
    let file = options.open(&path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            format!("media entry {hash} is missing from the media cache: {error}")
        } else if is_symlink_open_error(&error) {
            format!("media cache entry {hash} is a symlink; refusing to read it")
        } else {
            format!("cannot read media entry {hash} from the media cache: {error}")
        }
    })?;
    let metadata = file
        .metadata()
        .map_err(|error| format!("cannot stat media entry {hash}: {error}"))?;
    if !metadata.file_type().is_file() {
        return Err(format!(
            "media cache entry {hash} is not a regular file; refusing to read it"
        ));
    }
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read media entry {hash} from the media cache: {error}"))?;
    if bytes.len() > limit {
        return Err(format!("media entry {hash} exceeds the {limit}-byte limit"));
    }
    if crate::agent::image_sha256(&bytes) != hash {
        return Err(format!(
            "media entry {hash} is corrupt: the cached bytes do not hash to it"
        ));
    }
    Ok(bytes)
}

/// A content address is exactly a 64-character lowercase hex SHA-256 digest.
fn validate_media_hash(hash: &str) -> Result<(), String> {
    if hash.len() != 64
        || !hash
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(format!(
            "media reference hash `{hash}` is not a 64-character lowercase hex digest"
        ));
    }
    Ok(())
}

/// Whether an open error is the `O_NOFOLLOW` refusal of a symlink (`ELOOP`).
#[cfg(unix)]
fn is_symlink_open_error(error: &std::io::Error) -> bool {
    error.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error())
}

#[cfg(not(unix))]
fn is_symlink_open_error(_: &std::io::Error) -> bool {
    false
}

/// Create a brand-new private temp file in `store`: exclusive create (an
/// existing file or symlink at the name just makes it try the next sequence
/// number) and 0600 permissions on Unix.
fn create_private_temp(store: &Path, hash: &str) -> Result<(PathBuf, std::fs::File), String> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    for _ in 0..32 {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let temp = store.join(format!(".tmp-{hash}-{}-{seq}", std::process::id()));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        match options.open(&temp) {
            Ok(file) => return Ok((temp, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(format!(
                    "write media {hash}: cannot create temp file in {}: {error}",
                    store.display()
                ));
            }
        }
    }
    Err(format!(
        "write media {hash}: could not allocate a unique temp file in {}",
        store.display()
    ))
}
