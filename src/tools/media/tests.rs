use std::path::Path;

use super::*;

use crate::agent::IMAGE_MAX_BYTES;
use crate::video::{self, VideoPart};

/// Whether the sandboxed decoder prerequisites `crate::media` needs exist.
fn media_available() -> bool {
    cfg!(target_os = "linux")
        && Path::new("/usr/bin/bwrap").is_file()
        && Path::new("/usr/bin/ffmpeg").is_file()
        && Path::new("/usr/bin/ffprobe").is_file()
        && Path::new("/usr/bin/ldd").is_file()
        && crate::tools::bwrap_available()
}

/// Skip visibly (by test name) when the sandboxed media decoder is
/// unavailable, mirroring the `crate::media` tests.
fn require_media(test: &str) -> bool {
    if media_available() {
        return true;
    }
    eprintln!("bwrap/ffmpeg/ffprobe unavailable; skipping media test `{test}`");
    false
}

/// A synthetic ISO BMFF `ftyp` header (magic only, not a playable video).
fn ftyp_bytes(brand: &[u8; 4]) -> Vec<u8> {
    let mut bytes = vec![0, 0, 0, 0x18];
    bytes.extend_from_slice(b"ftyp");
    bytes.extend_from_slice(brand);
    bytes.extend_from_slice(&[0, 0, 0, 0]);
    bytes.extend_from_slice(brand);
    bytes.extend_from_slice(b"mp42");
    bytes
}

/// A synthetic EBML header whose DocType is `doc_type` (`webm`/`matroska`).
fn ebml_bytes(doc_type: &[u8]) -> Vec<u8> {
    let mut content = vec![0x42, 0x82, 0x80 | doc_type.len() as u8];
    content.extend_from_slice(doc_type);
    let mut bytes = vec![0x1A, 0x45, 0xDF, 0xA3, 0x80 | content.len() as u8];
    bytes.extend_from_slice(&content);
    bytes
}

/// Build a small 8 kHz mono 16-bit PCM WAV in Rust: audio-only fixtures need
/// no external encoder.
fn synthetic_wav(duration_secs: f64) -> Vec<u8> {
    const RATE: u32 = 8_000;
    let frames = (duration_secs * f64::from(RATE)).round() as usize;
    let mut pcm = Vec::with_capacity(frames * 2);
    for index in 0..frames {
        let phase = index as f64 * 440.0 * std::f64::consts::TAU / f64::from(RATE);
        let sample = (phase.sin() * 12_000.0) as i16;
        pcm.extend_from_slice(&sample.to_le_bytes());
    }
    let mut wav = Vec::with_capacity(44 + pcm.len());
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + pcm.len() as u32).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&RATE.to_le_bytes());
    wav.extend_from_slice(&(RATE * 2).to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
    wav.extend_from_slice(&pcm);
    wav
}

/// Run the system ffmpeg to synthesize a real 1-second 64x48 video in
/// `container` with an optional 440 Hz audio track. None when ffmpeg fails.
fn synthetic_video(container: &str, with_audio: bool) -> Option<Vec<u8>> {
    let dir = tempfile::tempdir().ok()?;
    let path = dir.path().join(format!("clip.{container}"));
    let mut command = std::process::Command::new("/usr/bin/ffmpeg");
    command.args([
        "-v",
        "error",
        "-y",
        "-f",
        "lavfi",
        "-i",
        "color=c=blue:s=64x48:d=1:r=10",
    ]);
    if with_audio {
        command.args([
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=1",
            "-shortest",
        ]);
    }
    match container {
        "webm" => {
            command.args(["-c:v", "libvpx"]);
            if with_audio {
                command.args(["-c:a", "libvorbis"]);
            }
        }
        "mp4" | "mov" | "mkv" => {
            command.args(["-c:v", "mpeg4"]);
            if with_audio {
                command.args(["-c:a", "aac"]);
            }
        }
        other => panic!("unsupported synthetic container {other}"),
    }
    command.arg(&path);
    let status = command.status().ok()?;
    if !status.success() {
        return None;
    }
    std::fs::read(&path).ok()
}

/// An audio-only MP4 with the `isom` (video/mp4) brand: valid container magic
/// but no video stream.
fn synthetic_audio_only_mp4() -> Option<Vec<u8>> {
    let dir = tempfile::tempdir().ok()?;
    let path = dir.path().join("audio-only.mp4");
    let status = std::process::Command::new("/usr/bin/ffmpeg")
        .args([
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=0.5",
            "-c:a",
            "aac",
        ])
        .arg(&path)
        .status()
        .ok()?;
    if !status.success() {
        return None;
    }
    std::fs::read(&path).ok()
}

/// A 3-second video whose audio track stops after 1 second: the container
/// duration (3 s) is longer than the audio actually present.
fn synthetic_short_audio_video() -> Option<Vec<u8>> {
    let dir = tempfile::tempdir().ok()?;
    let path = dir.path().join("short-audio.mp4");
    let status = std::process::Command::new("/usr/bin/ffmpeg")
        .args([
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "color=c=blue:s=64x48:d=3:r=10",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=1",
            "-c:v",
            "mpeg4",
            "-c:a",
            "aac",
        ])
        .arg(&path)
        .status()
        .ok()?;
    if !status.success() {
        return None;
    }
    std::fs::read(&path).ok()
}

/// A real 1-second 64x48 MP4 with an audio track, or a visible skip.
fn synthetic_av_mp4(test: &str) -> Option<Vec<u8>> {
    if !require_media(test) {
        return None;
    }
    match synthetic_video("mp4", true) {
        Some(bytes) => Some(bytes),
        None => {
            eprintln!("ffmpeg could not synthesize an MP4 fixture; skipping media test `{test}`");
            None
        }
    }
}

/// Media-backed tests launch real bubblewrap namespaces; serialize them
/// within this module so parallel test threads do not exhaust the host's
/// namespace budget (the decoder itself still bounds its own concurrency).
static MEDIA_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn lock_media_tests() -> tokio::sync::MutexGuard<'static, ()> {
    MEDIA_TEST_LOCK.lock().await
}

fn video_tool(temp: &tempfile::TempDir) -> ReadVideo {
    ReadVideo::with_stores(
        Workspace::new(temp.path()).unwrap(),
        temp.path().join("image-store"),
        temp.path().join("video-store"),
    )
}

fn audio_tool(temp: &tempfile::TempDir) -> ReadAudio {
    ReadAudio::with_stores(
        Workspace::new(temp.path()).unwrap(),
        temp.path().join("audio-store"),
        temp.path().join("video-store"),
    )
}

#[test]
fn video_container_magic_must_match_declared_mime() {
    let mp4 = ftyp_bytes(b"isom");
    assert_eq!(video::sniff_mime(&mp4), Some("video/mp4"));
    assert!(video::validate_container(&mp4, "video/mp4").is_ok());
    for wrong in ["video/quicktime", "video/webm", "video/x-matroska"] {
        let error = video::validate_container(&mp4, wrong).unwrap_err();
        assert!(
            error.contains("does not match the container magic"),
            "{wrong}: {error}"
        );
    }
    let mov = ftyp_bytes(b"qt  ");
    assert_eq!(video::sniff_mime(&mov), Some("video/quicktime"));
    assert!(video::validate_container(&mov, "video/quicktime").is_ok());
    assert!(video::validate_container(&mov, "video/mp4").is_err());

    // WebM and Matroska share the EBML magic; only the DocType tells them
    // apart, and the declared MIME must match it.
    let webm = ebml_bytes(b"webm");
    assert_eq!(video::sniff_mime(&webm), Some("video/webm"));
    assert!(video::validate_container(&webm, "video/webm").is_ok());
    let error = video::validate_container(&webm, "video/x-matroska").unwrap_err();
    assert!(
        error.contains("does not match the container magic"),
        "{error}"
    );
    let mkv = ebml_bytes(b"matroska");
    assert_eq!(video::sniff_mime(&mkv), Some("video/x-matroska"));
    assert!(video::validate_container(&mkv, "video/x-matroska").is_ok());
    assert!(video::validate_container(&mkv, "video/webm").is_err());

    // Only the four container MIME types are accepted.
    let error = video::validate_container(&mp4, "video/mpeg").unwrap_err();
    assert!(error.contains("unsupported video MIME"), "{error}");

    // Audio-only MP4 brands, image brands, WAV, and junk are never videos.
    assert_eq!(video::sniff_mime(&ftyp_bytes(b"m4a ")), None);
    assert_eq!(video::sniff_mime(&ftyp_bytes(b"heic")), None);
    assert_eq!(video::sniff_mime(&synthetic_wav(0.1)), None);
    assert_eq!(video::sniff_mime(b"plain text"), None);
    let error = video::validate_container(b"plain text", "video/mp4").unwrap_err();
    assert!(
        error.contains("not a supported MP4/MOV/WebM/MKV container"),
        "{error}"
    );

    // Empty input and the 64 MiB source cap are checked before the magic.
    assert_eq!(
        video::validate_container(&[], "video/mp4").unwrap_err(),
        "video is empty"
    );
    let oversized = vec![0u8; crate::media::MAX_SOURCE_BYTES + 1];
    let error = video::validate_container(&oversized, "video/mp4").unwrap_err();
    assert!(error.contains("exceeding the 64 MiB limit"), "{error}");

    // The extension hint is only a hint for `read_file` guidance.
    assert_eq!(video::video_mime_from_extension("a.MP4"), Some("video/mp4"));
    assert_eq!(
        video::video_mime_from_extension("a.mov"),
        Some("video/quicktime")
    );
    assert_eq!(
        video::video_mime_from_extension("a.webm"),
        Some("video/webm")
    );
    assert_eq!(
        video::video_mime_from_extension("a.mkv"),
        Some("video/x-matroska")
    );
    assert_eq!(video::video_mime_from_extension("a.wav"), None);
}

#[test]
fn video_cache_reads_are_bounded_and_refuse_symlinks_and_corruption() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("videos");
    let bytes = ftyp_bytes(b"isom");
    let hash = video::video_sha256(&bytes);
    std::fs::create_dir_all(&store).unwrap();
    std::fs::write(store.join(&hash), &bytes).unwrap();

    assert_eq!(video::load_video_bytes(Some(&store), &hash).unwrap(), bytes);

    // The hash must be a 64-character lowercase hex digest: traversal,
    // uppercase, short, and long names never address the cache.
    let bad_hashes = [
        "../etc/passwd".to_owned(),
        "ABC".to_owned(),
        "A".repeat(64),
        "f".repeat(63),
        "0".repeat(65),
    ];
    for bad in &bad_hashes {
        let error = video::load_video_bytes(Some(&store), bad).unwrap_err();
        assert!(
            error.contains("64-character lowercase hex digest"),
            "{bad}: {error}"
        );
    }

    // Missing entry.
    let missing = "0".repeat(64);
    let error = video::load_video_bytes(Some(&store), &missing).unwrap_err();
    assert!(error.contains("missing from the media cache"), "{error}");

    // A corrupt entry (same name, different bytes) is rejected.
    std::fs::write(store.join(&hash), b"corrupt bytes").unwrap();
    let error = video::load_video_bytes(Some(&store), &hash).unwrap_err();
    assert!(error.contains("corrupt"), "{error}");
    std::fs::write(store.join(&hash), &bytes).unwrap();
    assert_eq!(video::load_video_bytes(Some(&store), &hash).unwrap(), bytes);

    // The read limit bounds the loaded bytes without reading larger entries.
    let error = video::read_media_entry(&store, &hash, bytes.len() - 1).unwrap_err();
    assert!(error.contains("exceeds"), "{error}");

    // A directory at the content address is not a regular file.
    let dir_hash = "1".repeat(64);
    std::fs::create_dir_all(store.join(&dir_hash)).unwrap();
    let error = video::load_video_bytes(Some(&store), &dir_hash).unwrap_err();
    assert!(error.contains("not a regular file"), "{error}");

    // No store configured.
    let error = video::load_video_bytes(None, &hash).unwrap_err();
    assert!(error.contains("no video store"), "{error}");

    // A symlink is refused even when its target would hash correctly.
    #[cfg(unix)]
    {
        let real = store.join("real-bytes");
        std::fs::write(&real, &bytes).unwrap();
        let link_hash = "2".repeat(64);
        std::os::unix::fs::symlink(&real, store.join(&link_hash)).unwrap();
        let error = video::load_video_bytes(Some(&store), &link_hash).unwrap_err();
        assert!(error.contains("symlink"), "{error}");

        // A FIFO at the content address must never block and is refused by
        // the opened file's metadata (opened with NONBLOCK, never read).
        let fifo_hash = "3".repeat(64);
        let created = std::process::Command::new("mkfifo")
            .arg(store.join(&fifo_hash))
            .status();
        if created.is_ok_and(|status| status.success()) {
            let error = video::load_video_bytes(Some(&store), &fifo_hash).unwrap_err();
            assert!(error.contains("not a regular file"), "{error}");
        }
    }
}

#[test]
fn video_cache_publish_is_atomic_and_leaves_no_temp_files() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("videos");
    let bytes = ftyp_bytes(b"isom");
    let hash = video::video_sha256(&bytes);

    // Concurrent publishers of the same content address and concurrent
    // readers: every publisher succeeds with the same hash, every read sees
    // either "missing" (before the atomic rename) or the complete bytes —
    // never a partial write — and the store ends with only the final entry.
    let readers: Vec<_> = (0..4)
        .map(|_| {
            let store = store.clone();
            let hash = hash.clone();
            let bytes = bytes.clone();
            std::thread::spawn(move || {
                for _ in 0..300 {
                    match video::load_video_bytes(Some(&store), &hash) {
                        Ok(cached) => assert_eq!(cached, bytes),
                        Err(error) => {
                            assert!(error.contains("missing from the media cache"), "{error}")
                        }
                    }
                }
            })
        })
        .collect();
    let writers: Vec<_> = (0..8)
        .map(|_| {
            let store = store.clone();
            let hash = hash.clone();
            let bytes = bytes.clone();
            std::thread::spawn(move || video::publish_media(&store, &hash, &bytes))
        })
        .collect();
    for writer in writers {
        writer.join().unwrap().unwrap();
    }
    for reader in readers {
        reader.join().unwrap();
    }
    assert_eq!(video::load_video_bytes(Some(&store), &hash).unwrap(), bytes);
    let mut names: Vec<String> = std::fs::read_dir(&store)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names, vec![hash.clone()], "no temp file may be left behind");

    // Publishing refuses bytes that do not hash to the claimed address and
    // malformed hashes (the content address is never trusted).
    let error = video::publish_media(&store, &"a".repeat(64), &bytes).unwrap_err();
    assert!(
        error.contains("do not hash to the content address"),
        "{error}"
    );
    let error = video::publish_media(&store, "../escape", &bytes).unwrap_err();
    assert!(
        error.contains("64-character lowercase hex digest"),
        "{error}"
    );
}

#[test]
fn video_cache_publish_replaces_entries_without_following_links() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("videos");
    let bytes = ftyp_bytes(b"isom");
    let hash = video::video_sha256(&bytes);
    std::fs::create_dir_all(&store).unwrap();
    let target = store.join(&hash);

    // A corrupt regular entry is atomically replaced with the right bytes.
    std::fs::write(&target, b"old-content").unwrap();
    video::publish_media(&store, &hash, &bytes).unwrap();
    assert_eq!(video::load_video_bytes(Some(&store), &hash).unwrap(), bytes);

    // A hard link at the content address is replaced as a directory entry:
    // the other link keeps its old bytes and is never written through.
    let victim = temp.path().join("victim");
    std::fs::write(&victim, b"victim-bytes").unwrap();
    std::fs::remove_file(&target).unwrap();
    std::fs::hard_link(&victim, &target).unwrap();
    video::publish_media(&store, &hash, &bytes).unwrap();
    assert_eq!(std::fs::read(&victim).unwrap(), b"victim-bytes".to_vec());
    assert_eq!(video::load_video_bytes(Some(&store), &hash).unwrap(), bytes);

    // A symlink at the content address is replaced without being followed:
    // the link target is never written through.
    #[cfg(unix)]
    {
        std::fs::remove_file(&target).unwrap();
        std::os::unix::fs::symlink(&victim, &target).unwrap();
        video::publish_media(&store, &hash, &bytes).unwrap();
        assert_eq!(std::fs::read(&victim).unwrap(), b"victim-bytes".to_vec());
        assert!(
            !std::fs::symlink_metadata(&target)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(video::load_video_bytes(Some(&store), &hash).unwrap(), bytes);
    }

    let mut names: Vec<String> = std::fs::read_dir(&store)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names, vec![hash], "no temp file may be left behind");
}

#[cfg(unix)]
#[test]
fn video_cache_publish_failure_preserves_old_content_and_read_errors_are_reported() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("videos");
    let bytes = ftyp_bytes(b"isom");
    let hash = video::video_sha256(&bytes);
    std::fs::create_dir_all(&store).unwrap();
    let target = store.join(&hash);
    std::fs::write(&target, b"old-content").unwrap();

    // An unreadable entry is a reported read error, never silently skipped.
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o000)).unwrap();
    let read_result = video::load_video_bytes(Some(&store), &hash);
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
    match read_result {
        Err(error) => assert!(error.contains("cannot read"), "{error}"),
        Ok(_) => {
            eprintln!(
                "file modes are not enforced for this user; skipping unreadable-entry read check"
            );
        }
    }
    assert_eq!(std::fs::read(&target).unwrap(), b"old-content".to_vec());

    // A failed publish (read-only directory: the private temp file cannot be
    // created) keeps the old content intact and leaves no temp file behind.
    std::fs::set_permissions(&store, std::fs::Permissions::from_mode(0o500)).unwrap();
    let result = video::publish_media(&store, &hash, &bytes);
    std::fs::set_permissions(&store, std::fs::Permissions::from_mode(0o700)).unwrap();
    match result {
        Err(error) => {
            assert!(error.contains("write media"), "{error}");
            assert_eq!(std::fs::read(&target).unwrap(), b"old-content".to_vec());
            let mut names: Vec<String> = std::fs::read_dir(&store)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            assert_eq!(
                names,
                vec![hash],
                "a failed publish must leave no temp file"
            );
        }
        Ok(_) => {
            eprintln!(
                "directory modes are not enforced for this user; skipping read-only publish check"
            );
        }
    }
}

#[tokio::test]
async fn read_video_rejects_bad_arguments_and_unknown_hashes() {
    let temp = tempfile::tempdir().unwrap();
    let tool = video_tool(&temp);

    // Non-Linux: the platform error comes FIRST, so even malformed arguments
    // never reach argument validation or any cache/source read.
    if !cfg!(target_os = "linux") {
        for arguments in [json!({}), json!({"path": "a.mp4", "video": 1})] {
            let error = tool
                .execute_with_media(arguments.clone(), &[], &[])
                .await
                .unwrap_err();
            assert!(
                error.contains("only supported on Linux"),
                "{arguments}: {error}"
            );
        }
        return;
    }

    let cases = [
        // Missing, doubled, and malformed sources.
        json!({}),
        json!({"path": "a.mp4", "video": 1}),
        json!({"video": 0}),
        json!({"video": -1}),
        json!({"video": 1.5}),
        json!({"video": "1"}),
        json!({"path": ""}),
        json!({"path": 7}),
        // No arbitrary hash source exists.
        json!({"hash": "a".repeat(64)}),
        json!({"path": "a.mp4", "hash": "a".repeat(64)}),
        // Timestamp bounds and types.
        json!({"path": "a.mp4", "timestamps": []}),
        json!({"path": "a.mp4", "timestamps": [0.0, 0.5, 1.0, 1.5, 2.0]}),
        json!({"path": "a.mp4", "timestamps": [-1.0]}),
        json!({"path": "a.mp4", "timestamps": ["1"]}),
        json!({"path": "a.mp4", "timestamps": 1.0}),
        // metadata_only conflicts and types.
        json!({"path": "a.mp4", "metadata_only": true, "timestamps": [1.0]}),
        json!({"path": "a.mp4", "metadata_only": "yes"}),
    ];
    for arguments in cases {
        let error = tool
            .execute_with_media(arguments.clone(), &[], &[])
            .await
            .unwrap_err();
        assert!(!error.is_empty(), "{arguments}");
    }

    // A `video` reference needs a real video in THIS request's slice.
    let error = tool
        .execute_with_media(json!({"video": 1}), &[], &[])
        .await
        .unwrap_err();
    assert!(error.contains("carries no video references"), "{error}");

    let part = VideoPart {
        hash: "a".repeat(64),
        mime: "video/mp4".into(),
    };
    let error = tool
        .execute_with_media(json!({"video": 2}), &[], std::slice::from_ref(&part))
        .await
        .unwrap_err();
    assert!(error.contains("out of range"), "{error}");

    // A reference with an unsupported MIME or a non-hex hash is rejected
    // before any cache path is built.
    let bad_mime = VideoPart {
        hash: "a".repeat(64),
        mime: "video/mpeg".into(),
    };
    let error = tool
        .execute_with_media(json!({"video": 1}), &[], std::slice::from_ref(&bad_mime))
        .await
        .unwrap_err();
    assert!(error.contains("unsupported MIME"), "{error}");

    let traversal = VideoPart {
        hash: "../../etc/passwd".into(),
        mime: "video/mp4".into(),
    };
    let error = tool
        .execute_with_media(json!({"video": 1}), &[], std::slice::from_ref(&traversal))
        .await
        .unwrap_err();
    assert!(
        error.contains("64-character lowercase hex digest"),
        "{error}"
    );
}

#[tokio::test]
async fn read_audio_rejects_bad_arguments_and_respects_the_segment_cap() {
    let temp = tempfile::tempdir().unwrap();
    let tool = audio_tool(&temp);

    // Non-Linux: the platform error comes FIRST, before argument validation
    // and before any cache/source read.
    if !cfg!(target_os = "linux") {
        for arguments in [json!({}), json!({"path": "a.wav", "duration_secs": 999})] {
            let error = tool
                .execute_with_media(arguments.clone(), &[], &[])
                .await
                .unwrap_err();
            assert!(
                error.contains("only supported on Linux"),
                "{arguments}: {error}"
            );
        }
        return;
    }

    let cases = [
        json!({}),
        json!({"path": "a.wav", "video": 1}),
        json!({"video": 0}),
        json!({"video": true}),
        json!({"path": ""}),
        json!({"path": "a.wav", "hash": "a".repeat(64)}),
        json!({"path": "a.wav", "start_secs": -0.5}),
        json!({"path": "a.wav", "start_secs": "0"}),
        json!({"path": "a.wav", "duration_secs": 0}),
        json!({"path": "a.wav", "duration_secs": -1}),
        json!({"path": "a.wav", "duration_secs": 120.5}),
        json!({"path": "a.wav", "duration_secs": 121}),
        json!({"path": "a.wav", "duration_secs": "10"}),
        json!({"path": "a.wav", "metadata_only": 1}),
    ];
    for arguments in cases {
        let error = tool
            .execute_with_media(arguments.clone(), &[], &[])
            .await
            .unwrap_err();
        assert!(!error.is_empty(), "{arguments}");
    }

    // A `video` reference with no videos is rejected before any cache read.
    let error = tool
        .execute_with_media(json!({"video": 1}), &[], &[])
        .await
        .unwrap_err();
    assert!(error.contains("carries no video references"), "{error}");

    // Exactly 120 seconds is within the cap: the failure is the missing
    // file, not the duration.
    let error = tool
        .execute(json!({"path": "missing.wav", "duration_secs": 120}))
        .await
        .unwrap_err();
    assert!(!error.contains("duration_secs"), "{error}");
}

/// Non-Linux must answer with the platform error BEFORE any source or cache
/// entry is read. The fixture puts a corrupt video-cache entry and an
/// existing workspace source in place, so a read attempt yields a DIFFERENT
/// error (corrupt cache / probe failure / missing source) than the platform
/// gate. On Linux that is exactly what happens (the fixture discriminates);
/// off Linux every call is refused with the platform error and none of the
/// read or argument errors appears.
#[tokio::test]
async fn read_video_and_audio_refuse_before_reading_off_linux() {
    let temp = tempfile::tempdir().unwrap();
    let video_store = temp.path().join("video-store");
    std::fs::create_dir_all(&video_store).unwrap();
    let hash = "a".repeat(64);
    // A corrupt cache entry: reading it would yield a "corrupt" error.
    std::fs::write(video_store.join(&hash), b"not the cached media").unwrap();
    // An existing workspace source: reading it would reach the probe.
    std::fs::write(temp.path().join("clip.mp4"), b"not a playable video").unwrap();
    let part = VideoPart {
        hash: hash.clone(),
        mime: "video/mp4".into(),
    };
    let video = video_tool(&temp);
    let audio = audio_tool(&temp);

    let video_ref_error = video
        .execute_with_media(json!({"video": 1}), &[], std::slice::from_ref(&part))
        .await
        .unwrap_err();
    let video_path_error = video
        .execute(json!({"path": "clip.mp4"}))
        .await
        .unwrap_err();
    let video_arg_error = video.execute(json!({})).await.unwrap_err();
    let audio_path_error = audio
        .execute(json!({"path": "clip.mp4"}))
        .await
        .unwrap_err();
    let audio_arg_error = audio.execute(json!({})).await.unwrap_err();

    if cfg!(target_os = "linux") {
        // The platform gate passes: the corrupt cache entry is actually read
        // and reported, the workspace source is read/probed, and malformed
        // arguments reach argument validation.
        assert!(video_ref_error.contains("corrupt"), "{video_ref_error}");
        assert!(
            !video_ref_error.contains("only supported on Linux"),
            "{video_ref_error}"
        );
        assert!(
            video_arg_error.contains("missing source"),
            "{video_arg_error}"
        );
        assert!(
            audio_arg_error.contains("missing source"),
            "{audio_arg_error}"
        );
        assert!(
            !video_path_error.contains("only supported on Linux"),
            "{video_path_error}"
        );
        assert!(
            !audio_path_error.contains("only supported on Linux"),
            "{audio_path_error}"
        );
    } else {
        // Non-Linux: every call is refused with the platform error before any
        // argument validation, source read, or cache read.
        for error in [
            &video_ref_error,
            &video_path_error,
            &video_arg_error,
            &audio_path_error,
            &audio_arg_error,
        ] {
            assert!(error.contains("only supported on Linux"), "{error}");
            assert!(!error.contains("corrupt"), "{error}");
            assert!(!error.contains("missing source"), "{error}");
            assert!(!error.contains("read failed"), "{error}");
        }
    }
}

#[tokio::test]
async fn read_file_guides_video_and_audio_extensions() {
    let temp = tempfile::tempdir().unwrap();
    for name in ["clip.mp4", "clip.mov", "clip.webm", "clip.mkv"] {
        std::fs::write(temp.path().join(name), b"not playable").unwrap();
    }
    for name in ["voice.wav", "voice.mp3", "voice.m4a", "voice.ogg"] {
        std::fs::write(temp.path().join(name), b"not playable").unwrap();
    }
    std::fs::write(temp.path().join("notes.txt"), b"plain").unwrap();
    let tool = super::super::file::ReadFile {
        workspace: Workspace::new(temp.path()).unwrap(),
    };
    for name in ["clip.mp4", "clip.mov", "clip.webm", "clip.mkv"] {
        let error = tool.execute(json!({"path": name})).await.unwrap_err();
        assert!(error.contains("read_video"), "{name}: {error}");
        assert!(error.contains("read_audio"), "{name}: {error}");
    }
    for name in ["voice.wav", "voice.mp3", "voice.m4a", "voice.ogg"] {
        let error = tool.execute(json!({"path": name})).await.unwrap_err();
        assert!(error.contains("read_audio"), "{name}: {error}");
    }
    assert_eq!(
        tool.execute(json!({"path": "notes.txt"}))
            .await
            .unwrap()
            .content,
        "plain"
    );
}

#[tokio::test]
async fn read_audio_extracts_a_bounded_segment_from_a_synthetic_wav() {
    let _guard = lock_media_tests().await;
    if !require_media("read_audio_extracts_a_bounded_segment_from_a_synthetic_wav") {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let wav = synthetic_wav(1.0);
    std::fs::write(temp.path().join("tone.wav"), &wav).unwrap();
    let tool = audio_tool(&temp);
    let audio_store = temp.path().join("audio-store");

    // metadata_only reports the source and decodes/attaches nothing.
    let output = tool
        .execute(json!({"path": "tone.wav", "metadata_only": true}))
        .await
        .unwrap();
    assert!(output.audios.is_empty());
    assert!(output.images.is_empty());
    assert!(
        output.content.contains("metadata_only: true"),
        "{}",
        output.content
    );
    assert!(
        output.content.contains("audio track: yes"),
        "{}",
        output.content
    );
    assert!(!audio_store.exists(), "metadata_only must not store audio");

    // Default segment: the requested range and the measured WAV duration are
    // both reported; coverage is never claimed from the request alone.
    let output = tool.execute(json!({"path": "tone.wav"})).await.unwrap();
    assert_eq!(output.audios.len(), 1);
    assert!(output.images.is_empty());
    let part = &output.audios[0];
    assert_eq!(part.mime, "audio/wav");
    assert_eq!(part.format.as_deref(), Some("audio/wav"));
    assert_eq!(part.hash.len(), 64);
    let stored = std::fs::read(audio_store.join(&part.hash)).unwrap();
    assert_eq!(crate::agent::audio_sha256(&stored), part.hash);
    let info = crate::agent::inspect_audio(&stored, "audio/wav");
    assert!(info.is_ok(), "{info:?}");
    assert!(
        output
            .content
            .contains("requested 0.000s..1.000s of container duration 1.000s, decoded WAV 1.000s"),
        "{}",
        output.content
    );
    assert!(
        output.content.contains("uncovered: none reported"),
        "{}",
        output.content
    );
    assert!(
        !output.content.contains("whole source"),
        "{}",
        output.content
    );

    // A mid-clip segment states the requested range, the actual WAV duration,
    // and exactly what was left out.
    let output = tool
        .execute(json!({"path": "tone.wav", "start_secs": 0.5, "duration_secs": 0.25}))
        .await
        .unwrap();
    assert!(
        output
            .content
            .contains("requested 0.500s..0.750s of container duration 1.000s, decoded WAV 0.250s"),
        "{}",
        output.content
    );
    assert!(output.content.contains("uncovered:"), "{}", output.content);
    assert!(
        output
            .content
            .contains("0.000s..0.500s before the requested segment"),
        "{}",
        output.content
    );
    assert!(
        output
            .content
            .contains("0.750s..1.000s after the requested segment"),
        "{}",
        output.content
    );
    let stored = std::fs::read(audio_store.join(&output.audios[0].hash)).unwrap();
    let info = crate::agent::inspect_audio(&stored, "audio/wav");
    assert!(info.is_ok(), "{info:?}");

    // An over-long duration clamps at the end of the source and says so.
    let output = tool
        .execute(json!({"path": "tone.wav", "start_secs": 0.5, "duration_secs": 10}))
        .await
        .unwrap();
    assert!(
        output
            .content
            .contains("requested 0.500s..1.000s of container duration 1.000s, decoded WAV 0.500s"),
        "{}",
        output.content
    );
    assert!(
        output
            .content
            .contains("requested 10.000s, clamped to the 0.500s remaining"),
        "{}",
        output.content
    );

    // A start at or past the end is rejected with the real duration.
    let error = tool
        .execute(json!({"path": "tone.wav", "start_secs": 1.5}))
        .await
        .unwrap_err();
    assert!(error.contains("at or past the end"), "{error}");
}

#[tokio::test]
async fn read_audio_does_not_claim_full_coverage_when_the_audio_track_is_shorter() {
    let _guard = lock_media_tests().await;
    if !require_media("read_audio_does_not_claim_full_coverage_when_the_audio_track_is_shorter") {
        return;
    }
    let Some(clip) = synthetic_short_audio_video() else {
        eprintln!("ffmpeg could not synthesize a short-audio container; skipping that check");
        return;
    };
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("short-audio.mp4"), &clip).unwrap();
    let tool = audio_tool(&temp);
    let output = tool
        .execute(json!({"path": "short-audio.mp4"}))
        .await
        .unwrap();
    assert_eq!(output.audios.len(), 1);
    // The requested range reaches the 3 s container end, but the decoded WAV
    // is ~1 s: the result must report both and never claim full coverage.
    assert!(
        output
            .content
            .contains("requested 0.000s..3.000s of container duration 3.000s"),
        "{}",
        output.content
    );
    let stored =
        std::fs::read(temp.path().join("audio-store").join(&output.audios[0].hash)).unwrap();
    let wav = crate::agent::inspect_audio(&stored, "audio/wav").unwrap();
    assert!(
        (0.9..=1.1).contains(&wav.duration_secs),
        "{:?}",
        wav.duration_secs
    );
    assert!(
        output
            .content
            .contains(&format!("decoded WAV {:.3}s", wav.duration_secs)),
        "{}",
        output.content
    );
    assert!(
        output.content.contains("shorter than the requested"),
        "{}",
        output.content
    );
    assert!(
        !output.content.contains("whole source"),
        "{}",
        output.content
    );
}

#[tokio::test]
async fn read_audio_reads_a_videos_audio_track_and_read_video_does_not_analyze_audio() {
    let _guard = lock_media_tests().await;
    let test = "read_audio_reads_a_videos_audio_track_and_read_video_does_not_analyze_audio";
    let Some(mp4) = synthetic_av_mp4(test) else {
        return;
    };
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("clip.mp4"), &mp4).unwrap();
    let audio = audio_tool(&temp);

    let output = audio
        .execute(json!({"path": "clip.mp4", "metadata_only": true}))
        .await
        .unwrap();
    assert!(
        output.content.contains("audio track of a video"),
        "{}",
        output.content
    );
    assert!(
        output.content.contains("frames are NOT analyzed"),
        "{}",
        output.content
    );

    let output = audio.execute(json!({"path": "clip.mp4"})).await.unwrap();
    assert_eq!(output.audios.len(), 1);
    assert!(output.images.is_empty());
    assert!(
        output.content.contains("audio track: yes"),
        "{}",
        output.content
    );
    let stored =
        std::fs::read(temp.path().join("audio-store").join(&output.audios[0].hash)).unwrap();
    assert!(crate::agent::inspect_audio(&stored, "audio/wav").is_ok());

    // read_video reports whether audio exists and never analyzes it.
    let video = video_tool(&temp);
    let output = video
        .execute(json!({"path": "clip.mp4", "metadata_only": true}))
        .await
        .unwrap();
    assert!(output.images.is_empty());
    assert!(output.content.contains("64x48"), "{}", output.content);
    assert!(
        output.content.contains(
            "audio track: yes (audio was NOT analyzed here; use `read_audio` to extract it)"
        ),
        "{}",
        output.content
    );

    // A video without an audio track is reported truthfully by both tools.
    if let Some(silent) = synthetic_video("mp4", false) {
        std::fs::write(temp.path().join("silent.mp4"), &silent).unwrap();
        let error = audio
            .execute(json!({"path": "silent.mp4"}))
            .await
            .unwrap_err();
        assert!(error.contains("has no audio track"), "{error}");
        let output = video
            .execute(json!({"path": "silent.mp4", "metadata_only": true}))
            .await
            .unwrap();
        assert!(
            output.content.contains("audio track: none"),
            "{}",
            output.content
        );
    }

    // An audio-only file is not a video.
    std::fs::write(temp.path().join("tone.wav"), synthetic_wav(0.5)).unwrap();
    let error = video
        .execute(json!({"path": "tone.wav", "metadata_only": true}))
        .await
        .unwrap_err();
    assert!(error.contains("has no video stream"), "{error}");
}

#[tokio::test]
async fn read_video_extracts_requested_and_default_frames() {
    let _guard = lock_media_tests().await;
    let test = "read_video_extracts_requested_and_default_frames";
    let Some(mp4) = synthetic_av_mp4(test) else {
        return;
    };
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("clip.mp4"), &mp4).unwrap();
    let tool = video_tool(&temp);
    let image_store = temp.path().join("image-store");

    let output = tool
        .execute(json!({"path": "clip.mp4", "timestamps": [0.1, 0.7]}))
        .await
        .unwrap();
    assert_eq!(output.images.len(), 2);
    assert!(output.audios.is_empty());
    for image in &output.images {
        assert_eq!(image.mime, "image/png");
        let png = std::fs::read(image_store.join(&image.hash)).unwrap();
        assert_eq!(crate::agent::image_sha256(&png), image.hash);
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert!(png.len() <= IMAGE_MAX_BYTES);
    }
    assert!(
        output
            .content
            .contains("requested t=0.100s: attached image 1"),
        "{}",
        output.content
    );
    assert!(
        output
            .content
            .contains("requested t=0.700s: attached image 2"),
        "{}",
        output.content
    );

    // Default sampling: a few evenly spread frames (still bounded), paired
    // with the audio-track statement.
    let output = tool.execute(json!({"path": "clip.mp4"})).await.unwrap();
    assert_eq!(output.images.len(), DEFAULT_FRAMES);
    assert_eq!(output.content.lines().count(), 1 + DEFAULT_FRAMES);
    assert!(
        output.content.contains("audio track: yes"),
        "{}",
        output.content
    );

    // A timestamp at or past the end is rejected with the real duration:
    // sampling requires 0 <= t < duration.
    for past in [5.0, 1.0] {
        let error = tool
            .execute(json!({"path": "clip.mp4", "timestamps": [past]}))
            .await
            .unwrap_err();
        assert!(error.contains("must be less than"), "{past}: {error}");
    }
}

#[tokio::test]
async fn read_video_and_audio_accept_a_video_reference_from_the_video_cache() {
    let _guard = lock_media_tests().await;
    let test = "read_video_and_audio_accept_a_video_reference_from_the_video_cache";
    let Some(mp4) = synthetic_av_mp4(test) else {
        return;
    };
    let temp = tempfile::tempdir().unwrap();
    let video_store = temp.path().join("video-store");
    let part = crate::video::store_video_at(Some(&video_store), &mp4, "video/mp4")
        .await
        .unwrap();
    assert_eq!(part.hash, video::video_sha256(&mp4));
    assert!(video_store.join(&part.hash).is_file());
    // Dedupe is content-addressed and the cached bytes re-verify.
    let again = crate::video::store_video_at(Some(&video_store), &mp4, "video/mp4")
        .await
        .unwrap();
    assert_eq!(again, part);
    assert_eq!(
        video::load_video_bytes(Some(&video_store), &part.hash).unwrap(),
        mp4
    );

    let video = video_tool(&temp);
    let output = video
        .execute_with_media(
            json!({"video": 1, "timestamps": [0.2]}),
            &[],
            std::slice::from_ref(&part),
        )
        .await
        .unwrap();
    assert_eq!(output.images.len(), 1);
    assert!(
        output.content.starts_with("[video read: video #1]"),
        "{}",
        output.content
    );

    let audio = audio_tool(&temp);
    let output = audio
        .execute_with_media(json!({"video": 1}), &[], std::slice::from_ref(&part))
        .await
        .unwrap();
    assert_eq!(output.audios.len(), 1);
    assert!(
        output.content.starts_with("[audio read: video #1]"),
        "{}",
        output.content
    );

    // Out-of-range reference and a corrupt cache entry are refused.
    let error = video
        .execute_with_media(json!({"video": 2}), &[], std::slice::from_ref(&part))
        .await
        .unwrap_err();
    assert!(error.contains("out of range"), "{error}");
    std::fs::write(video_store.join(&part.hash), b"tampered").unwrap();
    let error = video
        .execute_with_media(json!({"video": 1}), &[], std::slice::from_ref(&part))
        .await
        .unwrap_err();
    assert!(error.contains("corrupt"), "{error}");
}

#[tokio::test]
async fn store_video_validates_real_media_and_refuses_non_video() {
    let _guard = lock_media_tests().await;
    let test = "store_video_validates_real_media_and_refuses_non_video";
    let Some(mp4) = synthetic_av_mp4(test) else {
        return;
    };
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("videos");

    // The declared MIME must match the container magic.
    let error = crate::video::store_video_at(Some(&store), &mp4, "video/webm")
        .await
        .unwrap_err();
    assert!(
        error.contains("does not match the container magic"),
        "{error}"
    );

    // A WAV declared as a video fails magic before probing.
    let error = crate::video::store_video_at(Some(&store), &synthetic_wav(0.2), "video/mp4")
        .await
        .unwrap_err();
    assert!(
        error.contains("not a supported MP4/MOV/WebM/MKV container"),
        "{error}"
    );

    // An audio-only MP4 has video/mp4 magic but no real video stream.
    if let Some(audio_only) = synthetic_audio_only_mp4() {
        let error = crate::video::store_video_at(Some(&store), &audio_only, "video/mp4")
            .await
            .unwrap_err();
        assert!(error.contains("no real video stream"), "{error}");
    } else {
        eprintln!("ffmpeg could not synthesize an audio-only MP4; skipping that check");
    }

    // A bare ftyp header passes magic but fails the probe.
    let error = crate::video::store_video_at(Some(&store), &ftyp_bytes(b"isom"), "video/mp4")
        .await
        .unwrap_err();
    assert!(error.contains("probe failed"), "{error}");

    // A genuine video is cached content-addressed; identical bytes dedupe and
    // a corrupt entry is repaired by the next store.
    let part = crate::video::store_video_at(Some(&store), &mp4, "video/mp4")
        .await
        .unwrap();
    assert_eq!(part.mime, "video/mp4");
    assert_eq!(part.hash, video::video_sha256(&mp4));
    let cached = store.join(&part.hash);
    assert_eq!(std::fs::read(&cached).unwrap(), mp4);
    let again = crate::video::store_video_at(Some(&store), &mp4, "video/mp4")
        .await
        .unwrap();
    assert_eq!(again, part);
    std::fs::write(&cached, b"corrupt").unwrap();
    let repaired = crate::video::store_video_at(Some(&store), &mp4, "video/mp4")
        .await
        .unwrap();
    assert_eq!(repaired, part);
    assert_eq!(std::fs::read(&cached).unwrap(), mp4);

    // MOV, MKV, and WebM are accepted under their own container MIME (a
    // container ffmpeg cannot synthesize here is skipped visibly).
    for (container, mime) in [
        ("mov", "video/quicktime"),
        ("mkv", "video/x-matroska"),
        ("webm", "video/webm"),
    ] {
        let Some(bytes) = synthetic_video(container, false) else {
            eprintln!("ffmpeg could not synthesize a {container} fixture; skipping that check");
            continue;
        };
        let part = crate::video::store_video_at(Some(&store), &bytes, mime)
            .await
            .unwrap();
        assert_eq!(part.mime, mime, "{container}");
        assert_eq!(part.hash, video::video_sha256(&bytes), "{container}");
    }

    // A symlink planted at the content address is replaced without being
    // followed: the link target is never written through, and the entry
    // becomes the real content-addressed file.
    #[cfg(unix)]
    {
        let victim = temp.path().join("victim");
        std::fs::write(&victim, b"victim-bytes").unwrap();
        std::fs::remove_file(&cached).unwrap();
        std::os::unix::fs::symlink(&victim, &cached).unwrap();
        let replaced = crate::video::store_video_at(Some(&store), &mp4, "video/mp4")
            .await
            .unwrap();
        assert_eq!(replaced, part);
        assert_eq!(
            std::fs::read(&victim).unwrap(),
            b"victim-bytes".to_vec(),
            "the symlink target must never be written through"
        );
        assert!(
            !std::fs::symlink_metadata(&cached)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            video::load_video_bytes(Some(&store), &part.hash).unwrap(),
            mp4
        );
    }
}
