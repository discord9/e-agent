#!/usr/bin/env python3
"""Real-browser acceptance for archived-only background completions.

Phase 1 (real stack): isolated ``e-agent --serve`` (temporary XDG config/state,
temporary workspace, dynamic ports) + stdlib mock OpenAI provider + real
headless chromium rendering the CURRENT checkout's ``src/ui/`` bundle
(``tests/e2e/common.assemble_html``). It proves, through product-visible
behavior only:

  1. A background task completes BEFORE the tool-continuation safe point (a
     foreground ``sleep`` holds the tool batch). At that safe point the
     ``background_completion`` entry is already persisted (``archived_only:
     true``) and the task panel shows real finished rows. The chat gains one
     CLOSED report card per completion (``details.bg-report``) whose summary
     carries only already-safe metadata while the report body stays unreadable
     in the page text, and the streaming reply stays one unbroken bubble.
  2. When Main goes idle, one ordinary persisted ``Notice`` (the batch
     summary) appears in the chat automatically; the test detects it by notice
     COUNT and by the persisted ``notice`` entry — it never parses Notice or
     assistant text to decide delivery. No provider request ever carries the
     report body (the only model-facing form is the bounded summary).
  3. Reload: history replay renders the SAME card (key, summary, full body) for
     every archived ``background_completion`` entry, still closed; expanding it
     once shows the complete report — a unique mark beyond the 512-byte Notice
     preview and the 512-char tool preview appears exactly once — and makes no
     request. The summary ``Notice`` renders once and the original report stays
     retrievable through the history API.

Phase 2 (frontend contract, mocked same-origin API, still a real browser):
missing / false ``archived_only`` keeps the OLD rendering — old
``background_completion`` records and live completion events without the flag
are still shown as notices, so old reports and subagent reports stay
retrievable, while archived ones render as closed report cards there too.

Run (never builds Rust):
  cd tests/e2e
  EAGENT_BIN=/abs/path/to/e-agent uv run --with playwright python3 \\
      background_delivery_web.py
"""
import asyncio
import json
import os
import re
import shutil
import socket
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.request
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

ROOT = Path(__file__).resolve().parents[2]
ARTIFACT_ROOT = ROOT / ".e-agent" / "background-delivery-web"
DEFAULT_BROWSER = Path(
    "/mnt/nvme_rust/cargo-home/playwright-browsers/"
    "chromium_headless_shell-1228/chrome-headless-shell-linux64/chrome-headless-shell")
PROMPT = "ARCHIVED-ONLY-ACCEPTANCE"
KEEPER_TITLE = "arch-keeper-title"
KEEPER_COMMAND = "sleep 300"
# The idle batch Notice shape is fixed by tests/e2e/background_delivery_acceptance.py.
BATCH_HEADER = "[background completions delivered as a batch]"
BACKGROUND_REMINDER_START = "Continue independent work if available; otherwise end your turn."
LONG_HEAD = "REPORT-ONE-HEAD"
LONG_MIDDLE = "REPORT-ONE-MIDDLE-MARKER"     # beyond the bounded preview
SHORT_BODY = "REPORT-TWO-BODY"
QUICK_TITLES = ("long-bg", "short-bg")
# Marks are assembled at run time so the command text never contains them.
QUICK_COMMANDS = (
    "sleep 0.3; printf 'REPORT-ONE-%s\n' HEAD; head -c 2048 /dev/zero | tr '\\0' 'x';"
    " printf '\nREPORT-ONE-%s\n' MIDDLE-MARKER",
    "sleep 0.6; printf 'REPORT-TWO-%s' BODY",
)
QUICK_MARKS = (LONG_HEAD, LONG_MIDDLE, SHORT_BODY)
FOREGROUND_COMMAND = "sleep 2"
STREAM_BEFORE = "turn-before-"
STREAM_AFTER = "turn-after"
SAFE_POINT_HOLD = 10.0


def fail(message):
    raise AssertionError(message)


def free_port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def sse(chunk):
    return "data: " + json.dumps(chunk, separators=(",", ":")) + "\n\n"


def tool_chunks(calls):
    """One assistant message carrying every tool call in ``calls``."""
    tool_calls = []
    for index, (call_id, arguments) in enumerate(calls):
        tool_calls.append({
            "index": index, "id": call_id, "type": "function",
            "function": {"name": "bash",
                         "arguments": json.dumps(arguments, separators=(",", ":"))},
        })
    return [
        {"id": "arch-call", "object": "chat.completion.chunk", "model": "arch-mock",
         "choices": [{"index": 0, "delta": {"role": "assistant", "tool_calls": tool_calls},
                      "finish_reason": None}]},
        {"id": "arch-call", "object": "chat.completion.chunk", "model": "arch-mock",
         "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]},
    ]


def text_chunks(text):
    return [
        {"id": "arch-text", "object": "chat.completion.chunk", "model": "arch-mock",
         "choices": [{"index": 0, "delta": {"role": "assistant", "content": text},
                      "finish_reason": None}]},
        {"id": "arch-text", "object": "chat.completion.chunk", "model": "arch-mock",
         "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]},
    ]


class MockHandler(BaseHTTPRequestHandler):
    lock = threading.Lock()
    streamed = False
    safe_point = threading.Event()
    # Every provider request's message array, in arrival order: the model-facing
    # view must never carry a report body (only the bounded summary Notice).
    requests = []

    def log_message(self, _fmt, *_args):
        return

    def do_GET(self):
        if self.path == "/health":
            self.send_response(200)
            self.end_headers()
            self.wfile.write(b"ok")
        else:
            self.send_error(404)

    def do_POST(self):
        raw = self.rfile.read(int(self.headers.get("Content-Length", "0")))
        request = json.loads(raw)
        messages = request.get("messages", [])
        with MockHandler.lock:
            MockHandler.requests.append(messages)
        tool_rounds = sum(1 for m in messages if m.get("role") == "tool")
        plan = self.plan(tool_rounds)
        if plan and isinstance(plan[0], tuple):
            self.respond_stream(plan)
        else:
            self.respond_chunks(plan)

    def plan(self, tool_rounds):
        if tool_rounds == 0:
            # Three background tasks start first; the trailing FOREGROUND call
            # keeps the tool batch busy until both quick tasks completed, so
            # they are durable already when the next model call is made.
            calls = [("call-keeper", {"command": KEEPER_COMMAND, "background": True,
                                      "title": KEEPER_TITLE})]
            for title, command in zip(QUICK_TITLES, QUICK_COMMANDS):
                calls.append(("call-" + title, {"command": command,
                                                "background": True, "title": title}))
            calls.append(("call-foreground", {"command": FOREGROUND_COMMAND}))
            return tool_chunks(calls)
        with MockHandler.lock:
            first = not MockHandler.streamed
            MockHandler.streamed = True
        if first:
            # Reaching this request IS the tool-continuation safe point: the
            # completions were folded/persisted before the model call.
            MockHandler.safe_point.set()
            return [(STREAM_BEFORE, SAFE_POINT_HOLD), (STREAM_AFTER, 0)]
        return text_chunks("mock idle delivery turn done")

    def respond_chunks(self, chunks):
        body = "".join(sse(chunk) for chunk in chunks) + "data: [DONE]\n\n"
        encoded = body.encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(encoded)))
        self.end_headers()
        self.wfile.write(encoded)

    def respond_stream(self, plan):
        """Chunked SSE so the reply spans the whole safe-point hold."""
        self.protocol_version = "HTTP/1.1"
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.send_header("Transfer-Encoding", "chunked")
        self.end_headers()

        def write(text):
            data = text.encode()
            self.wfile.write(b"%x\r\n" % len(data) + data + b"\r\n")
            self.wfile.flush()

        for text, delay in plan:
            write(sse({"id": "arch-stream", "object": "chat.completion.chunk",
                       "model": "arch-mock",
                       "choices": [{"index": 0, "delta": {"role": "assistant", "content": text},
                                    "finish_reason": None}]}))
            if delay:
                time.sleep(delay)
        write(sse({"id": "arch-stream", "object": "chat.completion.chunk",
                   "model": "arch-mock",
                   "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}))
        write("data: [DONE]\n\n")
        self.wfile.write(b"0\r\n\r\n")
        self.wfile.flush()
        self.close_connection = True


def request(base, token, method, path, body=None):
    data = None if body is None else json.dumps(body).encode()
    headers = {"Authorization": "Bearer " + token}
    if data is not None:
        headers["Content-Type"] = "application/json"
    req = urllib.request.Request(base + path, data=data, headers=headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=5) as response:
            text = response.read().decode()
            return response.status, json.loads(text) if text else None
    except urllib.error.HTTPError as error:
        text = error.read().decode()
        return error.code, json.loads(text) if text else None


def wait_until(description, predicate, timeout=30):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        last = predicate()
        if last:
            return last
        time.sleep(0.1)
    fail(f"timed out waiting for {description}")


def history_entries(base, token, session_id):
    status, payload = request(base, token, "GET", f"/api/sessions/{session_id}/history")
    if status != 200:
        fail(f"history for {session_id}: HTTP {status}, {payload!r}")
    return payload.get("entries", [])


def completions_with(entries, mark):
    return [entry for entry in entries if entry.get("type") == "background_completion"
            and mark in (entry.get("output") or "")]


def notice_entry_count(entries):
    return sum(1 for entry in entries if entry.get("type") == "notice")


def create_session(base, token):
    session_id = "archived-only-" + uuid.uuid4().hex[:10]
    status, _ = request(base, token, "POST", "/api/sessions", {"id": session_id})
    if status != 201:
        fail(f"create session {session_id}: HTTP {status}")
    return session_id


def start_prompt(base, token, session_id):
    status, _ = request(base, token, "POST", f"/api/sessions/{session_id}/prompt",
                        {"text": PROMPT})
    if status != 202:
        fail(f"prompt: HTTP {status}")


def cancel_tasks(base, token, session_ids):
    if not token or not session_ids:
        return
    try:
        status, tasks = request(base, token, "GET", "/api/tasks")
    except (OSError, urllib.error.URLError):
        return
    if status != 200:
        return
    for task in tasks or []:
        if task.get("session_id") not in session_ids:
            continue
        try:
            request(base, token, "DELETE",
                    f"/api/sessions/{task['session_id']}/tasks/{task['id']}")
        except (OSError, urllib.error.URLError):
            pass


async def wait_for(description, predicate, timeout=40):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        last = predicate()
        if last:
            return last
        await asyncio.sleep(0.2)
    fail(f"timed out waiting for {description}")


async def chat_text(page):
    return await page.inner_text("#messages")


async def chat_notice_count(page):
    return await page.evaluate(
        "() => document.querySelectorAll('#messages .notice').length")


async def notice_texts(page):
    return await page.evaluate(
        "() => [...document.querySelectorAll('#messages .notice')]"
        ".map((node) => node.innerText)")


async def assistant_bubbles(page):
    return await page.evaluate(
        "() => [...document.querySelectorAll('#messages .msg-assistant .msg-body')]"
        ".map((node) => node.innerText)")


async def wait_chat_text(page, text, timeout=40000):
    await page.wait_for_function(
        "t => { const m = document.getElementById('messages');"
        " return !!m && m.innerText.includes(t); }",
        arg=text, timeout=timeout)


async def install_event_recorder(page):
    """Capture each completion event together with the chat it arrived into."""
    await page.evaluate("""() => {
      window.__bgEvents = [];
      const original = applyLiveEvent;
      applyLiveEvent = function (name, payload) {
        if (name === "BackgroundCompleted" || name === "BackgroundCompletionNotice") {
          const before = document.querySelectorAll("#messages .notice").length;
          const cardsBefore = document.querySelectorAll("#messages details.bg-report").length;
          const result = original(name, payload);
          const after = document.querySelectorAll("#messages .notice").length;
          const cardsAfter = document.querySelectorAll("#messages details.bg-report").length;
          window.__bgEvents.push({
            name: name,
            payload: payload,
            notices_before: before,
            notices_after: after,
            cards_before: cardsBefore,
            cards_after: cardsAfter,
            chat: document.getElementById("messages").innerText || "",
          });
          return result;
        }
        return original(name, payload);
      };
    }""")


async def recorded_events(page):
    return await page.evaluate("() => window.__bgEvents || []")


async def report_cards(page):
    """Collapsed archived-report cards: key, open state, summary, full body."""
    return await page.evaluate("""() => [...document.querySelectorAll(
        '#messages details.bg-report')].map((card) => {
          const body = card.querySelector('.tool-result');
          const summary = card.querySelector('summary');
          return {
            key: card.getAttribute('data-bg-report-key'),
            open: card.hasAttribute('open'),
            summary: summary ? summary.innerText : '',
            body: body ? body.textContent : '',
            body_visible: body ? body.innerText : '',
          };
        })""")


async def wait_report_cards(page, expected, timeout=40000):
    """Wait until at least ``expected`` report cards exist; return them."""
    end = time.monotonic() + timeout
    last = []
    while time.monotonic() < end:
        last = await report_cards(page)
        if len(last) >= expected:
            return last
        await asyncio.sleep(0.2)
    fail(f"timed out waiting for {expected} report cards, saw {len(last)}: {last!r}")


async def open_session_page(browser, base, token, html, session_id):
    context = await browser.new_context(viewport={"width": 1280, "height": 900})
    page = await context.new_page()
    page.set_default_timeout(20000)
    errors = []
    requests = []
    page.on("request", lambda r: requests.append(r.url))
    page.on("pageerror", lambda e: errors.append("pageerror: " + str(e)))
    page.on("console", lambda m: errors.append("console.error: " + m.text)
            if m.type == "error" and "Failed to load resource" not in m.text else None)
    await page.add_init_script(
        "localStorage.setItem('eagent_token', %s)" % json.dumps(token))

    async def serve_checkout(page_route):
        if page_route.request.resource_type == "document":
            await page_route.fulfill(status=200,
                                     content_type="text/html; charset=utf-8", body=html)
        else:
            await page_route.continue_()

    await page.route("**/*", serve_checkout)
    await page.goto(base + "/?session=" + session_id, wait_until="load")
    await page.wait_for_function(
        "id => state.sessionId === id && state.initSource === 'history'",
        arg=session_id, timeout=30000)
    return context, page, errors, requests


async def visible_live_rows(page):
    return await page.evaluate(
        "() => [...document.querySelectorAll("
        "'#composerTasks .task-row:not(.task-row-finished)')]"
        ".map((row) => row.textContent)")


async def finished_row_lines(page):
    return await page.evaluate(
        "() => [...document.querySelectorAll("
        "'#composerTasks .tasks-finished-body .task-row-finished')]"
        ".map((row) => ((row.querySelector('.task-line') || {}).textContent || ''))")


async def open_task_panel(page):
    await page.wait_for_selector("#tasksToggleBar:not([hidden])", timeout=30000)
    await page.click("#tasksToggleBar")
    await page.wait_for_selector("#composerTasks .tasks-finished-header", timeout=30000)
    await page.click("#composerTasks .tasks-finished-header")
    await page.wait_for_selector("#composerTasks .tasks-finished-body:not([hidden])",
                                 timeout=20000)


async def wait_finished_row(page, title, timeout=40000):
    await page.wait_for_function(
        "t => [...document.querySelectorAll("
        "'#composerTasks .tasks-finished-body .task-row-finished')]"
        ".some((row) => row.textContent.includes(t))",
        arg=title, timeout=timeout)


def persisted_notice_texts(entries):
    return [str(entry.get("text") or "") for entry in entries
            if entry.get("type") == "notice"]


async def legacy_completion_cards(page):
    """Chat nodes that render a completion report the OLD notice way.

    Archived completions must never appear here: they use the report card.
    """
    return await page.evaluate("""() => [...document.querySelectorAll("#messages .notice")]
        .filter((node) => node.classList.contains("delegate-complete")
                       || node.querySelector(".notice-output"))
        .map((node) => node.innerText)""")


def no_report_body(chat):
    """No report BODY text is readable in the chat (cards stay closed)."""
    return not any(mark in chat for mark in QUICK_MARKS)


def request_carries_report_body(messages, marks):
    """True when a provider request's messages contain any report body mark."""
    joined = json.dumps(messages, ensure_ascii=False)
    return any(mark in joined for mark in marks)


def assert_no_js_errors(errors):
    if errors:
        fail("browser JS errors: " + "; ".join(errors[:5]))


async def run_real_case(browser, base, token, html, session_id):
    context, page, errors, requests = await open_session_page(
        browser, base, token, html, session_id)
    try:
        await install_event_recorder(page)
        start_prompt(base, token, session_id)
        await open_task_panel(page)
        await wait_chat_text(page, STREAM_BEFORE)

        # 1. Tool-continuation safe point: the completions are durable (and the
        #    panel has real finished rows). The chat gains one CLOSED report
        #    card per archived completion -- never a batch header, never the
        #    report body in readable page text.
        await wait_for("tool-continuation safe point",
                       lambda: MockHandler.safe_point.is_set(), timeout=60)
        await wait_for("persisted completions at the safe point",
                       lambda: all(completions_with(history_entries(base, token, session_id), mark)
                                   for mark in QUICK_MARKS), timeout=20)
        entries = history_entries(base, token, session_id)
        for mark in QUICK_MARKS:
            entry = completions_with(entries, mark)[-1]
            if entry.get("archived_only") is not True:
                fail(f"new Main completion lacks archived_only:true: {entry!r}")
            if entry.get("subagent_session_id") is not None:
                fail(f"bash completion gained a structured subagent id: {entry!r}")

        # The start reminder (BACKGROUND_REMINDER) is the only notice that may
        # exist here; wait for it so the baseline is deterministic.
        await page.wait_for_function(
            "t => [...document.querySelectorAll('#messages .notice')]"
            ".some((node) => node.innerText.includes(t))",
            arg=BACKGROUND_REMINDER_START, timeout=30000)
        baseline_notices = await notice_texts(page)
        baseline_persisted = persisted_notice_texts(entries)
        dom_sample = (await page.evaluate(
            "() => document.getElementById('messages').innerText || ''"))[:400]
        print("SAFE-POINT chat notices:", json.dumps(baseline_notices, ensure_ascii=False)[:600])
        print("SAFE-POINT persisted notices:",
              json.dumps(baseline_persisted, ensure_ascii=False)[:600])
        print("SAFE-POINT chat DOM sample:", json.dumps(dom_sample, ensure_ascii=False))

        # The only safe-point notice is the start reminder: distinguish it from
        # a premature batch delivery.
        if not any(BACKGROUND_REMINDER_START in text for text in baseline_persisted):
            fail(f"safe-point persisted notices are not the start reminder: "
                 f"{baseline_persisted!r}")
        for text in baseline_notices + baseline_persisted:
            if text.startswith(BATCH_HEADER):
                fail(f"batch delivery arrived during the active turn: {text!r}")
            if any(mark in text for mark in QUICK_MARKS):
                fail(f"completion report body leaked into a notice: {text!r}")
        # Every archived completion becomes ONE report card, closed by default,
        # with its full body already in the DOM but not in the page text.
        cards = await wait_report_cards(page, len(QUICK_TITLES), timeout=30000)
        if len(cards) != len(QUICK_TITLES):
            fail(f"expected one report card per archived completion: {cards!r}")
        for card in cards:
            if card["open"]:
                fail(f"report card must start collapsed: {card!r}")
            if not card["body"]:
                fail(f"report card body is empty: {card!r}")
            if LONG_MIDDLE in (card["body_visible"] or ""):
                fail(f"collapsed report card exposed its body text: {card!r}")
            if any(mark in card["summary"] for mark in QUICK_MARKS):
                fail(f"report card summary leaked report text: {card!r}")
            if "后台任务" not in card["summary"]:
                fail(f"report card summary lacks the task identity: {card!r}")
        if not any(LONG_MIDDLE in card["body"] for card in cards):
            fail(f"no report card carries the full long report: {cards!r}")
        chat = await chat_text(page)
        if BATCH_HEADER in chat:
            fail(f"batch header visible during the active turn: {chat!r}")
        if not no_report_body(chat):
            fail(f"report body text became readable while Main was active: {chat!r}")
        legacy = await legacy_completion_cards(page)
        if legacy:
            fail(f"archived-only completion used the old notice path: {legacy!r}")
        bubbles = await assistant_bubbles(page)
        if not any(STREAM_BEFORE in text for text in bubbles):
            fail(f"streaming reply bubble missing: {bubbles!r}")
        # The model never sees the report: no provider request carries it.
        with MockHandler.lock:
            seen_requests = list(MockHandler.requests)
        for index, messages in enumerate(seen_requests):
            if request_carries_report_body(messages, (LONG_MIDDLE,)):
                fail(f"provider request #{index} carried the report body: "
                     f"{json.dumps(messages, ensure_ascii=False)[:400]!r}")

        # Real finished rows at the tool continuation (not just running rows).
        for title in QUICK_TITLES:
            await wait_finished_row(page, title, timeout=30000)
        # The finished API keeps the parent session and carries no structured
        # child id for bash rows; the rendered rows show no child identity.
        status, finished_api = request(base, token, "GET", "/api/tasks/finished")
        if status != 200 or not isinstance(finished_api, list):
            fail(f"/api/tasks/finished failed: HTTP {status}, {finished_api!r}")
        for title in QUICK_TITLES:
            api_row = next((row for row in finished_api
                            if (row.get("label") or "") == title), None)
            if api_row is None:
                fail(f"/api/tasks/finished lacks {title!r}: {finished_api!r}")
            if api_row.get("session_id") != session_id:
                fail(f"finished row lost its parent session id: {api_row!r}")
            if api_row.get("subagent_session_id") is not None:
                fail(f"bash finished row gained a subagent_session_id: {api_row!r}")
        for line in await finished_row_lines(page):
            if "子代理会话" in line:
                fail(f"bash finished row rendered a child session identity: {line!r}")
        rows = await visible_live_rows(page)
        if len(rows) != 1 or KEEPER_COMMAND not in (rows[0] or ""):
            fail(f"live panel should keep only the keeper task: {rows!r}")

        # 2. The turn finishes as one unbroken bubble. Recorded archived events
        #    must never have changed the chat notice count.
        await wait_chat_text(page, STREAM_AFTER, timeout=60000)
        bubbles = await assistant_bubbles(page)
        if not any(STREAM_BEFORE in text and STREAM_AFTER in text for text in bubbles):
            fail(f"completion events interrupted the streaming reply: {bubbles!r}")
        arrivals = [event for event in await recorded_events(page)
                    if event.get("name") in ("BackgroundCompleted", "BackgroundCompletionNotice")]
        archived = [event for event in arrivals
                    if (event.get("payload") or {}).get("archived_only") is True]
        if not archived:
            fail(f"live completion events carried no archived_only:true: {arrivals!r}")
        for event in archived:
            if event.get("notices_before") != event.get("notices_after"):
                fail(f"archived_only event changed the chat notice count: {event!r}")
            if not no_report_body(event.get("chat") or ""):
                fail(f"archived_only live event exposed a report body: {event!r}")
            if (event.get("cards_after") or 0) - (event.get("cards_before") or 0) > 1:
                fail(f"archived_only event added more than one card: {event!r}")
        # Duplicate arrival paths (transient BackgroundCompleted + durable
        # BackgroundCompletionNotice) must not duplicate a card.
        if len(await report_cards(page)) != len(QUICK_TITLES):
            fail(f"completion events duplicated a report card: "
                 f"{(await report_cards(page))!r}")

        # 3. Idle: exactly ONE new persisted batch Notice relative to the
        #    safe-point baseline, in the sibling test's BATCH_HEADER shape.
        await page.wait_for_function(
            "n => document.querySelectorAll('#messages .notice').length > n",
            arg=len(baseline_notices), timeout=60000)
        notices = await notice_texts(page)
        if len(notices) != len(baseline_notices) + 1:
            fail(f"idle delivery added {len(notices) - len(baseline_notices)} notices, "
                 f"expected exactly one: {notices!r}")
        batch_notice = notices[-1]
        if not batch_notice.startswith(BATCH_HEADER):
            fail(f"idle notice is not the batch summary: {batch_notice!r}")
        for title in QUICK_TITLES:
            if title not in batch_notice:
                fail(f"batch notice lacks task {title!r}: {batch_notice!r}")
        if not re.search(r"read_output ref=\S+", batch_notice):
            fail(f"batch notice carries no report pointer: {batch_notice!r}")

        await wait_for("persisted idle summary notice",
                       lambda: notice_entry_count(history_entries(base, token, session_id))
                       == len(baseline_persisted) + 1, timeout=40)
        entries = history_entries(base, token, session_id)
        batch_entries = [text for text in persisted_notice_texts(entries)
                         if text.startswith(BATCH_HEADER)]
        if len(batch_entries) != 1:
            fail(f"expected exactly one persisted batch Notice: {batch_entries!r}")
        # The idle Notice is a plain notice: it adds no report card, and the
        # model-facing request of that delivery turn carries the bounded summary
        # only (never the report body).
        live_cards = await report_cards(page)
        if len(live_cards) != len(QUICK_TITLES):
            fail(f"idle delivery changed the report cards: {live_cards!r}")
        with MockHandler.lock:
            delivery_request = MockHandler.requests[-1] if MockHandler.requests else []
        delivery_text = json.dumps(delivery_request, ensure_ascii=False)
        if BATCH_HEADER not in delivery_text:
            fail(f"idle delivery request carried no batch summary: {delivery_text[:400]!r}")
        if LONG_MIDDLE in delivery_text:
            fail(f"idle delivery request carried the report body: {delivery_text[:400]!r}")

        # 4. Reload: the SAME card comes back for each archived completion (still
        #    closed), the batch Notice persists, and the full report body stays
        #    retrievable from history.
        def assistant_persisted():
            for item in history_entries(base, token, session_id):
                assistant = (item.get("message") or {}).get("Assistant") or {}
                content = assistant.get("content") or ""
                if STREAM_BEFORE in content and STREAM_AFTER in content:
                    return True
            return False
        await wait_for("persisted assistant reply", assistant_persisted, timeout=40)

        await page.reload(wait_until="load")
        await page.wait_for_function(
            "id => state.sessionId === id && state.initSource === 'history'"
            " && document.querySelectorAll('#messages .msg-assistant').length > 0",
            arg=session_id, timeout=30000)
        entries = history_entries(base, token, session_id)
        persisted_notices = notice_entry_count(entries)
        chat = await chat_text(page)
        if STREAM_BEFORE not in chat or STREAM_AFTER not in chat:
            fail(f"reload replay lost the assistant reply: {chat!r}")
        if chat.count(BATCH_HEADER) != 1:
            fail(f"reload replayed {chat.count(BATCH_HEADER)} batch headers: {chat!r}")
        if LONG_MIDDLE in chat:
            fail(f"reload replayed the archived original report text: {chat!r}")
        replay_notices = await chat_notice_count(page)
        if replay_notices != persisted_notices:
            fail(f"reload replayed {replay_notices} notices for "
                 f"{persisted_notices} persisted notices (archived entries leaked?): {chat!r}")
        # Live and reload render the SAME card: identical key, summary and full
        # body, still closed.
        reload_cards = await wait_report_cards(page, len(live_cards), timeout=30000)
        live_by_key = {card["key"]: card for card in live_cards}
        for card in reload_cards:
            if card["open"]:
                fail(f"reload rendered an open report card: {card!r}")
            live = live_by_key.get(card["key"])
            if live is None:
                fail(f"reload card has no live counterpart: {card!r} / {live_cards!r}")
            if live["summary"] != card["summary"]:
                fail(f"reload card summary differs from live: {card!r} vs {live!r}")
            if live["body"] != card["body"]:
                fail(f"reload card body differs from live ({len(card['body'])} vs "
                     f"{len(live['body'])} chars): {card['summary']!r}")
        # Expand once: the whole report, including the unique mark far beyond the
        # 512-byte Notice preview and the 512-char tool preview, appears once.
        long_card = next((card for card in reload_cards if LONG_MIDDLE in card["body"]), None)
        if long_card is None:
            fail(f"no reloaded card carries the long report body: {reload_cards!r}")
        requests_before_expand = len(requests)
        await page.click("#messages details.bg-report[data-bg-report-key=%s] > summary"
                         % json.dumps(long_card["key"]))
        await page.wait_for_function(
            "m => document.getElementById('messages').innerText.includes(m)",
            arg=LONG_MIDDLE, timeout=20000)
        expanded = next((card for card in await report_cards(page)
                         if card["key"] == long_card["key"]), None)
        if expanded is None or not expanded["open"]:
            fail(f"clicking the summary did not expand the card: {expanded!r}")
        if len(expanded["body"]) <= 2000:
            fail(f"expanded card body is not the full report: {len(expanded['body'])} chars")
        chat = await chat_text(page)
        if chat.count(LONG_MIDDLE) != 1:
            fail(f"expanded report showed its middle mark {chat.count(LONG_MIDDLE)} times: "
                 f"{chat[-600:]!r}")
        for url in requests[requests_before_expand:]:
            if "/output" in url:
                fail(f"expanding a report card fetched the report: {url!r}")
        for mark in QUICK_MARKS:
            stored = completions_with(entries, mark)
            if not stored:
                fail(f"original report {mark!r} is not retrievable from history")
            if stored[-1].get("archived_only") is not True:
                fail(f"stored completion {mark!r} lost archived_only:true")
        if LONG_MIDDLE not in (completions_with(entries, LONG_MIDDLE)[-1].get("output") or ""):
            fail("archived long report body is not retrievable from history")
        await open_task_panel(page)
        for title in QUICK_TITLES:
            await wait_finished_row(page, title)
        assert_no_js_errors(errors)
    finally:
        await context.close()


# ---------------------------------------------------------------------------
# Phase 2: archived_only=false / missing keeps the OLD rendering (real browser,
# mocked same-origin API; no Rust involved).
# ---------------------------------------------------------------------------
COMPAT_SESSION = "compat-historical"
COMPAT_HISTORY = {"entries": [
    {"type": "message", "message": {"User": {"content": "compat question", "images": []}}},
    {"type": "background_completion", "id": 41, "output": "compat-old-report",
     "label": "compat-old"},
    {"type": "background_completion", "id": 42, "output": "compat-archived-report",
     "label": "compat-archived", "archived_only": True},
    # New structured delegate row: real id wins over the fake body first line,
    # and the full output (including that first line) stays untrimmed.
    {"type": "background_completion", "id": 45, "label": "compat-delegate-new",
     "kind": "delegate", "subagent_session_id": "sub-real-45",
     "output": "subagent session: sub-fake-45\ncompat-delegate-body"},
    {"type": "background_completion", "id": 46, "label": "compat-fork-new",
     "kind": "delegate", "subagent_session_id": "fork-real-46",
     "output": "fork session: fork-fake-46\ncompat-fork-body"},
    # Legacy delegate row (no structured field) keeps the old rendering.
    {"type": "background_completion", "id": 47, "label": "compat-delegate-legacy",
     "kind": "delegate", "output": "subagent session: sub-legacy-47\ncompat-legacy-body"},
    # Explicit shell row whose body starts like a delegate: never misread.
    {"type": "background_completion", "id": 48, "label": "compat-shell",
     "kind": "bash", "output": "subagent session: sub-fake-48\ncompat-shell-body"},
    {"type": "message", "message": {"Assistant": {
        "content": "compat-answer", "tool_calls": [], "reasoning": None}}},
], "next_before_seq": None}
# Finished-panel rows: the same authoritative-id rules as the running panel
# (and the durable projection), rendered from GET /api/tasks/finished.
COMPAT_FINISHED = [
    {"session_id": COMPAT_SESSION, "seq": 910, "id": 61,
     "label": "finished-delegate", "kind": "delegate", "status": "completed",
     "exit_code": 0, "duration_ms": 123,
     "subagent_session_id": "sub-finished-61",
     "output": "subagent session: sub-fake-61\nfinished-delegate-body"},
    {"session_id": COMPAT_SESSION, "seq": 911, "id": 62,
     "label": "finished-legacy", "kind": "delegate", "status": "completed",
     "output": "subagent session: sub-legacy-62\nfinished-legacy-body"},
    {"session_id": COMPAT_SESSION, "seq": 912, "id": 63,
     "label": "finished-shell", "kind": "bash", "status": "completed",
     "exit_code": 0, "subagent_session_id": "sub-stray-63",
     "output": "subagent session: sub-fake-63\nfinished-shell-body"},
]
# One running task keeps the task panel visible; it is never expanded/clicked.
COMPAT_LIVE_TASKS = [
    {"session_id": COMPAT_SESSION, "id": 70, "kind": "bash",
     "label": "compat-keeper", "full_command": "sleep 300", "output": ""},
]
COMPAT_LIVE = [
    ("BackgroundCompletionNotice", {"id": 43, "output": "compat-live-legacy",
                                    "label": "compat-live-legacy"}),
    ("BackgroundCompletionNotice", {"id": 44, "output": "compat-live-archived",
                                    "label": "compat-live-archived",
                                    "archived_only": True}),
    ("BackgroundCompletionNotice", {
        "id": 49, "label": "compat-live-delegate", "kind": "delegate",
        "subagent_session_id": "sub-live-49",
        "output": "subagent session: sub-fake-49\ncompat-live-delegate-body"}),
    ("BackgroundCompletionNotice", {
        "id": 50, "label": "compat-live-shell", "kind": "bash",
        "output": "subagent session: sub-fake-50\ncompat-live-shell-body"}),
]


class CompatHandler(BaseHTTPRequestHandler):
    html = ""
    # Every path this mocked origin is asked for, so the test can prove that
    # rendering report cards adds no request of its own.
    paths = []

    def log_message(self, _fmt, *_args):
        return

    def do_GET(self):
        path = self.path.split("?")[0]
        CompatHandler.paths.append(path)
        if path == "/":
            return self.reply(200, self.html, "text/html; charset=utf-8")
        if path == "/api/sessions":
            return self.reply(200, json.dumps([
                {"id": COMPAT_SESSION, "status": "Idle", "active": True,
                 "title": "compat"}]))
        if path == f"/api/sessions/{COMPAT_SESSION}/history":
            return self.reply(200, json.dumps(COMPAT_HISTORY))
        if path.endswith("/events"):
            return self.sse()
        if path == "/api/tasks":
            return self.reply(200, json.dumps(COMPAT_LIVE_TASKS))
        if path == "/api/tasks/finished":
            return self.reply(200, json.dumps(COMPAT_FINISHED))
        return self.reply(200, "{}")

    def do_POST(self):
        CompatHandler.paths.append(self.path.split("?")[0])
        return self.reply(200, "{}")

    def reply(self, code, body, ctype="application/json"):
        data = body.encode()
        self.send_response(code)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def sse(self):
        self.protocol_version = "HTTP/1.1"
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.send_header("Transfer-Encoding", "chunked")
        self.end_headers()

        def write(text):
            data = text.encode()
            self.wfile.write(b"%x\r\n" % len(data) + data + b"\r\n")
            self.wfile.flush()

        write("event: bootstrap\ndata: " + json.dumps({
            "entries": COMPAT_HISTORY["entries"], "locations": [],
            "next_before_seq": None, "replay": []}) + "\n\n")
        time.sleep(0.8)
        for name, payload in COMPAT_LIVE:
            write("event: " + name + "\ndata: " + json.dumps(payload) + "\n\n")
            time.sleep(0.1)
        time.sleep(60)


async def run_compat_case(browser, base):
    context = await browser.new_context(viewport={"width": 1280, "height": 900})
    page = await context.new_page()
    page.set_default_timeout(20000)
    errors = []
    page.on("pageerror", lambda e: errors.append("pageerror: " + str(e)))
    await page.add_init_script("localStorage.setItem('eagent_token', 'compat-token')")
    await page.goto(base + "/?session=" + COMPAT_SESSION, wait_until="load")
    await page.wait_for_function(
        "id => state.sessionId === id && state.initSource === 'history'"
        " && document.getElementById('messages').innerText.includes('compat-answer')",
        arg=COMPAT_SESSION, timeout=30000)
    chat = await chat_text(page)
    if "compat-old-report" not in chat:
        fail(f"old record without archived_only must still render: {chat!r}")
    if "compat-archived-report" in chat:
        fail(f"archived report body must stay collapsed in the chat: {chat!r}")
    cards = await wait_report_cards(page, 1, timeout=20000)
    history_card = next((card for card in cards
                         if "compat-archived-report" in card["body"]), None)
    if history_card is None or history_card["open"]:
        fail(f"archived_only history entry must render one closed report card: {cards!r}")
    await page.wait_for_function(
        "() => document.getElementById('messages').innerText.includes('compat-live-legacy')",
        timeout=30000)
    chat = await chat_text(page)
    if "compat-live-archived" in chat:
        fail(f"archived live report body must stay collapsed in the chat: {chat!r}")
    cards = await wait_report_cards(page, 2, timeout=20000)
    live_card = next((card for card in cards if "compat-live-archived" in card["body"]), None)
    if live_card is None or live_card["open"]:
        fail(f"archived_only live notice must render one closed report card: {cards!r}")
    # New structured completions (history + live) identify the delegate from
    # the real field, never from the body, and keep the output's first line.
    await page.wait_for_function(
        "() => document.getElementById('messages').innerText.includes('compat-live-shell-body')"
        " && document.getElementById('messages').innerText.includes('compat-live-delegate-body')",
        timeout=30000)
    notices = await page.evaluate("""() => [...document.querySelectorAll("#messages .notice.delegate-complete")]
        .map((node) => ({
          session: (node.querySelector('.delegate-session') || {}).textContent || '',
          body: (node.querySelector('.tool-markdown') || {}).textContent || '',
          text: node.innerText,
        }))""")
    by_body = {}
    for notice in notices:
        for mark in ("compat-delegate-body", "compat-fork-body", "compat-legacy-body",
                     "compat-live-delegate-body"):
            if mark in notice["body"]:
                by_body[mark] = notice
    expected_sessions = {
        "compat-delegate-body": "子代理会话 sub-real-45",
        "compat-fork-body": "子代理会话 fork-real-46",
        "compat-legacy-body": "子代理会话 sub-legacy-47",
        "compat-live-delegate-body": "子代理会话 sub-live-49",
    }
    for mark, session in expected_sessions.items():
        notice = by_body.get(mark)
        if notice is None:
            fail(f"structured/legacy delegate completion {mark} rendered as notice: {notices!r}")
        if notice["session"] != session:
            fail(f"delegate identity for {mark} came from the wrong place: "
                 f"{notice!r}, expected {session!r}")
    # New records must not strip the first output line; legacy records keep
    # the old first-line-stripped rendering.
    new_del = by_body["compat-delegate-body"]["body"]
    if "subagent session: sub-fake-45" not in new_del or "compat-delegate-body" not in new_del:
        fail(f"new delegate completion stripped its output: {new_del!r}")
    fork_body = by_body["compat-fork-body"]["body"]
    if "fork session: fork-fake-46" not in fork_body or "compat-fork-body" not in fork_body:
        fail(f"new fork completion stripped its output: {fork_body!r}")
    live_body = by_body["compat-live-delegate-body"]["body"]
    if "subagent session: sub-fake-49" not in live_body:
        fail(f"live delegate completion stripped its output: {live_body!r}")
    legacy_body = by_body["compat-legacy-body"]["body"]
    if "subagent session: sub-legacy-47" in legacy_body:
        fail(f"legacy delegate row lost its old first-line-stripped rendering: {legacy_body!r}")
    # No fake body id may become an identity chip.
    all_sessions = await page.evaluate(
        "() => [...document.querySelectorAll('#messages .delegate-session')]"
        ".map((node) => node.textContent)")
    for fake in ("sub-fake-45", "fork-fake-46", "sub-fake-49", "sub-fake-48", "sub-fake-50"):
        if any(fake in session for session in all_sessions):
            fail(f"fake body id {fake!r} became a delegate identity: {all_sessions!r}")
    # Explicit shell rows (history + live) with a fake delegate first line stay
    # plain bash notices.
    chat = await chat_text(page)
    for expected in ("compat-shell-body", "compat-live-shell-body",
                     "subagent session: sub-fake-48", "subagent session: sub-fake-50"):
        if expected not in chat:
            fail(f"explicit shell completion lost its report text {expected!r}: {chat!r}")
    for mark in ("compat-shell-body", "compat-live-shell-body"):
        for notice in notices:
            if mark in notice["body"] or mark in notice["text"]:
                fail(f"explicit shell completion {mark} was misread as a delegate: {notice!r}")
    # Finished panel rows: delegate rows display the authoritative structured
    # child id while keeping the original parent session; a legacy delegate
    # keeps the old display (body never parsed); an explicit non-delegate
    # rejects its conflicting structured id.
    await page.evaluate("() => pollTasks()")
    await open_task_panel(page)
    await wait_finished_row(page, "finished-delegate")
    finished_rows = await page.evaluate("""() => [...document.querySelectorAll(
        '#composerTasks .tasks-finished-body .task-row-finished')].map((row) => ({
          id: (row.querySelector('.tid') || {}).textContent || '',
          line: (row.querySelector('.task-line') || {}).textContent || '',
        }))""")
    finished_by_id = {row["id"]: row["line"] for row in finished_rows}
    parent_tag = "会话 " + COMPAT_SESSION
    delegate_line = finished_by_id.get("#61", "")
    if ("子代理会话 sub-finished-61" not in delegate_line
            or parent_tag not in delegate_line
            or "sub-fake-61" in delegate_line):
        fail(f"finished delegate row lost its authoritative child/parent ids: "
             f"{delegate_line!r} / {finished_rows!r}")
    legacy_line = finished_by_id.get("#62", "")
    if ("子代理会话" in legacy_line or "sub-legacy-62" in legacy_line
            or parent_tag not in legacy_line):
        fail(f"finished legacy delegate row must keep the old display: "
             f"{legacy_line!r}")
    shell_line = finished_by_id.get("#63", "")
    if ("子代理会话" in shell_line or "sub-stray-63" in shell_line
            or parent_tag not in shell_line):
        fail(f"finished explicit non-delegate row must hide the conflicting id: "
             f"{shell_line!r}")
    # Rendering the cards must not fetch any report/task-detail endpoint: the
    # body comes from the event/history entry that was already in hand.
    unexpected = [path for path in CompatHandler.paths
                  if "/output" in path or re.search(r"/tasks/\d+", path)]
    if unexpected:
        fail(f"report cards requested report endpoints: {unexpected!r}")
    if errors:
        fail("browser JS errors in the compat phase: " + "; ".join(errors[:5]))
    await context.close()


async def run_acceptance(browser_path, base, token, html, session_id, compat_base):
    from playwright.async_api import async_playwright

    async with async_playwright() as playwright:
        browser = await playwright.chromium.launch(executable_path=str(browser_path))
        try:
            await run_real_case(browser, base, token, html, session_id)
            await run_compat_case(browser, compat_base)
        finally:
            await browser.close()


def main():
    import common

    binary = Path(os.environ.get("EAGENT_BIN", ROOT / "target" / "debug" / "e-agent"))
    if not binary.is_file() or not os.access(binary, os.X_OK):
        print(f"SKIP: built binary is not executable: {binary}\n"
              "  build it and set EAGENT_BIN (this test never builds Rust)", file=sys.stderr)
        return 2
    browser_path = Path(os.environ.get("EAGENT_CHROME", DEFAULT_BROWSER))
    if not browser_path.is_file():
        print(f"SKIP: chromium headless shell not found: {browser_path}", file=sys.stderr)
        return 2
    try:
        import playwright  # noqa: F401
    except ImportError:
        print("SKIP: playwright is not importable; run with:\n"
              "  uv run --with playwright python3 background_delivery_web.py", file=sys.stderr)
        return 2

    run = ARTIFACT_ROOT / ("run-" + uuid.uuid4().hex[:12])
    config = run / "config" / "e-agent"
    state = run / "state"
    workspace = run / "workspace"
    config.mkdir(parents=True)
    state.mkdir(parents=True)
    workspace.mkdir(parents=True)
    mock_port, server_port, compat_port = free_port(), free_port(), free_port()
    (config / "config.toml").write_text(
        "default = \"mock/archive\"\n"
        "[providers.mock]\n"
        f"base_url = \"http://127.0.0.1:{mock_port}/v1\"\n"
        "api_key_env = \"E2E_MOCK_KEY\"\n"
        "[models.\"mock/archive\"]\nmodel = \"arch-mock\"\n",
        encoding="utf-8",
    )
    html = common.assemble_html()
    mock = ThreadingHTTPServer(("127.0.0.1", mock_port), MockHandler)
    threading.Thread(target=mock.serve_forever, daemon=True).start()
    CompatHandler.html = html
    compat = ThreadingHTTPServer(("127.0.0.1", compat_port), CompatHandler)
    threading.Thread(target=compat.serve_forever, daemon=True).start()
    env = os.environ.copy()
    env.update({"XDG_CONFIG_HOME": str(run / "config"), "XDG_STATE_HOME": str(state),
                "HOME": str(run / "home"), "E2E_MOCK_KEY": "local-only"})
    Path(env["HOME"]).mkdir()
    server_log = (run / "server.log").open("w", encoding="utf-8")
    server = subprocess.Popen(
        [str(binary), "--serve", "--host", "127.0.0.1", "--port", str(server_port),
         "--workspace", str(workspace)],
        env=env, stdout=server_log, stderr=subprocess.STDOUT)
    base = f"http://127.0.0.1:{server_port}"
    compat_base = f"http://127.0.0.1:{compat_port}"
    token_path = state / "e-agent" / "server.token"
    token = None
    session_id = None
    ok = False
    try:
        def ready():
            nonlocal token
            if server.poll() is not None:
                fail(f"server exited {server.returncode}; log={run / 'server.log'}")
            if not token_path.exists():
                return False
            token = token_path.read_text().strip()
            return request(base, token, "GET", "/api/tasks")[0] == 200
        wait_until("server readiness", ready)
        session_id = create_session(base, token)
        asyncio.run(run_acceptance(browser_path, base, token, html, session_id, compat_base))
        print("PASS: task durable at the tool-continuation safe point; chat gained only "
              "closed report cards")
        print("PASS: task panel showed real finished rows while Main was active")
        print("PASS: streamed reply stayed one unbroken bubble across the completions")
        print("PASS: idle delivery arrived as exactly one ordinary persisted Notice")
        print("PASS: model requests carried the bounded summary only, never the report body")
        print("PASS: reload rendered the same closed cards; one click shows the whole report")
        print("PASS: archived_only missing/false still renders the old notice path")
        ok = True
        return 0
    finally:
        cancel_tasks(base, token, [session_id] if session_id else [])
        if server.poll() is None:
            server.terminate()
            try:
                server.wait(timeout=5)
            except subprocess.TimeoutExpired:
                server.kill()
                server.wait(timeout=5)
        server_log.close()
        for httpd in (mock, compat):
            httpd.shutdown()
            httpd.server_close()
        if ok:
            shutil.rmtree(run, ignore_errors=True)
        else:
            print(f"artifacts retained: {run}", file=sys.stderr)


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except AssertionError as error:
        print("FAIL:", error, file=sys.stderr)
        raise SystemExit(1)
