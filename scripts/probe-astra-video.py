#!/usr/bin/env python3
"""Offline-first probe for Responses video_read (client execution).

Sources: docs tools-video-understanding guide + openai-python client-side
example. Default: offline mock-SSE success demo (no network). Live only via
--live api (OPENAI_API_KEY, api.openai.com) or --live codex (the existing
e-agent ChatGPT login, read-only and never refreshed; a bundled Rust example
sends the request so the token stays out of Python, and passes back only SSE
and safe classifications). No redirects, response fields/headers/bodies,
secrets, or answers are printed. Synthetic
video: 4 s, 320x240, 10 fps, silent, red [0,2), blue [2,4); PNG on demand.
Caps: 8 calls/response, 8 M pixels total, 1024 px/side, 240 fps, 512 KiB/SSE
line, 8 MiB/SSE stream, 4096 events, 4 requests. read_verified needs actual
frame timestamps on both sides of 2 s plus the exact answer format.
"""

from __future__ import annotations

import argparse, base64, http.client, json, math, os, re, ssl, struct, subprocess, sys, threading, urllib.error, urllib.request, zlib
from dataclasses import dataclass
from fractions import Fraction
from pathlib import Path
from typing import Any, Iterable, Iterator, Mapping

API_ENDPOINT = "https://api.openai.com/v1/responses"
CODEX_ENDPOINT = "https://chatgpt.com/backend-api/codex/responses"
CODEX_BUILD_COMMAND = [
    "cargo", "build", "--offline", "--locked", "--example", "codex_probe",
    "--manifest-path", str(Path(__file__).resolve().parent.parent / "Cargo.toml"),
    "--message-format=json",
]
CODEX_BUILD_TIMEOUT = 600.0
CODEX_BUILD_ERROR = "cannot build the codex probe helper: cargo build --offline --locked --example codex_probe is unavailable or failed"
CODEX_HELPER_STDERR_TAIL = 64 * 1024
_CODEX_PROBE_EXECUTABLE: list[str] | None = None
DEFAULT_MODEL = "gpt-6.3-astra"
VIDEO_ID = "probe"

DURATION_SECONDS, WIDTH, HEIGHT, SOURCE_FPS, CHANGE_SECONDS = 4.0, 320, 240, 10.0, 2.0
RED, BLUE = (220, 30, 30), (30, 60, 220)
QUESTION = (
    "This synthetic clip has two solid-color halves and no audio. "
    "What color is shown before 2 seconds and what color is shown after 2 seconds? "
    "Answer with only the color names in order, in the form '<first> then <second>'."
)

MAX_TURNS, MAX_CALLS_PER_RESPONSE = 4, 8
MAX_TOTAL_PIXELS = 8_000_000
MAX_IMAGE_SIDE = 1024
MAX_FPS = 240.0
MAX_SSE_LINE_BYTES, MAX_SSE_BYTES, MAX_EVENTS = 512 * 1024, 8 * 1024 * 1024, 4096
LIVE_TIMEOUT = 120.0
CODEX_ERROR_FIELDS = ("instructions", "input_video_reference", "video_read", "parallel_tool_calls", "model", "include", "unknown")
CODEX_ERROR_KINDS = ("missing", "invalid", "unsupported", "unknown")

_SOURCE_RATE = Fraction(str(SOURCE_FPS))
_SOURCE_FRAME_COUNT = int(DURATION_SECONDS * SOURCE_FPS)
_CHANGE = Fraction(str(CHANGE_SECONDS))
_ANSWER_RE = re.compile(r"^\s*red\s+then\s+blue[\s.!?,;:。！？，；：]*$", re.IGNORECASE)


class ProbeError(Exception):
    """Base error; messages never contain secrets, headers, or response bodies."""


class RequestRejected(ProbeError):
    def __init__(self, status: int, reason: str = "http", *, field: str = "", kind: str = ""):
        super().__init__(reason)
        self.status, self.reason = int(status), reason
        self.field = field if field in CODEX_ERROR_FIELDS else ""
        self.kind = kind if kind in CODEX_ERROR_KINDS else ""


class TransportError(ProbeError):
    pass

class ProtocolError(ProbeError):
    pass

class LiveConfigError(ProbeError):
    pass


@dataclass
class ProbeResult:
    outcome: str
    turns: int = 0
    metadata_calls: int = 0
    read_calls: int = 0
    frames_read: int = 0
    covered_before: bool = False
    covered_after: bool = False
    answer_verified: bool = False
    detail: str = ""
    http_status: int | None = None
    http_field: str = ""
    http_kind: str = ""


class MediaBudget:
    def __init__(self, pixels: int = MAX_TOTAL_PIXELS):
        self.pixels = pixels


def _finite_number(value: Any) -> bool:
    return isinstance(value, (int, float)) and not isinstance(value, bool) and math.isfinite(float(value))


def _is_int(value: Any) -> bool:
    return isinstance(value, int) and not isinstance(value, bool)


def _int_box(value: Any, keys: tuple[str, ...]) -> tuple[int, ...] | None:
    if not isinstance(value, dict) or not all(_is_int(value.get(key)) for key in keys):
        return None
    return tuple(value[key] for key in keys)


def _png_chunk(tag: bytes, data: bytes) -> bytes:
    return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF)


def solid_png(width: int, height: int, color: tuple[int, int, int]) -> bytes:
    raw = (b"\x00" + bytes(color) * width) * height
    ihdr = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    return b"\x89PNG\r\n\x1a\n" + _png_chunk(b"IHDR", ihdr) + _png_chunk(b"IDAT", zlib.compress(raw, 6)) + _png_chunk(b"IEND", b"")


def _source_stamp(index: int) -> Fraction:
    return Fraction(index, 1) / _SOURCE_RATE


def sample_frame_times(start: float, end: float, fps: float) -> list[Fraction]:
    """Mirror the official example's nearest-source-frame sampling."""
    begin, stop, rate = Fraction(str(start)), Fraction(str(end)), Fraction(str(fps))
    if rate <= 0:
        return []
    half_tick = 1 / (2 * _SOURCE_RATE)
    stamps: list[Fraction] = []
    last: Fraction | None = None
    target_index = k = 0
    while True:
        target = begin + target_index / rate
        if target >= stop:
            break
        while k < _SOURCE_FRAME_COUNT and _source_stamp(k) + half_tick < target:
            k += 1
        while k < _SOURCE_FRAME_COUNT and (_source_stamp(k) < begin or (last is not None and _source_stamp(k) <= last)):
            k += 1
        if k >= _SOURCE_FRAME_COUNT:
            break
        stamp = _source_stamp(k)
        if stamp >= stop:
            break
        stamps.append(stamp)
        last = stamp
        target_index = max(target_index + 1, math.floor((stamp - begin) * rate) + 1)
        k += 1
    return stamps


class SyntheticVideo:
    duration_seconds, width, height, source_fps, has_audio = DURATION_SECONDS, WIDTH, HEIGHT, SOURCE_FPS, False

    def metadata(self) -> dict[str, Any]:
        return {"duration_seconds": self.duration_seconds, "width": self.width, "height": self.height, "source_fps": self.source_fps, "has_audio": self.has_audio}

    def read(self, call: Mapping[str, Any], budget: MediaBudget) -> dict[str, Any] | str:
        start_value, end_value = call.get("start_seconds"), call.get("end_seconds")
        if not _finite_number(start_value) or not _finite_number(end_value):
            return "Specify a finite start and end time."
        start, end = float(start_value), min(float(end_value), self.duration_seconds)
        if not (0 <= start < end):
            return "Choose a nonempty interval inside the video."
        modes, frames_options = call.get("modalities"), call.get("frames")
        if (
            not isinstance(modes, list)
            or not modes
            or any(mode not in ("frames", "audio") for mode in modes)
            or ("frames" in modes) != (frames_options is not None)
        ):
            return "Invalid modalities or frame options."
        if frames_options is None:
            return "This video has no audio track."
        frames = self._read_frames(start, end, frames_options, budget)
        if isinstance(frames, str):
            return frames
        if not frames:
            return "No frame falls inside this interval. Try a wider interval."
        return {"frames": frames}  # Silent source: omit audio even if requested.

    def _read_frames(self, start: float, end: float, options: Any, budget: MediaBudget) -> list[dict[str, Any]] | str:
        if not isinstance(options, dict):
            return "Invalid modalities or frame options."
        fps = options.get("fps")
        if not _finite_number(fps) or fps <= 0:
            return "Choose a positive frame rate."
        if fps > MAX_FPS:
            return f"Choose a frame rate at or below {int(MAX_FPS)} fps for this probe."
        crop = options.get("crop")
        if crop is None:
            x, y, w, h = 0, 0, self.width, self.height
        else:
            box = _int_box(crop, ("x", "y", "width", "height"))
            if box is None or box[0] < 0 or box[1] < 0 or box[2] <= 0 or box[3] <= 0 or box[0] + box[2] > self.width or box[1] + box[3] > self.height:
                return "Choose a crop inside the display dimensions."
            x, y, w, h = box
        size = options.get("size")
        if size is None:
            out_w, out_h = w, h
        else:
            box = _int_box(size, ("width", "height"))
            if box is None or box[0] <= 0 or box[1] <= 0:
                return "Choose positive frame dimensions."
            out_w, out_h = box
        if out_w > MAX_IMAGE_SIDE or out_h > MAX_IMAGE_SIDE:
            return "The requested dimensions exceed the probe's image safety limit."
        times = sample_frame_times(start, end, float(fps))
        if not times:
            return []
        pixels = len(times) * out_w * out_h
        if pixels > budget.pixels:
            return "This read would exceed the probe's frame budget. Try a shorter interval or smaller frames."
        budget.pixels -= pixels
        return [
            {
                "timestamp_seconds": float(stamp),
                "image_url": "data:image/png;base64,"
                + base64.b64encode(solid_png(out_w, out_h, RED if stamp < _CHANGE else BLUE)).decode("ascii"),
            }
            for stamp in times
        ]


def initial_history() -> list[dict[str, Any]]:
    content = [{"type": "input_text", "text": QUESTION}, {"type": "input_video_reference", "execution": "client", "video_id": VIDEO_ID}]
    return [{"role": "user", "content": content}]


def build_request(model: str, history: list[dict[str, Any]]) -> dict[str, Any]:
    return {
        "model": model, "input": list(history), "tools": [{"type": "video_read", "execution": "client"}],
        "parallel_tool_calls": False, "store": False, "stream": True, "include": ["reasoning.encrypted_content"],
    }


def answer_is_correct(text: str) -> bool:
    """Only the exact red-then-blue format; case, whitespace, trailing punctuation tolerated."""
    return _ANSWER_RE.fullmatch(text) is not None


def _validate_video_call(item: Mapping[str, Any], seen: set[str]) -> tuple[str, str, Mapping[str, Any]]:
    typ, call_id, execution = item.get("type"), item.get("call_id"), item.get("execution")
    valid = (
        typ in ("video_metadata_call", "video_read_call")
        and isinstance(call_id, str)
        and bool(call_id)
        and call_id not in seen
        and item.get("file_id") is None
        and item.get("video_id") == VIDEO_ID
    )
    if typ == "video_metadata_call":
        valid = valid and execution == "client"
    else:
        # Official example: a response read call may omit execution, but
        # replay input requires execution=client.
        valid = valid and execution in ("client", None) and item.get("status") == "completed"
    if not valid:
        raise ProtocolError("invalid_video_call")
    seen.add(call_id)
    return typ, call_id, item


# ----- SSE parsing ---------------------------------------------------------


def _reject_json_constant(_value: str) -> Any:
    raise ValueError("non-finite JSON constant")


def _empty_field(value: Any) -> bool:
    return value is None or value == "" or value == [] or value == {}


def _merge_reasoning_fields(base: dict[str, Any], extra: dict[str, Any]) -> dict[str, Any]:
    """Merge complementary reasoning fields from done and completed items."""
    merged = dict(base)
    for key, value in extra.items():
        if key not in merged or _empty_field(merged[key]):
            if not _empty_field(value) or key not in merged:
                merged[key] = value
        elif _empty_field(value):
            continue
        elif isinstance(merged[key], dict) and isinstance(value, dict):
            merged[key] = _merge_reasoning_fields(merged[key], value)
        elif merged[key] != value:
            raise ProtocolError("conflicting output_item.done reasoning fields.")
    return merged


def _parse_sse_payload(event_name: str | None, data: list[str]) -> tuple[str, dict[str, Any] | None]:
    payload = "\n".join(data)
    if payload.strip() == "[DONE]":
        return event_name or "done", None
    try:
        obj = json.loads(payload, parse_constant=_reject_json_constant)
    except (ValueError, TypeError):
        raise ProtocolError("SSE data is not valid JSON.") from None
    if not isinstance(obj, dict):
        raise ProtocolError("SSE data is not a JSON object.")
    typ = obj.get("type") if isinstance(obj.get("type"), str) and obj.get("type") else event_name
    if not isinstance(typ, str) or not typ:
        raise ProtocolError("SSE event has no type.")
    return typ, obj


def iter_sse_events(lines: Iterable[bytes | str]) -> Iterator[tuple[str, dict[str, Any] | None]]:
    event_name: str | None = None
    data: list[str] = []
    total_bytes = event_count = 0
    for raw in lines:
        raw_bytes = raw.encode("utf-8") if isinstance(raw, str) else raw
        if not isinstance(raw_bytes, (bytes, bytearray)):
            raise ProtocolError("SSE line has an invalid type.")
        total_bytes += len(raw_bytes)
        if total_bytes > MAX_SSE_BYTES:
            raise ProtocolError("SSE stream exceeded probe byte limit.")
        if len(raw_bytes) > MAX_SSE_LINE_BYTES:
            raise ProtocolError("SSE line exceeded probe byte limit.")
        try:
            line = bytes(raw_bytes).decode("utf-8").rstrip("\r\n")
        except UnicodeDecodeError:
            raise ProtocolError("SSE line is not UTF-8.") from None
        if line == "":
            if data:
                event_count += 1
                if event_count > MAX_EVENTS:
                    raise ProtocolError("SSE stream exceeded probe event limit.")
                yield _parse_sse_payload(event_name, data)
            event_name, data = None, []
            continue
        if line.startswith(":"):
            continue
        field, sep, value = line.partition(":")
        if sep and value.startswith(" "):
            value = value[1:]
        if field == "event":
            event_name = value
        elif field == "data":
            data.append(value)
    if data:
        event_count += 1
        if event_count > MAX_EVENTS:
            raise ProtocolError("SSE stream exceeded probe event limit.")
        yield _parse_sse_payload(event_name, data)


def consume_sse(lines: Iterable[bytes | str]) -> dict[str, Any]:
    done_items: dict[int, dict[str, Any]] = {}
    deltas: list[str] = []
    saw_refusal = False
    completed_response: dict[str, Any] | None = None
    terminal: str | None = None

    for _event_name, obj in iter_sse_events(lines):
        if obj is None:
            continue
        typ = obj.get("type")
        if typ == "response.output_item.done":
            index, item = obj.get("output_index"), obj.get("item")
            if not _is_int(index) or index < 0 or not isinstance(item, dict) or not isinstance(item.get("type"), str):
                raise ProtocolError("response.output_item.done is malformed.")
            if index in done_items and done_items[index] != item:
                raise ProtocolError("conflicting output_item.done events.")
            done_items[index] = item
        elif typ == "response.output_text.delta" and isinstance(obj.get("delta"), str):
            deltas.append(obj["delta"])
        elif typ in ("response.refusal.delta", "response.refusal.done"):
            saw_refusal = True
        elif typ == "response.completed":
            response = obj.get("response")
            if not isinstance(response, dict):
                raise ProtocolError("response.completed lacks its response object.")
            completed_response = response
            break
        elif typ in ("response.failed", "response.incomplete", "error", "response.error"):
            terminal = typ
            break

    empty = {"output": [], "text": "", "refusal": ""}
    if terminal is not None:
        return {"status": terminal, **empty}
    if completed_response is None:
        return {"status": "incomplete_stream", **empty}
    if completed_response.get("status") not in (None, "completed"):
        return {"status": "not_completed", **empty}

    output_value = completed_response.get("output")
    if isinstance(output_value, list):
        if not all(isinstance(item, dict) for item in output_value) or (not output_value and done_items):
            raise ProtocolError("response.completed output is unusable.")
        final_output = list(output_value)
        for index, done in done_items.items():
            if index >= len(final_output):
                raise ProtocolError("output_item.done index is outside completed output.")
            item = final_output[index]
            if done.get("type") != item.get("type") or done.get("id") != item.get("id"):
                raise ProtocolError("output_item.done disagrees with completed output.")
            if item.get("type") == "reasoning":
                # Streaming guidance: merge done/completed reasoning without
                # losing encrypted_content from either side.
                final_output[index] = _merge_reasoning_fields(item, done)
            elif done != item:
                raise ProtocolError("output_item.done disagrees with completed output.")
    elif output_value is None and done_items and set(done_items) == set(range(len(done_items))):
        final_output = [done_items[i] for i in range(len(done_items))]
    else:
        raise ProtocolError("response.completed has no usable output.")

    texts, refusals = [], []
    for item in final_output:
        if item.get("type") != "message" or not isinstance(item.get("content"), list):
            continue
        for part in item["content"]:
            if not isinstance(part, dict):
                continue
            if part.get("type") == "output_text" and isinstance(part.get("text"), str):
                texts.append(part["text"])
            elif part.get("type") == "refusal":
                saw_refusal = True
                if isinstance(part.get("refusal"), str):
                    refusals.append(part["refusal"])
    text = "".join(texts) or "".join(deltas)
    return {
        "status": "completed",
        "output": final_output,
        "text": text,
        "refusal": "".join(refusals) or ("refusal" if saw_refusal else ""),
    }


def _classify_rejection(status: int, reason: str) -> tuple[str, str]:
    if reason == "redirect_refused" or 300 <= status < 400:
        return "inconclusive", "redirect_refused"
    if status in (401, 403):
        return "inconclusive", "auth_or_permission"
    if status in (408, 429):
        return "inconclusive", "timeout" if status == 408 else "rate_limited"
    if 400 <= status < 500:
        return "rejected", "request_rejected"
    return "inconclusive", "server_error" if 500 <= status < 600 else "http_error"


def run_probe(
    transport: Any,
    *,
    model: str = DEFAULT_MODEL,
    max_turns: int = MAX_TURNS,
    budget: MediaBudget | None = None,
) -> ProbeResult:
    video, budget = SyntheticVideo(), budget or MediaBudget()
    history, seen_call_ids = initial_history(), set()
    turns = metadata_calls = read_calls = frames_read = 0
    covered_before = covered_after = False

    def result(outcome: str, **kwargs: Any) -> ProbeResult:
        return ProbeResult(outcome, turns, metadata_calls, read_calls, frames_read, covered_before, covered_after, **kwargs)

    for turn in range(1, max_turns + 1):
        try:
            stream = transport(build_request(model, history))
        except RequestRejected as error:
            outcome, detail = _classify_rejection(error.status, error.reason)
            return result(outcome, detail=detail, http_status=error.status, http_field=error.field, http_kind=error.kind)
        except TransportError:
            return result("inconclusive", detail="transport")
        except ProtocolError:
            return result("protocol_error", detail="transport_protocol")
        turns = turn
        try:
            outcome = consume_sse(stream)
        except ProtocolError:
            return result("protocol_error", detail="stream_protocol")
        except TransportError:
            return result("inconclusive", detail="transport")
        finally:
            close = getattr(stream, "close", None)
            if callable(close):
                close()

        if outcome["status"] != "completed":
            return result("inconclusive", detail=str(outcome["status"]))
        output = outcome["output"]
        video_items = [item for item in output if item.get("type") in ("video_metadata_call", "video_read_call")]
        if len(video_items) > MAX_CALLS_PER_RESPONSE:
            return result("protocol_error", detail="too_many_calls")
        try:
            calls = [_validate_video_call(item, seen_call_ids) for item in video_items]
        except ProtocolError:
            return result("protocol_error", detail="invalid_video_call")

        if not calls:
            missing = not (covered_before and covered_after)
            if not outcome["refusal"] and frames_read and not missing and answer_is_correct(outcome["text"]):
                return result("read_verified", answer_verified=True, detail="answer_matches")
            if frames_read == 0:
                return result("accepted_no_read", detail="no_frames_read")
            if outcome["refusal"]:
                detail = "refusal"
            elif missing:
                side = "both" if not covered_before and not covered_after else "before" if not covered_before else "after"
                detail = f"coverage_missing_{side}"
            else:
                detail = "answer_format" if outcome["text"] else "no_answer"
            return result("read_unverified", detail=detail)

        # Official stateless replay: append the full response output in order
        # (including encrypted reasoning), then call results, only in memory.
        for item in output:
            replay = item
            if item.get("type") == "video_read_call" and item.get("execution") is None:
                replay = {**item, "execution": "client"}  # required for replay input
            history.append(replay)

        for typ, call_id, item in calls:
            envelope = {"execution": "client", "call_id": call_id}
            if typ == "video_metadata_call":
                history.append({"type": "video_metadata_call_output", **envelope, "output": video.metadata()})
                metadata_calls += 1
                continue
            read_result = video.read(item, budget)
            history.append({"type": "video_read_call_output", **envelope, "status": "completed", "output": read_result})
            read_calls += 1
            if isinstance(read_result, dict) and isinstance(read_result.get("frames"), list):
                frames_read += len(read_result["frames"])
                for frame in read_result["frames"]:
                    stamp = frame.get("timestamp_seconds")
                    if _finite_number(stamp):
                        if stamp < CHANGE_SECONDS:
                            covered_before = True
                        else:
                            covered_after = True

    return result("inconclusive", detail="max_turns")


# ----- Live transport ------------------------------------------------------


def _valid_header_token(value: Any) -> bool:
    return isinstance(value, str) and bool(value) and all(0x21 <= ord(char) <= 0x7E for char in value)


def _env_token(env: Mapping[str, str], name: str, mode: str) -> str:
    token = env.get(name)
    if not _valid_header_token(token):
        raise LiveConfigError(f"{name} must be a single-line token in the environment for --live {mode} (credential files are not read).")
    return token


def prepare_live(mode: str, env: Mapping[str, str]) -> tuple[str, dict[str, str]]:
    headers = {"Content-Type": "application/json", "Accept": "text/event-stream"}
    if mode == "api":
        headers["Authorization"] = "Bearer " + _env_token(env, "OPENAI_API_KEY", "api")
        headers["User-Agent"] = "e-agent-astra-video-probe/1"
        return API_ENDPOINT, headers
    if mode == "codex":
        # Auth stays inside the bundled Rust example (read-only public
        # CodexAuth); no token is read from or exported through env/argv.
        return CODEX_ENDPOINT, headers
    raise LiveConfigError("--live must be 'api' or 'codex'.")


class _NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req: Any, fp: Any, code: int, msg: Any, headers: Any, newurl: str) -> Any:
        raise RequestRejected(code, "redirect_refused")


def _build_opener() -> urllib.request.OpenerDirector:
    return urllib.request.build_opener(_NoRedirect(), urllib.request.HTTPSHandler(context=ssl.create_default_context()))


def _close(response: Any) -> None:
    try:
        response.close()
    except Exception:
        pass


def _live_lines(response: Any) -> Iterator[bytes]:
    try:
        while True:
            try:
                line = response.readline(MAX_SSE_LINE_BYTES + 1)
            except (OSError, ValueError, http.client.HTTPException):
                raise TransportError("SSE read failed") from None
            if not line:
                return
            yield line
    finally:
        _close(response)


def open_stream(
    endpoint: str,
    headers: Mapping[str, str],
    body: Mapping[str, Any],
    *,
    opener: Any = None,
    timeout: float = LIVE_TIMEOUT,
) -> Iterator[bytes]:
    """POST one request; refuse redirects; never echo response fields/bodies."""
    data = json.dumps(body, separators=(",", ":"), ensure_ascii=False).encode("utf-8")
    request = urllib.request.Request(endpoint, data=data, headers=dict(headers), method="POST")
    active_opener = opener if opener is not None else _build_opener()
    try:
        response = active_opener.open(request, timeout=timeout)
    except urllib.error.HTTPError as error:
        status = error.code
        _close(error)
        raise RequestRejected(status, "redirect_refused" if 300 <= status < 400 else "http") from None
    except (urllib.error.URLError, OSError, http.client.HTTPException):
        raise TransportError("request failed") from None
    status = getattr(response, "status", None)
    if not isinstance(status, int):
        status = getattr(response, "code", 0)
    if not (200 <= status < 300):
        _close(response)
        raise RequestRejected(status, "redirect_refused" if 300 <= status < 400 else "http")
    if response.geturl() != endpoint:
        _close(response)
        raise RequestRejected(302, "redirect_refused")
    headers_obj = getattr(response, "headers", None)
    content_type = str(headers_obj.get("Content-Type", "") or "") if headers_obj is not None else ""
    if not content_type.lower().startswith("text/event-stream"):
        _close(response)
        raise ProtocolError("unexpected content type")
    return _live_lines(response)


# ----- Codex login helper (Rust example) -----------------------------------


def _parse_cargo_executable(stdout: bytes) -> str | None:
    for line in stdout.decode("utf-8", "replace").splitlines():
        try:
            message = json.loads(line)
        except ValueError:
            continue
        if not isinstance(message, dict) or message.get("reason") != "compiler-artifact":
            continue
        target = message.get("target")
        if not isinstance(target, dict) or target.get("name") != "codex_probe":
            continue
        kinds = target.get("kind")
        if not isinstance(kinds, list) or "example" not in kinds:
            continue
        executable = message.get("executable")
        if isinstance(executable, str) and executable:
            return executable
    return None


def _codex_probe_command() -> list[str]:
    global _CODEX_PROBE_EXECUTABLE
    if _CODEX_PROBE_EXECUTABLE is not None:
        return list(_CODEX_PROBE_EXECUTABLE)
    try:
        completed = subprocess.run(CODEX_BUILD_COMMAND, capture_output=True, timeout=CODEX_BUILD_TIMEOUT)
    except (OSError, subprocess.TimeoutExpired):
        raise LiveConfigError(CODEX_BUILD_ERROR) from None
    executable = _parse_cargo_executable(completed.stdout) if completed.returncode == 0 else None
    if executable is None:
        raise LiveConfigError(CODEX_BUILD_ERROR)
    _CODEX_PROBE_EXECUTABLE = [executable]
    return [executable]


def _drain_helper_stderr(stream: Any, tail: bytearray) -> None:
    try:
        while True:
            chunk = stream.read(4096)
            if not chunk:
                return
            tail.extend(chunk)
            if len(tail) > CODEX_HELPER_STDERR_TAIL:
                del tail[: len(tail) - CODEX_HELPER_STDERR_TAIL]
    except (OSError, ValueError):
        return


def _helper_failure(stderr: bytes, returncode: int) -> ProbeError | None:
    """Map only the helper's fixed classifications; never echo raw stderr."""
    status: int | None = None
    field = http_kind = ""
    error_kind: str | None = None
    for raw_line in reversed(stderr.decode("utf-8", "replace").splitlines()):
        line = raw_line.strip()
        if line.startswith("codex_probe_http_status="):
            value = line.split("=", 1)[1]
            if value.isdigit() and 100 <= int(value) <= 599 and status is None:
                status = int(value)
        elif line.startswith("codex_probe_http_field="):
            value = line.split("=", 1)[1]
            if value in CODEX_ERROR_FIELDS and not field:
                field = value
        elif line.startswith("codex_probe_http_kind="):
            value = line.split("=", 1)[1]
            if value in CODEX_ERROR_KINDS and not http_kind:
                http_kind = value
        elif line.startswith("codex_probe_error="):
            value = line.split("=", 1)[1]
            if error_kind is None:
                error_kind = value
    if status is not None:
        return RequestRejected(status, "redirect_refused" if 300 <= status < 400 else "http", field=field, kind=http_kind)
    if error_kind in ("login_unavailable", "login_unusable"):
        return LiveConfigError("cannot read the existing e-agent ChatGPT login in this environment (read-only reuse; no refresh)")
    if error_kind == "transport":
        return TransportError("request failed")
    if error_kind == "timeout":
        return TransportError("request timed out")
    if error_kind == "protocol":
        return ProtocolError("unexpected Codex probe helper response")
    if error_kind in ("response_limit", "sse_limit"):
        return ProtocolError("Codex probe response exceeded the probe byte limit.")
    return TransportError("request failed") if returncode != 0 else None


def _watchdog_kill(proc: Any, timed_out: threading.Event) -> None:
    timed_out.set()
    try:
        proc.kill()
    except OSError:
        pass


def _stop_helper(proc: Any, watchdog: threading.Timer, reader: threading.Thread) -> None:
    watchdog.cancel()
    if proc.poll() is None:
        try:
            proc.kill()
        except OSError:
            pass
        try:
            proc.wait(timeout=2)
        except subprocess.TimeoutExpired:
            pass
    for stream in (proc.stdin, proc.stdout, proc.stderr):
        if stream is not None:
            try:
                stream.close()
            except (OSError, ValueError):
                pass
    reader.join(timeout=2)


def _finish_helper(proc: Any, tail: bytearray, reader: threading.Thread, timed_out: threading.Event) -> ProbeError | None:
    try:
        code = proc.wait()
    except OSError:
        code = -1
    reader.join(timeout=2)
    if timed_out.is_set():
        return TransportError("request timed out")
    return _helper_failure(bytes(tail), code)


def _codex_lines(proc: Any, tail: bytearray, reader: threading.Thread, watchdog: threading.Timer, timed_out: threading.Event, first: bytes) -> Iterator[bytes]:
    try:
        yield first
        while True:
            try:
                line = proc.stdout.readline(MAX_SSE_LINE_BYTES + 1)
            except (OSError, ValueError):
                raise TransportError("request timed out" if timed_out.is_set() else "request failed") from None
            if len(line) > MAX_SSE_LINE_BYTES:
                raise ProtocolError("SSE line exceeded probe byte limit.")
            if not line:
                break
            yield line
        error = _finish_helper(proc, tail, reader, timed_out)
        if error is not None:
            raise error
    finally:
        _stop_helper(proc, watchdog, reader)


def open_codex_stream(body: Mapping[str, Any], *, command: list[str] | None = None, timeout: float = LIVE_TIMEOUT) -> Iterator[bytes]:
    """Run the built Rust helper with one total deadline; EOF is not required after response.completed."""
    active_command = list(_codex_probe_command() if command is None else command)
    data = json.dumps(body, separators=(",", ":"), ensure_ascii=False).encode("utf-8")
    try:
        proc = subprocess.Popen(active_command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    except OSError:
        raise LiveConfigError("cannot run the codex probe helper executable") from None
    tail = bytearray()
    reader = threading.Thread(target=_drain_helper_stderr, args=(proc.stderr, tail), daemon=True)
    reader.start()
    timed_out = threading.Event()
    watchdog = threading.Timer(timeout, _watchdog_kill, args=(proc, timed_out))
    watchdog.daemon = True
    watchdog.start()
    try:
        try:
            proc.stdin.write(data)
            proc.stdin.close()
        except (BrokenPipeError, OSError, ValueError):
            try:
                proc.stdin.close()
            except (BrokenPipeError, OSError, ValueError):
                pass
        try:
            first = proc.stdout.readline(MAX_SSE_LINE_BYTES + 1)
        except (OSError, ValueError):
            raise TransportError("request timed out" if timed_out.is_set() else "request failed") from None
        if len(first) > MAX_SSE_LINE_BYTES:
            raise ProtocolError("SSE line exceeded probe byte limit.")
        if not first:
            error = _finish_helper(proc, tail, reader, timed_out)
            if error is not None:
                raise error
            _stop_helper(proc, watchdog, reader)
            return iter(())
    except BaseException:
        _stop_helper(proc, watchdog, reader)
        raise
    return _codex_lines(proc, tail, reader, watchdog, timed_out, first)


def format_result(mode: str, result: ProbeResult, *, endpoint: str | None = None, model: str | None = None) -> str:
    fields = [f"mode={mode}"] + ([f"endpoint={endpoint}"] if endpoint else []) + ([f"model={model}"] if model else [])
    fields += [
        f"result={result.outcome}", f"turns={result.turns}", f"metadata_calls={result.metadata_calls}",
        f"read_calls={result.read_calls}", f"frames_read={result.frames_read}",
        f"covered_before={str(result.covered_before).lower()}", f"covered_after={str(result.covered_after).lower()}",
        f"answer_verified={str(result.answer_verified).lower()}",
    ]
    if result.http_status is not None:
        fields.append(f"http_status={result.http_status}")
    if result.http_field:
        fields.append(f"http_field={result.http_field}")
    if result.http_kind:
        fields.append(f"http_kind={result.http_kind}")
    if result.detail:
        fields.append(f"detail={result.detail}")
    return " ".join(fields)


# ----- Offline demo --------------------------------------------------------


def _sse_bytes(events: list[dict[str, Any]]) -> list[bytes]:
    return [part for event in events for part in (
        f"event: {event.get('type', 'message')}\n".encode("ascii"),
        b"data: " + json.dumps(event, separators=(",", ":")).encode("utf-8") + b"\n", b"\n",
    )]


def run_offline_self_test(model: str = DEFAULT_MODEL) -> ProbeResult:
    """One simulated-SSE success demo; the test script owns detailed assertions."""
    reasoning = {"id": "rs_demo", "type": "reasoning", "summary": [], "encrypted_content": "demo-encrypted-reasoning"}
    meta = {"id": "vmc_demo", "type": "video_metadata_call", "call_id": "call_meta", "execution": "client", "video_id": VIDEO_ID}
    read = {
        "id": "vrc_demo", "type": "video_read_call", "call_id": "call_read", "status": "completed",
        "video_id": VIDEO_ID, "start_seconds": 1, "end_seconds": 3, "modalities": ["frames", "audio"],
        "frames": {"fps": 2, "size": {"width": 64, "height": 48}}, "compression": 0.05,
    }
    complete = lambda output: {"type": "response.completed", "response": {"status": "completed", "output": output}}
    streams = [
        _sse_bytes([complete([reasoning, meta, read])]),
        _sse_bytes([complete([{"id": "msg_demo", "type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "red then blue"}]}])]),
    ]
    return run_probe(lambda body: iter(streams.pop(0)), model=model)


# ----- CLI -----------------------------------------------------------------


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Offline-first protocol probe for Responses video_read (client execution). "
        "Default: offline mock SSE self-test. Live requires --live api|codex."
    )
    parser.add_argument(
        "--live",
        choices=("api", "codex"),
        default=None,
        help="Explicit live mode: api uses OPENAI_API_KEY with api.openai.com; "
        "codex reuses the existing e-agent ChatGPT login read-only (no refresh, no environment token; chatgpt.com).",
    )
    parser.add_argument("--model", default=DEFAULT_MODEL, help="Responses model id")
    args = parser.parse_args(argv)
    if args.live is None:
        print("mode=offline mock_sse=true network=false")
        try:
            result = run_offline_self_test(args.model)
        except ProbeError as error:
            print(f"result=offline_self_test_failed detail={error}")
            return 1
        print(format_result("offline", result, model=args.model))
        ok = result.outcome == "read_verified"
        print("PASS: offline mock SSE validated request, replay, read, and answer checks" if ok else "FAIL: offline mock SSE demo did not verify")
        return 0 if ok else 1
    try:
        endpoint, headers = prepare_live(args.live, os.environ)
    except LiveConfigError as error:
        print(f"error: {error}", file=sys.stderr)
        return 2
    transport = (lambda body: open_stream(endpoint, headers, body)) if args.live == "api" else open_codex_stream
    try:
        result = run_probe(transport, model=args.model)
    except LiveConfigError as error:
        print(f"error: {error}", file=sys.stderr)
        return 2
    print(format_result(f"live:{args.live}", result, endpoint=endpoint, model=args.model))
    return 0 if result.outcome == "read_verified" else 1


if __name__ == "__main__":
    raise SystemExit(main())
