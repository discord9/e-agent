#!/usr/bin/env python3
"""Acceptance for the real ChatGPT subscription `gpt-6.3-astra` media path.

Default (offline): checks local synthesis tools and synthesizes/validates the
synthetic audio/video fixtures. No network, server, build, login or credential
read happens.

`--live`: builds this checkout's `e-agent` binary, writes a temporary config
that defines a `gpt-6.3-astra` profile with `vision = true` and `audio = true`
and overlays it read-only over the global config.toml path inside a private
bwrap mount namespace (the user's config file is never read, created or
modified), starts the real local `e-agent --serve` entry point on a temp
workspace (global agents/ and skills/ real directories are shadowed by empty
tmpfs mounts; no host file is created and symlinked dirs are not mounted),
and reuses the existing e-agent ChatGPT login at its real default path through
the client itself (the script only stats auth.json, never opens, copies or
logs it, and never logs in). It then drives real turns through the product
HTTP API:

  1. manual audio upload (`POST /api/sessions/{id}/prompt` `audios[]`) and a
     spoken four-digit answer;
  2. an uploaded video whose four 1.2 s slots split the passcode between
     time-aligned frame digits (slots 1/3) and spoken digits (slots 2/4); the
     model must proactively call `read_video` and `read_audio` and combine
     both in time order;
  3. a real `delegate` subagent that itself calls `read_video` and
     `read_audio` on a workspace clip and answers in time order.

Passcodes exist only in this driver's memory: they are not written to file
names, prompts, or tool text. Evidence is asserted from the persisted session
history (actual tool calls/results, cached media, final answers) and any
failure exits non-zero. There is no mock provider fallback. The temp run
directory and server process are always bounded and cleaned up.

Requirements / limits:
- Linux with the fixed /usr/bin/{bwrap,ffmpeg,ffprobe,ldd}; ffmpeg must have
  the `flite` and `drawtext` filters and a TrueType font must exist; cargo
  builds this checkout.
- An existing e-agent ChatGPT login at the client's default auth.json path
  and an existing global config.toml path are required. Both are only stat'ed
  by this script. The temp config is bind-mounted read-only over that path
  inside a private bwrap namespace, so the host config is neither read nor
  written; if no config.toml exists, --live refuses instead of creating one.
- The client may refresh the login normally (the real auth directory is
  writable inside the namespace). The temporary profile is used by the web
  summarizer too, so a live run makes a few extra real subscription calls.
- The default offline mode verifies local synthesis/preconditions only; it
  cannot prove subscription audio/vision behavior.
- `--live` prints content-free progress lines while waiting (status, entry
  counts, user/assistant/tool presence) and fails the first turn early when
  nothing progresses for 120 s by default (`--no-progress-timeout` extends it).
"""
from __future__ import annotations

import argparse
import array
import base64
import hashlib
import json
import os
import re
import secrets
import shutil
import signal
import socket
import stat
import subprocess
import sys
import tempfile
import time
import unicodedata
import urllib.error
import urllib.request
import wave
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
FFMPEG = "/usr/bin/ffmpeg"
FFPROBE = "/usr/bin/ffprobe"
BWRAP = "/usr/bin/bwrap"
LDD = "/usr/bin/ldd"
PNG_SIG = b"\x89PNG\r\n\x1a\n"

DIGIT_WORDS = (
    "zero", "one", "two", "three", "four",
    "five", "six", "seven", "eight", "nine",
)
SLOT_SECONDS = 1.2
SLOT_COUNT = 4
CLIP_SECONDS = SLOT_SECONDS * SLOT_COUNT
TIMESTAMPS = (0.6, 1.8, 3.0, 4.2)
SAMPLE_RATE = 16000
FONT_CANDIDATES = (
    "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
    "/usr/share/fonts/truetype/freefont/FreeSansBold.ttf",
    "/usr/share/fonts/truetype/lato/Lato-Bold.ttf",
)
PROVIDER_NAME_RE = re.compile(r"^[A-Za-z0-9_-]+$")
SESSION_STATUSES = frozenset({"Idle", "Busy", "Compacting", "WaitingInput", "Finished"})


class AcceptanceError(RuntimeError):
    """A live acceptance failure (exit non-zero)."""


class FatalError(AcceptanceError):
    """A non-retryable error inside a wait loop."""


class CheckFailed(FatalError):
    pass


class ApiError(Exception):
    """An API/HTTP failure; `status` is None for a transport error."""

    def __init__(self, message: str, status: int | None = None):
        super().__init__(message)
        self.status = status


# ---------------------------------------------------------------------------
# Sanitizing and helpers
# ---------------------------------------------------------------------------

def redact_text(text: str, extra_secrets=()) -> str:
    if not text:
        return ""
    out = text
    for secret in extra_secrets:
        if secret:
            out = out.replace(secret, "<redacted>")
    out = re.sub(r"(?i)(bearer\s+)[A-Za-z0-9._~+/=-]+", r"\1<redacted>", out)
    out = re.sub(r"(?i)(token\s*[:=]\s*)[A-Za-z0-9._~+/=-]+", r"\1<redacted>", out)
    out = re.sub(r"\beyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\b",
                 "<redacted-jwt>", out)
    out = re.sub(r"\bsk-[A-Za-z0-9_-]{8,}\b", "<redacted-key>", out)
    return out


def tail_text(text: str, limit: int = 1200, extra_secrets=()) -> str:
    cleaned = redact_text(text, extra_secrets).strip()
    if len(cleaned) <= limit:
        return cleaned
    return "…" + cleaned[-limit:]


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def file_sha256(path: Path) -> str:
    return sha256_bytes(path.read_bytes())


def free_port() -> int:
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def run_checked(cmd, *, timeout: int = 60) -> subprocess.CompletedProcess:
    try:
        result = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout)
    except subprocess.TimeoutExpired as exc:
        raise AcceptanceError(f"{Path(cmd[0]).name} timed out after {timeout}s") from exc
    if result.returncode != 0:
        detail = tail_text(result.stderr or result.stdout or "", 600)
        raise AcceptanceError(
            f"{Path(cmd[0]).name} failed ({result.returncode}): {detail}"
        )
    return result


# ---------------------------------------------------------------------------
# Runtime tool / font checks
# ---------------------------------------------------------------------------

def find_font():
    for candidate in FONT_CANDIDATES:
        path = Path(candidate)
        if path.is_file():
            return path
    fonts_root = Path("/usr/share/fonts")
    if fonts_root.is_dir():
        for path in sorted(fonts_root.rglob("*.ttf")):
            name = path.name.lower()
            if "sans" in name or "dejavu" in name:
                if not any(ch in str(path) for ch in ":',\\ "):
                    return path
    return None


def self_test_bwrap_overlay():
    """Prove bwrap can hide one existing file behind another read-only file
    without touching the host file, and that the host file stays unchanged."""
    try:
        with tempfile.TemporaryDirectory(prefix="astra-bwrap-check-") as td:
            root = Path(td)
            cfg_dir = root / "conf/e-agent"
            cfg_dir.mkdir(parents=True)
            real = cfg_dir / "config.toml"
            real.write_text("real\n", encoding="utf-8")
            overlay = root / "overlay.toml"
            overlay.write_text("overlay\n", encoding="utf-8")
            proc = subprocess.run([
                BWRAP, "--ro-bind", "/", "/", "--dev", "/dev", "--proc", "/proc",
                "--bind", str(root), str(root),
                "--bind", str(cfg_dir), str(cfg_dir),
                "--ro-bind", str(overlay), str(real),
                "/bin/sh", "-c", 'cat "$1"', "sh", str(real),
            ], capture_output=True, text=True, timeout=30)
            ok = (proc.returncode == 0 and proc.stdout.strip() == "overlay"
                  and real.read_text(encoding="utf-8") == "real\n")
            if ok:
                return True, ""
            return False, tail_text(proc.stderr or proc.stdout, 300)
    except Exception as exc:  # noqa: BLE001
        return False, type(exc).__name__


def check_runtime_tools() -> dict:
    result = {
        "errors": [],
        "details": {},
        "font": None,
        "filters": {},
        "bwrap_overlay": False,
        "cargo": shutil.which("cargo") or os.environ.get("CARGO"),
    }
    if not sys.platform.startswith("linux"):
        result["errors"].append("media decoding is Linux-only (bwrap/ffmpeg/ffprobe fixed paths)")
    for path in (FFMPEG, FFPROBE, BWRAP, LDD):
        ok = os.path.isfile(path) and os.access(path, os.X_OK)
        result["details"][path] = ok
        if not ok:
            result["errors"].append(f"missing or non-executable {path}")
    if os.path.isfile(FFMPEG) and os.access(FFMPEG, os.X_OK):
        try:
            proc = subprocess.run(
                [FFMPEG, "-hide_banner", "-filters"],
                capture_output=True, text=True, timeout=30,
            )
            text = proc.stdout + proc.stderr
            has_flite = re.search(r"\bflite\b", text) is not None
            has_drawtext = re.search(r"\bdrawtext\b", text) is not None
            result["filters"] = {"flite": has_flite, "drawtext": has_drawtext}
            if proc.returncode != 0:
                result["errors"].append("ffmpeg -filters failed")
            elif not has_flite:
                result["errors"].append("ffmpeg has no flite audio filter")
            elif not has_drawtext:
                result["errors"].append("ffmpeg has no drawtext video filter")
        except Exception as exc:  # noqa: BLE001
            result["errors"].append(f"cannot inspect ffmpeg filters: {type(exc).__name__}")
    overlay_ok, overlay_detail = self_test_bwrap_overlay()
    result["bwrap_overlay"] = overlay_ok
    if not overlay_ok:
        result["errors"].append("bwrap cannot overlay the temporary config safely: " + overlay_detail)
    font = find_font()
    result["font"] = font
    if font is None:
        result["errors"].append("no usable TrueType font found for drawtext")
    if not result["cargo"]:
        result["errors"].append("cargo not found in PATH")
    if not (ROOT / "Cargo.toml").is_file():
        result["errors"].append(f"Cargo.toml not found under {ROOT}")
    return result


# ---------------------------------------------------------------------------
# Synthetic media
# ---------------------------------------------------------------------------

def distinct_codes(count: int = 3) -> tuple[str, ...]:
    codes: list[str] = []
    while len(codes) < count:
        code = secrets.choice("123456789") + "".join(
            secrets.choice("0123456789") for _ in range(3)
        )
        if code not in codes:
            codes.append(code)
    return tuple(codes)


def _wave_info(path: Path) -> dict:
    with wave.open(str(path), "rb") as handle:
        frames = handle.getnframes()
        rate = handle.getframerate()
        return {
            "channels": handle.getnchannels(),
            "sample_width": handle.getsampwidth(),
            "sample_rate": rate,
            "frames": frames,
            "duration": frames / rate if rate else 0.0,
        }


def _slot_pcm_frames(path: Path) -> bytes:
    with wave.open(str(path), "rb") as handle:
        rate = handle.getframerate()
        if (handle.getnchannels(), handle.getsampwidth(), rate) != (1, 2, SAMPLE_RATE):
            raise AcceptanceError(
                f"{path.name}: expected 16 kHz mono 16-bit PCM, got "
                f"{rate} Hz {handle.getnchannels()} ch {handle.getsampwidth()} B"
            )
        frames = handle.readframes(handle.getnframes())
    target = int(SAMPLE_RATE * SLOT_SECONDS) * 2
    if len(frames) < target:
        frames += b"\x00" * (target - len(frames))
    return frames[:target]


def _make_silence_slot(path: Path) -> None:
    run_checked([
        FFMPEG, "-y", "-v", "error",
        "-f", "lavfi", "-i", "anullsrc=r=16000:cl=mono",
        "-t", f"{SLOT_SECONDS}", "-ar", "16000", "-ac", "1",
        "-c:a", "pcm_s16le", str(path),
    ])


def _make_spoken_slot(path: Path, word: str) -> None:
    run_checked([
        FFMPEG, "-y", "-v", "error",
        "-f", "lavfi", "-i", f"flite=text='{word}'",
        "-af",
        f"aresample={SAMPLE_RATE},aformat=channel_layouts=mono,"
        f"apad=whole_dur={SLOT_SECONDS},atrim=duration={SLOT_SECONDS}",
        "-ar", "16000", "-ac", "1", "-c:a", "pcm_s16le", str(path),
    ])


def _make_manual_audio(path: Path, code: str) -> None:
    text = ". ".join(DIGIT_WORDS[int(d)] for d in code) + "."
    run_checked([
        FFMPEG, "-y", "-v", "error",
        "-f", "lavfi", "-i", f"flite=text='{text}'",
        "-af", f"aresample={SAMPLE_RATE},aformat=channel_layouts=mono",
        "-ar", "16000", "-ac", "1", "-c:a", "pcm_s16le", str(path),
    ])


def _concat_slots(slot_paths, out_path: Path) -> None:
    with wave.open(str(out_path), "wb") as out:
        out.setnchannels(1)
        out.setsampwidth(2)
        out.setframerate(SAMPLE_RATE)
        for slot in slot_paths:
            out.writeframes(_slot_pcm_frames(slot))
    info = _wave_info(out_path)
    expected = int(SAMPLE_RATE * CLIP_SECONDS)
    if info["frames"] != expected:
        raise AcceptanceError(f"concatenated audio has {info['frames']} frames, expected {expected}")


def _video_filter(font: Path, chars) -> str:
    parts = []
    for index, char in enumerate(chars):
        color = "white" if char != "?" else "yellow"
        start = index * SLOT_SECONDS
        end = (index + 1) * SLOT_SECONDS
        parts.append(
            f"drawtext=fontfile={font}:text='{char}':fontsize=200:"
            f"fontcolor={color}:x=(w-text_w)/2:y=(h-text_h)/2:"
            f"enable='gte(t,{start:.1f})*lt(t,{end:.1f})'"
        )
    return ",".join(parts)


def synthesize_joint_clip(out_path: Path, code: str, work_dir: Path, font: Path) -> None:
    """Four 1.2 s slots: frames show digits for slots 1 and 3 (? for 2/4),
    audio is silent for slots 1 and 3 and speaks digits for slots 2 and 4."""
    visual = (code[0], "?", code[2], "?")
    spoken = (None, code[1], None, code[3])
    with tempfile.TemporaryDirectory(prefix="astra-joint-", dir=str(work_dir)) as td:
        tmp = Path(td)
        slots = []
        for index, digit in enumerate(spoken):
            slot = tmp / f"slot{index}.wav"
            if digit is None:
                _make_silence_slot(slot)
            else:
                _make_spoken_slot(slot, DIGIT_WORDS[int(digit)])
            slots.append(slot)
        audio = tmp / "av.wav"
        _concat_slots(slots, audio)
        visuals = tmp / "visual.mp4"
        run_checked([
            FFMPEG, "-y", "-v", "error",
            "-f", "lavfi", "-i", "color=c=0x102030:s=480x360:r=10:d=4.8",
            "-vf", _video_filter(font, visual),
            "-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p",
            str(visuals),
        ])
        run_checked([
            FFMPEG, "-y", "-v", "error",
            "-i", str(visuals), "-i", str(audio),
            "-c:v", "copy", "-c:a", "aac", "-b:a", "64k", "-shortest",
            str(out_path),
        ])


def _ffprobe_json(path: Path) -> dict:
    proc = run_checked([
        FFPROBE, "-v", "error", "-print_format", "json",
        "-show_format", "-show_streams", str(path),
    ], timeout=30)
    return json.loads(proc.stdout)


def _slot_energies(wav_path: Path) -> list[dict]:
    with wave.open(str(wav_path), "rb") as handle:
        rate = handle.getframerate()
        channels = handle.getnchannels()
        width = handle.getsampwidth()
        raw = handle.readframes(handle.getnframes())
    if (channels, width, rate) != (1, 2, SAMPLE_RATE):
        raise AcceptanceError(f"{wav_path.name}: expected 16 kHz mono 16-bit PCM")
    samples = array.array("h")
    samples.frombytes(raw)
    if sys.byteorder != "little":
        samples.byteswap()
    energies = []
    for index in range(SLOT_COUNT):
        start = int((index * SLOT_SECONDS + 0.1) * rate)
        end = min(len(samples), int(((index + 1) * SLOT_SECONDS - 0.1) * rate))
        segment = samples[start:end]
        if not segment:
            energies.append({"rms": 0.0, "peak": 0})
            continue
        rms = (sum(value * value for value in segment) / len(segment)) ** 0.5
        energies.append({"rms": round(rms, 1), "peak": max(abs(v) for v in segment)})
    return energies


def validate_joint_clip(path: Path, work_dir: Path) -> dict:
    probe = _ffprobe_json(path)
    streams = probe.get("streams") or []
    video = next((s for s in streams if s.get("codec_type") == "video"), None)
    audio = next((s for s in streams if s.get("codec_type") == "audio"), None)
    if video is None or audio is None:
        raise AcceptanceError(f"{path.name}: expected video and audio streams")
    if (video.get("width"), video.get("height")) != (480, 360):
        raise AcceptanceError(f"{path.name}: unexpected frame size {video.get('width')}x{video.get('height')}")
    if audio.get("codec_name") != "aac" or int(audio.get("sample_rate", 0)) != SAMPLE_RATE:
        raise AcceptanceError(f"{path.name}: unexpected audio stream {audio.get('codec_name')}/{audio.get('sample_rate')}")
    duration = float((probe.get("format") or {}).get("duration") or 0)
    if not 4.5 <= duration <= 5.2:
        raise AcceptanceError(f"{path.name}: unexpected duration {duration}")

    with tempfile.TemporaryDirectory(prefix="astra-validate-", dir=str(work_dir)) as td:
        tmp = Path(td)
        decoded = tmp / "decoded.wav"
        run_checked([
            FFMPEG, "-y", "-v", "error", "-i", str(path),
            "-vn", "-ac", "1", "-ar", str(SAMPLE_RATE), "-c:a", "pcm_s16le",
            str(decoded),
        ])
        energies = _slot_energies(decoded)
        for index in (0, 2):
            if energies[index]["peak"] > 1000 or energies[index]["rms"] > 150:
                raise AcceptanceError(f"{path.name}: silent slot {index + 1} is not silent: {energies[index]}")
        for index in (1, 3):
            if energies[index]["rms"] < 300 or energies[index]["peak"] < 1000:
                raise AcceptanceError(f"{path.name}: spoken slot {index + 1} is silent: {energies[index]}")

        frame_hashes = []
        for index, moment in enumerate(TIMESTAMPS):
            frame = tmp / f"frame{index}.png"
            run_checked([
                FFMPEG, "-y", "-v", "error", "-ss", f"{moment}",
                "-i", str(path), "-frames:v", "1", str(frame),
            ])
            data = frame.read_bytes()
            if not data.startswith(PNG_SIG) or len(data) < 500:
                raise AcceptanceError(f"{path.name}: frame at {moment}s is not a usable PNG")
            frame_hashes.append(sha256_bytes(data))
        if frame_hashes[0] == frame_hashes[1]:
            raise AcceptanceError(f"{path.name}: digit frame 1 looks identical to the ? frame")
        if frame_hashes[2] == frame_hashes[1]:
            raise AcceptanceError(f"{path.name}: digit frame 3 looks identical to the ? frame")
    return {
        "duration": duration,
        "audio_slots": energies,
        "frame_hashes": frame_hashes,
    }


def validate_manual_audio(path: Path) -> dict:
    info = _wave_info(path)
    if (info["channels"], info["sample_width"], info["sample_rate"]) != (1, 2, SAMPLE_RATE):
        raise AcceptanceError(f"{path.name}: expected 16 kHz mono 16-bit PCM")
    if info["duration"] < 0.8:
        raise AcceptanceError(f"{path.name}: audio is unexpectedly short ({info['duration']:.2f}s)")
    with wave.open(str(path), "rb") as handle:
        raw = handle.readframes(handle.getnframes())
    samples = array.array("h")
    samples.frombytes(raw)
    if sys.byteorder != "little":
        samples.byteswap()
    peak = max((abs(v) for v in samples), default=0)
    if peak < 500:
        raise AcceptanceError(f"{path.name}: synthesized audio is silent")
    return {**info, "peak": peak}


def synthesize_media(work_dir: Path, codes, font=None) -> dict:
    if len(codes) != 3 or any(not (len(c) == 4 and c.isdigit()) for c in codes):
        raise ValueError("expected three four-digit codes")
    work_dir.mkdir(parents=True, exist_ok=True)
    font = font or find_font()
    if font is None:
        raise AcceptanceError("no usable TrueType font for drawtext")
    manual = work_dir / "manual-audio.wav"
    video = work_dir / "video-upload.mp4"
    delegate = work_dir / "delegate-clip.mp4"
    _make_manual_audio(manual, codes[0])
    manual_info = validate_manual_audio(manual)
    synthesize_joint_clip(video, codes[1], work_dir, font)
    video_info = validate_joint_clip(video, work_dir)
    synthesize_joint_clip(delegate, codes[2], work_dir, font)
    delegate_info = validate_joint_clip(delegate, work_dir)
    return {
        "manual": manual,
        "video": video,
        "delegate": delegate,
        "manual_info": manual_info,
        "video_info": video_info,
        "delegate_info": delegate_info,
    }


# ---------------------------------------------------------------------------
# Config / auth preconditions (never reads auth.json content)
# ---------------------------------------------------------------------------

def config_candidates() -> list[Path]:
    paths: list[Path] = []
    xdg = os.environ.get("XDG_CONFIG_HOME")
    if xdg:
        paths.append(Path(xdg) / "e-agent/config.toml")
    home = os.environ.get("HOME")
    if home:
        fallback = Path(home) / ".config/e-agent/config.toml"
        if fallback not in paths:
            paths.append(fallback)
    return paths


def config_dir_path():
    if "XDG_CONFIG_HOME" in os.environ:
        return Path(os.environ.get("XDG_CONFIG_HOME", "")) / "e-agent"
    home = os.environ.get("HOME")
    if not home:
        return None
    return Path(home) / ".config/e-agent"


def real_auth_path():
    config_dir = config_dir_path()
    return config_dir / "auth.json" if config_dir is not None else None


def free_global_config():
    for path in config_candidates():
        if os.path.lexists(path):
            if not path.is_file():
                return path, f"config candidate {path} is not a regular file"
            return path, None
    return None, "no global e-agent config.toml found (checked XDG_CONFIG_HOME and ~/.config/e-agent)"


def stat_fingerprint(path: Path) -> dict:
    st = path.stat()
    return {"dev": st.st_dev, "ino": st.st_ino, "size": st.st_size, "mtime_ns": st.st_mtime_ns}


def inspect_account_preconditions(provider_override=None) -> dict:
    result = {
        "errors": [],
        "provider": None,
        "profile": None,
        "config_path": None,
        "config_stat": None,
        "auth_path": None,
        "auth_dir": None,
        "auth_present": False,
        "shadow_dirs": [],
    }
    config_path, config_error = free_global_config()
    if config_error:
        result["errors"].append(config_error)
    else:
        result["config_path"] = str(config_path)
        try:
            result["config_stat"] = stat_fingerprint(config_path)
        except OSError as exc:
            result["errors"].append(f"cannot stat global config {config_path}: {type(exc).__name__}")
    provider = provider_override or "chatgpt"
    if not PROVIDER_NAME_RE.match(provider):
        result["errors"].append(f"provider name {provider!r} has unsupported characters")
    else:
        result["provider"] = provider
        result["profile"] = f"{provider}/astra-media-verify"
    auth_path = real_auth_path()
    result["auth_path"] = str(auth_path) if auth_path is not None else None
    # Existence check only: auth.json content is never opened or copied here.
    result["auth_present"] = bool(auth_path is not None and auth_path.is_file())
    if result["auth_present"]:
        result["auth_dir"] = str(auth_path.parent)
        if not auth_path.is_absolute():
            result["errors"].append("ChatGPT auth path is not absolute")
        if not auth_path.parent.is_dir():
            result["errors"].append("ChatGPT auth directory is not a directory")
    else:
        result["errors"].append(
            "ChatGPT login auth file is missing; run e-agent login yourself first "
            "(this script never logs in or reads credentials)"
        )
    config_dir = config_dir_path()
    if config_dir is not None:
        try:
            result["shadow_dirs"] = existing_global_shadow_dirs(config_dir)
        except AcceptanceError as exc:
            result["errors"].append(str(exc))
    if not result["config_path"]:
        result["errors"].append(
            "no existing global config.toml to overlay read-only in the private mount namespace "
            "(the user config is never created or edited)"
        )
    return result


def build_temp_config(provider: str, *, base_url: str | None = None) -> str:
    profile = f"{provider}/astra-media-verify"
    lines = [
        "# Temporary acceptance config, overlaid read-only inside a private mount namespace.",
        f"default = {json.dumps(profile)}",
        "",
        f"[providers.{provider}]",
    ]
    if base_url is None:
        lines.extend([
            "# Uses the real default auth.json path; no credential is copied by this script.",
            'auth = "chatgpt"',
        ])
    else:
        lines.extend([
            "# Credential-free local provider used only for overlay/startup self-tests.",
            f"base_url = {json.dumps(base_url)}",
            'api_format = "responses"',
        ])
    lines.extend([
        "",
        f"[models.{json.dumps(profile)}]",
        'model = "gpt-6.3-astra"',
        "vision = true",
        "audio = true",
        "",
        "[roles]",
        f"main = {json.dumps(profile)}",
        f"subagent = {json.dumps(profile)}",
        f"summarizer = {json.dumps(profile)}",
        "",
        "[session]",
        'backend = "sqlite"',
        "",
        "[sandbox]",
        "enabled = true",
        "",
        "[github]",
        "notifications = false",
        "",
    ])
    return "\n".join(lines)


# ---------------------------------------------------------------------------
# Answer / history helpers
# ---------------------------------------------------------------------------

def answer_matches(text: str, code: str) -> bool:
    """The whole answer must be exactly the four-digit string (outer
    whitespace only): no words, negation, extra digits or other candidates."""
    if not isinstance(text, str) or re.fullmatch(r"[0-9]{4}", code) is None:
        return False
    return unicodedata.normalize("NFKC", text).strip() == code


def last_final_assistant(entries: list[dict]):
    for entry in reversed(entries):
        if entry.get("type") != "message":
            continue
        message = entry.get("message") or {}
        assistant = message.get("Assistant")
        if isinstance(assistant, dict):
            content = assistant.get("content")
            if isinstance(content, str) and content.strip() and not assistant.get("tool_calls"):
                return content
    return None


def first_user_message(entries: list[dict]):
    for entry in entries:
        if entry.get("type") != "message":
            continue
        message = entry.get("message") or {}
        user = message.get("User")
        if isinstance(user, dict):
            return user
    return None


def collect_tool_activity(entries: list[dict]):
    calls = []
    results: dict[str, list[dict]] = {}
    for entry in entries:
        if entry.get("type") != "message":
            continue
        message = entry.get("message") or {}
        assistant = message.get("Assistant")
        if isinstance(assistant, dict):
            for call in assistant.get("tool_calls") or []:
                raw_args = call.get("arguments")
                parsed = None
                if isinstance(raw_args, str):
                    try:
                        parsed = json.loads(raw_args)
                    except (ValueError, TypeError):
                        parsed = None
                calls.append({
                    "id": call.get("id"),
                    "name": call.get("name"),
                    "args": parsed,
                    "raw": raw_args,
                })
        tool = message.get("Tool")
        if isinstance(tool, dict):
            results.setdefault(tool.get("call_id"), []).append(tool)
    return calls, results


def source_matches(args, key: str, value) -> bool:
    if not isinstance(args, dict):
        return False
    if key == "path":
        path = args.get("path")
        return isinstance(path, str) and Path(path.replace("\\", "/")).name == value
    actual = args.get(key)
    return isinstance(actual, int) and not isinstance(actual, bool) and actual == value


def find_delegate_tool_result(entries: list[dict]):
    calls, results = collect_tool_activity(entries)
    for call in calls:
        if call["name"] != "delegate":
            continue
        tool = next((t for t in results.get(call["id"], []) if t.get("name") == "delegate"), None)
        if tool is None:
            continue
        if tool.get("is_error"):
            raise FatalError("delegate returned an error")
        content = str(tool.get("content", ""))
        started = re.search(r"started background task (\d+):", content)
        child = re.search(r"subagent session:\s*(sub-[A-Za-z0-9_-]+)", content)
        if started and child:
            return call, tool, int(started.group(1)), child.group(1)
    return None


def find_delegate_completion(entries: list[dict]):
    for entry in entries:
        if entry.get("type") == "background_completion" and entry.get("kind") == "delegate":
            return entry
    return None


def completion_answer_text(output: str) -> str:
    return "\n".join(
        line for line in str(output).splitlines()
        if not line.startswith("subagent session:")
        and not line.startswith("这是子任务证据")
    )


def validate_delegate_parent_tools(entries: list[dict], start_len: int, completion: dict):
    end = None
    for index in range(start_len, len(entries)):
        if entries[index] is completion:
            end = index
            break
    if end is None:
        for index in range(start_len, len(entries)):
            if entries[index] == completion:
                end = index
                break
    if end is None:
        raise FatalError("background_completion entry is not in parent history")
    calls = collect_tool_activity(entries[start_len:end])[0]
    if len(calls) != 1 or calls[0]["name"] != "delegate":
        raise FatalError(
            f"parent must call exactly one tool (delegate) before child completion; got "
            f"{[call['name'] for call in calls]}"
        )
    args = calls[0]["args"] or {}
    if args.get("fork") or args.get("resume"):
        raise FatalError("delegate fork/resume is not allowed")
    return calls[0]


def validate_child_history(entries: list[dict], expected_task: str, codes=()) -> None:
    users = []
    notices = []
    for entry in entries:
        if entry.get("type") == "message":
            message = entry.get("message") or {}
            user = message.get("User")
            if isinstance(user, dict) and isinstance(user.get("content"), str):
                users.append(user["content"])
        elif entry.get("type") == "notice" and isinstance(entry.get("text"), str):
            notices.append(entry["text"])
    if len(users) != 1 or users[0].strip() != expected_task.strip():
        raise FatalError("child must receive exactly one original task User message")
    if any(text.startswith("[agent message from ") for text in notices):
        raise FatalError("child received an [agent message from ...] Notice")
    if any(code in text for text in users for code in codes):
        raise FatalError("child task contains a passcode")


def _validate_cached_png(state_dir: Path, meta: dict) -> None:
    digest = meta.get("hash")
    if not isinstance(digest, str) or meta.get("mime") != "image/png":
        raise FatalError("read_video returned an invalid image reference")
    path = state_dir / "e-agent/images" / digest
    if not path.is_file():
        raise FatalError("read_video image cache entry is missing")
    data = path.read_bytes()
    if not data.startswith(PNG_SIG) or sha256_bytes(data) != digest:
        raise FatalError("read_video image cache entry is not a valid content-addressed PNG")


def _validate_cached_audio(state_dir: Path, meta: dict) -> None:
    digest = meta.get("hash")
    if not isinstance(digest, str) or meta.get("mime") != "audio/wav":
        raise FatalError("read_audio returned an invalid audio reference")
    path = state_dir / "e-agent/audio" / digest
    if not path.is_file():
        raise FatalError("read_audio audio cache entry is missing")
    if file_sha256(path) != digest:
        raise FatalError("read_audio audio cache entry does not match its hash")
    info = _wave_info(path)
    if (info["channels"], info["sample_width"], info["sample_rate"]) != (1, 2, SAMPLE_RATE):
        raise FatalError("read_audio WAV is not 16 kHz mono 16-bit PCM")
    if not 4.0 <= info["duration"] <= 5.0:
        raise FatalError(f"read_audio WAV duration {info['duration']:.2f}s is outside the clip range")


def validate_media_tools(entries: list[dict], state_dir: Path, *, key: str, value,
                         min_frames: int) -> None:
    calls, results = collect_tool_activity(entries)
    for call in calls:
        if call["name"] not in ("read_video", "read_audio") or not source_matches(call["args"], key, value):
            raise FatalError(
                f"unexpected tool call {call['name']!r}; only read_video/read_audio on {key}={value!r} are allowed"
            )
    video_calls = [
        call for call in calls
        if call["name"] == "read_video" and source_matches(call["args"], key, value)
    ]
    audio_calls = [
        call for call in calls
        if call["name"] == "read_audio" and source_matches(call["args"], key, value)
    ]
    if not video_calls:
        raise FatalError(f"read_video was not called with {key}={value!r}")
    if not audio_calls:
        raise FatalError(f"read_audio was not called with {key}={value!r}")
    frames = 0
    for call in video_calls:
        tool = next((t for t in results.get(call["id"], []) if t.get("name") == "read_video"), None)
        if tool is None:
            raise FatalError("read_video tool result is missing")
        if tool.get("is_error"):
            raise FatalError("read_video returned an error")
        if not str(tool.get("content", "")).startswith("[video read:"):
            raise FatalError("read_video result text is not a video read result")
        if tool.get("audios"):
            raise FatalError("read_video unexpectedly attached audio")
        for image in tool.get("images") or []:
            _validate_cached_png(state_dir, image)
            frames += 1
    for call in audio_calls:
        tool = next((t for t in results.get(call["id"], []) if t.get("name") == "read_audio"), None)
        if tool is None:
            raise FatalError("read_audio tool result is missing")
        if tool.get("is_error"):
            raise FatalError("read_audio returned an error")
        if not str(tool.get("content", "")).startswith("[audio read:"):
            raise FatalError("read_audio result text is not an audio read result")
        if tool.get("images"):
            raise FatalError("read_audio unexpectedly attached frames")
        audios = tool.get("audios") or []
        if not audios:
            raise FatalError("read_audio returned no audio attachment")
        for audio in audios:
            _validate_cached_audio(state_dir, audio)
    if frames < min_frames:
        raise FatalError(f"read_video attached only {frames} frame(s), expected at least {min_frames}")


# ---------------------------------------------------------------------------
# Build, server, API
# ---------------------------------------------------------------------------

def cargo_artifact_executable(stdout: str):
    """Extract the e-agent bin executable from cargo --message-format=json."""
    found = None
    for line in stdout.splitlines():
        try:
            message = json.loads(line)
        except (ValueError, TypeError):
            continue
        if message.get("reason") != "compiler-artifact":
            continue
        target = message.get("target") or {}
        executable = message.get("executable")
        if (target.get("name") == "e-agent"
                and "bin" in (target.get("kind") or [])
                and isinstance(executable, str) and executable):
            found = Path(executable)
    return found


def build_e_agent() -> Path:
    cargo = os.environ.get("CARGO") or shutil.which("cargo")
    if not cargo:
        raise AcceptanceError("cargo is not available")
    try:
        proc = subprocess.run(
            [cargo, "build", "--message-format=json", "--bin", "e-agent"],
            cwd=str(ROOT), capture_output=True, text=True, timeout=900,
        )
    except subprocess.TimeoutExpired as exc:
        raise AcceptanceError("cargo build timed out after 900s") from exc
    if proc.returncode != 0:
        raise AcceptanceError("cargo build --bin e-agent failed:\n"
                              + tail_text(proc.stderr or proc.stdout, 1500))
    binary = cargo_artifact_executable(proc.stdout)
    if binary is None:
        raise AcceptanceError("cargo build emitted no e-agent compiler-artifact.executable")
    if not (binary.is_file() and os.access(binary, os.X_OK)):
        raise AcceptanceError(f"built binary not executable: {binary}")
    return binary


def existing_global_shadow_dirs(config_dir: Path) -> list[Path]:
    """Existing real global agents/skills dirs only (never create or follow
    a symlink target; bwrap --tmpfs over a symlink would hide its target).
    A symlinked agents/ is rejected because the product follows
    agents/main.md; a symlinked skills/ is skipped like the product does."""
    found = []
    for name in ("agents", "skills"):
        path = config_dir / name
        try:
            mode = os.lstat(path).st_mode
        except FileNotFoundError:
            continue
        except OSError as exc:
            raise AcceptanceError(f"cannot lstat global {name} dir {path}: {exc}") from None
        if stat.S_ISLNK(mode):
            if name == "agents":
                raise AcceptanceError(
                    f"global agents directory {path} is a symlink; refusing to start "
                    "(the product follows agents/main.md and bwrap cannot shadow a symlink safely)"
                )
            continue
        if stat.S_ISDIR(mode):
            found.append(path)
        elif name == "agents":
            raise AcceptanceError(f"global agents path {path} is not a directory")
    return found


def build_server_command(binary: Path, workspace: Path, profile: str, port: int,
                         run_dir: Path, config_path: Path, auth_dir: Path,
                         temp_config: Path, shadow_dirs=None) -> list[str]:
    if shadow_dirs is None:
        shadow_dirs = existing_global_shadow_dirs(auth_dir)
    cmd = [
        BWRAP, "--die-with-parent",
        "--ro-bind", "/", "/",
        "--dev", "/dev", "--proc", "/proc",
        "--bind", "/tmp", "/tmp",
        "--bind", str(run_dir), str(run_dir),
        "--bind", str(auth_dir), str(auth_dir),
    ]
    for path in shadow_dirs:
        cmd.extend(["--tmpfs", str(path)])
    cmd.extend([
        "--ro-bind", str(temp_config), str(config_path),
        str(binary), "--serve",
        "--host", "127.0.0.1", "--port", str(port),
        "--profile", profile,
        "--workspace", str(workspace),
    ])
    return cmd


class Server:
    def __init__(self, binary: Path, workspace: Path, profile: str, run_dir: Path, env: dict,
                 config_path: Path, auth_dir: Path, temp_config: Path):
        self.binary = binary
        self.workspace = workspace
        self.profile = profile
        self.run_dir = run_dir
        self.env = env
        self.config_path = config_path.resolve()
        self.auth_dir = auth_dir.resolve()
        self.temp_config = temp_config
        self.port = free_port()
        self.state_dir = run_dir / "state"
        self.log_path = run_dir / "server.log"
        self.proc = None
        self.log_handle = None
        self.secrets: list[str] = []

    def start(self):
        self.log_handle = open(self.log_path, "wb")
        # Private mount namespace: the real config.toml path is hidden by the
        # temporary config (read-only), while the real auth directory stays
        # writable so the client refreshes the user's normal login file.
        cmd = build_server_command(
            self.binary, self.workspace, self.profile, self.port,
            self.run_dir, self.config_path, self.auth_dir, self.temp_config,
        )
        self.proc = subprocess.Popen(
            cmd, cwd=str(self.workspace), env=self.env,
            stdout=self.log_handle, stderr=subprocess.STDOUT,
            start_new_session=True,
        )

    def wait_token(self, timeout: float = 30.0) -> str:
        token_path = self.state_dir / "e-agent/server.token"
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            code = self.proc.poll()
            if code is not None:
                raise FatalError(f"e-agent server exited during startup (exit code {code})")
            if token_path.is_file() and token_path.stat().st_size > 0:
                token = token_path.read_text(encoding="utf-8").strip()
                if token:
                    self.secrets = [token]
                    return token
            time.sleep(0.05)
        raise FatalError("timeout waiting for e-agent server token")

    def stop(self) -> bool:
        ok = True
        if self.proc is not None and self.proc.poll() is None:
            try:
                os.killpg(self.proc.pid, signal.SIGTERM)
            except (ProcessLookupError, PermissionError):
                pass
            try:
                self.proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                try:
                    os.killpg(self.proc.pid, signal.SIGKILL)
                except (ProcessLookupError, PermissionError):
                    pass
                try:
                    self.proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    pass
            if self.proc.poll() is None:
                ok = False
        if self.log_handle is not None:
            try:
                self.log_handle.close()
            except OSError:
                ok = False
            self.log_handle = None
        return ok


def cleanup_run(server, run_dir: Path) -> list[str]:
    errors = []
    if server is not None:
        try:
            if not server.stop():
                pid = server.proc.pid if server.proc is not None else "?"
                errors.append(f"e-agent server did not stop (pid {pid})")
        except Exception as exc:  # noqa: BLE001
            errors.append(f"server stop failed: {type(exc).__name__}: {exc}")
    try:
        if run_dir.exists():
            shutil.rmtree(run_dir)
    except OSError as exc:
        errors.append(f"cannot remove run directory: {exc}")
    if run_dir.exists():
        errors.append(f"residual directory: {run_dir}")
    return errors


class Api:
    def __init__(self, base: str, token: str):
        self.base = base.rstrip("/")
        self.token = token
        self.opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))

    def request(self, method: str, path: str, data=None, expect=None, timeout: float = 30.0):
        body = json.dumps(data).encode("utf-8") if data is not None else None
        req = urllib.request.Request(
            self.base + path, data=body, method=method,
            headers={
                "Authorization": "Bearer " + self.token,
                "Content-Type": "application/json",
            },
        )
        try:
            with self.opener.open(req, timeout=timeout) as response:
                raw = response.read()
                if expect is not None and response.status != expect:
                    raise ApiError(
                        f"{method} {path}: expected HTTP {expect}, got {response.status}",
                        response.status,
                    )
                return json.loads(raw) if raw else None
        except urllib.error.HTTPError as exc:
            raise ApiError(f"{method} {path}: HTTP {exc.code}", exc.code) from None
        except urllib.error.URLError as exc:
            kind = (type(exc.reason).__name__
                    if isinstance(exc.reason, BaseException) else "URLError")
            raise ApiError(f"{method} {path}: transport error ({kind})") from None
        except OSError as exc:
            raise ApiError(f"{method} {path}: transport error ({type(exc).__name__})") from None

    def history(self, session_id: str) -> list[dict]:
        response = self.request("GET", f"/api/sessions/{session_id}/history?limit=1000", expect=200)
        if not isinstance(response, dict):
            raise FatalError(
                f"history response for {session_id} is malformed: expected an object, "
                f"got {type(response).__name__}"
            )
        entries = response.get("entries")
        if not isinstance(entries, list):
            raise FatalError(
                f"history response for {session_id} is malformed: expected an entries list"
            )
        for index, entry in enumerate(entries):
            if not isinstance(entry, dict) or not isinstance(entry.get("type"), str):
                raise FatalError(
                    f"history response for {session_id} entry {index} is malformed: "
                    "expected an object with a string type"
                )
            if entry["type"] == "message" and not isinstance(entry.get("message"), dict):
                raise FatalError(
                    f"history response for {session_id} entry {index} is malformed: "
                    "message entry without a message object"
                )
        return entries

    def session_status(self, session_id: str):
        """Allowlisted list status for one session (None when unlisted/unknown)."""
        sessions = self.request("GET", "/api/sessions", expect=200)
        if not isinstance(sessions, list):
            raise FatalError(
                "sessions list response is malformed: expected a list, "
                f"got {type(sessions).__name__}"
            )
        for meta in sessions:
            if isinstance(meta, dict) and meta.get("id") == session_id:
                status = meta.get("status")
                return status if status in SESSION_STATUSES else None
        return None

    def post_prompt(self, session_id: str, payload: dict):
        return self.request("POST", f"/api/sessions/{session_id}/prompt", payload, expect=202)


def wait_for(label: str, fn, *, timeout: float, server: Server | None = None,
             allow_missing: bool = False, stall_timeout: float | None = None,
             progress=None, progress_interval: float = 10.0, clock=None, sleep=None):
    """Poll `fn()` until it returns a truthy value.

    Only transport failures (ApiError without a status) and — with
    `allow_missing` — HTTP 404 are retried; any other API error fails
    immediately and non-API (programming) errors are never swallowed.
    `progress()` returns a content-free allowlisted status line printed at
    once when it changes and every `progress_interval` seconds; a change
    also resets the `stall_timeout` no-progress clock.
    """
    now_fn = clock or time.monotonic
    sleep_fn = sleep or time.sleep
    started = now_fn()
    deadline = started + max(0.1, timeout)
    last_error = None
    last_line = None
    last_change = started
    last_print = started
    while True:
        now = now_fn()
        if now >= deadline:
            break
        if stall_timeout is not None and now - last_change >= stall_timeout:
            suffix = f"; last progress: {last_line}" if last_line else ""
            raise FatalError(
                f"no progress waiting for {label} for {stall_timeout:.0f}s "
                f"({now - started:.0f}s elapsed){suffix}"
            )
        if server is not None and server.proc is not None:
            code = server.proc.poll()
            if code is not None:
                raise FatalError(f"{label}: e-agent server exited (exit code {code})")
        try:
            value = fn()
        except FatalError:
            raise
        except ApiError as exc:
            if exc.status is None or (exc.status == 404 and allow_missing):
                last_error = exc
            else:
                raise FatalError(f"{label}: {exc}") from exc
        else:
            if value:
                return value
        if progress is not None:
            now = now_fn()
            line = progress()
            if line:
                if line != last_line:
                    last_line = line
                    last_change = now
                    print(f"{line} [{now - started:.0f}s]", flush=True)
                    last_print = now
                elif now - last_print >= progress_interval:
                    print(f"{line} [{now - started:.0f}s]", flush=True)
                    last_print = now
        sleep_fn(0.25)
    detail = f": {redact_text(str(last_error))[:300]}" if last_error else ""
    suffix = f"; last progress: {last_line}" if last_line else ""
    raise FatalError(f"timeout waiting for {label} after {timeout:.0f}s{detail}{suffix}")


def wait_progress_facts(entries, start_len: int):
    """Allowlisted, content-free counters over one wait's history slice."""
    if entries is None:
        return None
    window = entries[start_len:]
    facts = {
        "entries": len(entries),
        "new": len(window),
        "user": first_user_message(window) is not None,
        "assistant": 0,
        "tool_calls": 0,
        "tool_results": 0,
        "errors": 0,
    }
    for entry in window:
        kind = entry.get("type")
        if kind == "error":
            facts["errors"] += 1
        elif kind == "message":
            message = entry.get("message")
            if not isinstance(message, dict):
                raise FatalError("history message entry is missing its message object")
            assistant = message.get("Assistant")
            if isinstance(assistant, dict):
                facts["assistant"] += 1
                calls = assistant.get("tool_calls")
                if isinstance(calls, list):
                    facts["tool_calls"] += len(calls)
            if isinstance(message.get("Tool"), dict):
                facts["tool_results"] += 1
    return facts


def wait_progress_line(facts, status, *, history_404: bool = False) -> str:
    safe_status = status if status in SESSION_STATUSES else "unknown"
    if facts is None:
        history = "HTTP 404 (session not visible yet)" if history_404 else "none yet"
        return f"status={safe_status} history={history}"
    return (
        f"status={safe_status} entries={facts['entries']} new={facts['new']} "
        f"user={'yes' if facts['user'] else 'no'} assistant={facts['assistant']} "
        f"tool_calls={facts['tool_calls']} tool_results={facts['tool_results']} "
        f"errors={facts['errors']}"
    )


def classify_session_error(text: str) -> str:
    """Map arbitrary session error text to one fixed allowlisted category."""
    lowered = text.lower()
    if "timed out" in lowered or "timeout" in lowered:
        return "request timeout"
    if "compaction" in lowered:
        return "compaction failure"
    if "model" in lowered or "provider" in lowered or "stream" in lowered:
        return "model/provider failure"
    if "image" in lowered:
        return "image rejection"
    if "audio" in lowered or "video" in lowered:
        return "media rejection"
    if "persist" in lowered:
        return "persistence failure"
    return "harness error"


def wait_status_verdict(status, *, saw_busy: bool, has_output: bool,
                        fail_on_idle_end: bool = True):
    """Reason the session can no longer yield the awaited result, else None."""
    if status == "WaitingInput":
        return "session is waiting for user input that this driver never answers"
    if status == "Finished":
        return "session finished without the expected result"
    if fail_on_idle_end and status == "Idle" and (saw_busy or has_output):
        return "turn ended without the expected result"
    return None


def wait_history(api, session_id: str, start_len: int, label: str, extract, *,
                 timeout: float, server=None, allow_missing: bool = False,
                 stall_timeout: float | None = None, fail_on_idle_end: bool = True,
                 progress_interval: float = 10.0, clock=None, sleep=None):
    """Wait for `extract` over one session's new history entries.

    Progress lines, early failures and timeout summaries carry only
    allowlisted metadata (counts, allowlisted status, elapsed seconds) —
    never message text, media or credentials. An HTTP 404 is retried only
    with `allow_missing` (a subagent session before it is visible), and a
    turn/ session that ended without the awaited result fails immediately.
    `WaitingInput` fails immediately too: this driver never answers a
    question, so that session can never progress.
    """
    state = {
        "entries": None,
        "status": None,
        "status_at": -1e9,
        "status_entries": -1,
        "missing": False,
        "saw_busy": False,
    }

    def refresh_status(entries_len: int):
        now = clock() if clock else time.monotonic()
        if now - state["status_at"] >= 1.0:
            state["status_at"] = now
            state["status_entries"] = entries_len
            try:
                state["status"] = api.session_status(session_id)
            except ApiError:
                state["status"] = None
            if state["status"] in ("Busy", "Compacting"):
                state["saw_busy"] = True
        return state["status"]

    def scan(entries):
        window = entries[start_len:]
        for entry in window:
            if entry.get("type") == "error":
                category = classify_session_error(str(entry.get("text", "")))
                raise FatalError(f"{label}: session error ({category})")
        return extract(window)

    def probe():
        try:
            entries = api.history(session_id)
        except ApiError as exc:
            if exc.status == 404:
                state["missing"] = True
                state["entries"] = None
            raise
        state["missing"] = False
        state["entries"] = entries
        value = scan(entries)
        if value is not None:
            return (entries, value)
        status = refresh_status(len(entries))
        if state["status_entries"] != len(entries):
            # No status sample for this exact history snapshot yet: never
            # judge an ended turn from a stale Idle sample.
            return None
        facts = wait_progress_facts(entries, start_len)
        has_output = bool(
            facts and (facts["assistant"] or facts["tool_calls"] or facts["tool_results"])
        )
        verdict = wait_status_verdict(
            status, saw_busy=state["saw_busy"], has_output=has_output,
            fail_on_idle_end=fail_on_idle_end,
        )
        if not verdict:
            return None
        # The terminal status was sampled AFTER `entries`: re-read history so
        # an answer or error that landed between the two reads is not missed.
        fresh = api.history(session_id)
        state["entries"] = fresh
        value = scan(fresh)
        if value is not None:
            return (fresh, value)
        if len(fresh) != len(entries):
            return None
        raise FatalError(f"{label}: {verdict}; " + wait_progress_line(facts, status))

    def progress():
        entries = state["entries"]
        status = refresh_status(-1 if entries is None else len(entries))
        facts = wait_progress_facts(entries, start_len)
        return f"WAIT {label}: " + wait_progress_line(
            facts, status, history_404=state["missing"]
        )

    return wait_for(label, probe, timeout=timeout, server=server,
                    allow_missing=allow_missing, stall_timeout=stall_timeout,
                    progress=progress, progress_interval=progress_interval,
                    clock=clock, sleep=sleep)


class Checks:
    def __init__(self):
        self.passed = 0

    def expect(self, name: str, ok: bool, detail: str = ""):
        if ok:
            self.passed += 1
            print(f"PASS {name}")
            return
        print(f"FAIL {name}" + (f" — {detail}" if detail else ""))
        raise CheckFailed(name)


# ---------------------------------------------------------------------------
# Live scenario
# ---------------------------------------------------------------------------

def manual_prompt() -> str:
    return (
        "The attached audio clip speaks four digits in order. Listen to it and reply "
        "with only those four digits, with no words, spaces or punctuation."
    )


def video_prompt() -> str:
    return (
        "The attached video is 4.8 seconds long: four consecutive 1.2-second slots in order. "
        "The video frames show the digit for slots 1 and 3 and show ? for slots 2 and 4. "
        "The audio track is silent for slots 1 and 3 and speaks the digits for slots 2 and 4. "
        "Call read_video on the attached video with timestamps [0.6, 1.8, 3.0, 4.2], and call "
        "read_audio on the attached video. Combine the frame digits and spoken digits in time "
        "order (slot 1, slot 2, slot 3, slot 4) and reply with only the four-digit result, no "
        "words or punctuation."
    )


def delegate_child_task() -> str:
    return (
        "In your workspace, inspect clip.mp4. The file is a 4.8-second video with four "
        "consecutive 1.2-second slots in order. The frames show the digit for slots 1 and 3 "
        "and show ? for slots 2 and 4. The audio track is silent for slots 1 and 3 and speaks "
        "the digits for slots 2 and 4. Call read_video(path=\"clip.mp4\", timestamps=[0.6, 1.8, 3.0, 4.2]) "
        "and read_audio(path=\"clip.mp4\") yourself. Combine the digits in time order and reply "
        "with only the four-digit result, no words or punctuation."
    )


def delegate_prompt(workspace: Path) -> str:
    return (
        "Call the delegate tool exactly once with workspace "
        + json.dumps(str(workspace))
        + ", label \"astra-child\", and this task:\n"
        + delegate_child_task()
        + "\nDo not inspect clip.mp4 yourself and do not solve the task. After the delegate "
        "tool returns, reply only \"DELEGATED\"."
    )


def run_live(args) -> int:
    tools = check_runtime_tools()
    if tools["errors"]:
        for error in tools["errors"]:
            print(f"PRECONDITION FAIL: {error}")
        return 2
    pre = inspect_account_preconditions(args.provider)
    if pre["errors"]:
        for error in pre["errors"]:
            print(f"PRECONDITION FAIL: {error}")
        return 2
    provider = pre["provider"]
    profile = pre["profile"]
    config_path = Path(pre["config_path"])
    config_stat = pre["config_stat"]
    print(f"live preconditions: provider={provider} profile={profile} auth=present (not read)")

    try:
        binary = build_e_agent()
    except Exception as exc:  # noqa: BLE001
        print("BUILD FAIL: " + tail_text(str(exc), 1500))
        return 2
    print(f"built {binary}")

    run_dir = Path(tempfile.mkdtemp(prefix="astra-media-verify-")).resolve()
    server = None
    checks = Checks()
    result = 1
    try:
        workspace = run_dir / "workspace"
        workspace.mkdir(parents=True, exist_ok=True)
        for name in ("state", "cache", "tmp"):
            (run_dir / name).mkdir(parents=True, exist_ok=True)
        temp_config = run_dir / "astra-config.toml"
        temp_config.write_text(build_temp_config(provider), encoding="utf-8")

        manual_code, video_code, child_code = distinct_codes(3)
        media = synthesize_media(run_dir / "media", (manual_code, video_code, child_code))
        shutil.copyfile(media["delegate"], workspace / "clip.mp4")
        manual_b64 = base64.b64encode(media["manual"].read_bytes()).decode("ascii")
        video_b64 = base64.b64encode(media["video"].read_bytes()).decode("ascii")
        manual_sha = file_sha256(media["manual"])
        video_sha = file_sha256(media["video"])

        env = os.environ.copy()
        env["XDG_STATE_HOME"] = str(run_dir / "state")
        env["XDG_CACHE_HOME"] = str(run_dir / "cache")
        env["TMPDIR"] = str(run_dir / "tmp")
        env["E_AGENT_GITHUB_NOTIFICATIONS"] = "0"
        # HOME and XDG_CONFIG_HOME stay untouched: inside the private
        # namespace e-agent sees the temporary config overlaid on config.toml
        # and the real default auth.json path for the existing login.

        server = Server(binary, workspace, profile, run_dir, env,
                        config_path=config_path,
                        auth_dir=Path(pre["auth_dir"]),
                        temp_config=temp_config)
        server.start()
        token = server.wait_token(30)
        api = Api(f"http://127.0.0.1:{server.port}", token)
        wait_for("server API readiness",
                 lambda: api.request("GET", "/api/sessions", expect=200) is not None,
                 timeout=30, server=server)
        profiles = api.request("GET", "/api/models", expect=200)
        checks.expect(
            "temporary gpt-6.3-astra vision/audio profile is active",
            isinstance(profiles, list) and profile in profiles,
            f"profile={profile}",
        )
        deadline = time.monotonic() + args.timeout

        def remaining() -> float:
            left = deadline - time.monotonic()
            if left <= 0:
                raise FatalError(f"acceptance timeout after {args.timeout:.0f}s")
            return left

        def create_session(session_id: str):
            api.request("POST", "/api/sessions", {"id": session_id}, expect=201)
            return session_id

        def submit_prompt(session_id: str, payload: dict, label: str):
            api.post_prompt(session_id, payload)
            print(f"prompt accepted (HTTP 202): {label}", flush=True)

        def wait_final(session_id: str, start_len: int, label: str, *,
                       allow_missing: bool = False, stall_timeout: float | None = None):
            return wait_history(
                api, session_id, start_len, label, last_final_assistant,
                timeout=remaining(), server=server, allow_missing=allow_missing,
                stall_timeout=stall_timeout,
            )

        # 1. Manual audio upload.
        audio_sid = create_session("astra-media-audio")
        start = len(api.history(audio_sid))
        submit_prompt(audio_sid, {
            "text": manual_prompt(),
            "audios": [{"mime": "audio/wav", "data": manual_b64}],
        }, "manual audio answer")
        entries, final = wait_final(
            audio_sid, start, "manual audio answer",
            stall_timeout=args.no_progress_timeout,
        )
        audio_slice = entries[start:]
        user = first_user_message(audio_slice)
        audios = (user or {}).get("audios") or []
        checks.expect(
            "manual audio upload is stored as one wav reference",
            user is not None and len(audios) == 1
            and audios[0].get("mime") == "audio/wav"
            and audios[0].get("hash") == manual_sha,
            f"audios={len(audios)}",
        )
        checks.expect(
            "manual uploaded audio answer matches the spoken passcode",
            answer_matches(final, manual_code),
            "answer mismatch",
        )
        audio_calls, _ = collect_tool_activity(audio_slice)
        checks.expect(
            "manual audio: zero tool calls",
            not audio_calls,
            f"tools={[c['name'] for c in audio_calls]}",
        )

        # 2. Uploaded video with time-aligned split audio/video passcode.
        video_sid = create_session("astra-media-video")
        video_start = len(api.history(video_sid))
        submit_prompt(video_sid, {
            "text": video_prompt(),
            "videos": [{"mime": "video/mp4", "data": video_b64}],
        }, "video joint answer")
        video_entries, video_final = wait_final(video_sid, video_start, "video joint answer")
        video_slice = video_entries[video_start:]
        user = first_user_message(video_slice)
        videos = (user or {}).get("videos") or []
        checks.expect(
            "video upload is stored as one mp4 reference",
            user is not None and len(videos) == 1
            and videos[0].get("mime") == "video/mp4"
            and videos[0].get("hash") == video_sha,
            f"videos={len(videos)}",
        )
        try:
            validate_media_tools(
                video_slice, run_dir / "state",
                key="video", value=1, min_frames=4,
            )
        except FatalError as exc:
            checks.expect("main video: read_video + read_audio actually ran", False, str(exc))
        checks.expect("main video: read_video + read_audio actually ran", True)
        checks.expect(
            "main video: time-aligned audio+frame joint answer matches",
            answer_matches(video_final, video_code),
            "joint answer mismatch",
        )

        # 3. Real delegate subagent that calls the media tools itself.
        delegate_sid = create_session("astra-media-delegate")
        third_start = len(api.history(delegate_sid))
        submit_prompt(delegate_sid, {"text": delegate_prompt(workspace)},
                      "delegate tool call + child session")

        _, (delegate_call, delegate_tool, task_id, child_id) = wait_history(
            api, delegate_sid, third_start, "delegate tool call + child session",
            find_delegate_tool_result,
            timeout=remaining(), server=server,
        )
        calls_args = delegate_call.get("args") or {}
        workspace_arg = calls_args.get("workspace")
        workspace_ok = False
        if isinstance(workspace_arg, str):
            try:
                candidate = Path(workspace_arg)
                if not candidate.is_absolute():
                    candidate = workspace / candidate
                workspace_ok = candidate.resolve() == workspace.resolve()
            except OSError:
                workspace_ok = False
        expected_task = delegate_child_task()
        parent_task = calls_args.get("task")
        checks.expect(
            "main delegate: real delegate call started a child session",
            "started background task" in str(delegate_tool.get("content", "")) and bool(child_id),
            f"child={child_id}",
        )
        checks.expect(
            "main delegate: delegate workspace is the temp workspace",
            workspace_ok,
            f"workspace={workspace_arg!r}",
        )
        checks.expect(
            "main delegate: original task text preserved",
            isinstance(parent_task, str)
            and parent_task.strip() == expected_task.strip()
            and all(code not in parent_task for code in (manual_code, video_code, child_code)),
            "delegate task mismatch",
        )

        delegate_entries, completion = wait_history(
            api, delegate_sid, third_start, "delegate child completion",
            find_delegate_completion,
            timeout=remaining(), server=server, fail_on_idle_end=False,
        )
        try:
            validate_delegate_parent_tools(delegate_entries, third_start, completion)
        except FatalError as exc:
            checks.expect("main delegate: exactly one delegate tool before completion",
                          False, str(exc))
        checks.expect("main delegate: exactly one delegate tool before completion", True)
        checks.expect(
            "delegate completion is completed and matches task id + child session",
            completion.get("status") == "completed"
            and completion.get("id") == task_id
            and f"subagent session: {child_id}" in str(completion.get("output", "")),
            f"status={completion.get('status')} id={completion.get('id')} expected={task_id}",
        )

        child_entries, child_final = wait_final(
            child_id, 0, f"child {child_id} history final answer", allow_missing=True
        )
        try:
            validate_child_history(
                child_entries, expected_task, (manual_code, video_code, child_code)
            )
        except FatalError as exc:
            checks.expect("delegate child: exactly one original task User, no agent-message Notice",
                          False, str(exc))
        checks.expect("delegate child: exactly one original task User, no agent-message Notice", True)
        try:
            validate_media_tools(
                child_entries, run_dir / "state",
                key="path", value="clip.mp4", min_frames=4,
            )
        except FatalError as exc:
            checks.expect("delegate child: read_video + read_audio actually ran itself", False, str(exc))
        checks.expect("delegate child: read_video + read_audio actually ran itself", True)
        checks.expect(
            "delegate child: time-aligned joint answer matches",
            answer_matches(child_final, child_code),
            "child answer mismatch",
        )
        completion_output = str(completion.get("output", ""))
        checks.expect(
            "delegate completion carries the child's answer",
            answer_matches(completion_answer_text(completion_output), child_code),
            "completion answer mismatch",
        )

        checks.expect(
            "user global config was not modified",
            config_path.is_file() and stat_fingerprint(config_path) == config_stat,
            "config.toml stat changed during the run",
        )
        result = 0
    except CheckFailed as exc:
        print(f"RESULT: FAIL ({exc})")
    except KeyboardInterrupt:
        print("RESULT: FAIL: interrupted")
        result = 130
    except FatalError as exc:
        print("RESULT: FAIL: " + tail_text(str(exc), 1200, server.secrets if server else ()))
    except Exception as exc:  # noqa: BLE001
        print("RESULT: FAIL: " + tail_text(f"{type(exc).__name__}: {exc}", 1200,
                                             server.secrets if server else ()))
    finally:
        try:
            previous_term = signal.signal(signal.SIGTERM, signal.SIG_IGN)
        except (ValueError, OSError):
            previous_term = None
        try:
            cleanup_errors = cleanup_run(server, run_dir)
        finally:
            if previous_term is not None:
                signal.signal(signal.SIGTERM, previous_term)
    if cleanup_errors:
        for error in cleanup_errors:
            print("CLEANUP FAIL: " + tail_text(str(error), 600, server.secrets if server else ()))
        if run_dir.exists():
            print(f"residual directory: {run_dir}")
        print("RESULT: FAIL: cleanup failed")
        return 1
    if result == 0:
        print(f"PASS: {checks.passed} live checks")
    return result


# ---------------------------------------------------------------------------
# Offline mode
# ---------------------------------------------------------------------------

def run_offline(provider_override=None) -> int:
    tools = check_runtime_tools()
    print("offline preconditions:")
    for path, ok in tools["details"].items():
        print(f"  {'OK' if ok else 'MISSING'} {path}")
    filters = tools.get("filters") or {}
    print(f"  {'OK' if filters.get('flite') else 'MISSING'} ffmpeg flite filter")
    print(f"  {'OK' if filters.get('drawtext') else 'MISSING'} ffmpeg drawtext filter")
    print(f"  {'OK' if tools['font'] else 'MISSING'} TrueType font"
          + (f" ({tools['font']})" if tools["font"] else ""))
    print(f"  {'OK' if tools.get('bwrap_overlay') else 'MISSING'} bwrap private config overlay")
    print(f"  {'OK' if tools['cargo'] else 'MISSING'} cargo ({tools['cargo'] or 'not found'})")
    pre = inspect_account_preconditions(provider_override)
    print("live account preconditions (config/auth content never read):")
    print(f"  {'OK' if pre['provider'] else 'MISSING'} temporary provider"
          + (f" ({pre['provider']}, auth = chatgpt)" if pre["provider"] else ""))
    print(f"  {'OK' if pre['config_path'] else 'MISSING'} existing global config.toml"
          + (f" ({pre['config_path']})" if pre["config_path"] else ""))
    print(f"  {'OK' if pre['auth_present'] else 'MISSING'} ChatGPT auth file exists (not opened)")
    for error in pre["errors"]:
        print(f"    note: {error}")

    if tools["errors"]:
        for error in tools["errors"]:
            print(f"OFFLINE FAIL: {error}")
        return 1
    try:
        with tempfile.TemporaryDirectory(prefix="astra-media-offline-") as td:
            root = Path(td)
            codes = distinct_codes(3)
            media = synthesize_media(root, codes)
            leak = any(code in p.name for code in codes for p in
                       (media["manual"], media["video"], media["delegate"]))
            if leak:
                raise AcceptanceError("a passcode appeared in a generated filename")
            if any(code.encode() in media["video"].read_bytes() for code in codes):
                raise AcceptanceError("a passcode appeared verbatim in the video file")
            print(
                "PASS offline synthesis: "
                f"manual={media['manual_info']['duration']:.2f}s "
                f"video={media['video_info']['duration']:.2f}s "
                f"(4 slots, silent/spoken time-aligned), delegate clip validated"
            )
    except Exception as exc:  # noqa: BLE001
        print("OFFLINE FAIL: " + redact_text(str(exc))[:800])
        return 1
    print(f"live ready: {'yes' if not pre['errors'] else 'no'}")
    return 0


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description="verify real gpt-6.3-astra media acceptance")
    parser.add_argument("--live", action="store_true", help="build + run the real subscription acceptance")
    parser.add_argument("--offline", action="store_true", help="offline synthesis/precondition check (default)")
    parser.add_argument("--provider", default=None,
                        help="temporary provider name in the generated config (default: chatgpt)")
    parser.add_argument("--timeout", type=float, default=600.0,
                        help="live acceptance timeout in seconds (default 600)")
    parser.add_argument("--no-progress-timeout", type=float, default=120.0,
                        help="live: fail the first turn when no progress is seen for this "
                             "many seconds (default 120; raise it to extend the wait)")
    args = parser.parse_args(argv)
    if args.live and args.offline:
        parser.error("--live and --offline are mutually exclusive")
    if args.timeout <= 0:
        parser.error("--timeout must be positive")
    if args.no_progress_timeout <= 0:
        parser.error("--no-progress-timeout must be positive")
    if not args.live:
        return run_offline(args.provider)

    def _sigterm(_signum, _frame):
        raise KeyboardInterrupt

    try:
        previous = signal.signal(signal.SIGTERM, _sigterm)
    except (ValueError, OSError):
        previous = None
    try:
        return run_live(args)
    except KeyboardInterrupt:
        print("interrupted")
        return 130
    finally:
        if previous is not None:
            signal.signal(signal.SIGTERM, previous)


if __name__ == "__main__":
    raise SystemExit(main())
