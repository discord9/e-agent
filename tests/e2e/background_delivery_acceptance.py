#!/usr/bin/env python3
"""Isolated real-server acceptance for main-session background delivery.

What this proves through the REAL entry points (a real `e-agent --serve`
process, the public prompt/history API, and the production bash/read_output
tools) against a stdlib mock provider:

A. Active turn: two background bash completions are committed at a tool-batch
   safe point. They are NOT in that turn's next tool-continuation request
   (the report bodies are absent), the turn ends normally, and exactly ONE
   automatic turn follows carrying the batched Notice: task ids, labels, a
   bounded preview and `read_output` refs. The mock reads one ref back and the
   full report text comes from `read_output`, so nothing was lost while the
   live chat saw no report body.
B. Queued user priority: while the turn is still in flight a user prompt is
   queued. That user turn's request does NOT contain the batch, and the batch
   arrives in the automatic turn after it.

Every byte of state is temporary (isolated HOME/XDG/temp workspace), and the
test never reads a real provider, session store, or config.
"""
import json
import os
from pathlib import Path
import re
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

REPO_ROOT = Path(__file__).resolve().parents[2]
BINARY = Path(os.environ.get("EAGENT_BIN", REPO_ROOT / "target/debug/e-agent")).resolve()

BATCH_HEADER = "[background completions delivered as a batch]"
LONG_HEAD = "REPORT-ONE-HEAD"
LONG_MIDDLE = "REPORT-ONE-MIDDLE-MARKER"
SHORT_BODY = "REPORT-TWO-BODY"


def port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def sse(response, model):
    chunk = {"id": "background-delivery", "object": "chat.completion.chunk", "model": model,
             "choices": [{"index": 0, "delta": response, "finish_reason": None}]}
    finish = "tool_calls" if "tool_calls" in response else "stop"
    end = {"id": "background-delivery", "object": "chat.completion.chunk", "model": model,
           "choices": [{"index": 0, "delta": {}, "finish_reason": finish}]}
    return b"".join(("data: " + json.dumps(item, separators=(",", ":")) + "\n\n").encode()
                    for item in (chunk, end)) + b"data: [DONE]\n\n"


def tool_call(call_id, name, arguments):
    return {"tool_calls": [{"index": 0, "id": call_id, "type": "function",
                            "function": {"name": name,
                                         "arguments": json.dumps(arguments, ensure_ascii=False)}}]}


def content_list(request):
    return [message["content"] for message in request.get("messages") or []
            if isinstance(message.get("content"), str)]


def last_user_text(request):
    for message in reversed(request.get("messages") or []):
        if message.get("role") == "user" and isinstance(message.get("content"), str):
            return message["content"]
    return ""


def long_report():
    return LONG_HEAD + "\n" + ("x" * 2048) + "\n" + LONG_MIDDLE


def main():
    if not BINARY.is_file() or not os.access(BINARY, os.X_OK):
        print(f"SETUP ERROR: executable e-agent binary not found: {BINARY}; build it first",
              file=sys.stderr)
        return 2

    root = Path(tempfile.mkdtemp(prefix="background-delivery-"))
    workspace = root / "workspace"
    workspace.mkdir()
    (root / "config/e-agent").mkdir(parents=True)
    for name in ("home", "state", "cache"):
        (root / name).mkdir()
    mock_port, api_port = port(), port()
    requests, errors = [], []
    lock = threading.Lock()
    release_active_turn = threading.Event()
    active_turn_reached = threading.Event()

    def decide(text):
        """Deterministic per-session state machine (substring checks only)."""
        if "START_BATCH" in text:
            if "started background task" not in text:
                return {"tool_calls": [
                    {"index": 0, "id": "bg-one", "type": "function",
                     "function": {"name": "bash", "arguments": json.dumps({
                         "command": "sleep 1; printf '%s' '" + long_report() + "'",
                         "background": True, "title": "long-bg"})}},
                    {"index": 1, "id": "bg-two", "type": "function",
                     "function": {"name": "bash", "arguments": json.dumps({
                         "command": "sleep 1; printf '%s' '" + SHORT_BODY + "'",
                         "background": True, "title": "short-bg"})}},
                ]}
            if BATCH_HEADER in text:
                if LONG_MIDDLE in text:
                    return {"content": "BATCH-DONE"}
                match = re.search(r"read_output ref=(eout1\.[A-Za-z0-9_.-]+)", text)
                if not match:
                    raise AssertionError("batch notice carries no read_output ref")
                return tool_call("read-report", "read_output", {"ref": match.group(1)})
            if "checkpoint" not in text:
                return tool_call("checkpoint-call", "bash",
                                 {"command": "sleep 2; printf checkpoint"})
            return {"content": "TURN-DONE"}
        if "START_USER_PRIORITY" in text:
            if "started background task" not in text:
                return {"tool_calls": [
                    {"index": 0, "id": "prio-bg", "type": "function",
                     "function": {"name": "bash", "arguments": json.dumps({
                         "command": "sleep 1; printf '%s' '" + SHORT_BODY + "'",
                         "background": True, "title": "priority-bg"})}},
                ]}
            if BATCH_HEADER in text:
                return {"content": "PRIORITY-BATCH-DONE"}
            if "USER-FOLLOW-UP" in text:
                return {"content": "USER-TURN-DONE"}
            active_turn_reached.set()
            if not release_active_turn.wait(30):
                raise AssertionError("active turn was never released")
            return {"content": "PRIORITY-TURN-DONE"}
        raise AssertionError("unexpected provider request: " + text[-400:])

    class Mock(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_POST(self):
            try:
                if self.path != "/v1/chat/completions":
                    raise AssertionError(f"unexpected provider path {self.path!r}")
                body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                text = "\n".join(content_list(body))
                latest_user = last_user_text(body)
                with lock:
                    requests.append(body)
                    (root / "provider-requests.json").write_text(
                        json.dumps(requests, indent=2), encoding="utf-8")

                response = decide(text)
                payload = sse(response, body.get("model", "mock"))
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Connection", "close")
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)
                self.wfile.flush()
            except Exception as exc:  # noqa: BLE001 - surfaced by the driver
                with lock:
                    errors.append(repr(exc))
                try:
                    self.send_error(500, str(exc))
                except OSError:
                    pass

    mock = ThreadingHTTPServer(("127.0.0.1", mock_port), Mock)
    threading.Thread(target=mock.serve_forever, daemon=True).start()
    (root / "config/e-agent/config.toml").write_text(
        'default = "mock/delivery-e2e"\n'
        '[providers.mock]\n'
        f'base_url = "http://127.0.0.1:{mock_port}/v1"\n'
        'api_key_env = "DELIVERY_E2E_KEY"\n'
        '[models."mock/delivery-e2e"]\n'
        'model = "delivery-e2e-model"\n'
        '[session]\nbackend = "jsonl"\n', encoding="utf-8")
    env = os.environ.copy()
    env.update({
        "HOME": str(root / "home"), "XDG_CONFIG_HOME": str(root / "config"),
        "XDG_STATE_HOME": str(root / "state"), "XDG_CACHE_HOME": str(root / "cache"),
        "DELIVERY_E2E_KEY": "isolated-dummy-value",
        "NO_PROXY": "127.0.0.1,localhost", "no_proxy": "127.0.0.1,localhost",
    })
    log = (root / "server.log").open("wb")
    proc = subprocess.Popen(
        [str(BINARY), "--serve", "--host", "127.0.0.1", "--port", str(api_port),
         "--workspace", str(workspace)],
        cwd=workspace, env=env, stdout=log, stderr=subprocess.STDOUT)
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    try:
        token_path = root / "state/e-agent/server.token"
        deadline = time.monotonic() + 30
        while time.monotonic() < deadline and not (
                token_path.exists() and token_path.stat().st_size):
            if proc.poll() is not None:
                raise AssertionError(f"server exited during startup; see {root / 'server.log'}")
            time.sleep(.05)
        token = token_path.read_text(encoding="utf-8").strip()
        base = f"http://127.0.0.1:{api_port}"

        def api(method, path, data=None, status=200):
            request = urllib.request.Request(
                base + path, data=json.dumps(data).encode() if data is not None else None,
                method=method,
                headers={"Authorization": "Bearer " + token,
                         "Content-Type": "application/json"})
            try:
                with opener.open(request, timeout=10) as response:
                    assert response.status == status, (response.status, method, path)
                    raw = response.read()
                    return json.loads(raw) if raw else None
            except urllib.error.HTTPError as exc:
                actual = exc.read().decode(errors="replace")
                raise AssertionError(f"{method} {path}: {exc.code} {actual}") from exc

        def wait_for(predicate, label, timeout=90):
            end = time.monotonic() + timeout
            while time.monotonic() < end:
                if errors:
                    raise AssertionError("mock provider failed: " + errors[0])
                if proc.poll() is not None:
                    raise AssertionError(f"server exited while waiting for {label}")
                value = predicate()
                if value:
                    return value
                time.sleep(.1)
            raise AssertionError(f"timeout waiting for {label}")

        def session_history(session):
            return api("GET", f"/api/sessions/{session}/history")["entries"]

        def wait_idle(session):
            def idle():
                sessions = api("GET", "/api/sessions")
                meta = next((item for item in sessions if item.get("id") == session), None)
                return meta is not None and meta.get("status") == "Idle"
            wait_for(idle, f"{session} idle")

        # Allow the HTTP server to finish initialization.
        for _ in range(200):
            try:
                api("GET", "/api/sessions")
                break
            except (OSError, urllib.error.URLError, AssertionError):
                time.sleep(.05)

        # ---- Scenario A: active turn, one idle batch, full report readable ----
        session_a = "delivery-active"
        api("POST", "/api/sessions", {"id": session_a, "initial_prompt": "START_BATCH"}, 201)

        def scenario_a_done():
            history = json.dumps(session_history(session_a), ensure_ascii=False)
            return "BATCH-DONE" in history and BATCH_HEADER in history
        wait_for(scenario_a_done, "scenario A batch delivery")
        wait_idle(session_a)
        with lock:
            observed = list(requests)
        bodies = [json.dumps(request, ensure_ascii=False) for request in observed]
        # Find the active turn's continuation round: it carried the checkpoint
        # tool result and the final answer ended the turn.
        continuation = [request for request in observed
                        if "checkpoint" in json.dumps(request, ensure_ascii=False)
                        and "TURN-DONE" in json.dumps(request, ensure_ascii=False)]
        # The continuation round request itself is the one that must not carry
        # the reports; identify it as the request whose last message is the
        # checkpoint tool result.
        def is_checkpoint_result(request):
            messages = request.get("messages") or []
            return bool(messages) and messages[-1].get("role") == "tool" and \
                "checkpoint" in str(messages[-1].get("content"))
        continuation_requests = [request for request in observed if is_checkpoint_result(request)]
        if len(continuation_requests) != 1:
            raise AssertionError(
                f"expected one tool-continuation round, got {len(continuation_requests)}")
        active_text = json.dumps(continuation_requests[0], ensure_ascii=False)
        # The report BODIES also appear inside the model's own earlier bash
        # command arguments, so the real assertion is that no completion
        # projection (and no batch notice) is present in this round.
        for forbidden in (BATCH_HEADER, "[background task 1 completed",
                          "[background task 2 completed"):
            if forbidden in active_text:
                raise AssertionError(
                    f"an active turn's continuation round received {forbidden!r}")
        # The first request that carries the batch notice is the batch turn's
        # own request (later rounds inherit it as history).
        batch_requests = [request for request in observed
                          if BATCH_HEADER in json.dumps(request, ensure_ascii=False)]
        if not batch_requests:
            raise AssertionError("no request carried the batch notice")
        notices = [message["content"] for message in batch_requests[0].get("messages") or []
                   if isinstance(message.get("content"), str)
                   and message["content"].startswith(BATCH_HEADER)]
        if len(notices) != 1:
            raise AssertionError(f"expected one batch notice message, got {len(notices)}")
        notice = notices[0]
        for needle in ("#1", "#2", "long-bg", "short-bg", "read_output ref=eout1."):
            if needle not in notice:
                raise AssertionError(f"batch notice lacks {needle!r}")
        if LONG_MIDDLE in notice:
            raise AssertionError("the batch notice preview is not bounded")
        if len(notice) > 4096:
            raise AssertionError(f"the batch notice is not bounded: {len(notice)} bytes")
        read_requests = [request for request in observed
                         if '"offset"' in json.dumps(request, ensure_ascii=False)
                         and LONG_MIDDLE in json.dumps(request, ensure_ascii=False)]
        if not read_requests:
            raise AssertionError("read_output never returned the full report")
        history_a = session_history(session_a)
        batch_notices = [entry for entry in history_a
                         if entry.get("type") == "notice"
                         and str(entry.get("text", "")).startswith(BATCH_HEADER)]
        if len(batch_notices) != 1:
            raise AssertionError(f"expected exactly one batch Notice, got {len(batch_notices)}")
        archived = [entry for entry in history_a
                    if entry.get("type") == "background_completion"
                    and entry.get("archived_only") is True]
        if len(archived) != 2:
            raise AssertionError(f"expected two archived completions, got {len(archived)}")
        long_archived = next((entry for entry in archived if entry.get("id") == 1), None)
        if long_archived is None or LONG_MIDDLE not in long_archived.get("output", ""):
            raise AssertionError("the archived completion lost its full report")
        print(f"PASS A: active turn excluded reports, one idle batch, full report via read_output; "
              f"artifacts: {root}", flush=True)

        # ---- Scenario B: a queued user turn never consumes the batch ----
        session_b = "delivery-user-priority"
        api("POST", "/api/sessions", {"id": session_b, "initial_prompt": "START_USER_PRIORITY"}, 201)
        wait_for(lambda: active_turn_reached.is_set(), "held active turn")
        api("POST", f"/api/sessions/{session_b}/prompt", {"prompt": "USER-FOLLOW-UP"}, 202)
        release_active_turn.set()
        wait_for(lambda: "PRIORITY-BATCH-DONE" in json.dumps(
            session_history(session_b), ensure_ascii=False), "scenario B batch delivery")
        wait_idle(session_b)
        with lock:
            observed = list(requests)
        user_turn = [request for request in observed
                     if last_user_text(request) == "USER-FOLLOW-UP"]
        if len(user_turn) != 1:
            raise AssertionError(f"expected one queued user turn, got {len(user_turn)}")
        if BATCH_HEADER in json.dumps(user_turn[0], ensure_ascii=False):
            raise AssertionError("a queued user turn consumed the pending batch")
        priority_batch = [request for request in observed
                          if BATCH_HEADER in json.dumps(request, ensure_ascii=False)
                          and "PRIORITY-TURN-DONE" in json.dumps(request, ensure_ascii=False)]
        if len(priority_batch) != 1:
            raise AssertionError("the batch did not follow the user turn")
        print(f"PASS B: queued user turn kept priority, batch delivered afterwards; "
              f"artifacts: {root}", flush=True)
        return 0
    except Exception:
        try:
            print("--- diagnostics ---", file=sys.stderr)
            with lock:
                print(f"provider requests: {len(requests)}; mock errors: {errors}",
                      file=sys.stderr)
            print((root / "server.log").read_text(errors="replace")[-4000:], file=sys.stderr)
            for session_file in sorted((workspace / ".e-agent/sessions").glob("*.jsonl")):
                print(f"== {session_file.name}", file=sys.stderr)
                for line in session_file.read_text(errors="replace").splitlines():
                    print(line[:400], file=sys.stderr)
        except Exception as dump_error:  # noqa: BLE001 - diagnostics only
            print(f"diagnostics failed: {dump_error!r}", file=sys.stderr)
        raise
    finally:
        release_active_turn.set()
        if proc is not None and proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                proc.kill()
        log.close()


if __name__ == "__main__":
    try:
        sys.exit(main())
    except AssertionError as exc:
        print(f"FAIL: {exc}", file=sys.stderr)
        sys.exit(1)
