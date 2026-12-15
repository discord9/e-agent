#!/usr/bin/env python3
"""聊天视图用例（基于 05fc4c8 已合入功能）：

  * chat_open_sse     —— 侧边栏树打开会话、加载历史；
                          SSE 基本流（mock 事件）：status/UserPrompt/AssistantDelta/
                          ReasoningDelta/ToolCall/ToolResult/AssistantText/Notice/
                          Usage/Error 的渲染；Busy 状态取消可用。
  * chat_state_preserved —— 状态保留：切走再切回，草稿 / 滚动位置 / 消息缓存
                          原样恢复，且不重新加载历史。
  * chat_error_render —— 错误渲染：statusLabel('Failed(xx)')=失败、error chip、
                          appendError 前缀、Finished 禁输入。
  * conflict_card    —— 并发写冲突（按当前合入现状）：Failed 状态 -> 「失败」chip、
                         冲突错误消息渲染为「错误: 」普通行（无 .msg-error.conflict
                         友好卡片 —— 卡片未合入，用例登记现状）。
"""
import json

import common

def S(id_, status="Idle", busy=False, parent=None, title=None, active=True):
    return {"id": id_, "model": "flash", "role": "fixer" if parent else "main",
            "status": status, "busy": busy, "active": active,
            "parent_session_id": parent, "title": title,
            "entry_count": 2, "created_at": "2026-01-01T00:00:00Z"}

async def run_chat_open_sse(c):
    c.sessions = [S("main-idle", "Idle", False, None, "主会话")]
    c.history = {
        "entries": [
            {"type": "message", "message": {"User": {"content": "你好，帮我看看", "images": []}}},
            {"type": "message", "message": {"Assistant": {"content": "好的，`<workspace>/.e-agent/agents/*.md` 和 <workspace>。",
                "tool_calls": [{"id": "call1", "name": "bash", "arguments": '{"command":"ls"}'}],
                "reasoning": None}}},
            {"type": "message", "message": {"Tool": {"call_id": "call1", "name": "bash",
                "content": "file1\nfile2", "is_error": False, "synthetic": False}}},
            {"type": "compaction", "summary": "早期内容已压缩", "retained": []},
        ],
        "next_before_seq": None,
    }
    c.sse_body = "\n\n".join([
        "event: status\ndata: {\"status\":\"Busy\"}",
        "event: UserPrompt\ndata: {\"type\":\"user_prompt\",\"session_id\":\"s1\",\"seq\":1,\"text\":\"再来一次\"}",
        "event: AssistantDelta\ndata: {\"type\":\"assistant_delta\",\"session_id\":\"s1\",\"seq\":2,\"delta\":\"正在\"}",
        "event: AssistantDelta\ndata: {\"type\":\"assistant_delta\",\"session_id\":\"s1\",\"seq\":3,\"delta\":\"处理\"}",
        "event: ReasoningDelta\ndata: {\"type\":\"reasoning_delta\",\"session_id\":\"s1\",\"seq\":4,\"delta\":\"推理中\"}",
        "event: ToolCall\ndata: {\"type\":\"tool_call\",\"session_id\":\"s1\",\"seq\":5,\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"a.txt\\\"}\"}",
        "event: ToolResult\ndata: {\"type\":\"tool_result\",\"session_id\":\"s1\",\"seq\":6,\"is_error\":true,\"content\":\"文件不存在\"}",
        "event: AssistantText\ndata: {\"type\":\"assistant_text\",\"session_id\":\"s1\",\"seq\":7,\"text\":\"出错了，**换个方式**，`<workspace>/.e-agent/agents/*.md` 和 <workspace>。\"}",
        "event: Notice\ndata: {\"type\":\"notice\",\"session_id\":\"s1\",\"seq\":8,\"text\":\"系统提示行\"}",
        "event: Usage\ndata: {\"type\":\"usage\",\"session_id\":\"s1\",\"seq\":9,\"context_input\":1234,\"session\":{\"input_tokens\":100,\"output_tokens\":50}}",
        "event: Error\ndata: {\"type\":\"error\",\"session_id\":\"s1\",\"seq\":10,\"error\":\"回合失败\"}",
    ]) + "\n\n"

    await c.start()
    await c.open_sidebar()
    await c.page.locator("#sidebarTree .tree-row", has_text="main-idle").first.locator(".tree-id").click()
    await c.page.wait_for_function("() => state.sessionId === 'main-idle'")
    await c.page.wait_for_timeout(800)
    c.check("openSession：进入当前会话", await c.ev("state.sessionId") == "main-idle",
            await c.ev("state.sessionId"))
    c.check("openSession：标题与会话 id 显示",
            "主会话" in (await c.page.locator("#chatSessionId").text_content())
            and "main-idle" in (await c.page.locator("#chatSessionId").text_content()), "")
    c.check("标签页标题同步当前会话名",
            await c.ev("document.title") == "主会话 · e-agent", await c.ev("document.title"))
    c.check("openSession：chatView 可见且退出空状态",
            await c.ev("!els.chatView.classList.contains('hidden') && !els.chatView.classList.contains('no-session')"), "")

    # history 渲染
    t = await c.ev("els.messages.textContent")
    c.check("历史：用户消息", "你好，帮我看看" in t, "")
    c.check("历史：助手消息", "好的，" in t and "<workspace>/.e-agent/agents/*.md" in t
            and "<workspace>" in t, "")
    history_body = c.page.locator("#messages .msg-assistant .msg-body").first
    c.check("历史：占位符 DOM 文本无嵌套 HTML",
            await history_body.locator("code").first.text_content() == "<workspace>/.e-agent/agents/*.md"
            and await history_body.locator("code").first.locator("*").count() == 0,
            await history_body.inner_html())
    c.check("历史：工具卡片（bash + 完成）",
            await c.ev("els.messages.querySelectorAll('.tool-card').length") >= 1
            and "bash" in t and "file1" in t, "")
    c.check("历史：压缩分界线", "—— 上下文已压缩 ——" in t and "早期内容已压缩" in t, "")

    # SSE live 事件
    c.check("SSE：UserPrompt 渲染", "再来一次" in t, "")
    c.check("SSE：AssistantDelta 累积（正在处理）", "正在" in t and "处理" in t, "")
    c.check("SSE：ReasoningDelta 进思考块", "推理中" in t, "")
    c.check("SSE：ToolCall + 错误 ToolResult（失败）",
            "read_file" in t and "文件不存在" in t
            and await c.ev("els.messages.querySelectorAll('.tool-result.err').length") == 1, "")
    html = await c.ev("els.messages.innerHTML")
    c.check("SSE：AssistantText markdown 渲染", "出错了，" in t and "<strong>换个方式</strong>" in html, "")
    live_body = c.page.locator("#messages .msg-assistant .msg-body").last
    c.check("SSE：占位符 DOM 文本无嵌套 HTML",
            await live_body.locator("code").first.text_content() == "<workspace>/.e-agent/agents/*.md"
            and await live_body.locator("code").first.locator("*").count() == 0
            and "<workspace>" in await live_body.text_content(),
            await live_body.inner_html())
    c.check("SSE：Notice 渲染", "系统提示行" in t, "")
    usage_text = await c.ev("els.usageInfo.textContent")
    c.check("SSE：Usage 无 window 回退为完整上下文（不显示累计输入/输出）",
            "上下文 1234 tok" in usage_text
            and "输入" not in usage_text and "输出" not in usage_text
            and await c.ev("els.usageInfo.querySelectorAll('.usage-pct').length") == 0
            and await c.ev("els.usageInfo.querySelectorAll('.usage-detail').length") == 1,
            usage_text)

    # 有 context_window：桌面同时显示短百分比与完整详情；窄屏只隐藏详情，
    # 不通过整串 ellipsis 冒险丢掉末尾百分比。
    await c.ev("applyUsage({context_input:132865, context_window:512000, session:{input_tokens:999, output_tokens:888}})")
    usage_text = await c.ev("els.usageInfo.textContent")
    c.check("Usage 桌面：百分比短标签 DOM 存在",
            await c.ev("els.usageInfo.querySelector('.usage-pct').textContent") == "26%", usage_text)
    c.check("Usage 桌面：完整详情可见且不含累计输入/输出",
            await c.ev("els.usageInfo.querySelector('.usage-detail').textContent.includes('上下文 132865/512000 tok')")
            and await c.ev("getComputedStyle(els.usageInfo.querySelector('.usage-detail')).display !== 'none'")
            and "输入" not in usage_text and "输出" not in usage_text, usage_text)
    c.check("Usage DOM 阅读顺序：百分比优先、详情随后",
            await c.ev("els.usageInfo.children[0].classList.contains('usage-pct')")
            and await c.ev("els.usageInfo.children[1].classList.contains('usage-detail')"), "")

    await c.page.set_viewport_size({"width": 390, "height": 844})
    c.check("Usage 手机：保留百分比并隐藏详情",
            await c.ev("getComputedStyle(els.usageInfo.querySelector('.usage-pct')).display !== 'none'")
            and await c.ev("getComputedStyle(els.usageInfo.querySelector('.usage-detail')).display === 'none'")
            and await c.ev("els.usageInfo.querySelector('.usage-pct').textContent") == "26%", "")
    await c.ev("applyUsage({context_input:410000, context_window:512000})")
    c.check("Usage >=80%：整体高用量红色语义保持",
            await c.ev("els.usageInfo.classList.contains('usage-high')")
            and await c.ev("els.usageInfo.querySelector('.usage-pct').textContent") == "80%", "")
    await c.ev("applyUsage({context_input:1234})")
    c.check("Usage 手机无 window：仍显示上下文 fallback",
            await c.ev("els.usageInfo.querySelectorAll('.usage-pct').length") == 0
            and await c.ev("getComputedStyle(els.usageInfo.querySelector('.usage-detail')).display !== 'none'")
            and "上下文 1234 tok" in await c.ev("els.usageInfo.textContent"), "")
    c.check("SSE：Error 渲染", "错误: 回合失败" in t, "")
    c.check("SSE：status Busy -> 处理中 + 取消可用",
            (await c.page.locator("#chatStatus").text_content()) == "处理中"
            and await c.ev("els.cancelBtn.disabled") is False
            and await c.ev("els.compactBtn.disabled") is True, "")

    # Busy -> Idle：取消/压缩恢复
    await c.ev("applyStatus('Idle')")
    c.check("回到 Idle：取消禁用、压缩可用",
            await c.ev("els.cancelBtn.disabled") is True and await c.ev("els.compactBtn.disabled") is False, "")

async def run_chat_state_preserved(c):
    c.sessions = [S("sess-a", "Idle", False, None), S("sess-b", "Idle", False, None)]
    entries = []
    for i in range(30):                                  # 足够长，让 messages 可滚动
        entries.append({"type": "message",
                        "message": {"User": {"content": "历史消息 %d" % i, "images": []}}})
    entries.append({"type": "message",
                    "message": {"Assistant": {"content": "长内容" * 60, "tool_calls": [],
                                              "reasoning": None}}})
    c.history = {"entries": entries, "next_before_seq": None}

    # 本用例不需要 SSE 事件：让 /events 流挂起（不结束），避免 app 的 3s 断线
    # 重连触发 loadHistory，干扰「不重新加载历史」的计数断言。
    import asyncio as _asyncio

    async def hold_events(route, url, method):
        # Query-aware Web attach matcher: establish the authoritative head
        # first, then leave no live events for this cached-view case.
        bootstrap = {"entries": c.history["entries"], "locations": [],
                     "next_before_seq": c.history["next_before_seq"], "replay": []}
        await route.fulfill(status=200, headers={"content-type": "text/event-stream"},
                            body="event: bootstrap\ndata: " + json.dumps(bootstrap) + "\n\n")
    c.extra_handlers.append((lambda url, method: url.split("?", 1)[0].endswith("/events"), hold_events))

    await c.start()
    await c.open_sidebar()
    await c.page.locator("#sidebarTree .tree-row", has_text="sess-a").first.locator(".tree-id").click()
    await c.page.wait_for_selector("#messages .msg-user", timeout=8000)
    n = await c.page.locator("#messages .msg-user").count()
    c.check("打开 sess-a：历史渲染", n == 30, f"msgs={n}")

    # 写草稿 + 上滚
    await c.page.fill("#promptInput", "草稿甲")
    await c.ev("els.promptInput.dispatchEvent(new Event('input'))")
    saved_scroll = await c.ev("els.messages.scrollTop = 300; els.messages.scrollTop")
    c.check("会话可滚动（scrollTop 生效）", saved_scroll > 0, f"scrollTop={saved_scroll}")

    # 通过唯一导航切到 sess-b（首次打开 -> 拉历史）
    await c.page.locator("#sidebarTree .tree-row", has_text="sess-b").first.locator(".tree-id").click()
    await c.page.wait_for_function("() => state.sessionId === 'sess-b'")
    c.check("切到 sess-b：进入聊天", await c.ev("state.sessionId") == "sess-b", "")

    # 通过侧边栏切回 sess-a：草稿/滚动/缓存恢复，不重新拉历史
    await c.page.locator("#sidebarTree .tree-row", has_text="sess-a").first.locator(".tree-id").click()
    await c.page.wait_for_function("() => state.sessionId === 'sess-a'")
    await c.page.wait_for_timeout(300)
    c.check("切回 sess-a：草稿恢复",
            await c.ev("els.promptInput.value") == "草稿甲",
            await c.ev("els.promptInput.value"))
    restored_scroll = await c.ev("els.messages.scrollTop")
    c.check("切回 sess-a：滚动位置恢复", abs(restored_scroll - saved_scroll) <= 2,
            f"saved={saved_scroll} restored={restored_scroll}")
    c.check("切回 sess-a：消息缓存恢复（不重新渲染）",
            await c.page.locator("#messages .msg-user").count() == 30, "")
    hist_a = [u for u, _ in c.records["history"] if "/sess-a/history" in u]
    c.check("切回 sess-a：缓存先恢复并通过 Web bootstrap 追平", len(hist_a) == 0, f"history_fetches={len(hist_a)}")

async def run_chat_error_render(c):
    c.sessions = [
        S("main-failed", "Failed", False, None, "失败会话"),
        S("main-finished", "Finished", False, None, "结束会话"),
        S("sub-finished", "Finished", False, "main-finished", "子任务已完"),
    ]
    await c.start()

    c.check("Failed 状态标签与样式映射",
            await c.ev("statusLabel('Failed')") == "失败"
            and await c.ev("statusChipClass('Failed')") == "error", "")

    # 从侧边栏打开失败会话 -> applyStatus('Failed(xx)') -> 失败
    await c.open_sidebar()
    await c.page.locator("#sidebarTree .tree-row", has_text="main-failed").first.locator(".tree-id").click()
    await c.page.wait_for_function("() => state.sessionId === 'main-failed'")
    await c.ev("applyStatus('Failed(xx)')")
    c.check("applyStatus('Failed(xx)')：状态标签=失败",
            (await c.page.locator("#chatStatus").text_content()) == "失败", "")
    c.check("statusLabel('Failed(xx)') === '失败'",
            await c.ev("statusLabel('Failed(xx)')") == "失败", "")
    c.check("statusChipClass('Failed(xx)') === 'error'",
            await c.ev("statusChipClass('Failed(xx)')") == "error", "")
    c.check("Failed 非 Finished：输入仍可用",
            await c.ev("els.sendBtn.disabled") is False, "")

    # appendError 旧路径
    t = await c.ev("appendError('boom'); els.messages.textContent")
    c.check("appendError -> 「错误: 」前缀", "错误: boom" in t, "")

    # Finished 主会话：禁输入 + 会话已结束
    await c.ev("openSession('main-finished')")
    await c.page.wait_for_timeout(400)
    await c.ev("applyStatus('Finished')")
    c.check("Finished 主会话：sendBtn+输入框禁用 + 会话已结束",
            await c.ev("els.sendBtn.disabled") is True
            and await c.ev("els.promptInput.disabled") is True
            and await c.ev("els.promptInput.placeholder") == "会话已结束",
            await c.ev("els.promptInput.placeholder"))

    # Finished subagent：子任务提示
    await c.ev("openSession('sub-finished')")
    await c.page.wait_for_timeout(400)
    await c.ev("applyStatus('Finished')")
    c.check("Finished subagent：placeholder=子任务已结束",
            await c.ev("els.promptInput.placeholder") == "子任务已结束，无法继续发送",
            await c.ev("els.promptInput.placeholder"))


async def run_conflict_card(c):
    """并发写冲突现状（feat/conflict-friendly-web 只合入了「Failed→失败」一行；
    友好卡片未合入）。冲突回合在服务端表现为 Failed 状态 + 错误消息走 SSE Error，
    前端渲染为普通「错误: 」行 —— 用例按现状断言，不假设 .conflict 卡片存在。"""
    c.sessions = [
        S("main-conflict", "Failed", False, None, "冲突会话"),
        S("main-ok", "Idle", False, None, "正常会话"),
    ]
    c.history = {
        "entries": [
            {"type": "message", "message": {"User": {"content": "写日志", "images": []}}},
        ],
        "next_before_seq": None,
    }
    c.sse_body = ("event: status\ndata: {\"status\":\"Failed(concurrent write conflict)\"}\n\n"
                  "event: Error\ndata: {\"type\":\"error\",\"session_id\":\"s1\","
                  "\"seq\":1,\"error\":\"会话被其他客户端占用，已停止写入以避免数据冲突。\"}\n\n")

    await c.start()
    # statusLabel：Failed* -> 失败（现状唯一合入的友好化改动）
    c.check("statusLabel('Failed(concurrent write conflict)') === '失败'",
            await c.ev("statusLabel('Failed(concurrent write conflict)')") == "失败", "")

    # 从侧边栏打开会话：SSE status=Failed + Error 事件（冲突提示）渲染
    await c.open_sidebar()
    await c.page.locator("#sidebarTree .tree-row", has_text="main-conflict").first.locator(".tree-id").click()
    await c.page.wait_for_function("() => state.sessionId === 'main-conflict'")
    await c.page.wait_for_timeout(1000)
    c.check("冲突回合：聊天状态 chip 文本=失败",
            (await c.page.locator("#chatStatus").text_content()) == "失败",
            await c.page.locator("#chatStatus").text_content())
    t = await c.ev("els.messages.textContent")
    c.check("冲突错误消息渲染（错误: 前缀）",
            "错误: 会话被其他客户端占用，已停止写入以避免数据冲突。" in t, "")
    n_err = await c.ev("els.messages.querySelectorAll('.msg-error').length")
    n_conf = await c.ev("els.messages.querySelectorAll('.msg-error.conflict').length")
    c.check("现状：错误行是 .msg-error 普通行（无 .conflict 子类卡片）",
            n_err >= 1 and n_conf == 0, f"msg-error={n_err} conflict={n_conf}")

DIAGRAM_FIXTURE = """┌────────────┐              ┌────────────┐              ┌────────────┐
│    用户    │              │  Web 服务  │              │   数据库   │
└─────┬──────┘              └─────┬──────┘              └─────┬──────┘
      │─────────发送请求──────────>                           │
      <──────────返回结果─────────│                           │
      │                           │─────────查询数据──────────>
      │                           <──────────响应数据─────────│
ASCII W │ ─ ← → — 用"""


async def run_markdown_cjk_diagram(c):
    c.sessions = [S("diagram", "Idle", False, None, "图表排版")]
    markdown = ("普通 **Markdown** 保持渲染；行内代码 `代码 示例 普通 文本 仍然 可以 自动 换行` "
                "后面的正文也可正常换行。\n\n```text\n" + DIAGRAM_FIXTURE + "\n```")
    c.history = {"entries": [{"type": "message", "message": {
        "Assistant": {"content": markdown, "tool_calls": [], "reasoning": None}}}],
        "next_before_seq": None}

    font_path = (common.REPO_ROOT / "src/ui/fonts/"
                 "SarasaFixedSC-Regular-0eef5142e058644f.woff2")
    async def bundled_font(route, url, method):
        await route.fulfill(status=200, content_type="font/woff2",
                            body=font_path.read_bytes())
    c.extra_handlers.append((lambda url, method: "/fonts/SarasaFixedSC-Regular-" in url,
                             bundled_font))
    await c.start()
    await c.open_sidebar()
    await c.page.locator("#sidebarTree .tree-row", has_text="diagram").first.locator(".tree-id").click()
    await c.page.wait_for_function("() => state.sessionId === 'diagram'")
    await c.page.wait_for_selector(".msg-assistant pre code")
    await c.ev("document.fonts.ready")

    measure_js = """() => {
      const code = document.querySelector('.msg-assistant pre code');
      const pre = code.parentElement;
      const text = code.textContent.replace(/\\n$/, '');
      const lines = text.split('\\n');
      const starts = []; let off = 0;
      for (const line of lines) { starts.push(off); off += line.length + 1; }
      function rect(line, index) {
        const r = new Range();
        r.setStart(code.firstChild, starts[line] + index);
        r.setEnd(code.firstChild, starts[line] + index + 1);
        const b = r.getBoundingClientRect();
        return {x: b.left, width: b.width};
      }
      function nth(line, ch, n) {
        let from = -1;
        for (let i = 0; i <= n; i++) from = lines[line].indexOf(ch, from + 1);
        return rect(line, from);
      }
      const spread = v => Math.max(...v) - Math.min(...v);
      const rightBorderDelta = Math.max(
        spread([nth(0, '┐', 0).x, nth(1, '│', 1).x, nth(2, '┘', 0).x]),
        spread([nth(0, '┐', 1).x, nth(1, '│', 3).x, nth(2, '┘', 1).x]),
        spread([nth(0, '┐', 2).x, nth(1, '│', 5).x, nth(2, '┘', 2).x]));
      const endpointDelta = Math.max(
        spread([nth(2, '┬', 0).x, nth(3, '│', 0).x, nth(4, '<', 0).x,
                nth(5, '│', 0).x, nth(6, '│', 0).x]),
        spread([nth(2, '┬', 1).x, nth(3, '>', 0).x, nth(4, '│', 0).x,
                nth(5, '│', 1).x, nth(6, '<', 0).x]),
        spread([nth(2, '┬', 2).x, nth(3, '│', 1).x, nth(4, '│', 1).x,
                nth(5, '>', 0).x, nth(6, '│', 1).x]));
      const cs = getComputedStyle(code), ps = getComputedStyle(pre);
      return {
        ascii: rect(1, lines[1].indexOf('W')).width,
        box: rect(0, lines[0].indexOf('─')).width,
        cjk: rect(1, lines[1].indexOf('用')).width,
        arrow: rect(7, lines[7].indexOf('→')).width,
        rightBorderDelta, endpointDelta, fontFamily: cs.fontFamily,
        whiteSpace: ps.whiteSpace, tabSize: ps.tabSize, overflowX: ps.overflowX,
        preClientWidth: pre.clientWidth, preScrollWidth: pre.scrollWidth,
        pageClientWidth: document.documentElement.clientWidth,
        pageScrollWidth: document.documentElement.scrollWidth
      };
    }"""
    code = c.page.locator(".msg-assistant pre code")
    await code.evaluate("el => el.style.fontFamily = 'inherit'")
    before = await c.page.evaluate(measure_js)
    await code.evaluate("el => el.style.fontFamily = ''")
    after = await c.page.evaluate(measure_js)
    print("  [MEASURE] before=" + json.dumps(before, ensure_ascii=False, sort_keys=True))
    print("  [MEASURE] after-desktop=" + json.dumps(after, ensure_ascii=False, sort_keys=True))

    c.check("Sarasa Fixed SC 与 ASCII/框线/CJK 1:1:2 advance",
            after["fontFamily"].lstrip().startswith('"Sarasa Fixed SC"')
            and abs(after["box"] - after["ascii"]) <= 0.25
            and abs(after["arrow"] - after["ascii"]) <= 0.25
            and abs(after["cjk"] - 2 * after["ascii"]) <= 0.5,
            json.dumps(after, ensure_ascii=False))
    c.check("桌面边框与端点偏差 <=1px",
            after["rightBorderDelta"] <= 1 and after["endpointDelta"] <= 1,
            "right=%.3f endpoint=%.3f" % (after["rightBorderDelta"], after["endpointDelta"]))
    c.check("pre 空白/tab/内部滚动且桌面无页面横溢",
            after["whiteSpace"] == "pre" and after["tabSize"] == "4"
            and after["overflowX"] == "auto"
            and after["pageScrollWidth"] <= after["pageClientWidth"] + 1,
            json.dumps(after))

    inline = await c.page.locator(".msg-assistant code:not(pre code)").evaluate(
        "el => { const s=getComputedStyle(el); return {display:s.display, whiteSpace:s.whiteSpace, font:s.fontFamily}; }")
    c.check("普通 Markdown 与 inline code 未受影响",
            await c.ev("!!document.querySelector('.msg-assistant strong')")
            and inline["display"] == "inline" and inline["whiteSpace"] == "normal"
            and "Sarasa Fixed SC" not in inline["font"],
            json.dumps(inline, ensure_ascii=False))

    await c.page.set_viewport_size({"width": 390, "height": 844})
    mobile = await c.page.evaluate(measure_js)
    print("  [MEASURE] after-mobile=" + json.dumps(mobile, ensure_ascii=False, sort_keys=True))
    c.check("手机对齐、内部滚动且无页面横溢",
            mobile["rightBorderDelta"] <= 1 and mobile["endpointDelta"] <= 1
            and abs(mobile["box"] - mobile["ascii"]) <= 0.25
            and abs(mobile["arrow"] - mobile["ascii"]) <= 0.25
            and abs(mobile["cjk"] - 2 * mobile["ascii"]) <= 0.5
            and mobile["preScrollWidth"] > mobile["preClientWidth"]
            and mobile["pageScrollWidth"] <= mobile["pageClientWidth"] + 1,
            json.dumps(mobile))


async def run_waiting_input(c):
    """WaitingInput composer contract, stale-call safety, a11y, and mobile layout."""
    import asyncio

    c.sessions = [
        {"id": "wait-1", "title": "等待输入会话", "status": "WaitingInput",
         "entry_count": 1, "active": True, "busy": False},
    ]
    c.sse_body = (
        'event: status\ndata: {"status":"WaitingInput","call_id":"call-a",'
        '"questions":[{"id":"region","prompt":"请选择部署区域？"}]}\n\n'
    )

    async def prompt_handler(route, url, method):
        body = route.request.post_data or ""
        c.records["prompt"].append((url, body))
        parsed = json.loads(body)
        if parsed.get("text") in ("华东", "只回答 A"):
            await asyncio.sleep(0.25)
            return await route.fulfill(status=202, content_type="application/json", body="{}")
        if parsed.get("text") == "冲突时保留":
            return await route.fulfill(status=409, content_type="text/plain", body="stale call_id")
        if parsed.get("text") == "断网时保留":
            return await route.abort("failed")
        return await route.fulfill(status=202, content_type="application/json", body="{}")

    c.extra_handlers.append((
        lambda url, method: method == "POST" and url.endswith("/prompt"),
        prompt_handler,
    ))
    await c.start()
    await c.open_sidebar()
    row = c.page.locator("#sidebarTree .tree-row", has_text="等待输入会话").first
    row_text = await row.text_content()
    c.check("列表 WaitingInput 独立显示", "等待回答" in row_text,
            row_text)
    c.check("列表 WaitingInput 保持 active=true busy=false",
            await c.ev("state.lastList[0].active === true && state.lastList[0].busy === false"), "")
    await row.locator(".tree-id").click()
    await c.page.wait_for_function("() => state.status === 'WaitingInput'")

    c.check("SSE 初始状态重建回答面板",
            await c.page.locator("#waitingInputPanel").is_visible()
            and await c.page.locator("#waitingInputQuestions").text_content() == "请选择部署区域？", "")
    c.check("WaitingInput cyan + visible text",
            await c.page.locator("#chatStatus").text_content() == "等待回答"
            and await c.ev("getComputedStyle(els.chatStatus).borderColor === 'rgb(42, 161, 152)'"),
            await c.ev("getComputedStyle(els.chatStatus).cssText"))
    c.check("回答面板和错误区 ARIA 语义",
            await c.ev("els.waitingInputPanel.getAttribute('role') === 'status'"
                       " && els.waitingInputPanel.getAttribute('aria-live') === 'polite'"
                       " && els.waitingInputError.getAttribute('role') === 'alert'"), "")
    c.check("等待状态不是模型 busy",
            await c.ev("isRunningStatus(state.status) === false && els.cancelBtn.disabled"), "")
    # A reconnect/snapshot begins with a fresh stream but must rebuild the same panel
    # from its authoritative initial status payload.
    await c.ev("clearWaitingInput()")
    await c.ev("handleSSEBlock('event: status\\ndata: {\"status\":\"WaitingInput\","
               "\"call_id\":\"call-a\",\"questions\":[{\"id\":\"region\","
               "\"prompt\":\"请选择部署区域？\"}]}\\n\\n', state.sessionId,"
               " state.workspace.id, sessionOpenEpoch)")
    c.check("SSE reconnect status payload reconstructs panel",
            await c.page.locator("#waitingInputPanel").is_visible()
            and await c.page.locator("#waitingInputQuestions").text_content() == "请选择部署区域？", "")

    textarea = c.page.locator("#promptInput")
    await textarea.focus()
    c.check("composer keyboard focus is visible",
            await c.ev("document.activeElement === els.promptInput"
                       " && getComputedStyle(els.promptInput).outlineStyle !== 'none'"), "")
    await textarea.fill("华东")
    await textarea.press("Enter")
    await c.page.locator("#sendBtn").click(force=True)  # disabled while first POST is in flight
    await c.page.wait_for_timeout(350)
    first_bodies = [body for _, body in c.records["prompt"]]
    c.check("Enter/重复点击仅提交一次 exact call_id",
            first_bodies == ['{"text":"华东","call_id":"call-a"}'],
            repr(first_bodies))
    c.check("202 后安全等待 Busy 状态帧",
            await c.page.locator("#sendBtn").text_content() == "已回答"
            and await c.page.locator("#sendBtn").is_disabled(), "")
    await c.ev("handleSSEBlock('event: status\\ndata: {\"status\":\"Busy\"}\\n\\n',"
               " state.sessionId, state.workspace.id, sessionOpenEpoch)")
    c.check("Busy 为红色且回答面板收起",
            not await c.page.locator("#waitingInputPanel").is_visible()
            and await c.ev("getComputedStyle(els.chatStatus).borderColor === 'rgb(220, 50, 47)'"), "")

    async def show_wait(call_id, prompt):
        await c.page.evaluate("([callId,prompt]) => handleSSEBlock('event: status\\ndata: '"
                              "+ JSON.stringify({status:'WaitingInput',call_id:callId,questions:[{id:'answer',prompt}]})"
                              "+ '\\n\\n', state.sessionId, state.workspace.id, sessionOpenEpoch)",
                              [call_id, prompt])

    await show_wait("call-a", "请选择部署区域？")
    await textarea.fill("冲突时保留")
    await c.page.locator("#sendBtn").click()
    await c.page.wait_for_function("() => !els.waitingInputError.hidden")
    c.check("409 保留原文并显示 inline alert",
            await textarea.input_value() == "冲突时保留"
            and "HTTP 409" in await c.page.locator("#waitingInputError").text_content(), "")

    await textarea.fill("断网时保留")
    await c.page.locator("#sendBtn").click()
    await c.page.wait_for_function("() => els.waitingInputError.textContent.includes('回答未发送')")
    c.check("网络失败保留原文且不降级普通 prompt",
            await textarea.input_value() == "断网时保留"
            and json.loads(c.records["prompt"][-1][1]) == {"text": "断网时保留", "call_id": "call-a"},
            c.records["prompt"][-1][1])

    await show_wait("call-a", "请选择部署区域？")
    await textarea.fill("只回答 A")
    async with c.page.expect_request(
            lambda req: req.url.endswith("/prompt") and "只回答 A" in (req.post_data or "")):
        stale_task = asyncio.create_task(c.page.locator("#sendBtn").click())
    await show_wait("call-b", "新的问题 B？")
    await stale_task
    await c.page.wait_for_timeout(300)
    c.check("A 迟到完成不改写 B 且 B 不继承 A 草稿",
            await c.page.locator("#waitingInputQuestions").text_content() == "新的问题 B？"
            and await textarea.input_value() == ""
            and await c.page.locator("#sendBtn").text_content() == "回答", "")
    stale_body = c.records["prompt"][-1][1]
    c.check("stale A POST 仍只绑定显示时捕获的 call-a",
            json.loads(stale_body) == {"text": "只回答 A", "call_id": "call-a"}, stale_body)

    await c.ev("handleSSEBlock('event: status\\ndata: {\"status\":\"Idle\"}\\n\\n',"
               " state.sessionId, state.workspace.id, sessionOpenEpoch)")
    await textarea.fill("普通消息")
    await c.page.locator("#sendBtn").click()
    ordinary_body = c.records["prompt"][-1][1]
    c.check("Idle 普通消息不含 call_id",
            json.loads(ordinary_body) == {"text": "普通消息"}, ordinary_body)
    c.check("Idle 为绿色",
            await c.ev("getComputedStyle(els.chatStatus).borderColor === 'rgb(133, 153, 0)'"), "")
    await c.ev("applyStatus('Failed(test)')")
    c.check("Error 为黄色并有可见文字",
            await c.page.locator("#chatStatus").text_content() == "失败"
            and await c.ev("getComputedStyle(els.chatStatus).borderColor === 'rgb(181, 137, 0)'"), "")

    await c.page.set_viewport_size({"width": 390, "height": 844})
    if await c.ev("state.sidebar.open"):
        await c.close_sidebar()
    await show_wait("call-mobile", "手机上仍可阅读并回答这个问题吗？")
    await c.page.wait_for_timeout(100)
    c.check("390px 无页面横向溢出",
            await c.ev("document.documentElement.scrollWidth <= document.documentElement.clientWidth"
                       " && document.body.scrollWidth <= document.body.clientWidth"), "")
    box = await textarea.bounding_box()
    send_box = await c.page.locator("#sendBtn").bounding_box()
    c.check("移动端 composer 输入与回答按钮可用",
            bool(box and send_box and box["width"] > 250 and send_box["width"] >= 44)
            and await textarea.is_editable(), f"textarea={box} send={send_box}")

    # Bounded long-question regressions: real WaitingInput DOM through the same SSE path.
    long_prompt = "\n".join(f"第{i:03d}行：这是用于验证内部滚动的中文问题内容。" for i in range(100)) + "\nTAIL-完整问题末尾"
    long_unbroken = "X" * 12000 + "UNBROKEN-TAIL"
    for width, height, app_height, prompt in [
            (390, 844, None, long_prompt), (320, 568, None, long_prompt),
            (390, 420, None, long_prompt), (390, 844, 420, long_unbroken)]:
        await c.page.set_viewport_size({"width": width, "height": height})
        if await c.ev("state.sidebar.open"):
            await c.close_sidebar()
        await c.ev("new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)))")
        await c.ev("document.documentElement.style.removeProperty('--app-height')")
        if app_height is not None:
            await c.ev(f"document.documentElement.style.setProperty('--app-height', '{app_height}px')")
        await c.ev("new Promise(resolve => requestAnimationFrame(resolve))")
        await show_wait(f"call-long-{width}-{height}-{app_height}", prompt)
        question = c.page.locator("#waitingInputQuestions")
        await question.evaluate("el => el.scrollTop = el.scrollHeight")
        await c.ev("new Promise(resolve => requestAnimationFrame(resolve))")
        bounds = await c.page.evaluate("""() => {
          const q=document.querySelector('#waitingInputQuestions');
          const input=document.querySelector('#promptInput'), button=document.querySelector('#sendBtn');
          const rect=el=>{const r=el.getBoundingClientRect();return {top:r.top,bottom:r.bottom,left:r.left,right:r.right,width:r.width,height:r.height};};
          const visible=el=>{const r=el.getBoundingClientRect();return r.top>=0 && r.bottom<=window.innerHeight && r.left>=0 && r.right<=window.innerWidth;};
          const hit=el=>{const r=el.getBoundingClientRect();const x=(r.left+r.right)/2,y=(r.top+r.bottom)/2;return document.elementFromPoint(x,y)===el;};
          return {q:rect(q), qClient:q.clientHeight,qScroll:q.scrollHeight,qTop:q.scrollTop,
            input:rect(input),button:rect(button),inputVisible:visible(input),buttonVisible:visible(button),
            inputHit:hit(input),buttonHit:hit(button),appHeight:getComputedStyle(document.documentElement).getPropertyValue('--app-height').trim()};
        }""")
        actual = await question.text_content()
        app_bound = app_height if app_height is not None else height
        if app_height is not None:
            c.check("模拟键盘 --app-height 测试值保留", bounds["appHeight"] == f"{app_height}px", bounds["appHeight"])
        c.check(f"{width}x{height} WaitingInput full question text",
                actual == prompt and actual.endswith("TAIL-完整问题末尾" if prompt == long_prompt else "UNBROKEN-TAIL"),
                f"length={len(actual)} tail={actual[-30:]!r}")
        c.check(f"{width}x{height} question internally scrolls to tail",
                bounds["qScroll"] > bounds["qClient"] and bounds["qTop"] + bounds["qClient"] >= bounds["qScroll"] - 2,
                json.dumps(bounds, ensure_ascii=False))
        c.check(f"{width}x{height} textarea/send reachable within app height {app_bound}",
                bounds["input"]["top"] >= 0 and bounds["button"]["bottom"] <= app_bound
                and bounds["inputVisible"] and bounds["buttonVisible"]
                and bounds["inputHit"] and bounds["buttonHit"], json.dumps(bounds))

    await textarea.fill("\n".join(f"长答案第{i:03d}行内容" for i in range(80)))
    answer_bounds = await c.page.evaluate("""() => {
      const input=document.querySelector('#promptInput'), button=document.querySelector('#sendBtn');
      const ir=input.getBoundingClientRect(), br=button.getBoundingClientRect();
      const hit=el=>{const r=el.getBoundingClientRect();return document.elementFromPoint((r.left+r.right)/2,(r.top+r.bottom)/2)===el;};
      return {input:{top:ir.top,bottom:ir.bottom,height:ir.height},button:{top:br.top,bottom:br.bottom},
        inputHit:hit(input),buttonHit:hit(button),appHeight:getComputedStyle(document.documentElement).getPropertyValue('--app-height').trim()};
    }""")
    answer_text = await textarea.input_value()
    c.check("长问题后长答案可输入且回答按钮在模拟键盘上方可达",
            len(answer_text.splitlines()) == 80 and answer_bounds["input"]["top"] >= 0
            and answer_bounds["button"]["bottom"] <= 420
            and answer_bounds["inputHit"] and answer_bounds["buttonHit"]
            and await c.page.locator("#sendBtn").is_enabled(),
            json.dumps({"length": len(answer_text), **answer_bounds}))
    await c.page.locator("#sendBtn").click()
    c.check("长答案 regular click 精确提交 WaitingInput call_id",
            json.loads(c.records["prompt"][-1][1]) == {"text": answer_text, "call_id": "call-long-390-844-420"},
            c.records["prompt"][-1][1])
    await textarea.fill("")


# ---------------------------------------------------------------------------
# 流式正文的连续 Markdown 渲染（中间态）
# ---------------------------------------------------------------------------
# 回合未结束（status 一直是 Busy，用例里绝不发 Idle）时正文就要排版：首块 delta
# 立即排版，其后按节流帧整段重算（帧内多个 delta 合并），帧与帧之间不往 DOM 插
# 原文（否则同一段落会掉到块外、每帧闪跳）。边界（AssistantText / Idle）收尾后
# 与 history 同一套 renderMarkdown 渲染一致。
STREAM_HEAD = ("## 结论\n\n**粗体**、`code` 与列表：\n\n"
               "- 项一\n- 项二\n\n"
               "| 列A | 列B |\n| --- | --- |\n| 1 | 2 |\n\n"
               "```rust\nfn main() {}\n```\n\n")


async def run_stream_markdown(c):
    c.sessions = [S("stream-main", "Busy", True, None, "流式排版"),
                  S("stream-other", "Idle", False, None, "另一个会话")]
    c.history = {"entries": [
        {"type": "message", "message": {"User": {"content": "开始", "images": []}}},
        {"type": "message", "message": {"Assistant": {"content": "上一轮已完成。",
            "tool_calls": [], "reasoning": None}}},
    ], "next_before_seq": None}
    # 只有 Busy：本用例全程没有 Idle，中间态断言才有意义
    c.sse_body = "event: status\ndata: {\"status\":\"Busy\"}\n\n"

    await c.start()
    await c.open_sidebar()
    await c.page.locator("#sidebarTree .tree-row", has_text="stream-main").first.locator(".tree-id").click()
    await c.page.wait_for_function("() => state.sessionId === 'stream-main'")
    await c.page.wait_for_function("() => state.initSource === 'history'", timeout=10000)
    # mock 流是整段 fulfill、随即结束：断掉重连定时器，本用例用 handleSSEBlock 精确
    # 控制「中间态」（事件路径与真实 SSE 完全同一条：applyLiveEvent）。
    await c.ev("stopSSE()")

    async def push(event, payload):
        block = "event: %s\ndata: %s\n\n" % (event, json.dumps(payload, ensure_ascii=False))
        await c.page.evaluate(
            "b => handleSSEBlock(b, state.sessionId, state.workspace.id, sessionOpenEpoch)", block)

    def live_js(expr):
        """对最后一个（在途）助手正文 body 求值；b 为 null 时返回 null。"""
        return ("() => { const b = [...document.querySelectorAll('#messages .msg-assistant .msg-body')].pop();"
                " return b ? (%s) : null; }" % expr)

    def live_text():
        return c.page.evaluate(live_js("b.textContent"))

    async def wait_live(expr, timeout=4000):
        await c.page.wait_for_function(live_js(expr), timeout=timeout)

    # ---- 1. 未 Idle 前就排版（标题 / 粗体 / 列表 / 表格 / 围栏） ----
    # 真实回合总以 UserPrompt 开始（它结束上一条历史气泡的累积）
    await push("UserPrompt", {"type": "user_prompt", "text": "开始流式"})
    await push("AssistantDelta", {"type": "assistant_delta", "delta": STREAM_HEAD})
    await wait_live("!!b.querySelector('h2') && !!b.querySelector('strong')"
                    " && !!b.querySelector('ul li') && !!b.querySelector('table td')"
                    " && !!b.querySelector('pre code')")
    live_body = c.page.locator("#messages .msg-assistant .msg-body").last
    c.check("中间态（Busy，无 Idle）：标题/粗体/列表/表格/围栏已排版",
            await c.ev("state.status") == "Busy"
            and await c.page.evaluate(live_js("b.getAttribute('data-streaming')")) == "1"
            and await live_body.locator("h2").count() == 1
            and await live_body.locator("strong").first.text_content() == "粗体"
            and await live_body.locator("table td").first.text_content() == "1"
            and "fn main()" in await live_body.locator("pre code").first.text_content(),
            await live_body.inner_html())
    text_now = await live_text()
    c.check("中间态：markdown 标记不残留为原文",
            "**粗体**" not in text_now and "| 列A | 列B |" not in text_now and "```" not in text_now,
            text_now[:160])

    # ---- 2. 真实 DOM 的行内续写：同一段落内联排版，不换行闪跳 ----
    # 未闭合的 **粗 先按字面显示；补齐后同一段 <p> 变成 <strong>粗体</strong>续写。
    await push("AssistantDelta", {"type": "assistant_delta", "delta": "\n\n行内**粗"})
    await wait_live("(() => { const p = [...b.querySelectorAll('p')].pop();"
                    " return !!p && p.textContent === '行内**粗' && !p.querySelector('strong'); })()")
    await push("AssistantDelta", {"type": "assistant_delta", "delta": "体**续写结束"})
    await wait_live("(() => { const p = [...b.querySelectorAll('p')].pop();"
                    " const s = p && p.querySelector('strong');"
                    " return !!p && p.textContent === '行内粗体续写结束'"
                    " && !!s && s.textContent === '粗体'; })()")
    inline = await c.page.evaluate(live_js(
        "(() => { const p = [...b.querySelectorAll('p')].pop();"
        " const stray = [...b.childNodes].some(n => n.nodeType === 3 && n.textContent.trim());"
        " return { ptext: p && p.textContent, strong: p && p.querySelector('strong') && p.querySelector('strong').textContent,"
        "   strayTextNodes: stray, pcount: b.querySelectorAll('p').length }; })()"))
    c.check("中间态行内续写：同一段落内 <strong> 内联，帧间没有块外散落文本",
            inline["ptext"] == "行内粗体续写结束" and inline["strong"] == "粗体"
            and inline["strayTextNodes"] is False,
            json.dumps(inline, ensure_ascii=False))
    # 原文没有被复制（纯文本投影里这段只出现一次）
    text_now = await live_text()
    c.check("中间态：正文内容不重复",
            text_now.count("行内粗体续写结束") == 1 and text_now.count("列A") == 1,
            text_now[-160:])

    # ---- 3. 未闭合围栏可读 + 原始 HTML 不执行 ----
    await push("AssistantDelta", {"type": "assistant_delta", "delta": "\n\n```python\nprint('未闭合围栏')\n"})
    await wait_live("(() => [...b.querySelectorAll('pre code')]"
                    ".some(x => x.textContent.includes('未闭合围栏')))()")
    c.check("中间态：未闭合围栏渲染成代码块（内容可读）",
            await c.page.evaluate(live_js(
                "(() => { const c2 = [...b.querySelectorAll('pre code')].pop();"
                " return !!c2 && c2.textContent.includes(\"print('未闭合围栏')\"); })()")), "")
    await push("AssistantDelta", {"type": "assistant_delta", "delta": "```\n"})
    evil = '<img src=x onerror="window.__pwned=(window.__pwned||0)+1"><script>window.__pwned=99</script>'
    await push("AssistantDelta", {"type": "assistant_delta", "delta": "\n\n" + evil})
    await wait_live("b.textContent.includes('<img src=x onerror=')")
    await c.page.wait_for_timeout(600)          # 让一帧排版跑完
    c.check("中间态：原始 HTML 不执行、不生成元素（只作为文本）",
            await c.ev("window.__pwned === undefined")
            and await c.ev("els.messages.querySelectorAll('img').length === 0")
            and await c.ev("els.messages.querySelectorAll('.msg-body script').length === 0")
            and evil in (await live_text()), await c.ev("String(window.__pwned)"))

    # ---- 4. 选中正文不被排版打断；放手后自动追上 ----
    await c.page.evaluate("""() => {
        const b = [...document.querySelectorAll('#messages .msg-assistant .msg-body')].pop();
        const p = b.querySelector('h2');
        const r = document.createRange(); r.selectNodeContents(p);
        const s = window.getSelection(); s.removeAllRanges(); s.addRange(r);
        window.__selText = s.toString();
        window.__htmlAtSelect = b.innerHTML;
    }""")
    await push("AssistantDelta", {"type": "assistant_delta", "delta": "\n\n选中期间的增量"})
    await c.page.wait_for_timeout(800)          # 至少跨过一次节流帧
    sel_state = await c.page.evaluate(live_js(
        "({ sel: window.getSelection().toString(), same: b.innerHTML === window.__htmlAtSelect,"
        "   has: b.textContent.includes('选中期间的增量') })"))
    raw_state = await c.ev("state.acc.assistantText.includes('选中期间的增量')")
    c.check("中间态：选中正文时 DOM 不被重排（选区保留）",
            sel_state["sel"] == "结论" and sel_state["same"] is True
            and sel_state["has"] is False and raw_state is True,
            json.dumps(sel_state, ensure_ascii=False) + " raw=" + str(raw_state))
    await c.ev("window.getSelection().removeAllRanges()")   # 放手：selectionchange 追上
    await wait_live("b.textContent.includes('选中期间的增量')")
    c.check("中间态：选区结束后自动补排（无需新 delta）",
            await c.page.evaluate(live_js("b.textContent.includes('选中期间的增量')")), "")

    # ---- 5. 用户上滚看历史时排版不抢滚动 ----
    await push("AssistantDelta", {"type": "assistant_delta",
                                  "delta": "\n\n" + "\n".join("滚动测试行 %02d" % i for i in range(60))})
    await wait_live("b.textContent.includes('滚动测试行 59')")
    scrollable = await c.ev("els.messages.scrollHeight > els.messages.clientHeight")
    await c.ev("els.messages.scrollTop = 120")
    await c.page.wait_for_timeout(120)          # 真浏览器里 scroll 事件是异步派发的
    await push("AssistantDelta", {"type": "assistant_delta", "delta": "\n\n上滚时继续流式"})
    await wait_live("b.textContent.includes('上滚时继续流式')")
    await c.page.wait_for_timeout(400)
    top_after = await c.ev("els.messages.scrollTop")
    c.check("中间态：用户上滚时排版不把视图拽回底部",
            scrollable and abs(top_after - 120) <= 4, "top=%s scrollable=%s" % (top_after, scrollable))

    # ---- 6. 回合结束：最终 DOM 与 history 同源渲染一致、无重复气泡 ----
    raw_final = await c.ev("state.acc.assistantText")
    await push("AssistantText", {"type": "assistant_text", "text": raw_final})
    await push("status", {"status": "Idle"})
    final_state = await c.page.evaluate("""(raw) => {
        // 同一份 HTML 走一遍解析再序列化：把转义/属性引号规范化（浏览器 innerHTML
        // 会把正文里的 " 序列化成 &quot;），比的是 DOM 结构而不是字节。
        const norm = (html) => {
            const d = document.createElement('div');
            d.innerHTML = html;
            return d.innerHTML.replace(/>\\s+</g, '><').trim();
        };
        const bodies = [...document.querySelectorAll('#messages .msg-assistant .msg-body')];
        const last = bodies[bodies.length - 1];
        return { same: norm(last.innerHTML) === norm(renderMarkdown(raw)),
                 streaming: last.getAttribute('data-streaming'),
                 bodies: bodies.length, textOk: last.textContent.includes('滚动测试行 59') };
    }""", raw_final)
    c.check("回合结束：最终渲染与 renderMarkdown(原文) 一致、标记清除、无重复气泡",
            final_state["same"] and final_state["streaming"] is None
            and final_state["bodies"] == 2 and final_state["textOk"],
            json.dumps(final_state, ensure_ascii=False))

    # ---- 7. 切走再切回：snapshot 续写同一气泡，不丢不重 ----
    await push("UserPrompt", {"type": "user_prompt", "text": "第二轮"})
    await push("AssistantDelta", {"type": "assistant_delta", "delta": "## 第二轮\n\n"})
    await push("AssistantDelta", {"type": "assistant_delta", "delta": "第一段文字\n"})
    await wait_live("!!b.querySelector('h2')")
    cached_raw = await c.ev("state.acc.assistantText")
    await c.ev("openSession('stream-other')")
    await c.page.wait_for_function("() => state.sessionId === 'stream-other'")
    await c.ev("openSession('stream-main')")
    await c.page.wait_for_function(
        "() => state.sessionId === 'stream-main' && state.initSource === 'history'", timeout=10000)
    await c.page.wait_for_timeout(600)          # 等 bootstrap 落定（同为 history 渲染）
    await c.ev("stopSSE()")
    await push("snapshot", [{"type": "assistant_delta", "data": "## 第二轮\n\n"},
                            {"type": "assistant_delta", "data": "第一段文字\n"},
                            {"type": "assistant_delta", "data": "第二段文字\n"}])
    await c.page.wait_for_function(
        "() => document.querySelectorAll('#messages .msg-body[data-streaming=\"1\"]').length === 1",
        timeout=5000)
    resumed = await c.page.evaluate("""() => {
        const bodies = [...document.querySelectorAll('#messages .msg-assistant .msg-body')];
        const streaming = bodies.filter(b => b.getAttribute('data-streaming') === '1');
        return { n: bodies.length, streaming: streaming.length,
                 text: streaming.length ? streaming[0].textContent : '',
                 history: els.messages.textContent.includes('上一轮已完成。') };
    }""")
    c.check("切回 + snapshot：续写同一气泡（不丢不重），历史仍在",
            resumed["streaming"] == 1 and resumed["n"] == 2
            and "第一段文字" in resumed["text"] and "第二段文字" in resumed["text"]
            and resumed["history"], json.dumps(resumed, ensure_ascii=False))
    await push("AssistantDelta", {"type": "assistant_delta", "delta": "第三段文字\n"})
    await wait_live("b.textContent.includes('第三段文字')")
    c.check("切回后 live delta 继续写进同一气泡",
            await c.page.evaluate(
                "() => document.querySelectorAll('#messages .msg-body[data-streaming=\"1\"]').length === 1")
            and "第一段文字" in (await live_text()), await live_text())



async def run_resync_stream(c):
    """resync 重放以 assistant_delta 结尾：重放尾巴要在挂载后立即排版，后续 live
    delta 续写同一个气泡，回合结束时全文不丢不重且等于整段 Markdown。

    离屏重放容器（cloneNode）里的节点 isConnected === false，正文排版一律被守护
    条件挡下；因此 resync 必须把重放节点 **移动** 到真实容器并保留累积器引用，
    挂载后再刷新——否则重放正文整段消失，下一条 delta 另起气泡。
    """
    c.sessions = [S("resync-main", "Busy", True, None, "resync 流式")]
    c.history = {"entries": [
        {"type": "message", "message": {"User": {"content": "历史用户", "images": []}}},
        {"type": "message", "message": {"Assistant": {"content": "历史已完成。",
            "tool_calls": [], "reasoning": None}}},
    ], "next_before_seq": None}
    c.sse_body = "event: status\ndata: {\"status\":\"Busy\"}\n\n"

    await c.start()
    await c.open_sidebar()
    await c.page.locator("#sidebarTree .tree-row", has_text="resync-main").first.locator(".tree-id").click()
    await c.page.wait_for_function("() => state.sessionId === 'resync-main'")
    await c.page.wait_for_function("() => state.initSource === 'history'", timeout=10000)
    await c.ev("stopSSE()")             # 断开 mock 流，用 handleSSEBlock 精确控制中间态

    async def push(event, payload):
        block = "event: %s\ndata: %s\n\n" % (event, json.dumps(payload, ensure_ascii=False))
        await c.page.evaluate(
            "b => handleSSEBlock(b, state.sessionId, state.workspace.id, sessionOpenEpoch)", block)

    seg1, seg2, seg3 = "## 重放标题\n\n", "第一段正文\n", "第三段正文\n"
    await push("resync", [
        {"type": "user_prompt", "data": "重放用户"},
        {"type": "assistant_delta", "data": seg1},
        {"type": "assistant_delta", "data": seg2},
    ])
    # 同步断言：resync 处理完（还没有任何一节流帧、更没有 Idle）就必须已排版
    after = await c.page.evaluate("""() => {
        const b = [...document.querySelectorAll('#messages .msg-assistant .msg-body')].pop();
        window.__resyncBody = b || null;
        return { n: document.querySelectorAll('#messages .msg-assistant').length,
                 h2: b && b.querySelector('h2') ? b.querySelector('h2').textContent : null,
                 text: b ? b.textContent : '',
                 streaming: b && b.getAttribute('data-streaming'),
                 historyGone: !els.messages.textContent.includes('历史已完成。') };
    }""")
    c.check("resync（两段 assistant_delta 结尾）：Idle 前重放正文已排版",
            after["n"] == 1 and after["h2"] == "重放标题"
            and "第一段正文" in after["text"] and after["streaming"] == "1"
            and after["historyGone"], json.dumps(after, ensure_ascii=False))

    await push("AssistantDelta", {"type": "assistant_delta", "delta": seg3})
    await c.page.wait_for_function(
        "() => [...document.querySelectorAll('#messages .msg-assistant .msg-body')].pop()"
        ".textContent.includes('第三段正文')", timeout=4000)
    cont = await c.page.evaluate("""() => {
        const b = [...document.querySelectorAll('#messages .msg-assistant .msg-body')].pop();
        return { n: document.querySelectorAll('#messages .msg-assistant').length,
                 same: b === window.__resyncBody, text: b.textContent };
    }""")
    c.check("resync 后第三段 delta 续写同一气泡（不另起）",
            cont["n"] == 1 and cont["same"] is True
            and "第一段正文" in cont["text"] and "第三段正文" in cont["text"],
            json.dumps(cont, ensure_ascii=False))

    raw = await c.ev("state.acc.assistantText")
    await push("AssistantText", {"type": "assistant_text", "text": raw})
    await push("status", {"status": "Idle"})
    final = await c.page.evaluate("""(raw) => {
        const norm = (html) => {
            const d = document.createElement('div');
            d.innerHTML = html;
            return d.innerHTML.replace(/>\s+</g, '><').trim();
        };
        const bodies = [...document.querySelectorAll('#messages .msg-assistant .msg-body')];
        const last = bodies[bodies.length - 1];
        return { n: bodies.length, same: norm(last.innerHTML) === norm(renderMarkdown(raw)),
                 streaming: last.getAttribute('data-streaming'),
                 once1: last.textContent.split('第一段正文').length === 2,
                 once3: last.textContent.split('第三段正文').length === 2 };
    }""", raw)
    c.check("resync 回合结束：单气泡、全文不丢不重且等于整段 Markdown",
            final["n"] == 1 and final["same"] and final["streaming"] is None
            and final["once1"] and final["once3"], json.dumps(final, ensure_ascii=False))



async def run_compaction_resync(c):
    """Compacting → resync（已完成 AssistantText）→ 仍是 Compacting → 压缩摘要
    delta → Display(compacted: …)。

    resync 会重建累积器；若它把「正在压缩」这个流式状态丢了，压缩摘要的
    AssistantDelta（压缩期间服务端只广播、不带 tag）就会续写进压缩前的已完成
    正文，等 durable 投影再画一次摘要——旧正文被污染，摘要出现两次。
    """
    c.sessions = [S("cmp-main", "Busy", True, None, "压缩流")]
    c.history = {"entries": [
        {"type": "message", "message": {"User": {"content": "历史用户", "images": []}}},
        {"type": "message", "message": {"Assistant": {"content": "压缩前的正文。",
            "tool_calls": [], "reasoning": None}}},
    ], "next_before_seq": None}
    c.sse_body = "event: status\ndata: {\"status\":\"Busy\"}\n\n"

    await c.start()
    await c.open_sidebar()
    await c.page.locator("#sidebarTree .tree-row", has_text="cmp-main").first.locator(".tree-id").click()
    await c.page.wait_for_function("() => state.sessionId === 'cmp-main'")
    await c.page.wait_for_function("() => state.initSource === 'history'", timeout=10000)
    await c.ev("stopSSE()")

    async def push(event, payload):
        block = "event: %s\ndata: %s\n\n" % (event, json.dumps(payload, ensure_ascii=False))
        await c.page.evaluate(
            "b => handleSSEBlock(b, state.sessionId, state.workspace.id, sessionOpenEpoch)", block)

    await push("status", {"status": "Compacting"})
    seen = await c.page.evaluate(
        "() => ({ status: state.status, streaming: !!(state.acc && state.acc.compactionStreaming) })")
    c.check("Compacting：进入压缩流状态（脚手架待命）",
            seen["status"] == "Compacting" and seen["streaming"] is True,
            json.dumps(seen, ensure_ascii=False))

    # resync 追平：重放里只有「已完成的压缩前正文」，没有任何 delta
    await push("resync", [{"type": "assistant_text", "data": "压缩前的正文。"}])
    after_resync = await c.page.evaluate("""() => ({
        status: state.status,
        streaming: !!(state.acc && state.acc.compactionStreaming),
        body: (document.querySelector('#messages .msg-assistant .msg-body') || {}).textContent || '',
    })""")
    # 压缩摘要 delta（压缩期间不带 tag，只能靠累积器的压缩流状态分流）
    await push("AssistantDelta", {"type": "assistant_delta", "delta": "压缩摘要增量"})
    await c.page.wait_for_timeout(120)          # 允许一次节流帧
    during = await c.page.evaluate("""() => {
        const old = document.querySelector('#messages .msg-assistant:not(.compaction-stream) .msg-body');
        const scaf = document.querySelector('#messages .compaction-stream .msg-body');
        return { old: old ? old.textContent : null,
                 scaffold: scaf ? scaf.textContent : null,
                 streaming: !!(state.acc && state.acc.compactionStreaming) };
    }""")
    c.check("resync 后压缩流状态仍生效：摘要 delta 不写进压缩前的旧正文",
            (during["old"] or "").strip() == "压缩前的正文。"
            and during["scaffold"] is not None
            and "压缩摘要增量" in during["scaffold"],
            json.dumps({"after_resync": after_resync, "during": during}, ensure_ascii=False))

    # durable 投影：脚手架原地换成「分界线 + 摘要」，摘要只保留一份
    await push("Display", {"type": "display", "text": "compacted: 压缩摘要"})
    await c.page.wait_for_timeout(120)
    final = await c.page.evaluate("""() => {
        const t = els.messages.textContent;
        return { old: (document.querySelector('#messages .msg-assistant:not(.compaction-stream) .msg-body') || {}).textContent || '',
                 scaffolds: document.querySelectorAll('#messages .compaction-stream').length,
                 boundaries: document.querySelectorAll('#messages .compaction').length,
                 summary: t.split('摘要: 压缩摘要').length - 1,
                 leaked: t.split('压缩摘要增量').length - 1,
                 before: t.split('压缩前的正文。').length - 1,
                 streaming: !!(state.acc && state.acc.compactionStreaming) };
    }""")
    c.check("compacted 投影：旧正文干净、摘要仅一次、脚手架已收",
            (final["old"] or "").strip() == "压缩前的正文。" and final["scaffolds"] == 0
            and final["boundaries"] == 1 and final["summary"] == 1
            and final["leaked"] == 0 and final["before"] == 1
            and final["streaming"] is False,
            json.dumps(final, ensure_ascii=False))


async def run_delegate_fork_chip(c):
    """delegate fork:true 标题标签：历史与实时 SSE 的 fork delegate 在折叠/展开
    的标题行都显示 delegate-chip「fork」；普通 delegate 与其他工具不误标。"""
    c.sessions = [S("fork-main", "Idle", False, None, "fork 标题")]
    hist_fork = json.dumps({"task": "历史 fork 任务", "fork": True}, ensure_ascii=False)
    hist_plain = json.dumps({"task": "历史普通任务"}, ensure_ascii=False)
    hist_bash = json.dumps({"command": "echo ok", "fork": True}, ensure_ascii=False)
    c.history = {
        "entries": [
            {"type": "message", "message": {"User": {"content": "看标题", "images": []}}},
            {"type": "message", "message": {"Assistant": {"content": "", "reasoning": None, "tool_calls": [
                {"id": "hist-fork", "name": "delegate", "arguments": hist_fork},
                {"id": "hist-plain", "name": "delegate", "arguments": hist_plain},
                {"id": "hist-bash", "name": "bash", "arguments": hist_bash},
            ]}}},
            {"type": "message", "message": {"Tool": {"call_id": "hist-fork", "name": "delegate",
                "content": "历史 fork 结果", "is_error": False, "synthetic": False}}},
            {"type": "message", "message": {"Tool": {"call_id": "hist-plain", "name": "delegate",
                "content": "历史普通结果", "is_error": False, "synthetic": False}}},
            {"type": "message", "message": {"Tool": {"call_id": "hist-bash", "name": "bash",
                "content": "ok", "is_error": False, "synthetic": False}}},
        ],
        "next_before_seq": None,
    }
    live_fork = json.dumps({"task": "实时 fork 任务", "fork": True}, ensure_ascii=False)
    live_plain = json.dumps({"task": "实时普通任务", "fork": False}, ensure_ascii=False)

    def ev(event, payload):
        return "event: %s\ndata: %s" % (event, json.dumps(payload, ensure_ascii=False))

    c.sse_body = "\n\n".join([
        ev("status", {"status": "Busy"}),
        ev("ToolCall", {"type": "tool_call", "session_id": "fork-main", "seq": 1,
                        "call_id": "live-fork", "name": "delegate", "arguments": live_fork}),
        ev("ToolResult", {"type": "tool_result", "session_id": "fork-main", "seq": 2,
                          "call_id": "live-fork", "content": "实时 fork 结果", "is_error": False}),
        ev("ToolCall", {"type": "tool_call", "session_id": "fork-main", "seq": 3,
                        "call_id": "live-plain", "name": "delegate", "arguments": live_plain}),
        ev("ToolResult", {"type": "tool_result", "session_id": "fork-main", "seq": 4,
                          "call_id": "live-plain", "content": "实时普通结果", "is_error": False}),
    ]) + "\n\n"

    await c.start()
    await c.open_sidebar()
    await c.page.locator("#sidebarTree .tree-row", has_text="fork-main").first.locator(".tree-id").click()
    await c.page.wait_for_function("() => state.sessionId === 'fork-main'")
    await c.page.wait_for_function("""() => {
        const cards = [...document.querySelectorAll('#messages details.tool-card')];
        return cards.length >= 5 && cards.every((k) => {
            const st = k.querySelector('.tool-state');
            return st && st.textContent === '完成';
        });
    }""", timeout=10000)

    info = await c.page.evaluate("""() => {
        const cards = [...document.querySelectorAll('#messages details.tool-card')];
        const meta = (k) => {
            const head = k.querySelector('.tool-head');
            const chips = [...head.querySelectorAll('.delegate-chip')];
            const chip = chips[0] || null;
            const rect = chip ? chip.getBoundingClientRect() : null;
            return {
                name: head.querySelector('.tool-name').textContent,
                state: head.querySelector('.tool-state').textContent,
                open: k.hasAttribute('open'),
                headChildren: [...head.children].map((x) => x.className),
                headChips: chips.map((x) => x.textContent),
                chipVisible: !!rect && rect.width > 0 && rect.height > 0
                    && getComputedStyle(chip).display !== 'none',
                chipFontSize: chip ? getComputedStyle(chip).fontSize : null,
            };
        };
        const find = (needle) => {
            const k = cards.find((card) => (card.getAttribute('data-tool-args') || '').includes(needle));
            return k ? meta(k) : null;
        };
        return {
            total: cards.length,
            hist_fork: find('历史 fork 任务'),
            hist_plain: find('历史普通任务'),
            hist_bash: find('echo ok'),
            live_fork: find('实时 fork 任务'),
            live_plain: find('实时普通任务'),
        };
    }""")

    for key, label in [("hist_fork", "历史"), ("live_fork", "实时")]:
        card = info.get(key) or {}
        c.check(label + " fork delegate 折叠标题行显示 fork 标签",
                info.get("total") == 5 and card.get("name") == "delegate"
                and card.get("state") == "完成" and card.get("open") is False
                and card.get("headChildren") == ["tool-name", "delegate-chip", "tool-state"]
                and card.get("headChips") == ["fork"]
                and card.get("chipVisible") is True and card.get("chipFontSize") == "11px",
                json.dumps(card, ensure_ascii=False))
    for key, label in [("hist_plain", "历史普通 delegate"), ("live_plain", "实时普通 delegate"),
                       ("hist_bash", "fork:true 的 bash")]:
        card = info.get(key) or {}
        c.check(label + " 不误标 fork",
                card.get("name") in ("delegate", "bash") and card.get("open") is False
                and card.get("headChips") == []
                and "delegate-chip" not in card.get("headChildren", []),
                json.dumps(card, ensure_ascii=False))

    for needle, label in [("历史 fork 任务", "历史"), ("实时 fork 任务", "实时")]:
        card = c.page.locator("#messages details.tool-card", has_text=needle).first
        chip = card.locator(".tool-head .delegate-chip")
        collapsed_visible = await chip.is_visible()
        was_open = await card.evaluate("el => el.open")
        await card.locator(".tool-head").click()
        expanded = await card.evaluate("el => el.open")
        expanded_visible = await chip.is_visible()
        await card.locator(".tool-head").click()
        recollapsed = await card.evaluate("el => el.open")
        recollapsed_visible = await chip.is_visible()
        c.check(label + " fork 标签折叠/展开/再折叠均可见",
                was_open is False and collapsed_visible is True
                and expanded is True and expanded_visible is True
                and recollapsed is False and recollapsed_visible is True,
                "open=%s/%s/%s visible=%s/%s/%s" % (
                    was_open, expanded, recollapsed,
                    collapsed_visible, expanded_visible, recollapsed_visible))


CASES = [
    {"name": "markdown_cjk_diagram", "desc": "Markdown 中文框线图自托管 Sarasa 字体与响应式滚动",
     "run": run_markdown_cjk_diagram},
    {"name": "delegate_fork_chip", "desc": "delegate fork:true 标题 fork 标签（历史/实时 SSE、折叠/展开可见、普通 delegate 不误标）",
     "run": run_delegate_fork_chip},
    {"name": "waiting_input", "desc": "WaitingInput 回答面板、call_id 安全、错误保稿与移动端",
     "run": run_waiting_input},
    {"name": "chat_open_sse", "desc": "openSession + SSE 基本流（mock 事件渲染）+ Busy 状态",
     "run": run_chat_open_sse},
    {"name": "chat_stream_markdown_live", "desc": "流式正文连续 Markdown（未 Idle 就排版、行内续写、选区/上滚/缓存恢复）",
     "run": run_stream_markdown},
    {"name": "chat_compaction_resync", "desc": "resync 后的压缩流：摘要 delta 不污染旧正文、摘要仅一次",
     "run": run_compaction_resync},
    {"name": "chat_resync_stream", "desc": "resync 重放尾巴：挂载后即排版、后续 delta 续写同一气泡",
     "run": run_resync_stream},
    {"name": "chat_state_preserved", "desc": "切会话状态保留（草稿/滚动/缓存，不重拉历史）",
     "run": run_chat_state_preserved},
    {"name": "chat_error_render", "desc": "错误渲染（Failed->失败、错误行、Finished 禁输入）",
     "run": run_chat_error_render},
    {"name": "conflict_card", "desc": "并发写冲突现状：Failed->失败 chip、冲突错误消息行（无 .conflict 卡片）",
     "run": run_conflict_card},
]
