#!/usr/bin/env python3
"""Offline stdlib tests for scripts/probe-astra-video.py (no model calls)."""

from __future__ import annotations

import base64, contextlib, http.client, http.server, importlib.util, io, json, os, struct, subprocess, sys, tempfile, threading, time, unittest, zlib
from pathlib import Path
from unittest import mock

sys.dont_write_bytecode = True
ROOT = Path(__file__).resolve().parent
SPEC = importlib.util.spec_from_file_location("probe_astra_video", ROOT / "probe-astra-video.py")
probe = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = probe
SPEC.loader.exec_module(probe)
BUDGET = "This read would exceed the probe's frame budget. Try a shorter interval or smaller frames."
TINY = {"fps": 1, "size": {"width": 16, "height": 16}}
MOCK_CODEX_STREAM = """\
import sys
from pathlib import Path
log, responses = Path(sys.argv[1]), Path(sys.argv[2])
body = sys.stdin.buffer.read()
with open(log, "ab") as handle:
    handle.write(body + b"\\n")
index = len(log.read_bytes().splitlines()) - 1
sys.stdout.buffer.write((responses / f"{index}.sse").read_bytes())
sys.stdout.buffer.flush()
"""
MOCK_CODEX_MISSING_LOGIN = """\
import os, sys
from pathlib import Path
home = os.environ.get("HOME", "")
xdg = os.environ.get("XDG_CONFIG_HOME")
config = Path(xdg) if xdg else Path(home) / ".config"
sys.stdin.buffer.read()
if (config / "e-agent" / "auth.json").exists():
    sys.stderr.write("codex_probe_error=unexpected_auth\\n")
    sys.exit(9)
sys.stderr.write("codex_probe_error=login_unavailable\\n")
sys.exit(2)
"""
MOCK_CODEX_HOLD = """\
import os, sys, time
from pathlib import Path
log, responses, pids = Path(sys.argv[1]), Path(sys.argv[2]), Path(sys.argv[3])
body = sys.stdin.buffer.read()
with open(log, "ab") as handle:
    handle.write(body + b"\\n")
index = len(log.read_bytes().splitlines()) - 1
with open(pids, "a") as handle:
    handle.write(f"{os.getpid()}\\n")
sys.stdout.buffer.write((responses / f"{index}.sse").read_bytes())
sys.stdout.buffer.flush()
time.sleep(30)
"""
MOCK_CODEX_HANG = """\
import os, sys, time
from pathlib import Path
sys.stdin.buffer.read()
Path(sys.argv[1]).write_text(str(os.getpid()))
sys.stdout.buffer.write(b'data: {"type":"x"}\\n')
sys.stdout.buffer.flush()
time.sleep(30)
"""

def wait_process_gone(pid, timeout=2.0):
    if os.name != "posix":
        return True
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            os.kill(pid, 0)
        except ProcessLookupError:
            return True
        except PermissionError:
            return False
        time.sleep(0.01)
    return False

def helper_stub(stdout=b"", stderr="", code=0):
    source = (
        "import sys; "
        f"sys.stdout.buffer.write({stdout!r}); sys.stdout.buffer.flush(); "
        f"sys.stderr.write({stderr!r}); sys.stderr.flush(); "
        f"sys.exit({code})"
    )
    return [sys.executable, "-B", "-c", source]

def sse(events):
    return [part for event in events for part in (
        f"event: {event.get('type', 'message')}\n".encode(),
        b"data: " + json.dumps(event, separators=(",", ":")).encode() + b"\n", b"\n",
    )]

def transport(streams, bodies=None, reject=None):
    queue = list(streams)
    def send(body):
        if bodies is not None:
            bodies.append(body)
        if reject is not None:
            raise reject
        return iter(sse(queue.pop(0)))
    return send

def done(index, item):
    return {"type": "response.output_item.done", "output_index": index, "item": item}

def completed(output, status="completed"):
    return {"type": "response.completed", "response": {"status": status, "output": output}}

def message(text, refusal=None):
    content = [{"type": "output_text", "text": text}]
    if refusal is not None:
        content.append({"type": "refusal", "refusal": refusal})
    return {"id": "msg", "type": "message", "role": "assistant", "status": "completed", "content": content}

def read_call(**overrides):
    call = {"id": "vrc", "type": "video_read_call", "call_id": "call_read", "execution": "client",
            "status": "completed", "video_id": probe.VIDEO_ID, "start_seconds": 1, "end_seconds": 3,
            "modalities": ["frames"], "frames": {"fps": 2, "size": {"width": 48, "height": 32}},
            "compression": 0.05}
    call.update(overrides)
    return call

def meta_call(**overrides):
    call = {"id": "vmc", "type": "video_metadata_call", "call_id": "call_meta", "execution": "client", "video_id": probe.VIDEO_ID}
    call.update(overrides)
    return call

def decode_png(url):
    raw, pos = base64.b64decode(url.split(",", 1)[1]), 8
    while pos < len(raw):
        size = struct.unpack(">I", raw[pos:pos + 4])[0]
        tag, chunk = raw[pos + 4:pos + 8], raw[pos + 8:pos + 8 + size]
        pos += 12 + size
        if tag == b"IHDR":
            width, height = struct.unpack(">II", chunk[:8])
        elif tag == b"IDAT":
            pixels = zlib.decompress(chunk)
    pixel = tuple(pixels[1:4])
    assert pixels == (b"\x00" + bytes(pixel) * width) * height
    return width, height, pixel

def frames_for(call, budget=None):
    return probe.SyntheticVideo().read(call, budget or probe.MediaBudget())["frames"]

class FrameTests(unittest.TestCase):
    def test_frames_metadata_and_limits(self):
        self.assertEqual([float(x) for x in probe.sample_frame_times(1, 3, 2)], [1.0, 1.5, 2.0, 2.5])
        video = probe.SyntheticVideo()
        self.assertEqual(video.metadata(), {"duration_seconds": 4.0, "width": 320, "height": 240, "source_fps": 10.0, "has_audio": False})
        frames = frames_for(read_call())
        self.assertEqual([f["timestamp_seconds"] for f in frames], [1.0, 1.5, 2.0, 2.5])
        decoded = [decode_png(f["image_url"]) for f in frames]
        self.assertEqual([item[2] for item in decoded], [probe.RED, probe.RED, probe.BLUE, probe.BLUE])
        self.assertEqual({item[:2] for item in decoded}, {(48, 32)})
        crop = read_call(start_seconds=0, end_seconds=1, frames={"fps": 1, "crop": {"x": 10, "y": 20, "width": 100, "height": 50}, "size": {"width": 64, "height": 48}})
        self.assertEqual(decode_png(frames_for(crop)[0]["image_url"]), (64, 48, probe.RED))
        self.assertEqual(video.read(read_call(modalities=["audio"], frames=None), probe.MediaBudget()), "This video has no audio track.")
        budget = probe.MediaBudget()
        bad = [
            (read_call(start_seconds=float("nan")), "Specify a finite start and end time."),
            (read_call(start_seconds=3, end_seconds=3), "Choose a nonempty interval inside the video."),
            (read_call(frames={"fps": 241}), "Choose a frame rate at or below 240 fps for this probe."),
            (read_call(modalities=[]), "Invalid modalities or frame options."),
            (read_call(frames={"fps": 1, "crop": {"x": 300, "y": 0, "width": 100, "height": 1}}), "Choose a crop inside the display dimensions."),
            (read_call(frames={"fps": 1, "size": {"width": 1025, "height": 1}}), "The requested dimensions exceed the probe's image safety limit."),
            (read_call(start_seconds=0, end_seconds=4, frames={"fps": 10, "size": {"width": 768, "height": 432}}), BUDGET),
        ]
        for call, error in bad:
            self.assertEqual(video.read(call, budget), error)
        self.assertEqual(budget.pixels, probe.MAX_TOTAL_PIXELS)
        self.assertEqual(video.read(read_call(), probe.MediaBudget(pixels=1)), BUDGET)
        clamped = frames_for(read_call(start_seconds=3, end_seconds=10, frames={"fps": 10}))
        self.assertEqual((len(clamped), max(f["timestamp_seconds"] for f in clamped) < 4.0), (10, True))

class SSETests(unittest.TestCase):
    def test_parse_and_consume(self):
        payload = json.dumps(completed([]))
        cut = payload.index(",") + 1
        events = list(probe.iter_sse_events([
            b": hi\r\n", b"event: response.completed\r\n", b"data: " + payload[:cut].encode() + b"\r\n",
            b"data: " + payload[cut:].encode() + b"\r\n", b"\r\n", b"data: [DONE]\r\n", b"\r\n",
        ]))
        self.assertEqual((events[0][0], events[1]), ("response.completed", ("done", None)))
        for bad in ([b"data: bad\n", b"\n"], [b"data: [1]\n", b"\n"], [b"data: {\"type\":\"x\",\"v\":NaN}\n", b"\n"]):
            with self.assertRaises(probe.ProtocolError):
                list(probe.iter_sse_events(bad))
        for name, value, lines in (
            ("MAX_SSE_BYTES", 8, [b"data: a\n", b"\n"]),
            ("MAX_EVENTS", 1, [b"data: {\"type\":\"x\"}\n", b"\n", b"data: {\"type\":\"y\"}\n", b"\n"]),
        ):
            with mock.patch.object(probe, name, value):
                with self.assertRaises(probe.ProtocolError):
                    list(probe.iter_sse_events(lines))
        msg, reasoning = message("red then blue"), {"id": "rs", "type": "reasoning", "encrypted_content": None}
        out = probe.consume_sse(iter(sse([done(0, {"id": "rs", "type": "reasoning", "encrypted_content": "enc"}), done(1, msg), completed([reasoning, msg])])))
        self.assertEqual((out["output"][0]["encrypted_content"], out["text"]), ("enc", "red then blue"))
        with self.assertRaises(probe.ProtocolError):
            probe.consume_sse(iter(sse([{"type": "response.completed", "response": {"status": "completed"}}])))
        for typ in ("response.failed", "response.incomplete", "error", "response.error"):
            self.assertEqual(probe.consume_sse(iter(sse([{"type": typ}])))["status"], typ)
        self.assertEqual(probe.consume_sse(iter([]))["status"], "incomplete_stream")
        self.assertEqual(probe.consume_sse(iter(sse([completed([], status="incomplete")])))["status"], "not_completed")
        self.assertTrue(probe.consume_sse(iter(sse([{"type": "response.refusal.delta"}, completed([msg])])))["refusal"])

    def test_done_vs_completed_consistency(self):
        msg = message("red then blue")
        read = read_call()
        conflict_cases = [
            [done(0, msg), done(0, message("blue then red")), completed([msg])],
            [done(1, msg), completed([msg])],
            [done(0, meta_call()), completed([msg])],
            [done(0, dict(msg, id="other")), completed([msg])],
            [done(0, message("red then blue", refusal="cannot")), completed([msg])],
            [done(0, message("blue then red")), completed([msg])],
            [done(0, dict(read, start_seconds=0)), completed([read])],
            [done(0, msg), done(1, read), completed([msg])],
        ]
        for events in conflict_cases:
            with self.subTest(events=events):
                with self.assertRaises(probe.ProtocolError):
                    probe.consume_sse(iter(sse(events)))
        reasoning = {"id": "rs", "type": "reasoning"}
        done_reasoning = {"id": "rs", "type": "reasoning", "encrypted_content": "enc"}
        out = probe.consume_sse(iter(sse([done(0, done_reasoning), done(1, msg), completed([reasoning, msg])])))
        self.assertEqual((out["output"][0], out["output"][1]), (done_reasoning, msg))

    def test_reasoning_merge_directions_null_conflict_and_replay(self):
        bare = {"id": "r", "type": "reasoning"}
        full = {"id": "r", "type": "reasoning", "encrypted_content": "synthetic"}
        nulled = {"id": "r", "type": "reasoning", "encrypted_content": None}
        for done_item, completed_item in ((bare, full), (full, bare), (nulled, full), (full, nulled)):
            out = probe.consume_sse(iter(sse([done(0, done_item), completed([completed_item])])))
            self.assertEqual(out["output"][0], full)
        for done_item, completed_item in ((bare, full), (full, bare), (nulled, full), (full, nulled)):
            bodies = []
            result = probe.run_probe(transport([
                [done(0, done_item), done(1, meta_call()), done(2, read_call()),
                 completed([completed_item, meta_call(), read_call()])],
                [completed([message("red then blue")])],
            ], bodies=bodies))
            self.assertEqual(result.outcome, "read_verified")
            self.assertEqual(bodies[1]["input"][1], full)
        conflict = {"id": "r", "type": "reasoning", "encrypted_content": "other"}
        for done_item, completed_item in ((conflict, full), (full, conflict)):
            with self.assertRaises(probe.ProtocolError):
                probe.consume_sse(iter(sse([done(0, done_item), completed([completed_item])])))
        with self.assertRaises(probe.ProtocolError):
            probe.consume_sse(iter(sse([done(0, dict(full, id="other")), completed([full])])))

class ProbeTests(unittest.TestCase):
    def test_offline_demo_and_request_replay(self):
        demo = probe.run_offline_self_test()
        self.assertEqual((demo.outcome, demo.answer_verified, demo.covered_before, demo.covered_after), ("read_verified", True, True, True))
        reasoning = {"id": "rs", "type": "reasoning", "summary": [], "encrypted_content": "enc"}
        meta, read, bodies = meta_call(), read_call(execution=None, extra="keep"), []
        scenario = transport([[done(0, reasoning), done(1, meta), done(2, read), completed([reasoning, meta, read])], [completed([message("red then blue")])]], bodies=bodies)
        buf = io.StringIO()
        with mock.patch("builtins.open", side_effect=AssertionError("file access")), contextlib.redirect_stdout(buf):
            result = probe.run_probe(scenario)
        self.assertEqual((buf.getvalue(), result.outcome), ("", "read_verified"))
        first, second = bodies
        self.assertEqual(set(first), {"model", "input", "tools", "parallel_tool_calls", "store", "stream", "include"})
        self.assertEqual((first["store"], first["stream"], first["parallel_tool_calls"]), (False, True, False))
        self.assertEqual((first["tools"], first["include"]), ([{"type": "video_read", "execution": "client"}], ["reasoning.encrypted_content"]))
        self.assertEqual(first["input"], [{"role": "user", "content": [{"type": "input_text", "text": probe.QUESTION}, {"type": "input_video_reference", "execution": "client", "video_id": "probe"}]}])
        self.assertNotIn("previous_response_id", second)
        replay = second["input"][1:]
        self.assertEqual(len(replay), 5)
        self.assertEqual((replay[0], replay[1], replay[2]["execution"], replay[2]["extra"]), (reasoning, meta, "client", "keep"))
        self.assertEqual({k: v for k, v in replay[2].items() if k != "execution"}, {k: v for k, v in read.items() if k != "execution"})
        self.assertEqual(replay[3], {"type": "video_metadata_call_output", "execution": "client", "call_id": "call_meta", "output": probe.SyntheticVideo().metadata()})
        self.assertEqual((replay[4]["type"], replay[4]["call_id"], replay[4]["status"]), ("video_read_call_output", "call_read", "completed"))
        self.assertEqual([f["timestamp_seconds"] for f in replay[4]["output"]["frames"]], [1.0, 1.5, 2.0, 2.5])

    def test_coverage_answer_format_and_refusal(self):
        for text in ("red then blue", " RED   THEN\n BLUE ", "Red then blue.", "red then blue!?"):
            self.assertTrue(probe.answer_is_correct(text), text)
        for text in ("blue then red", "red", "blue", "", "red then blue because", "not red then blue", "red then blue (no audio)", "red and blue"):
            self.assertFalse(probe.answer_is_correct(text), text)
        def run(streams):
            return probe.run_probe(transport(streams))
        good, both = message("red then blue"), read_call()
        red_only = read_call(start_seconds=0, end_seconds=1, frames=TINY)
        blue_only = read_call(start_seconds=2, end_seconds=3, frames=TINY)
        self.assertEqual(run([[completed([good])]]).outcome, "accepted_no_read")
        r = run([[completed([red_only])], [completed([good])]])
        self.assertEqual((r.outcome, r.covered_before, r.covered_after, r.answer_verified, r.detail), ("read_unverified", True, False, False, "coverage_missing_after"))
        r = run([[completed([blue_only])], [completed([good])]])
        self.assertEqual((r.outcome, r.covered_before, r.covered_after, r.detail), ("read_unverified", False, True, "coverage_missing_before"))
        r = run([[completed([
            read_call(call_id="c1", start_seconds=0, end_seconds=1, frames=TINY),
            read_call(call_id="c2", start_seconds=2, end_seconds=3, frames=TINY),
        ])], [completed([good])]])
        self.assertEqual((r.outcome, r.read_calls, r.frames_read, r.covered_before, r.covered_after), ("read_verified", 2, 2, True, True))
        for bad_text in ("blue then red", "red then blue because", "not red then blue"):
            r = run([[completed([both])], [completed([message(bad_text)])]])
            self.assertEqual((r.outcome, r.detail), ("read_unverified", "answer_format"), bad_text)
        r = run([[completed([both])], [completed([message("red then blue", refusal="cannot")])]])
        self.assertEqual((r.outcome, r.detail), ("read_unverified", "refusal"))
        r = probe.run_probe(transport([[completed([both])], [{"type": "response.refusal.delta", "delta": "no"}, completed([good])]]))
        self.assertEqual((r.outcome, r.detail), ("read_unverified", "refusal"))
        self.assertTrue(run([[completed([both])], [completed([good])]]).answer_verified)

    def test_call_validation_and_error_classification(self):
        invalid_calls = [
            [meta_call(execution=None)], [meta_call(video_id="other")], [meta_call(file_id="file")],
            [read_call(execution="server")], [read_call(status="incomplete")], [read_call(call_id="")],
            [meta_call(), meta_call()], [meta_call(call_id=f"c{i}") for i in range(probe.MAX_CALLS_PER_RESPONSE + 1)],
        ]
        for calls in invalid_calls:
            result = probe.run_probe(transport([[completed(calls)]]))
            self.assertEqual((result.outcome, result.detail in ("invalid_video_call", "too_many_calls")), ("protocol_error", True))
        rejections = [
            (probe.RequestRejected(400), ("rejected", "request_rejected")),
            (probe.RequestRejected(401), ("inconclusive", "auth_or_permission")),
            (probe.RequestRejected(429), ("inconclusive", "rate_limited")),
            (probe.RequestRejected(500), ("inconclusive", "server_error")),
            (probe.TransportError("x"), ("inconclusive", "transport")),
            (probe.ProtocolError("x"), ("protocol_error", "transport_protocol")),
        ]
        for error, expected in rejections:
            result = probe.run_probe(transport([], reject=error))
            self.assertEqual((result.outcome, result.detail), expected, error)
        events = [
            ([[{"type": "response.failed"}]], ("inconclusive", "response.failed")),
            ([[{"type": "response.incomplete"}]], ("inconclusive", "response.incomplete")),
            ([[{"type": "error"}]], ("inconclusive", "error")),
            ([[]], ("inconclusive", "incomplete_stream")),
            ([[completed([], status="incomplete")]], ("inconclusive", "not_completed")),
        ]
        for streams, expected in events:
            result = probe.run_probe(transport(streams))
            self.assertEqual((result.outcome, result.detail), expected, streams)
        bodies = []
        result = probe.run_probe(transport([[completed([meta_call(call_id=f"m{i}")])] for i in range(5)], bodies=bodies), max_turns=2)
        self.assertEqual((result.outcome, result.detail, len(bodies)), ("inconclusive", "max_turns", 2))

class LiveTests(unittest.TestCase):
    def test_config_fixed_endpoints_env_only(self):
        self.assertEqual((probe.API_ENDPOINT, probe.CODEX_ENDPOINT), ("https://api.openai.com/v1/responses", "https://chatgpt.com/backend-api/codex/responses"))
        endpoint, headers = probe.prepare_live("api", {"OPENAI_API_KEY": "api-token"})
        self.assertEqual((endpoint, headers["Authorization"]), (probe.API_ENDPOINT, "Bearer api-token"))
        endpoint, headers = probe.prepare_live("codex", {"CODEX_ACCESS_TOKEN": "codex-token", "CODEX_ACCOUNT_ID": "acct", "OPENAI_API_KEY": "api-token"})
        self.assertEqual(endpoint, probe.CODEX_ENDPOINT)
        self.assertNotIn("Authorization", headers)
        self.assertNotIn("ChatGPT-Account-ID", headers)
        endpoint, headers = probe.prepare_live("codex", {})
        self.assertEqual((endpoint, headers.get("Authorization")), (probe.CODEX_ENDPOINT, None))
        with self.assertRaises(probe.LiveConfigError) as ctx:
            probe.prepare_live("api", {"CODEX_ACCESS_TOKEN": "codex"})
        self.assertIn("OPENAI_API_KEY", str(ctx.exception))
        with self.assertRaises(probe.LiveConfigError):
            probe.prepare_live("api", {"OPENAI_API_KEY": "a\nb"})
        with self.assertRaises(probe.LiveConfigError):
            probe.prepare_live("bogus", {})
        with mock.patch("builtins.open", side_effect=AssertionError("file access")):
            probe.prepare_live("codex", {"CODEX_ACCESS_TOKEN": "codex-token"})
            probe.run_offline_self_test()

    def test_codex_helper_mock_stream_and_cli(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            log, responses = root / "bodies.jsonl", root / "responses"
            responses.mkdir()
            (responses / "0.sse").write_bytes(b"".join(sse([completed([meta_call(), read_call()])])))
            (responses / "1.sse").write_bytes(b"".join(sse([completed([message("red then blue")])])))
            helper = root / "mock_helper.py"
            helper.write_text(MOCK_CODEX_STREAM)
            command = [sys.executable, "-B", str(helper), str(log), str(responses)]
            env = {"HOME": str(root), "XDG_CONFIG_HOME": str(root / "config"), "CODEX_ACCESS_TOKEN": "legacy-secret"}
            with mock.patch.dict(os.environ, env, clear=True):
                result = probe.run_probe(lambda body: probe.open_codex_stream(body, command=command))
            self.assertEqual(result.outcome, "read_verified")
            bodies = [json.loads(line) for line in log.read_text().splitlines()]
            self.assertEqual(len(bodies), 2)
            self.assertEqual(bodies[0], probe.build_request(probe.DEFAULT_MODEL, probe.initial_history()))
            self.assertEqual(len(bodies[1]["input"]), 5)
            self.assertEqual(bodies[1]["input"][1], meta_call())
            out, err = io.StringIO(), io.StringIO()
            log.unlink()
            with mock.patch.dict(os.environ, env, clear=True), mock.patch.object(probe, "_codex_probe_command", lambda: command), \
                 contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
                self.assertEqual(probe.main(["--live", "codex"]), 0)
            self.assertIn("mode=live:codex", out.getvalue())
            self.assertIn(f"endpoint={probe.CODEX_ENDPOINT}", out.getvalue())
            self.assertIn("result=read_verified", out.getvalue())
            for leak in ("legacy-secret", "red then blue"):
                self.assertNotIn(leak, out.getvalue() + err.getvalue())

    def test_codex_helper_safe_classifications(self):
        with self.assertRaises(probe.RequestRejected) as ctx:
            probe.open_codex_stream({}, command=helper_stub(stderr="codex_probe_http_status=302\n", code=4))
        self.assertEqual((ctx.exception.status, ctx.exception.reason), (302, "redirect_refused"))
        for status, expected in ((400, ("rejected", "request_rejected")), (401, ("inconclusive", "auth_or_permission")), (403, ("inconclusive", "auth_or_permission")), (429, ("inconclusive", "rate_limited")), (500, ("inconclusive", "server_error"))):
            command = helper_stub(stderr=f"codex_probe_http_status={status}\n", code=4)
            result = probe.run_probe(lambda body: probe.open_codex_stream(body, command=command))
            self.assertEqual((result.outcome, result.detail, result.http_status), (*expected, status))
            if expected == ("inconclusive", "auth_or_permission"):
                text = probe.format_result("live:codex", result, endpoint=probe.CODEX_ENDPOINT, model=probe.DEFAULT_MODEL)
                self.assertIn("result=inconclusive", text)
                self.assertIn("detail=auth_or_permission", text)
        for kind in ("login_unavailable", "login_unusable"):
            with self.assertRaises(probe.LiveConfigError) as ctx:
                probe.open_codex_stream({}, command=helper_stub(stderr=f"MOCK_RAW_SECRET\ncodex_probe_error={kind}\n", code=2))
            message = str(ctx.exception)
            self.assertIn("existing e-agent ChatGPT login", message)
            self.assertIn("read-only reuse", message)
            self.assertIn("no refresh", message)
            self.assertNotIn("run `e-agent login`", message)
            self.assertNotIn("MOCK_RAW_SECRET", message)
        with self.assertRaises(probe.TransportError) as ctx:
            probe.open_codex_stream({}, command=helper_stub(stderr="MOCK_PRIVATE_RESPONSE\n", code=9))
        self.assertNotIn("MOCK_PRIVATE_RESPONSE", str(ctx.exception))
        result = probe.run_probe(lambda body: probe.open_codex_stream(body, command=helper_stub(stdout=b'data: {"type":"x"}\n', stderr="codex_probe_error=response_limit\n", code=5)))
        self.assertEqual((result.outcome, result.detail), ("protocol_error", "stream_protocol"))
        result = probe.run_probe(lambda body: probe.open_codex_stream(body, command=helper_stub(stderr="codex_probe_error=transport\n", code=3)))
        self.assertEqual((result.outcome, result.detail), ("inconclusive", "transport"))
        result = probe.run_probe(lambda body: probe.open_codex_stream(body, command=helper_stub(stderr="codex_probe_error=timeout\n", code=3)))
        self.assertEqual((result.outcome, result.detail), ("inconclusive", "transport"))

    def test_codex_http_error_diagnostics_and_sentinels(self):
        recognized = helper_stub(
            stderr=(
                "MOCK_RAW_SECRET\n"
                "codex_probe_http_status=400\n"
                "codex_probe_http_field=parallel_tool_calls\n"
                "codex_probe_http_kind=unsupported\n"
            ),
            code=4,
        )
        result = probe.run_probe(lambda body: probe.open_codex_stream(body, command=recognized))
        text = probe.format_result("live:codex", result, endpoint=probe.CODEX_ENDPOINT, model=probe.DEFAULT_MODEL)
        self.assertEqual(
            (result.outcome, result.detail, result.http_status, result.http_field, result.http_kind),
            ("rejected", "request_rejected", 400, "parallel_tool_calls", "unsupported"),
        )
        for expected in ("http_status=400", "http_field=parallel_tool_calls", "http_kind=unsupported", "detail=request_rejected"):
            self.assertIn(expected, text)
        self.assertNotIn("MOCK_RAW_SECRET", text)

        unknown = helper_stub(stderr="codex_probe_http_status=400\ncodex_probe_http_field=unknown\ncodex_probe_http_kind=unknown\n", code=4)
        result = probe.run_probe(lambda body: probe.open_codex_stream(body, command=unknown))
        text = probe.format_result("live:codex", result, endpoint=probe.CODEX_ENDPOINT, model=probe.DEFAULT_MODEL)
        self.assertEqual(
            (result.outcome, result.detail, result.http_status, result.http_field, result.http_kind),
            ("rejected", "request_rejected", 400, "unknown", "unknown"),
        )
        self.assertIn("http_status=400", text)
        self.assertIn("detail=request_rejected", text)

        bad = helper_stub(
            stderr=(
                "MOCK_RAW_SECRET\n"
                "codex_probe_http_status=400\n"
                "codex_probe_http_field=MOCK_FIELD_SENTINEL\n"
                "codex_probe_http_kind=MOCK_KIND_SENTINEL\n"
            ),
            code=4,
        )
        out, err = io.StringIO(), io.StringIO()
        with mock.patch.dict(os.environ, {"PATH": os.environ.get("PATH", "")}, clear=True), \
             mock.patch.object(probe, "_codex_probe_command", lambda: bad), \
             contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            self.assertEqual(probe.main(["--live", "codex"]), 1)
        printed = out.getvalue() + err.getvalue()
        self.assertIn("http_status=400", printed)
        self.assertIn("detail=request_rejected", printed)
        for leak in ("MOCK_RAW_SECRET", "MOCK_FIELD_SENTINEL", "MOCK_KIND_SENTINEL", "http_field=", "http_kind="):
            self.assertNotIn(leak, printed)

    def test_codex_build_uses_offline_locked_and_distinguishes_failure(self):
        artifact = {"reason": "compiler-artifact", "target": {"name": "codex_probe", "kind": ["example"]}, "executable": "/fake/codex_probe"}
        stdout = (json.dumps({"reason": "compiler-message", "message": "noise"}) + "\n" + json.dumps(artifact) + "\n").encode()
        with mock.patch.object(probe, "_CODEX_PROBE_EXECUTABLE", None), \
             mock.patch.object(probe.subprocess, "run", return_value=subprocess.CompletedProcess([], 0, stdout=stdout, stderr=b"")) as run:
            self.assertEqual(probe._codex_probe_command(), ["/fake/codex_probe"])
            self.assertEqual(probe._codex_probe_command(), ["/fake/codex_probe"])
            self.assertEqual(run.call_count, 1)
        command = run.call_args.args[0]
        for flag in ("--offline", "--locked", "--example", "codex_probe", "--message-format=json"):
            self.assertIn(flag, command)
        failures = [
            mock.Mock(return_value=subprocess.CompletedProcess([], 101, stdout=b"", stderr=b"SECRET_BUILD_STDERR")),
            mock.Mock(side_effect=FileNotFoundError("cargo")),
            mock.Mock(side_effect=subprocess.TimeoutExpired("cargo", 1)),
        ]
        for failure in failures:
            with mock.patch.object(probe, "_CODEX_PROBE_EXECUTABLE", None), mock.patch.object(probe.subprocess, "run", failure):
                with self.assertRaises(probe.LiveConfigError) as ctx:
                    probe._codex_probe_command()
                message = str(ctx.exception)
                self.assertIn("cargo build", message)
                self.assertIn("--offline --locked", message)
                self.assertNotIn("login", message.lower())
                self.assertNotIn("SECRET_BUILD_STDERR", message)
        out, err = io.StringIO(), io.StringIO()
        failure = mock.Mock(return_value=subprocess.CompletedProcess([], 101, stdout=b"", stderr=b"SECRET_BUILD_STDERR"))
        with mock.patch.object(probe, "_CODEX_PROBE_EXECUTABLE", None), mock.patch.object(probe.subprocess, "run", failure), \
             mock.patch.dict(os.environ, {}, clear=True), contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            self.assertEqual(probe.main(["--live", "codex"]), 2)
        self.assertIn("cargo build", err.getvalue())
        self.assertNotIn("login", err.getvalue().lower())
        self.assertNotIn("SECRET_BUILD_STDERR", out.getvalue() + err.getvalue())

    def test_codex_missing_login_with_empty_xdg(self):
        with tempfile.TemporaryDirectory() as temp:
            empty_xdg = Path(temp) / "empty-xdg"
            empty_xdg.mkdir()
            home = Path(temp) / "empty-home"
            home.mkdir()
            helper = Path(temp) / "mock_missing_helper.py"
            helper.write_text(MOCK_CODEX_MISSING_LOGIN)
            command = [sys.executable, "-B", str(helper)]
            env = {"XDG_CONFIG_HOME": str(empty_xdg), "HOME": str(home), "PATH": os.environ.get("PATH", ""), "CODEX_ACCESS_TOKEN": "should-be-ignored"}
            out, err = io.StringIO(), io.StringIO()
            with mock.patch.dict(os.environ, env, clear=True), mock.patch.object(probe, "_codex_probe_command", lambda: command), \
                 contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
                code = probe.main(["--live", "codex"])
            self.assertEqual(code, 2)
            self.assertEqual(out.getvalue(), "")
            self.assertIn("existing e-agent ChatGPT login", err.getvalue())
            self.assertIn("read-only reuse", err.getvalue())
            self.assertIn("no refresh", err.getvalue())
            self.assertNotIn("run `e-agent login`", err.getvalue())
            self.assertNotIn("Traceback", err.getvalue())
            self.assertNotIn("should-be-ignored", out.getvalue() + err.getvalue())
            self.assertFalse((empty_xdg / "e-agent" / "auth.json").exists())

    @unittest.skipUnless(os.name == "posix", "POSIX process liveness check")
    def test_codex_completed_without_eof_and_trailing_done(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            log, responses, pids = root / "bodies.jsonl", root / "responses", root / "pids.txt"
            responses.mkdir()
            (responses / "0.sse").write_bytes(b"".join(sse([completed([meta_call(), read_call()])])) + b"data: [DONE]\n\n")
            (responses / "1.sse").write_bytes(b"".join(sse([completed([message("red then blue")])])) + b"data: [DONE]\n\n")
            helper = root / "hold_helper.py"
            helper.write_text(MOCK_CODEX_HOLD)
            command = [sys.executable, "-B", str(helper), str(log), str(responses), str(pids)]
            started = time.monotonic()
            result = probe.run_probe(lambda body: probe.open_codex_stream(body, command=command, timeout=2.0))
            elapsed = time.monotonic() - started
            self.assertEqual(result.outcome, "read_verified")
            self.assertLess(elapsed, 1.5)
            pids_seen = [int(item) for item in pids.read_text().split()]
            self.assertEqual(len(pids_seen), 2)
            for pid in pids_seen:
                self.assertTrue(wait_process_gone(pid), f"helper process {pid} still alive")
        # A trailing [DONE] after response.completed in the same batch is not needed for completion.
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            log, responses = root / "bodies.jsonl", root / "responses"
            responses.mkdir()
            (responses / "0.sse").write_bytes(b"".join(sse([completed([message("red then blue")])])) + b"data: [DONE]\n\n")
            helper = root / "stream_helper.py"
            helper.write_text(MOCK_CODEX_STREAM)
            command = [sys.executable, "-B", str(helper), str(log), str(responses)]
            outcome = probe.consume_sse(probe.open_codex_stream({}, command=command))
            self.assertEqual((outcome["status"], outcome["text"]), ("completed", "red then blue"))

    @unittest.skipUnless(os.name == "posix", "POSIX process liveness check")
    def test_codex_helper_hang_times_out_and_reaps_child(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            helper, pid_file = root / "hang_helper.py", root / "pid.txt"
            helper.write_text(MOCK_CODEX_HANG)
            command = [sys.executable, "-B", str(helper), str(pid_file)]
            started = time.monotonic()
            result = probe.run_probe(lambda body: probe.open_codex_stream(body, command=command, timeout=1.0))
            elapsed = time.monotonic() - started
            self.assertEqual((result.outcome, result.detail), ("inconclusive", "transport"))
            self.assertLess(elapsed, 3.0)
            self.assertTrue(pid_file.exists())
            self.assertTrue(wait_process_gone(int(pid_file.read_text())))

    def test_http_redirect_headers_and_sse(self):
        hits = {"redirect": 0, "target": 0, "reject": 0, "json": 0, "sse": 0}
        routes = {
            "/reject": (400, None, b"SECRET_BODY", {"x-request-id": "req-secret-123", "x-secret-header": "SECRET_HEADER"}),
            "/sse": (200, "text/event-stream", b'data: {"type":"response.completed","response":{"status":"completed","output":[]}}\n\n', {"x-request-id": "req-ok-123"}),
        }
        class Handler(http.server.BaseHTTPRequestHandler):
            def do_POST(self):
                self.rfile.read(int(self.headers.get("Content-Length", "0")))
                if self.path in ("/redirect", "/target"):
                    hits[self.path[1:]] += 1
                    if self.path == "/redirect":
                        self.send_response(302)
                        self.send_header("Location", f"http://127.0.0.1:{self.server.server_port}/target")
                    else:
                        self.send_response(200)
                        self.send_header("Content-Type", "text/event-stream")
                    self.end_headers()
                    return
                hits[self.path[1:]] += 1
                status, ctype, body, extra = routes[self.path]
                self.send_response(status)
                if ctype:
                    self.send_header("Content-Type", ctype)
                for key, value in extra.items():
                    self.send_header(key, value)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
            def log_message(self, *args):
                pass
        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        base, headers = f"http://127.0.0.1:{server.server_address[1]}", {"Content-Type": "application/json", "Accept": "text/event-stream"}
        try:
            with self.assertRaises(probe.RequestRejected) as ctx:
                list(probe.open_stream(base + "/redirect", headers, {"x": 1}, timeout=5))
            self.assertEqual((ctx.exception.status, ctx.exception.reason, hits["target"], hasattr(ctx.exception, "request_id")), (302, "redirect_refused", 0, False))
            result = probe.run_probe(lambda body: probe.open_stream(base + "/reject", headers, body, timeout=5))
            text = probe.format_result("live:api", result, endpoint=probe.API_ENDPOINT, model=probe.DEFAULT_MODEL)
            self.assertEqual((result.outcome, result.detail, result.http_status), ("rejected", "request_rejected", 400))
            self.assertIn("http_status=400", text)
            self.assertEqual((result.http_field, result.http_kind), ("", ""))
            for leak in ("SECRET_BODY", "SECRET_HEADER", "req-secret-123"):
                self.assertNotIn(leak, text)
            outcome = probe.consume_sse(probe.open_stream(base + "/sse", headers, {"x": 1}, timeout=5))
            self.assertEqual((outcome["status"], "req-ok-123" in repr(outcome)), ("completed", False))
        finally:
            server.shutdown()
            server.server_close()
            thread.join(timeout=5)

    def test_cli_default_live_and_no_echo(self):
        out = io.StringIO()
        with mock.patch.dict(os.environ, {"OPENAI_API_KEY": "sk-secret", "CODEX_ACCESS_TOKEN": "codex-secret"}, clear=True):
            with contextlib.redirect_stdout(out), contextlib.redirect_stderr(io.StringIO()):
                self.assertEqual(probe.main([]), 0)
        self.assertIn("mode=offline", out.getvalue())
        self.assertNotIn("sk-secret", out.getvalue())
        self.assertNotIn("red then blue", out.getvalue())
        err = io.StringIO()
        with mock.patch.dict(os.environ, {}, clear=True), contextlib.redirect_stderr(err), contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(probe.main(["--live", "api"]), 2)
        self.assertIn("OPENAI_API_KEY", err.getvalue())
        captured = []
        def fake_open_stream(endpoint, headers, body, **kwargs):
            captured.append((endpoint, dict(headers), body))
            return iter(sse([completed([message("red then blue")])]))
        out = io.StringIO()
        env = {"OPENAI_API_KEY": "sk-secret", "CODEX_ACCESS_TOKEN": "codex-secret", "CODEX_ACCOUNT_ID": "acct"}
        with mock.patch.dict(os.environ, env, clear=True), mock.patch.object(probe, "open_stream", fake_open_stream):
            with contextlib.redirect_stdout(out), contextlib.redirect_stderr(io.StringIO()):
                self.assertEqual(probe.main(["--live", "api"]), 1)
        self.assertEqual(captured[0][0], probe.API_ENDPOINT)
        self.assertEqual(captured[0][1]["Authorization"], "Bearer sk-secret")
        for secret in ("sk-secret", "codex-secret", "red then blue"):
            self.assertNotIn(secret, out.getvalue())

    def test_bad_status_line_is_fixed_transport_error(self):
        class BadStatusOpener:
            def open(self, request, timeout=None):
                raise http.client.BadStatusLine("MOCK_PRIVATE_RESPONSE")

        out, err = io.StringIO(), io.StringIO()
        with mock.patch.dict(os.environ, {"OPENAI_API_KEY": "sk-secret"}, clear=True), \
             mock.patch.object(probe, "_build_opener", lambda: BadStatusOpener()), \
             contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            code = probe.main(["--live", "api"])
        self.assertEqual(code, 1)
        self.assertIn("result=inconclusive", out.getvalue())
        self.assertIn("detail=transport", out.getvalue())
        for text in (out.getvalue(), err.getvalue()):
            self.assertNotIn("MOCK_PRIVATE_RESPONSE", text)

if __name__ == "__main__":
    unittest.main()
