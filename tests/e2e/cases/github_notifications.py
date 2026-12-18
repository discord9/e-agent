#!/usr/bin/env python3
"""个人 GitHub 通知 Web 入口用例（全 mock，不依赖真实 server / gh）。

覆盖：
  * 初次已认证加载一次、未读线程数徽标、弹层条目（仓库/标题/原因中文/时间/
    原帖/完整收件箱）、所有原因可见（含未知原因回退原文）、重点原因高亮；
  * 外部文本与链接安全（textContent 渲染、拒绝 javascript:/非 GitHub URL）；
  * enabled:false 与旧版不支持（404 / 缺 enabled）→ 无入口且不重试；
  * 仅页面可见时按服务端 retry_after_secs 调度下一次（隐藏暂停、恢复补齐）；
  * 合法 enabled+error 也接收服务端 items/has_more；成功时间仅无错时更新；
  * 传输/HTTP 失败保留上次并至少 60 秒后再试；初始隐藏页等待可见再探测；
  * 切换/删除工作区与鉴权变化清空旧数据/定时器并拒收过期响应；
  * 移动端 390px 不溢出 + 键盘 Esc/焦点恢复；
  * 首屏 PR/Issue 编号只从验证过的规范 github.com 链接派生（非线程 ID），
    旧 DTO 也支持；完整长标题；按需展开详情（完整时间/原因/线程 ID/上次阅读/
    latest_comment_url/完整嵌套原始字段，不截断）、恶意内容纯文本无注入、
    仅安全 github.com 外链、旧服务缺 raw 与未知类型降级、全程无额外请求；
  * 自动刷新/失败重绘按当前 DOM 展开线程的真实 ID 保留展开状态（乱序/内容更新/
    移除不残留，不按编号或下标恢复、无全局表），aria-label 与展开/收起匹配；
  * 红点只计 !delivered && !delivery_pending；所有 GitHub 未读仍可见并含完整
    详情，标识已投递/待匹配/无人接手；只有用户点击「全部已读」才单次 PUT
    （无 body、既有鉴权、同服务全部通知含未展示历史），受理中保留未确认项并
    显示等待确认、不自动重发，失败保留列表和红点；慢 POST/token/workspace
    切换/双击不覆盖已读结果且不自动写；共享轮询、折叠详情与移动端保持。
"""
import asyncio
import json
import time

import common


def S(id_, parent=None, title=None):
    return {"id": id_, "model": "flash", "role": "fixer" if parent else "main",
            "status": "Idle", "busy": False, "active": True,
            "parent_session_id": parent, "title": title,
            "entry_count": 2, "created_at": "2026-01-01T00:00:00Z"}


def N(id_, reason="mention", title=None, repo="acme/widget", kind="Issue",
      url=None, updated_at="2026-01-02T03:04:05Z", raw=None,
      delivered=None, delivery_pending=None):
    item = {
        "id": id_,
        "repo": repo,
        "title": title if title is not None else ("通知标题 " + id_),
        "reason": reason,
        "kind": kind,
        "url": url if url is not None else ("https://github.com/acme/widget/issues/" + id_),
        "updated_at": updated_at,
    }
    if raw is not None:
        item["raw"] = raw
    if delivered is not None:
        item["delivered"] = delivered
    if delivery_pending is not None:
        item["delivery_pending"] = delivery_pending
    return item


def payload(items, enabled=True, retry=3600.0, has_more=False, error=None,
            read_pending=None):
    body = {
        "enabled": enabled,
        "items": items,
        "retry_after_secs": retry,
        "has_more": has_more,
        "error": error,
    }
    if read_pending is not None:
        body["read_pending"] = read_pending
    return body


def notify_pred(url, method):
    return method in ("POST", "PUT") and url.split("?", 1)[0].endswith(
        "/api/github/notifications")


async def start_once(c, wait_rows=1, hidden=False):
    """单次页面加载（c.start 会 goto + reload，这里只加载一次，便于断言
    “初次已认证加载一次”）。hidden=True 时在页面脚本运行前令 document.hidden
    为 true，用于验证初始隐藏页不探测通知。"""
    await c.page.add_init_script(
        "localStorage.setItem('eagent_token', %s)" % json.dumps(c.token))
    if hidden:
        await c.page.add_init_script(
            "window.__notifyHidden = true;\n"
            "Object.defineProperty(document, 'hidden', {configurable: true, get: () => window.__notifyHidden});\n")
    await c.page.goto(common.BASE + "/", wait_until="load")
    await c.page.wait_for_function(
        "n => Array.isArray(state.lastList) && "
        "(state.lastList.length >= n || (n === 0 && state.workspaceErrors[state.workspace.id] !== undefined))",
        arg=wait_rows, timeout=10000)


async def wait_calls(c, calls, n, timeout=4.0):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if len(calls) >= n:
            return True
        await c.page.wait_for_timeout(25)
    return False


async def run_github_notifications_unread(c):
    """入口/徽标/弹层内容、原因全可见、安全渲染与键盘操作。"""
    c.sessions = [S("root-a", None, "根会话A")]
    calls = []
    xss_title = '修复 <img src=x onerror="window.__notifyXss=1"> 漏洞'
    body = payload([
        N("1", reason="mention", title=xss_title, kind="Issue"),
        N("2", reason="team_mention", title="团队提及", kind="PullRequest"),
        N("3", reason="author", title="你创建的", kind="PullRequest"),
        N("4", reason="review_requested", title="请求评审", kind="PullRequest"),
        N("5", reason="comment", title="普通评论", kind="Issue"),
        N("6", reason="future_reason", title="未知原因", kind="Discussion",
          url="javascript:window.__notifyClick=1"),
        N("7", reason="security_alert", title="安全警报", kind="Advisory",
          url="https://evil.example/phish"),
    ], retry=3600.0, has_more=True)

    async def on_notify(route, url, method):
        calls.append({
            "url": url, "method": method, "body": route.request.post_data,
            "auth": route.request.headers.get("authorization"),
        })
        await route.fulfill(status=200, content_type="application/json",
                            body=json.dumps(body, ensure_ascii=False))

    c.extra_handlers.append((notify_pred, on_notify))
    await start_once(c)
    await c.page.wait_for_function("() => typeof githubNotify !== 'undefined' && githubNotify.enabled === true")
    await c.page.wait_for_selector("#githubNotifyBtn:not([hidden])")

    c.check("初次已认证加载只请求一次 POST /api/github/notifications（无 body）",
            len(calls) == 1 and calls[0]["method"] == "POST"
            and calls[0]["url"].split("?", 1)[0].endswith("/api/github/notifications")
            and calls[0]["body"] in (None, ""), str(calls))
    c.check("请求带当前 workspace 的 Bearer token",
            calls[0]["auth"] == "Bearer test-token-123", str(calls[0]))
    c.check("未读线程数徽标显示 7+（has_more）",
            await c.ev("els.githubNotifyCount.textContent") == "7+"
            and await c.ev("!els.githubNotifyCount.hidden")
            and "7+" in await c.ev("els.githubNotifyBtn.getAttribute('aria-label')"), "")
    stored = await c.ev("JSON.stringify(Object.entries(localStorage))")
    c.check("通知数据不写 localStorage",
            "修复" not in stored and "通知标题" not in stored
            and await c.ev("localStorage.getItem('githubNotify') === null"), "")

    # 打开弹层：包含所有原因（含未知回退原文），重点原因高亮，链接/文本安全。
    await c.page.click("#githubNotifyBtn")
    await c.page.wait_for_selector("#githubNotifyPopover:not([hidden])")
    c.check("打开弹层不额外请求",
            await c.ev("githubNotify.popoverOpen === true && document.activeElement.id === 'githubNotifyClose'")
            and len(calls) == 1, "")
    c.check("弹层渲染全部 7 条（原因不漏）",
            await c.ev("document.querySelectorAll('#githubNotifyList .notify-item').length") == 7, "")
    reasons = await c.ev("[...document.querySelectorAll('#githubNotifyList .notify-reason')].map(e => e.textContent)")
    expect_reasons = ["提到了你", "提到了你的团队", "你创建的", "请求评审", "评论",
                      "future_reason", "安全警报"]
    c.check("原因中文映射 + 未知原因原样可见（不漏）", reasons == expect_reasons, str(reasons))
    prio = await c.ev("[...document.querySelectorAll('#githubNotifyList .notify-reason.priority')].map(e => e.textContent)")
    c.check("mention/team_mention/author/review_requested 高亮",
            sorted(prio) == sorted(["提到了你", "提到了你的团队", "你创建的", "请求评审"])
            and await c.ev("document.querySelectorAll('#githubNotifyList .notify-reason[data-priority]').length") == 4,
            str(prio))
    c.check("条目显示仓库、标题、时间、打开原帖与完整收件箱",
            await c.ev("document.querySelector('#githubNotifyList .notify-repo').textContent") == "acme/widget"
            and "根" not in await c.ev("document.querySelector('#githubNotifyList .notify-repo').textContent")
            and "修复 <img src=x" in await c.ev("document.querySelector('#githubNotifyList .notify-title').textContent")
            and await c.ev("document.querySelector('#githubNotifyList .notify-time').textContent.length > 0")
            and await c.ev("document.querySelector('#githubNotifyList .notify-open').textContent") == "打开原帖"
            and await c.ev("document.querySelector('#githubNotifyInbox').getAttribute('href')") == "https://github.com/notifications",
            "")
    c.check("has_more 提示与完整收件箱链接可见",
            await c.ev("!els.githubNotifyMore.hidden")
            and await c.ev("document.querySelector('#githubNotifyInbox').textContent.includes('GitHub 收件箱')")
            and await c.ev("document.querySelector('#githubNotifyInbox').target") == "_blank"
            and "noopener" in (await c.ev("document.querySelector('#githubNotifyInbox').rel"))
            and "noreferrer" in (await c.ev("document.querySelector('#githubNotifyInbox').rel")), "")

    safe = await c.ev("""() => {
      const item = [...document.querySelectorAll('#githubNotifyList .notify-item')]
        .find(e => e.textContent.includes('修复'));
      const title = item.querySelector('.notify-title');
      const open = item.querySelector('.notify-open');
      return {tag: title.tagName, href: title.getAttribute('href'),
              target: title.target, rel: title.rel,
              openHref: open.getAttribute('href'), openRel: open.rel};
    }""")
    c.check("安全条目链接为 https://github.com 且带 noopener noreferrer",
            safe["tag"] == "A" and safe["href"] == "https://github.com/acme/widget/issues/1"
            and safe["target"] == "_blank" and "noopener" in safe["rel"] and "noreferrer" in safe["rel"]
            and safe["openHref"] == safe["href"] and "noopener" in safe["openRel"], str(safe))
    c.check("外部标题按纯文本渲染（无 HTML 注入）",
            await c.ev("window.__notifyXss === undefined")
            and await c.ev("document.querySelectorAll('#githubNotifyList img').length") == 0
            and "修复 <img src=x" in await c.ev("els.githubNotifyList.textContent"), "")
    unsafe = await c.ev("""() => {
      const item = [...document.querySelectorAll('#githubNotifyList .notify-item')]
        .find(e => e.textContent.includes('未知原因'));
      return {anchors: item.querySelectorAll('a').length,
              openText: item.querySelector('.notify-open').textContent,
              openTag: item.querySelector('.notify-open').tagName};
    }""")
    c.check("javascript:/非 GitHub URL 不生成可点击链接（点击安全）",
            unsafe["anchors"] == 0 and unsafe["openTag"] == "SPAN"
            and unsafe["openText"] == "链接不可用"
            and await c.ev("document.querySelectorAll('#githubNotifyList a[href^=\"javascript\"]').length") == 0
            and await c.ev("document.querySelectorAll('#githubNotifyList a[href*=\"evil.example\"]').length") == 0,
            str(unsafe))
    url_before = c.page.url
    await c.page.locator("#githubNotifyList .notify-item", has_text="未知原因").locator(".notify-open").click()
    await c.page.wait_for_timeout(100)
    c.check("点击不可用链接不触发脚本/导航",
            await c.ev("window.__notifyClick === undefined") and c.page.url == url_before, c.page.url)

    # 键盘：Esc 关闭并回到入口；Enter 打开并聚焦关闭按钮。
    await c.page.keyboard.press("Escape")
    c.check("Esc 关闭弹层并恢复焦点到入口",
            await c.ev("!githubNotify.popoverOpen && els.githubNotifyPopover.hidden")
            and await c.ev("document.activeElement.id === 'githubNotifyBtn'"), "")
    await c.page.keyboard.press("Enter")
    c.check("Enter 可重新打开弹层",
            await c.ev("githubNotify.popoverOpen && document.activeElement.id === 'githubNotifyClose'"), "")
    await c.page.click("#githubNotifyClose")
    c.check("关闭按钮关闭并恢复入口焦点",
            await c.ev("!githubNotify.popoverOpen && document.activeElement.id === 'githubNotifyBtn'"), "")

    # 切换会话不按会话查询通知（仍只有最初那一次）。
    await c.open_sidebar()
    await c.page.locator("#sidebarTree .tree-row", has_text="根会话A").first.locator(".tree-id").click()
    await c.page.wait_for_function("() => state.sessionId === 'root-a'")
    await c.page.wait_for_timeout(200)
    c.check("打开/切换会话不重新查询通知且不触发模型",
            len(calls) == 1 and len(c.records["prompt"]) == 0 and len(c.records["goal"]) == 0,
            str(calls))


async def run_github_notifications_disabled(c):
    """enabled:false → 无入口、不重试、不显示旧数据。"""
    c.sessions = [S("root-a", None, "根会话A")]
    calls = []

    async def on_notify(route, url, method):
        calls.append(url)
        await route.fulfill(status=200, content_type="application/json",
                            body=json.dumps(payload([N("1")], enabled=False, retry=0.2)))

    c.extra_handlers.append((notify_pred, on_notify))
    await start_once(c)
    c.check("enabled:false 初次仍只查询一次", await wait_calls(c, calls, 1), str(calls))
    await c.page.wait_for_timeout(650)
    c.check("enabled:false：无入口（按钮隐藏）且不重试",
            len(calls) == 1
            and await c.ev("els.githubNotifyBtn.hidden === true")
            and await c.ev("els.githubNotifyPopover.hidden === true")
            and await c.page.locator("#githubNotifyBtn").is_hidden(), str(calls))


async def run_github_notifications_unsupported(c):
    """旧版不支持（404 / 200 缺 enabled）→ 无入口、不重试。"""
    c.sessions = [S("root-a", None, "根会话A")]
    mode = {"v": "404"}
    calls = []

    async def on_notify(route, url, method):
        calls.append(mode["v"])
        if mode["v"] == "404":
            await route.fulfill(status=404, content_type="application/json", body="{}")
        else:
            await route.fulfill(status=200, content_type="application/json", body="{}")

    c.extra_handlers.append((notify_pred, on_notify))
    await start_once(c)
    c.check("旧版 404：查询一次", await wait_calls(c, calls, 1), str(calls))
    await c.page.wait_for_timeout(500)
    c.check("旧版 404：无入口且不重试",
            calls == ["404"] and await c.ev("els.githubNotifyBtn.hidden === true"), str(calls))

    mode["v"] = "missing"
    await c.page.reload(wait_until="load")
    c.check("旧版缺 enabled 字段：重新加载后查询一次",
            await wait_calls(c, calls, 2), str(calls))
    await c.page.wait_for_timeout(500)
    c.check("旧版缺 enabled：无入口且不重试",
            calls.count("missing") == 1
            and await c.ev("els.githubNotifyBtn.hidden === true")
            and await c.ev("els.githubNotifyPopover.hidden === true"), str(calls))


async def run_github_notifications_throttle_visibility(c):
    """按服务端 retry_after_secs 节流；页面隐藏暂停，恢复按到期时间补齐。"""
    c.sessions = [S("root-a", None, "根会话A")]
    calls = []
    retry = 0.4

    async def on_notify(route, url, method):
        calls.append(time.monotonic())
        await route.fulfill(status=200, content_type="application/json",
                            body=json.dumps(payload([N("1")], retry=retry)))

    c.extra_handlers.append((notify_pred, on_notify))
    await start_once(c)
    c.check("初次加载一次", await wait_calls(c, calls, 1), str(calls))
    await c.page.wait_for_function("() => !githubNotify.loading")
    await c.page.wait_for_timeout(120)
    c.check("retry_after_secs 之前不重复请求", len(calls) == 1, str(len(calls)))

    c.check("按服务端 retry_after_secs 安排下一次", await wait_calls(c, calls, 2, timeout=3.0), str(len(calls)))
    gap = calls[1] - calls[0]
    c.check("下一次请求间隔不早于 retry_after_secs（留调度抖动余量）",
            gap >= 0.25, f"gap={gap:.3f}s")
    await c.page.wait_for_function("() => !githubNotify.loading && githubNotify.timer !== null")

    # 页面隐藏：清除定时器、不发请求。
    await c.ev("""() => {
      window.__notifyHidden = true;
      Object.defineProperty(document, 'hidden', {
        configurable: true, get: () => window.__notifyHidden,
      });
      document.dispatchEvent(new Event('visibilitychange'));
    }""")
    await c.page.wait_for_timeout(100)
    c.check("页面隐藏立即停止定时器", await c.ev("githubNotify.timer === null"), "")
    await c.page.wait_for_timeout(700)
    c.check("页面隐藏期间不发起新请求", len(calls) == 2, str(len(calls)))

    # 重新可见：已过 retry_after_secs，立即补一次；之后继续按节奏。
    await c.ev("""() => {
      window.__notifyHidden = false;
      document.dispatchEvent(new Event('visibilitychange'));
    }""")
    c.check("重新可见后立即补一次到期的刷新", await wait_calls(c, calls, 3, timeout=1.0), str(len(calls)))
    await c.page.wait_for_function("() => !githubNotify.loading && githubNotify.timer !== null")
    c.check("恢复后重新安排下一次（无重复请求）", len(calls) == 3, str(len(calls)))


async def run_github_notifications_error_payload(c):
    """P1：合法 enabled:true 即使带 error 也接收 items/has_more（首次、更新、
    合法空页）；错误单独显示；成功时间只在无错时更新；无可用列表才保留本地。"""
    c.sessions = [S("root-a", None, "根会话A")]
    calls = []
    state = {"n": 0}
    item_a1 = N("a1", reason="mention", title="首次错误通知 A1")
    item_a2 = N("a2", reason="comment", title="首次错误通知 A2")
    item_b = N("b", reason="author", title="成功更新通知 B")
    item_c1 = N("c1", reason="mention", title="错误更新通知 C1")
    item_c2 = N("c2", reason="team_mention", title="错误更新通知 C2")
    item_c3 = N("c3", reason="review_requested", title="错误更新通知 C3")
    item_d = N("d", reason="mention", title="恢复后的通知 D")

    async def on_notify(route, url, method):
        state["n"] += 1
        calls.append(state["n"])
        n = state["n"]
        if n == 1:
            body = payload([item_a1, item_a2], retry=0.5, has_more=True, error="首次错误")
        elif n == 2:
            body = payload([item_b], retry=0.5)
        elif n == 3:
            body = payload([item_c1, item_c2, item_c3], retry=0.5,
                           has_more=True, error="部分失败")
        elif n == 4:
            body = payload([], retry=0.5, has_more=False, error="空页错误")
        elif n == 5:
            body = payload([item_d], retry=0.5)
        else:
            # 无可用列表（items 缺失）→ 保留上次本地结果。
            body = {"enabled": True, "retry_after_secs": 3600.0,
                    "has_more": True, "error": "响应不可用"}
        await route.fulfill(status=200, content_type="application/json",
                            body=json.dumps(body, ensure_ascii=False))

    c.extra_handlers.append((notify_pred, on_notify))
    await start_once(c)
    await c.page.wait_for_function("() => typeof githubNotify !== 'undefined' && githubNotify.error === '首次错误'")
    c.check("首次缓存带 error：仍接收服务端 items/has_more，错误单独显示，成功时间为 0",
            await c.ev("githubNotify.enabled === true && githubNotify.items.length === 2")
            and await c.ev("githubNotify.hasMore === true")
            and await c.ev("els.githubNotifyCount.textContent") == "2+"
            and await c.ev("githubNotify.updatedAt === 0")
            and await c.ev("els.githubNotifyBtn.classList.contains('has-error')")
            and await c.ev("githubNotify.retained === false")
            and not await c.ev("els.githubNotifyUpdated.textContent"), "")
    c.check("首次带 error 的条目会显示在弹层且错误文案不宣称保留旧数据",
            await c.ev("els.githubNotifyList.textContent.includes('首次错误通知 A1')")
            and await c.ev("els.githubNotifyError.textContent.includes('首次错误')")
            and "保留上次结果" not in await c.ev("els.githubNotifyError.textContent"), "")

    c.check("下一次周期刷新成功", await wait_calls(c, calls, 2, timeout=3.0), str(calls))
    await c.page.wait_for_function("() => githubNotify.error === null && githubNotify.items[0] && githubNotify.items[0].title === '成功更新通知 B'")
    t1 = await c.ev("githubNotify.updatedAt")
    c.check("成功响应更新条目/清除错误/更新时间",
            t1 > 0 and await c.ev("githubNotify.items.length === 1")
            and await c.ev("githubNotify.hasMore === false")
            and await c.ev("els.githubNotifyCount.textContent") == "1"
            and await c.ev("els.githubNotifyError.hidden === true")
            and bool(await c.ev("els.githubNotifyUpdated.textContent")), str(t1))

    c.check("更新响应带 error 仍接收 items/has_more", await wait_calls(c, calls, 3, timeout=3.0), str(calls))
    await c.page.wait_for_function("() => githubNotify.error === '部分失败'")
    c.check("错误更新采用服务端 3 条 + has_more，成功时间保持不变",
            await c.ev("githubNotify.items.length === 3")
            and await c.ev("githubNotify.hasMore === true")
            and await c.ev("els.githubNotifyCount.textContent") == "3+"
            and await c.ev("githubNotify.updatedAt") == t1
            and await c.ev("githubNotify.retained === false")
            and await c.ev("els.githubNotifyList.textContent.includes('错误更新通知 C2')"), "")

    c.check("合法空页也按服务端结果接收", await wait_calls(c, calls, 4, timeout=3.0), str(calls))
    await c.page.wait_for_function("() => githubNotify.error === '空页错误'")
    c.check("空页带 error：清空列表与 has_more、保持成功时间、入口仍可见",
            await c.ev("githubNotify.items.length === 0 && githubNotify.hasMore === false")
            and await c.ev("githubNotify.updatedAt") == t1
            and await c.ev("els.githubNotifyBtn.hidden === false")
            and await c.ev("els.githubNotifyCount.hidden === true")
            and await c.ev("els.githubNotifyList.textContent.trim()") == "暂无未读通知"
            and await c.ev("els.githubNotifyError.textContent.includes('空页错误')")
            and "保留上次结果" not in await c.ev("els.githubNotifyError.textContent"), "")

    c.check("无错恢复刷新", await wait_calls(c, calls, 5, timeout=3.0), str(calls))
    await c.page.wait_for_function("() => githubNotify.error === null && githubNotify.items[0] && githubNotify.items[0].title === '恢复后的通知 D'")
    t2 = await c.ev("githubNotify.updatedAt")
    c.check("无错恢复后更新时间前进并显示新条目",
            t2 > t1 and await c.ev("githubNotify.updatedAt") == t2
            and await c.ev("els.githubNotifyCount.textContent") == "1"
            and await c.ev("els.githubNotifyError.hidden === true"), f"t1={t1} t2={t2}")

    c.check("无可用列表（items 缺失）的响应", await wait_calls(c, calls, 6, timeout=3.0), str(calls))
    await c.page.wait_for_function("() => githubNotify.error === '响应不可用'")
    c.check("无可用数据保留本地结果与成功时间，并提示保留上次",
            await c.ev("githubNotify.items.length === 1 && githubNotify.items[0].title === '恢复后的通知 D'")
            and await c.ev("githubNotify.hasMore === false")
            and await c.ev("githubNotify.updatedAt") == t2
            and await c.ev("githubNotify.retained === true")
            and "保留上次结果" in await c.ev("els.githubNotifyError.textContent")
            and "响应不可用" in await c.ev("els.githubNotifyError.textContent"), "")


async def run_github_notifications_transport_error(c):
    """P2：HTTP 失败保留上次数据并提示，下一次重试至少 60 秒（不沿用上次 1s 级间隔）。"""
    c.sessions = [S("root-a", None, "根会话A")]
    calls = []
    state = {"n": 0}
    item_a = N("a", reason="mention", title="上次成功通知 A")

    async def on_notify(route, url, method):
        state["n"] += 1
        calls.append(time.monotonic())
        if state["n"] == 1:
            await route.fulfill(status=200, content_type="application/json",
                                body=json.dumps(payload([item_a], retry=0.5)))
        else:
            await route.fulfill(status=500, content_type="application/json", body="{}")

    c.extra_handlers.append((notify_pred, on_notify))
    await start_once(c)
    await c.page.wait_for_function("() => typeof githubNotify !== 'undefined' && githubNotify.enabled === true")
    t1 = await c.ev("githubNotify.updatedAt")
    c.check("HTTP 失败前保留成功数据", t1 > 0 and await c.ev("githubNotify.items[0].title === '上次成功通知 A'"), "")

    c.check("按上次 retry_after_secs 发起刷新并得到 HTTP 500", await wait_calls(c, calls, 2, timeout=2.5), str(calls))
    await c.page.wait_for_function("() => githubNotify.error === 'HTTP 500' && githubNotify.retryAfter >= 60")
    c.check("HTTP 失败保留上次条目/成功时间并提示（retained）",
            await c.ev("githubNotify.items.length === 1 && githubNotify.items[0].title === '上次成功通知 A'")
            and await c.ev("githubNotify.updatedAt") == t1
            and await c.ev("githubNotify.retained === true")
            and await c.ev("els.githubNotifyBtn.classList.contains('has-error')")
            and "HTTP 500" in await c.ev("els.githubNotifyError.textContent")
            and "保留上次结果" in await c.ev("els.githubNotifyError.textContent"), "")
    remain = await c.ev("githubNotify.nextAt - Date.now()")
    c.check("HTTP 失败后下一次间隔至少 60 秒（不每秒重试）",
            await c.ev("githubNotify.retryAfter >= 60") and remain >= 55000,
            f"retryAfter={await c.ev('githubNotify.retryAfter')} remainMs={remain}")
    await c.page.wait_for_timeout(900)
    c.check("等待超过上次 0.5s 间隔仍无第 3 次请求", len(calls) == 2, str(calls))


async def run_github_notifications_network_error(c):
    """P2：网络传输失败同样保留上次数据，下一次重试至少 60 秒。"""
    c.sessions = [S("root-a", None, "根会话A")]
    calls = []
    state = {"n": 0}
    item_a = N("a", reason="mention", title="网络失败前通知 A")

    async def on_notify(route, url, method):
        state["n"] += 1
        calls.append(time.monotonic())
        if state["n"] == 1:
            await route.fulfill(status=200, content_type="application/json",
                                body=json.dumps(payload([item_a], retry=0.4)))
        else:
            await route.abort()

    c.extra_handlers.append((notify_pred, on_notify))
    await start_once(c)
    await c.page.wait_for_function("() => typeof githubNotify !== 'undefined' && githubNotify.enabled === true")
    t1 = await c.ev("githubNotify.updatedAt")
    c.check("网络失败前有成功数据", t1 > 0 and await c.ev("githubNotify.items[0].title === '网络失败前通知 A'"), "")

    c.check("周期请求发生网络失败", await wait_calls(c, calls, 2, timeout=2.0), str(calls))
    await c.page.wait_for_function("() => githubNotify.error !== null && githubNotify.retryAfter >= 60 && !githubNotify.loading")
    c.check("网络失败保留上次条目/成功时间并提示",
            await c.ev("githubNotify.items.length === 1 && githubNotify.items[0].title === '网络失败前通知 A'")
            and await c.ev("githubNotify.updatedAt") == t1
            and await c.ev("githubNotify.retained === true")
            and await c.ev("githubNotify.error.length > 0")
            and "保留上次结果" in await c.ev("els.githubNotifyError.textContent"), "")
    remain = await c.ev("githubNotify.nextAt - Date.now()")
    c.check("网络失败后下一次间隔至少 60 秒",
            await c.ev("githubNotify.retryAfter >= 60") and remain >= 55000,
            f"retryAfter={await c.ev('githubNotify.retryAfter')} remainMs={remain}")
    await c.page.wait_for_timeout(800)
    c.check("等待超过上次 0.4s 间隔仍无第 3 次请求", len(calls) == 2, str(calls))


async def run_github_notifications_hidden_start(c):
    """P2：初始隐藏页面不探测，可见后只探测一次；禁用结果不重试。"""
    c.sessions = [S("root-a", None, "根会话A")]
    calls = []

    async def on_notify(route, url, method):
        calls.append(url)
        await route.fulfill(status=200, content_type="application/json",
                            body=json.dumps(payload([N("1", title="隐藏页通知")], enabled=False, retry=0.2)))

    c.extra_handlers.append((notify_pred, on_notify))
    await start_once(c, hidden=True)
    await c.page.wait_for_timeout(300)
    c.check("初始隐藏页等待可见：不发请求且入口隐藏",
            calls == [] and await c.ev("githubNotify.pendingProbe === true")
            and await c.ev("els.githubNotifyBtn.hidden === true"), str(calls))

    await c.ev("""() => {
      window.__notifyHidden = false;
      document.dispatchEvent(new Event('visibilitychange'));
    }""")
    c.check("页面可见后探测一次", await wait_calls(c, calls, 1, timeout=1.5), str(calls))
    await c.page.wait_for_function("() => githubNotify.pendingProbe === false && !githubNotify.loading")
    c.check("探测到 enabled:false 后保持无入口且不重试",
            len(calls) == 1 and await c.ev("els.githubNotifyBtn.hidden === true")
            and await c.ev("githubNotify.enabled === false"), str(calls))
    await c.page.wait_for_timeout(500)
    c.check("禁用结果不被 retry_after_secs 触发重试", len(calls) == 1, str(calls))


async def run_github_notifications_workspace_reset(c):
    """切换工作区清空旧数据/定时器并拒收过期响应。"""
    c.sessions = [S("root-a", None, "根会话A")]
    calls = []
    b_count = {"n": 0}

    async def on_notify(route, url, method):
        auth = route.request.headers.get("authorization")
        calls.append(auth)
        if auth == "Bearer test-token-123":       # 默认 workspace A：短 retry 验证定时器被清
            await route.fulfill(status=200, content_type="application/json",
                                body=json.dumps(payload([N("a", title="工作区A通知")], retry=1.0)))
        elif auth == "Bearer token-b":
            b_count["n"] += 1
            await asyncio.sleep(0.2)   # 留出观察「切换瞬间已清空」的窗口
            await route.fulfill(status=200, content_type="application/json",
                                body=json.dumps(payload([N("b", title="工作区B通知" + str(b_count["n"]))], retry=3600.0)))
        elif auth == "Bearer token-c":
            await asyncio.sleep(0.35)
            try:
                await route.fulfill(status=200, content_type="application/json",
                                    body=json.dumps(payload([N("c", title="工作区C迟到通知")], retry=3600.0)))
            except Exception:
                pass
        else:
            await route.fulfill(status=200, content_type="application/json",
                                body=json.dumps(payload([], enabled=False)))

    c.extra_handlers.append((notify_pred, on_notify))
    await start_once(c)
    await c.page.wait_for_function("() => typeof githubNotify !== 'undefined' && githubNotify.enabled === true")
    await c.page.click("#githubNotifyBtn")
    c.check("工作区 A 数据已加载并打开弹层",
            await c.ev("githubNotify.popoverOpen && githubNotify.items[0].title === '工作区A通知'"), "")

    await c.ev("if (typeof usageDashboardState === 'undefined') globalThis.usageDashboardState = {open: false};")
    await c.page.evaluate("""async () => {
      state.workspaces.push({id: 'ws-b', name: 'B', url: '', token: 'token-b'});
      state.workspaces.push({id: 'ws-c', name: 'C', url: '', token: 'token-c'});
      await switchWorkspace('ws-b');
    }""")
    c.check("切换工作区立即清空旧数据/关闭弹层/隐藏入口",
            await c.ev("githubNotify.enabled === false && githubNotify.items.length === 0")
            and await c.ev("!githubNotify.popoverOpen && els.githubNotifyPopover.hidden")
            and await c.ev("els.githubNotifyBtn.hidden === true"), "")
    await c.page.wait_for_function("() => githubNotify.enabled === true && githubNotify.items[0] && githubNotify.items[0].title === '工作区B通知1'")
    c.check("新工作区加载自己的通知", "Bearer token-b" in calls, str(calls))
    await c.page.wait_for_timeout(1200)
    c.check("旧工作区短 retry 定时器被清除（无额外请求）", len(calls) == 2, str(calls))

    # 迟到的 C 响应：切到 C 后立刻切回 B，C 的慢响应不能覆盖 B。
    await c.page.evaluate("async () => { await switchWorkspace('ws-c'); }")
    await c.page.evaluate("async () => { await switchWorkspace('ws-b'); }")
    await c.page.wait_for_function("() => githubNotify.enabled === true && githubNotify.items[0] && githubNotify.items[0].title === '工作区B通知2'")
    await c.page.wait_for_timeout(600)
    c.check("过期工作区响应被拒收（不覆盖新工作区数据）",
            await c.ev("githubNotify.items.length === 1 && githubNotify.items[0].title === '工作区B通知2'")
            and "工作区C迟到通知" not in await c.ev("els.githubNotifyList.textContent")
            and len(calls) == 4, str(calls))


async def run_github_notifications_auth_reset(c):
    """鉴权变化清空旧数据/定时器并拒收旧 token 响应。"""
    c.sessions = [S("root-a", None, "根会话A")]
    calls = []

    async def on_notify(route, url, method):
        auth = route.request.headers.get("authorization")
        calls.append(auth)
        if auth == "Bearer test-token-123":
            await route.fulfill(status=200, content_type="application/json",
                                body=json.dumps(payload([N("old", title="旧 token 通知")], retry=1.0)))
        else:
            await asyncio.sleep(0.2)
            await route.fulfill(status=200, content_type="application/json",
                                body=json.dumps(payload([N("new", title="新 token 通知")], retry=3600.0)))

    c.extra_handlers.append((notify_pred, on_notify))
    await start_once(c)
    await c.page.wait_for_function("() => typeof githubNotify !== 'undefined' && githubNotify.enabled === true")
    await c.page.click("#githubNotifyBtn")
    c.check("旧 token 通知已显示", await c.ev("githubNotify.items[0].title === '旧 token 通知'"), "")

    await c.page.click("#tokenToggle")
    await c.page.fill("#tokenInput", "new-token-456")
    c.check("鉴权变化立即清空旧数据/关闭弹层/隐藏入口",
            await c.ev("githubNotify.enabled === false && githubNotify.items.length === 0")
            and await c.ev("!githubNotify.popoverOpen && els.githubNotifyPopover.hidden")
            and await c.ev("els.githubNotifyBtn.hidden === true")
            and calls[-1] == "Bearer new-token-456", str(calls))
    await c.page.wait_for_function("() => githubNotify.enabled === true && githubNotify.items[0] && githubNotify.items[0].title === '新 token 通知'")
    await c.page.wait_for_timeout(1200)
    c.check("旧 token 数据/定时器不再生效，新 token 数据唯一",
            await c.ev("githubNotify.items.length === 1 && githubNotify.items[0].title === '新 token 通知'")
            and "旧 token 通知" not in await c.ev("els.githubNotifyList.textContent")
            and len(calls) == 2, str(calls))

    # 清空鉴权（退出登录式变化）：清空数据/定时器、隐藏入口且不再请求。
    await c.page.fill("#tokenInput", "")
    await c.page.wait_for_timeout(200)
    c.check("清空鉴权后清空旧数据并隐藏入口，不再请求",
            await c.ev("githubNotify.enabled === false && githubNotify.items.length === 0")
            and await c.ev("els.githubNotifyBtn.hidden === true")
            and await c.ev("githubNotify.timer === null")
            and len(calls) == 2, str(calls))


async def run_github_notifications_details(c):
    """首屏编号/长标题/展开原始字段/恶意内容纯文本/旧 DTO 与未知类型降级/无额外请求。"""
    c.sessions = [S("root-a", None, "根会话A")]
    calls = []
    long_title = "很长的完整标题-" + ("标题片段0123456789" * 12) + "-标题结尾"
    long_note = "很长的原始字段-" + ("raw-value-0123456789" * 16) + "-字段结尾"
    pr_raw = {
        "id": "thread-9001",
        "unread": True,
        "reason": "mention",
        "updated_at": "2026-01-02T03:04:05Z",
        "last_read_at": "2026-01-01T22:00:00Z",
        "latest_comment_url": "https://api.github.com/repos/acme/widget/issues/comments/987654",
        "subject": {
            "title": long_title,
            "url": "https://api.github.com/repos/acme/widget/pulls/42",
            "latest_comment_url": "https://api.github.com/repos/acme/widget/issues/comments/987654",
            "type": "PullRequest",
        },
        "repository": {
            "id": 123456,
            "name": "widget",
            "full_name": "acme/widget",
            "private": False,
            "description": None,
            "owner": {"login": "acme", "id": 7, "site_admin": False},
            "html_url": "https://github.com/acme/widget",
            "topics": ["alpha", "beta"],
        },
        "url": "https://api.github.com/notifications/threads/thread-9001",
        "subscription_url": "https://api.github.com/notifications/threads/thread-9001/subscription",
        "platform_note": long_note,
        "nested": {"deep": {"level": 3, "values": [1, 2, None, True]}},
    }
    issue_title = ('恶意 <img src=x onerror="window.__notifyDetailXss=1"> 与 '
                   '<script>window.__notifyDetailXss=2</script> 结尾')
    issue_raw = {
        "id": "thread-888",
        "unread": True,
        "reason": "comment",
        "updated_at": "2026-02-03T04:05:06Z",
        "last_read_at": None,
        "latest_comment_url": "javascript:window.__notifyDetailClick=1",
        "subject": {
            "title": issue_title,
            "url": "https://evil.example/acme/widget/issues/7",
            "latest_comment_url": "https://evil.example/comments/1",
            "type": "Issue",
        },
        "html_url": "https://evil.example/phish",
        "note": "<svg onload=window.__notifyDetailXss=3>",
        "deep": {"evil": "javascript:alert(1)",
                 "good": "https://github.com/acme/widget/issues/7"},
    }
    discussion_raw = {
        "id": "thread-404",
        "unread": True,
        "reason": "future_reason",
        "updated_at": "2026-04-05T06:07:08Z",
        "last_read_at": "2026-04-01T00:00:00Z",
        "subject": {
            "title": "未知类型讨论通知",
            "type": "Discussion",
            "url": "https://api.github.com/repos/acme/widget/discussions/5",
        },
        "latest_comment_url": None,
    }
    body = payload([
        N("thread-9001", reason="mention", title=long_title, kind="PullRequest",
          url="https://github.com/acme/widget/pull/42",
          updated_at="2026-01-02T03:04:05Z", raw=pr_raw),
        N("thread-888", reason="comment", title=issue_title, kind="Issue",
          url="https://github.com/acme/widget/issues/7",
          updated_at="2026-02-03T04:05:06Z", raw=issue_raw),
        N("thread-555", reason="comment", title="旧 DTO 完整标题", kind="Issue",
          url="https://github.com/acme/widget/issues/8",
          updated_at="2026-03-04T05:06:07Z"),
        N("thread-404", reason="future_reason", title="未知类型讨论通知",
          kind="Discussion", url="https://github.com/notifications",
          updated_at="2026-04-05T06:07:08Z", raw=discussion_raw),
        N("42", reason="author", title="非规范链接通知", kind="PullRequest",
          url="https://github.com/acme/widget/pull/42/extra",
          updated_at="2026-05-06T07:08:09Z",
          raw={"id": "42", "subject": {"type": "PullRequest"}}),
    ], retry=3600.0, has_more=True)

    async def on_notify(route, url, method):
        calls.append(1)
        await route.fulfill(status=200, content_type="application/json",
                            body=json.dumps(body, ensure_ascii=False))

    c.extra_handlers.append((notify_pred, on_notify))
    await start_once(c)
    await c.page.wait_for_function("() => typeof githubNotify !== 'undefined' && githubNotify.enabled === true")
    await c.page.wait_for_selector("#githubNotifyBtn:not([hidden])")
    await c.page.click("#githubNotifyBtn")
    await c.page.wait_for_selector("#githubNotifyPopover:not([hidden])")
    c.check("打开弹层仍只有初次那一次通知请求", len(calls) == 1, str(calls))
    extra_requests = []
    c.page.on("request", lambda r: extra_requests.append(r.url))

    refs = await c.ev("""() => [...document.querySelectorAll('#githubNotifyList .notify-item')]
      .map(item => {
        const ref = item.querySelector('.notify-ref');
        return {ref: ref ? ref.textContent : null,
                kind: ref ? ref.dataset.refKind : null,
                number: ref ? ref.dataset.refNumber : null,
                repo: item.querySelector('.notify-repo').textContent,
                title: item.querySelector('.notify-title').textContent,
                head: item.querySelector('.notify-item-head').textContent,
                kindPill: item.querySelector('.notify-kind') &&
                          item.querySelector('.notify-kind').textContent};
      })""")
    c.check("首屏 PR/Issue 编号只从规范 github.com 链接派生（不是线程 ID）",
            [r["ref"] for r in refs] == ["PR #42", "Issue #7", "Issue #8", None, None]
            and [r["number"] for r in refs[:3]] == ["42", "7", "8"]
            and [r["kind"] for r in refs[:3]] == ["pull", "issues", "issues"]
            and refs[0]["repo"] == "acme/widget", str(refs))
    c.check("线程 ID 不出现在首屏（不拿通知 id 当编号）",
            all("thread-" not in r["head"] and "9001" not in r["head"]
                and "888" not in r["head"] and "555" not in r["head"]
                for r in refs[:3]),
            str([r["head"] for r in refs]))
    c.check("完整长标题（不截断）与完整仓库名首屏可见",
            refs[0]["title"] == long_title and len(long_title) > 120
            and await c.ev("""() => {
              const t = document.querySelector('#githubNotifyList .notify-title');
              const cs = getComputedStyle(t);
              return cs.webkitLineClamp === 'none' && cs.textOverflow !== 'ellipsis'
                && cs.whiteSpace !== 'nowrap' && t.textContent.length > 120;
            }"""), "")
    c.check("非规范链接（多余路径段）不派生编号，即使线程 id 为 42",
            refs[4]["ref"] is None and refs[4]["kind"] is None
            and await c.ev("""() => {
              const item = document.querySelectorAll('#githubNotifyList .notify-item')[4];
              return item.querySelector('.notify-title').getAttribute('href')
                  === 'https://github.com/acme/widget/pull/42/extra'
                && item.querySelector('.notify-open').getAttribute('href')
                  === 'https://github.com/acme/widget/pull/42/extra';
            }"""), str(refs[4]))
    c.check("未知类型显示原始类型标签且无幻觉编号",
            refs[3]["ref"] is None and refs[3]["kindPill"] == "Discussion", str(refs[3]))
    c.check("未展开时不渲染原始字段树（按需渲染、不重复大段内容）",
            await c.ev("document.querySelectorAll('#githubNotifyList .notify-raw-tree').length") == 0
            and await c.ev("document.querySelectorAll('#githubNotifyList .notify-detail').length") == 5
            and await c.ev("""() => [...document.querySelectorAll('#githubNotifyList .notify-detail')]
                 .every(d => d.hidden && d.childElementCount === 0)"""), "")

    # 展开第一条（PR #42）：摘要 + 完整嵌套原始字段 + 安全外链。
    await c.page.locator("#githubNotifyList .notify-item").nth(0).locator(".notify-detail-toggle").click()
    pr_detail = await c.ev("""() => {
      const item = document.querySelectorAll('#githubNotifyList .notify-item')[0];
      const detail = item.querySelector('.notify-detail');
      const facts = {};
      for (const dt of detail.querySelectorAll('.notify-fact-label'))
        facts[dt.textContent] = dt.nextElementSibling.textContent;
      return {visible: !detail.hidden, facts,
              expanded: item.querySelector('.notify-detail-toggle').getAttribute('aria-expanded'),
              toggleText: item.querySelector('.notify-detail-toggle').textContent,
              rawTrees: detail.querySelectorAll('.notify-raw-tree').length,
              text: detail.textContent};
    }""")
    c.check("展开详情直接显示完整时间/原因/线程 ID/上次阅读/最新评论定位",
            pr_detail["visible"] and pr_detail["expanded"] == "true"
            and pr_detail["facts"].get("完整时间") == "2026-01-02T03:04:05Z"
            and pr_detail["facts"].get("原因") == "提到了你（mention）"
            and pr_detail["facts"].get("线程 ID") == "thread-9001"
            and pr_detail["facts"].get("上次阅读") == "2026-01-01T22:00:00Z"
            and pr_detail["facts"].get("最新评论定位")
                == "https://api.github.com/repos/acme/widget/issues/comments/987654",
            str(pr_detail["facts"]))
    raw_text = pr_detail["text"]
    c.check("展开后完整展示嵌套原始字段（含长值/数组/null/布尔，不截断且不重复）",
            pr_detail["rawTrees"] > 0
            and all(k in raw_text for k in [
                "repository", "full_name", "acme/widget", "owner", "login",
                "site_admin", "private", "false", "description", "null",
                "topics", "alpha", "beta", "subject",
                "https://api.github.com/repos/acme/widget/pulls/42",
                "nested", "deep", "level", "3", "values", "true",
                "platform_note", long_note, "subscription_url",
                "thread-9001/subscription",
            ])
            and raw_text.count(long_note) == 1
            and "…" not in raw_text, "")
    raw_links = await c.ev("""() => {
      const detail = document.querySelectorAll('#githubNotifyList .notify-item')[0]
        .querySelector('.notify-detail');
      const anchors = [...detail.querySelectorAll('a')];
      return {hrefs: anchors.map(a => a.getAttribute('href')),
              apiText: detail.textContent.includes(
                'https://api.github.com/notifications/threads/thread-9001'),
              bad: anchors.filter(a => {
                try { const u = new URL(a.getAttribute('href'));
                  return u.protocol !== 'https:' || u.hostname !== 'github.com'; }
                catch (e) { return true; }
              }).length};
    }""")
    c.check("原始字段里只有安全 github.com URL 可点击（API/其他 URL 仅纯文本）",
            raw_links["hrefs"] == ["https://github.com/acme/widget"]
            and raw_links["bad"] == 0 and raw_links["apiText"], str(raw_links))

    await c.page.locator("#githubNotifyList .notify-item").nth(0).locator(".notify-detail-toggle").click()
    c.check("收起详情隐藏面板并保留已渲染内容（不重复渲染）",
            await c.ev("""() => {
              const item = document.querySelectorAll('#githubNotifyList .notify-item')[0];
              const detail = item.querySelector('.notify-detail');
              const toggle = item.querySelector('.notify-detail-toggle');
              return detail.hidden && toggle.getAttribute('aria-expanded') === 'false'
                && toggle.textContent === '详情' && detail.childElementCount > 0;
            }"""), "")
    await c.page.locator("#githubNotifyList .notify-item").nth(0).locator(".notify-detail-toggle").click()
    c.check("重新展开复用已渲染的原始字段（长值只出现一次）",
            await c.page.evaluate("""(needle) => {
              const item = document.querySelectorAll('#githubNotifyList .notify-item')[0];
              const detail = item.querySelector('.notify-detail');
              return !detail.hidden && detail.textContent.split(needle).length - 1 === 1;
            }""", long_note), "")

    # 展开第二条（Issue #7）：恶意标题/原始字段/URL 只能纯文本，不得成为脚本或外链。
    await c.page.locator("#githubNotifyList .notify-item").nth(1).locator(".notify-detail-toggle").click()
    xss = await c.ev("""() => {
      const item = document.querySelectorAll('#githubNotifyList .notify-item')[1];
      const detail = item.querySelector('.notify-detail');
      const facts = {};
      for (const dt of detail.querySelectorAll('.notify-fact-label'))
        facts[dt.textContent] = dt.nextElementSibling.textContent;
      const anchors = [...document.querySelectorAll('#githubNotifyList a')];
      return {
        clean: window.__notifyDetailXss === undefined && window.__notifyDetailClick === undefined,
        dangerousTags: document.querySelectorAll(
          '#githubNotifyList img, #githubNotifyList svg, #githubNotifyList script, '
          + '#githubNotifyList iframe').length,
        anchors: anchors.map(a => a.getAttribute('href')),
        badAnchors: anchors.filter(a => {
          try { const u = new URL(a.getAttribute('href'));
            return u.protocol !== 'https:' || u.hostname !== 'github.com'; }
          catch (e) { return true; }
        }).length,
        text: detail.textContent,
        facts,
      };
    }""")
    c.check("恶意标题/原始字段按纯文本渲染（无 HTML 注入）",
            xss["clean"] and xss["dangerousTags"] == 0
            and '<img src=x onerror="window.__notifyDetailXss=1">' in xss["text"]
            and '<script>window.__notifyDetailXss=2</script>' in xss["text"]
            and '<svg onload=window.__notifyDetailXss=3>' in xss["text"],
            f"tags={xss['dangerousTags']}")
    c.check("弹层内可点击外链全部为安全 github.com",
            xss["badAnchors"] == 0 and len(xss["anchors"]) > 0
            and all(h.startswith("https://github.com/") for h in xss["anchors"]),
            str(xss["anchors"]))
    c.check("恶意 latest_comment_url 只作纯文本定位信息（不生成链接）",
            xss["facts"].get("最新评论定位") == "javascript:window.__notifyDetailClick=1"
            and "javascript:window.__notifyDetailClick=1" not in xss["anchors"]
            and "https://evil.example" not in "\n".join(xss["anchors"]),
            str(xss["facts"]))
    url_before = c.page.url
    await c.page.locator("#githubNotifyList .notify-item").nth(1) \
        .locator(".notify-raw-value", has_text="<img src=x").first.click()
    await c.page.wait_for_timeout(100)
    c.check("点击恶意文本不执行脚本/不导航",
            await c.ev("window.__notifyDetailXss === undefined && window.__notifyDetailClick === undefined")
            and c.page.url == url_before, c.page.url)

    # 旧 DTO（无 item.raw）：仍显示规范链接编号，详情明确降级。
    await c.page.locator("#githubNotifyList .notify-item").nth(2).locator(".notify-detail-toggle").click()
    old = await c.ev("""() => {
      const item = document.querySelectorAll('#githubNotifyList .notify-item')[2];
      const detail = item.querySelector('.notify-detail');
      const facts = {};
      for (const dt of detail.querySelectorAll('.notify-fact-label'))
        facts[dt.textContent] = dt.nextElementSibling.textContent;
      return {ref: item.querySelector('.notify-ref').textContent, facts,
              rawTrees: detail.querySelectorAll('.notify-raw-tree').length,
              note: detail.textContent.includes('旧版服务端未提供原始字段')};
    }""")
    c.check("旧 DTO（无 raw）仍派生编号并降级展示详情",
            old["ref"] == "Issue #8"
            and old["facts"].get("完整时间") == "2026-03-04T05:06:07Z"
            and old["facts"].get("原因") == "评论（comment）"
            and old["facts"].get("线程 ID") == "thread-555"
            and old["facts"].get("上次阅读") == "旧版服务端未提供"
            and "最新评论定位" not in old["facts"]
            and old["rawTrees"] == 0 and old["note"], str(old))

    # 未知类型/缺 latest_comment_url：降级无编号、保留原始类型与字段。
    await c.page.locator("#githubNotifyList .notify-item").nth(3).locator(".notify-detail-toggle").click()
    unknown = await c.ev("""() => {
      const item = document.querySelectorAll('#githubNotifyList .notify-item')[3];
      const detail = item.querySelector('.notify-detail');
      const facts = {};
      for (const dt of detail.querySelectorAll('.notify-fact-label'))
        facts[dt.textContent] = dt.nextElementSibling.textContent;
      return {ref: !!item.querySelector('.notify-ref'),
              kind: item.querySelector('.notify-kind') &&
                    item.querySelector('.notify-kind').textContent,
              facts, text: detail.textContent};
    }""")
    c.check("未知类型/缺字段降级：无编号、原始类型与嵌套字段可见、不伪造评论/提及者",
            unknown["ref"] is False and unknown["kind"] == "Discussion"
            and unknown["facts"].get("原因") == "future_reason"
            and unknown["facts"].get("上次阅读") == "2026-04-01T00:00:00Z"
            and "最新评论定位" not in unknown["facts"]
            and "discussions/5" in unknown["text"]
            and "提及者" not in unknown["text"] and "评论正文" not in unknown["text"],
            str(unknown["facts"]))

    c.check("展开/收起/点击详情全程无额外请求（仍只有初次一次通知请求）",
            len(calls) == 1 and extra_requests == [],
            f"calls={len(calls)} extra={extra_requests[:3]}")


async def run_github_notifications_refresh_state(c):
    """自动刷新/失败重绘保留当前 DOM 已展开线程的真实 ID 状态：乱序/内容更新/
    移除/错误、不按编号或下标恢复、无全局表、aria-label 匹配、无额外请求。"""
    c.sessions = [S("root-a", None, "根会话A")]
    calls = []
    state = {"n": 0}

    def raw_for(thread, title, note, updated, last_read, latest,
                reason="mention", kind="PullRequest"):
        subject_url = ("https://api.github.com/repos/acme/widget/pulls/42"
                       if kind == "PullRequest"
                       else "https://api.github.com/repos/acme/widget/issues/7")
        return {
            "id": thread,
            "unread": True,
            "reason": reason,
            "updated_at": updated,
            "last_read_at": last_read,
            "latest_comment_url": latest,
            "subject": {"title": title, "type": kind, "url": subject_url},
            "note": note,
        }

    a1 = N("thread-9001", reason="mention", title="通知 A 初始标题",
           kind="PullRequest", url="https://github.com/acme/widget/pull/42",
           updated_at="2026-01-02T03:04:05Z",
           raw=raw_for("thread-9001", "通知 A 初始标题", "A-第一版原始字段",
                       "2026-01-02T03:04:05Z", "2026-01-01T22:00:00Z",
                       "https://api.github.com/repos/acme/widget/issues/comments/1001"))
    b1 = N("thread-888", reason="comment", title="通知 B 初始标题",
           kind="Issue", url="https://github.com/acme/widget/issues/7",
           updated_at="2026-02-02T03:04:05Z",
           raw=raw_for("thread-888", "通知 B 初始标题", "B-第一版原始字段",
                       "2026-02-02T03:04:05Z", "2026-02-01T22:00:00Z",
                       "https://api.github.com/repos/acme/widget/issues/comments/2001",
                       reason="comment", kind="Issue"))
    c1 = N("thread-555", reason="comment", title="通知 C 初始标题",
           kind="Issue", url="https://github.com/acme/widget/issues/8",
           updated_at="2026-02-05T03:04:05Z",
           raw=raw_for("thread-555", "通知 C 初始标题", "C-第一版原始字段",
                       "2026-02-05T03:04:05Z", "2026-02-04T22:00:00Z",
                       "https://api.github.com/repos/acme/widget/issues/comments/3001",
                       reason="comment", kind="Issue"))
    a2 = N("thread-9001", reason="mention", title="通知 A 更新标题",
           kind="PullRequest", url="https://github.com/acme/widget/pull/42",
           updated_at="2026-01-03T03:04:05Z",
           raw=raw_for("thread-9001", "通知 A 更新标题", "A-第二版原始字段",
                       "2026-01-03T03:04:05Z", "2026-01-02T22:00:00Z",
                       "https://api.github.com/repos/acme/widget/issues/comments/1002"))
    b2 = N("thread-888", reason="comment", title="通知 B 更新标题",
           kind="Issue", url="https://github.com/acme/widget/issues/7",
           updated_at="2026-02-03T03:04:05Z",
           raw=raw_for("thread-888", "通知 B 更新标题", "B-第二版原始字段",
                       "2026-02-03T03:04:05Z", "2026-02-02T22:00:00Z",
                       "https://api.github.com/repos/acme/widget/issues/comments/2002",
                       reason="comment", kind="Issue"))
    b3 = N("thread-888", reason="comment", title="通知 B 更新标题 3",
           kind="Issue", url="https://github.com/acme/widget/issues/7",
           updated_at="2026-02-04T03:04:05Z",
           raw=raw_for("thread-888", "通知 B 更新标题 3", "B-第三版原始字段",
                       "2026-02-04T03:04:05Z", "2026-02-03T22:00:00Z",
                       "https://api.github.com/repos/acme/widget/issues/comments/2003",
                       reason="comment", kind="Issue"))
    x = N("thread-9999", reason="mention", title="替换线程通知 X",
          kind="PullRequest", url="https://github.com/acme/widget/pull/42",
          updated_at="2026-05-01T00:00:00Z",
          raw=raw_for("thread-9999", "替换线程通知 X", "X-原始字段",
                      "2026-05-01T00:00:00Z", "2026-04-30T22:00:00Z",
                      "https://api.github.com/repos/acme/widget/issues/comments/9001"))
    a_ret = N("thread-9001", reason="mention", title="A 回归通知",
              kind="PullRequest", url="https://github.com/acme/widget/pull/42",
              updated_at="2026-06-01T00:00:00Z",
              raw=raw_for("thread-9001", "A 回归通知", "A-回归原始字段",
                          "2026-06-01T00:00:00Z", "2026-05-31T22:00:00Z",
                          "https://api.github.com/repos/acme/widget/issues/comments/1003"))

    async def on_notify(route, url, method):
        state["n"] += 1
        n = state["n"]
        calls.append(n)
        if n == 3:
            await route.fulfill(status=500, content_type="application/json", body="{}")
            return
        if n == 1:
            body = payload([a1, b1, c1], retry=2.0)
        elif n == 2:
            body = payload([c1, b2, a2], retry=3600.0)
        elif n == 4:
            body = payload([b3], retry=3600.0, error="部分失败")
        elif n == 5:
            body = payload([x], retry=3600.0)
        else:
            body = payload([a_ret, x], retry=3600.0)
        await route.fulfill(status=200, content_type="application/json",
                            body=json.dumps(body, ensure_ascii=False))

    async def manual_refresh():
        await c.page.evaluate("async () => { await githubNotifyLoad(); }")
        await c.page.wait_for_function("() => !githubNotify.loading")

    c.extra_handlers.append((notify_pred, on_notify))
    await start_once(c)
    await c.page.wait_for_function("() => typeof githubNotify !== 'undefined' && githubNotify.enabled === true")
    await c.page.wait_for_selector("#githubNotifyBtn:not([hidden])")
    await c.page.click("#githubNotifyBtn")
    await c.page.wait_for_selector("#githubNotifyPopover:not([hidden])")
    after_requests = []
    after_notify = []

    def on_request(request):
        after_requests.append(request.url)
        if request.url.split("?", 1)[0].endswith("/api/github/notifications"):
            after_notify.append(request.url)

    c.page.on("request", on_request)

    c.check("初始条目折叠，aria-label 与展开文本匹配",
            await c.ev("""() => [...document.querySelectorAll('#githubNotifyList .notify-detail-toggle')]
              .every(t => t.getAttribute('aria-expanded') === 'false'
                && t.getAttribute('aria-label').startsWith('展开通知详情：')
                && t.textContent === '详情')"""), "")
    await c.page.locator("#githubNotifyList .notify-item").nth(0).locator(".notify-detail-toggle").click()
    await c.page.locator("#githubNotifyList .notify-item").nth(1).locator(".notify-detail-toggle").click()
    c.check("手动展开 A/B：aria-label/文本匹配且点击不产生请求",
            await c.ev("""() => {
              const rows = [...document.querySelectorAll('#githubNotifyList .notify-item')];
              return rows[0].getAttribute('data-notify-thread') === 'thread-9001'
                && rows[1].getAttribute('data-notify-thread') === 'thread-888'
                && rows[2].getAttribute('data-notify-thread') === 'thread-555'
                && rows[0].querySelector('.notify-detail-toggle').getAttribute('aria-expanded') === 'true'
                && rows[0].querySelector('.notify-detail-toggle').getAttribute('aria-label') === '收起通知详情：通知 A 初始标题'
                && rows[0].querySelector('.notify-detail-toggle').textContent === '收起'
                && rows[0].querySelector('.notify-detail').textContent.includes('A-第一版原始字段')
                && rows[1].querySelector('.notify-detail-toggle').getAttribute('aria-expanded') === 'true'
                && rows[1].querySelector('.notify-detail-toggle').getAttribute('aria-label') === '收起通知详情：通知 B 初始标题'
                && rows[1].querySelector('.notify-detail').textContent.includes('B-第一版原始字段')
                && rows[2].querySelector('.notify-detail-toggle').getAttribute('aria-expanded') === 'false'
                && rows[2].querySelector('.notify-detail').hidden;
            }""") and calls == [1] and after_notify == [],
            f"calls={calls} notify_after={after_notify}")

    # 初始 retry=2.0s：等待自动定时刷新（n=2，列表乱序 + 内容更新）。
    await c.page.wait_for_function(
        "() => githubNotify.items.length === 3"
        " && githubNotify.items[0].title === '通知 C 初始标题'"
        " && githubNotify.items[2].title === '通知 A 更新标题'",
        timeout=6000)
    reordered = await c.ev("""() => [...document.querySelectorAll('#githubNotifyList .notify-item')].map(item => {
      const toggle = item.querySelector('.notify-detail-toggle');
      const detail = item.querySelector('.notify-detail');
      return {thread: item.getAttribute('data-notify-thread'),
              title: item.querySelector('.notify-title').textContent,
              expanded: toggle.getAttribute('aria-expanded'),
              label: toggle.getAttribute('aria-label'),
              toggleText: toggle.textContent,
              hidden: detail.hidden,
              children: detail.childElementCount,
              text: detail.textContent};
    })""")
    c.check("自动刷新乱序：展开状态按真实线程 ID 跟随、标题/详情内容更新",
            [r["thread"] for r in reordered] == ["thread-555", "thread-888", "thread-9001"]
            and reordered[0]["expanded"] == "false" and reordered[0]["hidden"]
            and reordered[0]["children"] == 0
            and reordered[0]["label"] == "展开通知详情：通知 C 初始标题"
            and reordered[0]["toggleText"] == "详情"
            and reordered[1]["expanded"] == "true" and not reordered[1]["hidden"]
            and reordered[1]["label"] == "收起通知详情：通知 B 更新标题"
            and reordered[1]["toggleText"] == "收起"
            and "B-第二版原始字段" in reordered[1]["text"]
            and "2026-02-03T03:04:05Z" in reordered[1]["text"]
            and "comments/2002" in reordered[1]["text"]
            and "B-第一版原始字段" not in reordered[1]["text"]
            and reordered[2]["expanded"] == "true" and not reordered[2]["hidden"]
            and reordered[2]["label"] == "收起通知详情：通知 A 更新标题"
            and reordered[2]["toggleText"] == "收起"
            and "A-第二版原始字段" in reordered[2]["text"]
            and "2026-01-03T03:04:05Z" in reordered[2]["text"]
            and "comments/1002" in reordered[2]["text"]
            and "A-第一版原始字段" not in reordered[2]["text"]
            and calls == [1, 2] and len(after_notify) == 1,
            str(reordered))

    await c.page.locator("#githubNotifyList .notify-item").nth(2).locator(".notify-detail-toggle").click()
    c.check("重绘后收起 A：aria-label/文本切回展开，已渲染内容保留",
            await c.ev("""() => {
              const row = document.querySelectorAll('#githubNotifyList .notify-item')[2];
              const toggle = row.querySelector('.notify-detail-toggle');
              const detail = row.querySelector('.notify-detail');
              return toggle.getAttribute('aria-expanded') === 'false'
                && toggle.getAttribute('aria-label') === '展开通知详情：通知 A 更新标题'
                && toggle.textContent === '详情'
                && detail.hidden && detail.childElementCount > 0
                && detail.textContent.includes('A-第二版原始字段');
            }"""), "")
    await c.page.locator("#githubNotifyList .notify-item").nth(2).locator(".notify-detail-toggle").click()
    c.check("重绘后重新展开 A：aria-label/文本切回收起且不再请求",
            await c.ev("""() => {
              const row = document.querySelectorAll('#githubNotifyList .notify-item')[2];
              const toggle = row.querySelector('.notify-detail-toggle');
              const detail = row.querySelector('.notify-detail');
              return toggle.getAttribute('aria-expanded') === 'true'
                && toggle.getAttribute('aria-label') === '收起通知详情：通知 A 更新标题'
                && toggle.textContent === '收起' && !detail.hidden
                && detail.textContent.includes('A-第二版原始字段');
            }""") and len(after_notify) == 1, "")

    # HTTP 500 失败重绘：保留上次列表与展开状态。
    await manual_refresh()
    failure = await c.ev("""() => [...document.querySelectorAll('#githubNotifyList .notify-item')].map(item => {
      const toggle = item.querySelector('.notify-detail-toggle');
      const detail = item.querySelector('.notify-detail');
      return {thread: item.getAttribute('data-notify-thread'),
              expanded: toggle.getAttribute('aria-expanded'),
              label: toggle.getAttribute('aria-label'),
              hidden: detail.hidden,
              text: detail.textContent};
    })""")
    c.check("HTTP 失败重绘保留 A/B 展开与更新内容并显示错误",
            calls == [1, 2, 3] and len(after_notify) == 2
            and await c.ev("githubNotify.error === 'HTTP 500' && githubNotify.retained === true")
            and await c.ev("els.githubNotifyError.textContent.includes('HTTP 500')")
            and await c.ev("els.githubNotifyError.textContent.includes('保留上次结果')")
            and [r["thread"] for r in failure] == ["thread-555", "thread-888", "thread-9001"]
            and failure[0]["expanded"] == "false" and failure[0]["hidden"]
            and failure[1]["expanded"] == "true" and not failure[1]["hidden"]
            and failure[1]["label"] == "收起通知详情：通知 B 更新标题"
            and "B-第二版原始字段" in failure[1]["text"]
            and failure[2]["expanded"] == "true" and not failure[2]["hidden"]
            and failure[2]["label"] == "收起通知详情：通知 A 更新标题"
            and "A-第二版原始字段" in failure[2]["text"],
            str(failure))

    # 合法错误响应（enabled:true + error + items）：移除 A/C，B 内容更新。
    await manual_refresh()
    after_remove = await c.ev("""() => [...document.querySelectorAll('#githubNotifyList .notify-item')].map(item => {
      const toggle = item.querySelector('.notify-detail-toggle');
      const detail = item.querySelector('.notify-detail');
      return {thread: item.getAttribute('data-notify-thread'),
              expanded: toggle.getAttribute('aria-expanded'),
              label: toggle.getAttribute('aria-label'),
              hidden: detail.hidden,
              text: detail.textContent};
    })""")
    c.check("错误响应重绘：仍在的 B 保持展开且内容更新，移除的 A/C 不残留",
            calls == [1, 2, 3, 4] and len(after_notify) == 3
            and await c.ev("githubNotify.error === '部分失败' && githubNotify.retained === false")
            and await c.ev("els.githubNotifyError.textContent.includes('部分失败')")
            and len(after_remove) == 1
            and after_remove[0]["thread"] == "thread-888"
            and after_remove[0]["expanded"] == "true" and not after_remove[0]["hidden"]
            and after_remove[0]["label"] == "收起通知详情：通知 B 更新标题 3"
            and "B-第三版原始字段" in after_remove[0]["text"]
            and "B-第二版原始字段" not in after_remove[0]["text"]
            and await c.ev("document.querySelectorAll('#githubNotifyList .notify-detail').length") == 1
            and "通知 A 更新标题" not in await c.ev("els.githubNotifyList.textContent")
            and "通知 C 初始标题" not in await c.ev("els.githubNotifyList.textContent")
            and "A-第二版" not in await c.ev("els.githubNotifyList.textContent")
            and "C-第一版" not in await c.ev("els.githubNotifyList.textContent"),
            str(after_remove))

    # 新线程复用同一 PR #42 与旧下标：不得恢复展开。
    await manual_refresh()
    replacement = await c.ev("""() => {
      const rows = [...document.querySelectorAll('#githubNotifyList .notify-item')];
      const item = rows[0];
      const toggle = item.querySelector('.notify-detail-toggle');
      const detail = item.querySelector('.notify-detail');
      return {rows: rows.length, thread: item.getAttribute('data-notify-thread'),
              ref: item.querySelector('.notify-ref').textContent,
              title: item.querySelector('.notify-title').textContent,
              expanded: toggle.getAttribute('aria-expanded'),
              label: toggle.getAttribute('aria-label'),
              toggleText: toggle.textContent,
              hidden: detail.hidden, children: detail.childElementCount};
    }""")
    c.check("移除后同编号 PR #42 的新线程不按下标/编号恢复展开",
            calls == [1, 2, 3, 4, 5] and len(after_notify) == 4
            and replacement["rows"] == 1
            and replacement["thread"] == "thread-9999"
            and replacement["ref"] == "PR #42"
            and replacement["title"] == "替换线程通知 X"
            and replacement["expanded"] == "false"
            and replacement["label"] == "展开通知详情：替换线程通知 X"
            and replacement["toggleText"] == "详情"
            and replacement["hidden"] and replacement["children"] == 0,
            str(replacement))

    # 曾被展开的旧线程重新出现：不应从任何全局表恢复。
    await manual_refresh()
    reappear = await c.ev("""() => [...document.querySelectorAll('#githubNotifyList .notify-item')].map(item => {
      const toggle = item.querySelector('.notify-detail-toggle');
      const detail = item.querySelector('.notify-detail');
      return {thread: item.getAttribute('data-notify-thread'),
              title: item.querySelector('.notify-title').textContent,
              expanded: toggle.getAttribute('aria-expanded'),
              label: toggle.getAttribute('aria-label'),
              hidden: detail.hidden, children: detail.childElementCount};
    })""")
    c.check("被移除线程重新出现仍为折叠（无全局展开表，不残留）",
            calls == [1, 2, 3, 4, 5, 6] and len(after_notify) == 5
            and [r["thread"] for r in reappear] == ["thread-9001", "thread-9999"]
            and reappear[0]["title"] == "A 回归通知"
            and all(r["expanded"] == "false" and r["hidden"] and r["children"] == 0
                    and r["label"].startswith("展开通知详情：") for r in reappear),
            str(reappear))
    c.check("全程刷新/重绘/点击无额外请求（仅初次 + 自动/显式刷新各一次）",
            calls == [1, 2, 3, 4, 5, 6] and len(after_notify) == 5
            and all(u.split("?", 1)[0].endswith("/api/github/notifications")
                    for u in after_notify),
            f"calls={calls} notify_after={after_notify}")



async def run_github_notifications_delivery_and_mark_read(c):
    """红点只计无人接手未读；全部未读可见含完整详情与投递状态；只有点击
    「全部已读」才一次 PUT（无 body、既有鉴权、同服务全部通知）；受理中保留
    未确认项/等待确认/不自动重发；成功据实更新；错误保留列表与红点。"""
    c.sessions = [S("root-a", None, "根会话A")]
    posts = []
    puts = []
    state = {"n": 0, "p": 0}
    raw_d = {"id": "d1", "note": "已投递原始字段 D",
             "subject": {"title": "已投递 D"}}
    u1 = N("u1", reason="mention", title="无人接手 U1")
    u2 = N("u2", reason="comment", title="无人接手 U2",
           delivered=False, delivery_pending=False)
    d1 = N("d1", reason="comment", title="已投递 D",
           delivered=True, raw=raw_d)
    p1 = N("p1", reason="author", title="待匹配 P",
           delivery_pending=True)
    both = N("both", reason="comment", title="已投递且待匹配 B",
             delivered=True, delivery_pending=True)

    async def manual_refresh():
        await c.page.evaluate("async () => { await githubNotifyLoad(); }")
        await c.page.wait_for_function("() => !githubNotify.loading")

    async def on_notify(route, url, method):
        if method == "PUT":
            state["p"] += 1
            p = state["p"]
            puts.append({
                "url": url, "method": method,
                "body": route.request.post_data,
                "auth": route.request.headers.get("authorization"),
                "content_type": route.request.headers.get("content-type"),
            })
            if p == 1:
                await asyncio.sleep(0.4)
                body = payload([], retry=3600.0, has_more=False, read_pending=False)
                await route.fulfill(status=200, content_type="application/json",
                                    body=json.dumps(body, ensure_ascii=False))
            elif p == 2:
                body = payload([], retry=3600.0, has_more=False, read_pending=True)
                await route.fulfill(status=200, content_type="application/json",
                                    body=json.dumps(body, ensure_ascii=False))
            elif p == 3:
                await route.fulfill(status=500, content_type="application/json", body="{}")
            elif p == 4:
                body = payload([], retry=3600.0, has_more=False,
                               error="GitHub 拒绝", read_pending=False)
                await route.fulfill(status=200, content_type="application/json",
                                    body=json.dumps(body, ensure_ascii=False))
            else:
                body = payload([d1], retry=3600.0, has_more=True,
                               read_pending=False)
                await route.fulfill(status=200, content_type="application/json",
                                    body=json.dumps(body, ensure_ascii=False))
            return
        state["n"] += 1
        n = state["n"]
        posts.append({"url": url, "method": method,
                      "body": route.request.post_data,
                      "auth": route.request.headers.get("authorization")})
        if n == 1:
            body = payload([u1, u2, d1, p1, both], retry=3600.0, has_more=True)
        elif n == 2:
            body = payload([d1, p1], retry=3600.0, has_more=False)
        elif n == 3:
            body = payload([], retry=3600.0, has_more=False, read_pending=False)
        elif n == 4:
            body = payload([u1, d1], retry=3600.0, has_more=False)
        else:
            body = payload([], retry=3600.0)
        await route.fulfill(status=200, content_type="application/json",
                            body=json.dumps(body, ensure_ascii=False))

    c.extra_handlers.append((notify_pred, on_notify))
    await start_once(c)
    await c.page.wait_for_function(
        "() => githubNotify.enabled === true && githubNotify.items.length === 5")
    await c.page.click("#githubNotifyBtn")
    await c.page.wait_for_selector("#githubNotifyPopover:not([hidden])")
    init = await c.ev("""() => {
      const rows = [...document.querySelectorAll('#githubNotifyList .notify-item')];
      return {
        badge: els.githubNotifyCount.textContent,
        badgeHidden: els.githubNotifyCount.hidden,
        badgeAria: els.githubNotifyBtn.getAttribute('aria-label'),
        rows: rows.length,
        titles: rows.map(r => r.querySelector('.notify-title').textContent),
        delivery: rows.map(r => {
          const d = r.querySelector('.notify-delivery');
          return d ? {text: d.textContent.trim(), state: d.dataset.delivery,
                      title: d.title} : null;
        }),
        red: githubNotifyRedCount(),
        popText: els.githubNotifyPopover.textContent,
        scope: document.getElementById('githubNotifyReadScope').textContent,
        markText: els.githubNotifyMarkRead.textContent.trim(),
        markDisabled: els.githubNotifyMarkRead.disabled,
        markTitle: els.githubNotifyMarkRead.title,
        moreHidden: els.githubNotifyMore.hidden,
      };
    }""")
    c.check("红点只计 !delivered && !delivery_pending（2+），全部未读仍在列表且可查看",
            init["moreHidden"] is False
            and "还有更多通知" in init["popText"]
            and "全部可见" not in init["popText"]
            and init["badge"] == "2+" and not init["badgeHidden"]
            and "2+" in init["badgeAria"]
            and init["rows"] == 5 and init["red"] == 2
            and sorted(init["titles"]) == sorted(
                ["无人接手 U1", "无人接手 U2", "已投递 D", "待匹配 P", "已投递且待匹配 B"]),
            str(init))
    c.check("每条标识已投递/待匹配/无人接手，红点含义与全部已读范围可见",
            [d["state"] for d in init["delivery"]] ==
                ["unclaimed", "unclaimed", "delivered", "pending", "delivered"]
            and [d["text"] for d in init["delivery"]] ==
                ["无人接手", "无人接手", "已投递", "待匹配", "已投递"]
            and all(d["title"] for d in init["delivery"])
            and "红点只计" in init["popText"]
            and "未投递给任何 Agent" in init["popText"]
            and "初次匹配" in init["popText"]
            and "服务启动后检测到的未读" in init["popText"]
            and "红点只计无人接手" in init["popText"]
            and "整个 GitHub 账号" in init["scope"]
            and "包括未展示的历史" in init["scope"]
            and init["markText"] == "全部已读"
            and not init["markDisabled"]
            and "整个 GitHub 账号" in init["markTitle"]
            and "包括未展示的历史" in init["markTitle"], str(init["delivery"]))
    await c.page.locator(
        "#githubNotifyList .notify-item[data-notify-thread='d1'] "
        ".notify-detail-toggle").click()
    d_detail = await c.ev("""() => {
      const row = document.querySelector(
        "#githubNotifyList .notify-item[data-notify-thread='d1']");
      const d = row.querySelector('.notify-detail');
      return {visible: !d.hidden, text: d.textContent,
              delivery: row.querySelector('.notify-delivery').textContent.trim(),
              hasDeliveryFact: [...d.querySelectorAll('.notify-fact-label')]
                .some(e => e.textContent === '投递状态')};
    }""")
    c.check("已投递条目仍可展开完整详情（不因不计红点而隐藏）",
            d_detail["visible"] and "已投递原始字段 D" in d_detail["text"]
            and "2026-01-02T03:04:05Z" in d_detail["text"]
            and d_detail["delivery"] == "已投递" and d_detail["hasDeliveryFact"],
            str(d_detail))
    c.check("展开详情不产生任何网络请求",
            len(posts) == 1 and len(puts) == 0, f"posts={len(posts)} puts={len(puts)}")

    before = await c.ev(
        "({nextAt: githubNotify.nextAt, timer: githubNotify.timer !== null})")
    await c.page.locator("#githubNotifyMarkRead").click()
    await c.page.wait_for_function("() => githubNotify.readLoading === true")
    loading = await c.ev("""() => ({
      disabled: els.githubNotifyMarkRead.disabled,
      busy: els.githubNotifyMarkRead.getAttribute('aria-busy'),
      status: els.githubNotifyReadStatus.textContent,
      statusHidden: els.githubNotifyReadStatus.hidden,
      rows: document.querySelectorAll('#githubNotifyList .notify-item').length,
      badge: els.githubNotifyCount.textContent,
    })""")
    await c.page.evaluate(
        "() => { els.githubNotifyMarkRead.click(); void githubNotifyMarkAllRead(); }")
    await c.page.wait_for_function(
        "() => !githubNotify.readLoading && githubNotify.readPending === false"
        " && githubNotify.items.length === 0")
    after = await c.ev("""() => ({
      rows: document.querySelectorAll('#githubNotifyList .notify-item').length,
      empty: els.githubNotifyList.textContent.trim(),
      badgeHidden: els.githubNotifyCount.hidden,
      badgeText: els.githubNotifyCount.textContent,
      markDisabled: els.githubNotifyMarkRead.disabled,
      statusHidden: els.githubNotifyReadStatus.hidden,
      statusText: els.githubNotifyReadStatus.textContent,
      errorHidden: els.githubNotifyError.hidden,
      readPending: githubNotify.readPending,
      readError: githubNotify.readError,
      nextAt: githubNotify.nextAt,
      timer: githubNotify.timer !== null,
    })""")
    c.check("真实点击只发一次 PUT：无 body、既有鉴权/URL，双击不重复，期间禁用/提示",
            len(puts) == 1 and len(posts) == 1
            and puts[0]["method"] == "PUT"
            and puts[0]["url"].split("?", 1)[0].endswith("/api/github/notifications")
            and puts[0]["auth"] == "Bearer test-token-123"
            and puts[0]["body"] in (None, "")
            and puts[0]["content_type"] in (None, "")
            and loading["disabled"] and loading["busy"] == "true"
            and "正在提交全部已读" in loading["status"]
            and not loading["statusHidden"]
            and loading["rows"] == 5 and loading["badge"] == "2+",
            f"puts={puts} loading={loading}")
    c.check("PUT 成功 read_pending:false 据实更新为空列表/隐藏红点，按钮可再次手动操作，无自动重发且轮询保留",
            len(puts) == 1 and len(posts) == 1
            and after["rows"] == 0 and after["empty"] == "暂无未读通知"
            and after["badgeHidden"] and after["badgeText"] == ""
            and not after["markDisabled"] and after["statusHidden"]
            and after["errorHidden"] and not after["readPending"]
            and after["readError"] is None
            and after["timer"] and before["timer"]
            and after["nextAt"] == before["nextAt"], str(after))

    await manual_refresh()
    await c.page.wait_for_function(
        "() => githubNotify.items.length === 2 && !githubNotify.loading")
    zero_red = await c.ev("""() => ({
      rows: document.querySelectorAll('#githubNotifyList .notify-item').length,
      titles: [...document.querySelectorAll('#githubNotifyList .notify-title')]
        .map(e => e.textContent),
      delivery: [...document.querySelectorAll('#githubNotifyList .notify-delivery')]
        .map(e => e.textContent.trim()),
      badgeHidden: els.githubNotifyCount.hidden,
      badgeText: els.githubNotifyCount.textContent,
      red: githubNotifyRedCount(),
      markDisabled: els.githubNotifyMarkRead.disabled,
      aria: els.githubNotifyBtn.getAttribute('aria-label'),
    })""")
    c.check("全为已投递/待匹配时红点隐藏但全部未读仍可见，且「全部已读」仍可用",
            len(posts) == 2 and len(puts) == 1 and zero_red["rows"] == 2
            and sorted(zero_red["titles"]) == sorted(["已投递 D", "待匹配 P"])
            and zero_red["delivery"] == ["已投递", "待匹配"]
            and zero_red["badgeHidden"] and zero_red["badgeText"] == ""
            and zero_red["red"] == 0 and not zero_red["markDisabled"]
            and "没有无人接手的未读线程" in zero_red["aria"], str(zero_red))

    await c.page.locator("#githubNotifyMarkRead").click()
    await c.page.wait_for_function(
        "() => githubNotify.readPending === true && !githubNotify.readLoading")
    pending = await c.ev("""() => ({
      rows: document.querySelectorAll('#githubNotifyList .notify-item').length,
      titles: [...document.querySelectorAll('#githubNotifyList .notify-title')]
        .map(e => e.textContent),
      badgeHidden: els.githubNotifyCount.hidden,
      status: els.githubNotifyReadStatus.textContent,
      statusHidden: els.githubNotifyReadStatus.hidden,
      markDisabled: els.githubNotifyMarkRead.disabled,
      timer: githubNotify.timer !== null,
      readPending: githubNotify.readPending,
    })""")
    await c.page.wait_for_timeout(150)
    c.check("受理中 read_pending:true 保留未确认项、显示准确等待提示且按钮不再永久禁用，不自动重发",
            len(puts) == 2 and len(posts) == 2
            and pending["rows"] == 2
            and sorted(pending["titles"]) == sorted(["已投递 D", "待匹配 P"])
            and pending["badgeHidden"] and pending["statusHidden"] is False
            and "等待 GitHub 确认" in pending["status"]
            and "已受理" in pending["status"]
            and "保留未确认" in pending["status"]
            and "不会自动重发" in pending["status"]
            and "已确认" not in pending["status"]
            and not pending["markDisabled"] and pending["readPending"]
            and pending["timer"], str(pending))

    await manual_refresh()
    await c.page.wait_for_function(
        "() => githubNotify.items.length === 0 && githubNotify.readPending === false"
        " && !githubNotify.loading")
    confirmed = await c.ev("""() => ({
      rows: document.querySelectorAll('#githubNotifyList .notify-item').length,
      empty: els.githubNotifyList.textContent.trim(),
      badgeHidden: els.githubNotifyCount.hidden,
      statusHidden: els.githubNotifyReadStatus.hidden,
      markDisabled: els.githubNotifyMarkRead.disabled,
    })""")
    c.check("等待确认后由共享刷新据实确认并清空/隐藏红点，仍不自动发 PUT 且按钮可用",
            len(puts) == 2 and len(posts) == 3
            and confirmed["rows"] == 0 and confirmed["empty"] == "暂无未读通知"
            and confirmed["badgeHidden"] and confirmed["statusHidden"]
            and not confirmed["markDisabled"], str(confirmed))

    await manual_refresh()
    await c.page.wait_for_function(
        "() => githubNotify.items.length === 2 && !githubNotify.loading")
    await c.page.locator("#githubNotifyMarkRead").click()
    await c.page.wait_for_function(
        "() => !githubNotify.readLoading && githubNotify.readError !== null")
    failed = await c.ev("""() => ({
      rows: document.querySelectorAll('#githubNotifyList .notify-item').length,
      titles: [...document.querySelectorAll('#githubNotifyList .notify-title')]
        .map(e => e.textContent),
      badgeHidden: els.githubNotifyCount.hidden,
      badgeText: els.githubNotifyCount.textContent,
      markDisabled: els.githubNotifyMarkRead.disabled,
      status: els.githubNotifyReadStatus.textContent,
      statusHidden: els.githubNotifyReadStatus.hidden,
      errorClass: els.githubNotifyReadStatus.classList.contains('error'),
      errorHidden: els.githubNotifyError.hidden,
      timer: githubNotify.timer !== null,
    })""")
    await c.page.wait_for_timeout(150)
    c.check("PUT HTTP 失败保留列表与红点、显示错误提示且不自动重试",
            len(puts) == 3 and len(posts) == 4
            and failed["rows"] == 2
            and sorted(failed["titles"]) == sorted(["无人接手 U1", "已投递 D"])
            and not failed["badgeHidden"] and failed["badgeText"] == "1"
            and not failed["markDisabled"]
            and not failed["statusHidden"] and failed["errorClass"]
            and "全部已读失败" in failed["status"]
            and "HTTP 500" in failed["status"]
            and "保留未读列表与红点" in failed["status"]
            and "不会自动重试" in failed["status"]
            and failed["errorHidden"] and failed["timer"], str(failed))

    await c.page.locator("#githubNotifyMarkRead").click()
    await c.page.wait_for_function(
        "() => !githubNotify.readLoading && githubNotify.readError === 'GitHub 拒绝'")
    payload_failed = await c.ev("""() => ({
      rows: document.querySelectorAll('#githubNotifyList .notify-item').length,
      badgeText: els.githubNotifyCount.textContent,
      status: els.githubNotifyReadStatus.textContent,
      statusHidden: els.githubNotifyReadStatus.hidden,
      markDisabled: els.githubNotifyMarkRead.disabled,
    })""")
    await c.page.wait_for_timeout(150)
    c.check("同一响应结构带 error 的 PUT 也保留列表/红点并报错，仍不自动重发",
            len(puts) == 4 and len(posts) == 4
            and payload_failed["rows"] == 2
            and payload_failed["badgeText"] == "1"
            and not payload_failed["statusHidden"]
            and "GitHub 拒绝" in payload_failed["status"]
            and not payload_failed["markDisabled"], str(payload_failed))

    await c.page.locator("#githubNotifyMarkRead").click()
    await c.page.wait_for_function(
        "() => !githubNotify.readLoading && githubNotify.readError === null"
        " && githubNotify.items.length === 1")
    applied = await c.ev("""() => ({
      rows: document.querySelectorAll('#githubNotifyList .notify-item').length,
      titles: [...document.querySelectorAll('#githubNotifyList .notify-title')]
        .map(e => e.textContent),
      badgeHidden: els.githubNotifyCount.hidden,
      moreHidden: els.githubNotifyMore.hidden,
      statusHidden: els.githubNotifyReadStatus.hidden,
      markDisabled: els.githubNotifyMarkRead.disabled,
    })""")
    c.check("成功响应按服务端实际 items 据实更新（非一律清空）并清空错误/红点",
            len(puts) == 5 and len(posts) == 4
            and applied["rows"] == 1 and applied["titles"] == ["已投递 D"]
            and applied["badgeHidden"] and not applied["moreHidden"]
            and applied["statusHidden"] and not applied["markDisabled"],
            str(applied))



async def run_github_notifications_mark_read_races(c):
    """慢 POST 不覆盖 PUT（成功/受理中），token/workspace 切换使在途 PUT 失效，
    全程只有用户点击才发 PUT，共享轮询保持可用。"""
    c.sessions = [S("root-a", None, "根会话A")]
    posts = []
    puts = []
    state = {"n": 0, "p": 0}
    a = N("a", reason="mention", title="无人接手 A")
    b = N("b", reason="comment", title="已投递 B", delivered=True)
    fresh = N("fresh", reason="mention", title="刷新后的 F")
    tok_item = N("tok", reason="mention", title="Token 切换前通知")
    b_item = N("bws", reason="comment", title="Token B 通知")
    c_item = N("cws", reason="comment", title="Workspace C 通知")
    slow_post_entered = asyncio.Event()
    slow_post_release = asyncio.Event()
    slow_post2_entered = asyncio.Event()
    slow_post2_release = asyncio.Event()
    slow_put_entered = asyncio.Event()
    slow_put_release = asyncio.Event()
    slow_put2_entered = asyncio.Event()
    slow_put2_release = asyncio.Event()

    async def manual_refresh():
        await c.page.evaluate("async () => { await githubNotifyLoad(); }")
        await c.page.wait_for_function("() => !githubNotify.loading")

    async def on_notify(route, url, method):
        auth = route.request.headers.get("authorization")
        if method == "PUT":
            state["p"] += 1
            p = state["p"]
            puts.append({"auth": auth, "method": method,
                         "body": route.request.post_data, "url": url})
            try:
                if p == 1:
                    body = payload([], retry=3600.0, has_more=False,
                                   read_pending=False)
                elif p == 2:
                    body = payload([], retry=3600.0, has_more=False,
                                   read_pending=True)
                elif p == 3:
                    slow_put_entered.set()
                    await slow_put_release.wait()
                    body = payload([], retry=3600.0, has_more=False,
                                   read_pending=False)
                else:
                    slow_put2_entered.set()
                    await slow_put2_release.wait()
                    body = payload([], retry=3600.0, has_more=False,
                                   read_pending=False)
                await route.fulfill(status=200, content_type="application/json",
                                    body=json.dumps(body, ensure_ascii=False))
            except Exception:
                pass
            return
        state["n"] += 1
        n = state["n"]
        posts.append({"auth": auth, "method": method, "n": n})
        if auth == "Bearer token-b":
            body = payload([b_item], retry=3600.0, has_more=False)
        elif auth == "Bearer token-c":
            body = payload([c_item], retry=3600.0, has_more=False)
        elif n == 1:
            body = payload([a, b], retry=3600.0, has_more=False)
        elif n == 2:
            slow_post_entered.set()
            await slow_post_release.wait()
            body = payload([a, b], retry=3600.0, has_more=False)
        elif n == 3:
            body = payload([fresh], retry=3600.0, has_more=False)
        elif n == 4:
            slow_post2_entered.set()
            await slow_post2_release.wait()
            body = payload([a, b], retry=3600.0, has_more=False)
        elif n == 5:
            body = payload([], retry=3600.0, has_more=False, read_pending=False)
        else:
            body = payload([tok_item], retry=3600.0, has_more=False)
        await route.fulfill(status=200, content_type="application/json",
                            body=json.dumps(body, ensure_ascii=False))

    c.extra_handlers.append((notify_pred, on_notify))
    await start_once(c)
    await c.page.wait_for_function(
        "() => githubNotify.enabled === true && githubNotify.items.length === 2")
    await c.page.click("#githubNotifyBtn")
    await c.page.wait_for_selector("#githubNotifyPopover:not([hidden])")
    initial_red = await c.ev("githubNotifyRedCount()")
    initial_timer = await c.ev("githubNotify.timer !== null && githubNotify.nextAt > 0")
    c.check("初始红点只计无人接手（1），尚未发生任何 PUT",
            len(posts) == 1 and len(puts) == 0 and initial_red == 1
            and initial_timer, f"posts={posts} puts={puts}")

    await c.page.evaluate("() => { void githubNotifyLoad(); }")
    await asyncio.wait_for(slow_post_entered.wait(), timeout=2)
    c.check("慢 POST 已在途（loading）时尚未有写入",
            await c.ev("githubNotify.loading === true") and len(puts) == 0, "")
    await c.page.locator("#githubNotifyMarkRead").click()
    await c.page.wait_for_function(
        "() => !githubNotify.readLoading && githubNotify.items.length === 0")
    c.check("用户点击 PUT 成功先完成，忽略在途慢 POST 之前的状态",
            len(puts) == 1 and len(posts) == 2
            and await c.ev("els.githubNotifyCount.hidden === true"), f"puts={puts}")
    slow_post_release.set()
    await c.page.wait_for_timeout(120)
    after_slow = await c.ev("""() => ({
      items: githubNotify.items.length,
      rows: document.querySelectorAll('#githubNotifyList .notify-item').length,
      badgeHidden: els.githubNotifyCount.hidden,
      loading: githubNotify.loading,
      timer: githubNotify.timer !== null,
    })""")
    c.check("慢 POST 随后返回旧列表也不覆盖 PUT 成功结果，轮询/loading 恢复",
            len(puts) == 1 and len(posts) == 2
            and after_slow["items"] == 0 and after_slow["rows"] == 0
            and after_slow["badgeHidden"] and not after_slow["loading"]
            and after_slow["timer"], str(after_slow))

    await manual_refresh()
    await c.page.wait_for_function(
        "() => githubNotify.items.length === 1 && !githubNotify.loading")
    c.check("PUT 后共享 POST 刷新继续可用（无新增 PUT）",
            len(posts) == 3 and len(puts) == 1
            and await c.ev("githubNotify.items[0].title === '刷新后的 F'"), "")

    await c.page.evaluate("() => { void githubNotifyLoad(); }")
    await asyncio.wait_for(slow_post2_entered.wait(), timeout=2)
    await c.page.locator("#githubNotifyMarkRead").click()
    await c.page.wait_for_function(
        "() => githubNotify.readPending === true && !githubNotify.readLoading")
    slow_post2_release.set()
    await c.page.wait_for_timeout(120)
    pending_race = await c.ev("""() => ({
      items: githubNotify.items.map(i => i.title),
      rows: document.querySelectorAll('#githubNotifyList .notify-item').length,
      badgeText: els.githubNotifyCount.textContent,
      badgeHidden: els.githubNotifyCount.hidden,
      readPending: githubNotify.readPending,
      status: els.githubNotifyReadStatus.textContent,
      statusHidden: els.githubNotifyReadStatus.hidden,
      loading: githubNotify.loading,
    })""")
    c.check("慢 POST 不覆盖 read_pending:true 的保留项/等待确认状态",
            len(puts) == 2 and len(posts) == 4
            and pending_race["items"] == ["刷新后的 F"]
            and pending_race["rows"] == 1
            and pending_race["badgeText"] == "1"
            and not pending_race["badgeHidden"]
            and pending_race["readPending"]
            and "等待 GitHub 确认" in pending_race["status"]
            and not pending_race["statusHidden"]
            and not pending_race["loading"], str(pending_race))

    await manual_refresh()
    await c.page.wait_for_function(
        "() => githubNotify.readPending === false && githubNotify.items.length === 0")
    await manual_refresh()
    await c.page.wait_for_function(
        "() => githubNotify.items.length === 1 && !githubNotify.loading")
    c.check("等待确认后的共享刷新与 token 切换前通知就绪",
            len(puts) == 2 and len(posts) == 6
            and await c.ev("githubNotify.items[0].title === 'Token 切换前通知'"), "")

    # token 切换：旧 token 的慢 PUT 响应绝不能更新/清除新 token 的列表。
    await c.page.locator("#githubNotifyMarkRead").click()
    await asyncio.wait_for(slow_put_entered.wait(), timeout=2)
    c.check("慢 PUT 在途时按钮禁用并显示提交中",
            await c.ev("githubNotify.readLoading === true"
                       " && els.githubNotifyMarkRead.disabled"
                       " && !els.githubNotifyReadStatus.hidden"),
            "")
    await c.page.click("#tokenToggle")
    await c.page.fill("#tokenInput", "token-b")
    await c.page.wait_for_function(
        "() => githubNotify.enabled === true && githubNotify.items[0]"
        " && githubNotify.items[0].title === 'Token B 通知' && !githubNotify.loading")
    slow_put_release.set()
    await c.page.wait_for_timeout(150)
    token_race = await c.ev("""() => ({
      items: githubNotify.items.map(i => i.title),
      rows: document.querySelectorAll('#githubNotifyList .notify-item').length,
      badgeText: els.githubNotifyCount.textContent,
      readPending: githubNotify.readPending,
      readError: githubNotify.readError,
      readLoading: githubNotify.readLoading,
      statusHidden: els.githubNotifyReadStatus.hidden,
    })""")
    c.check("token 切换使在途旧 PUT 失效：新 token 列表/红点不被清空",
            len(puts) == 3 and len(posts) == 7
            and puts[2]["auth"] == "Bearer test-token-123"
            and token_race["items"] == ["Token B 通知"]
            and token_race["rows"] == 1 and token_race["badgeText"] == "1"
            and not token_race["readPending"]
            and token_race["readError"] is None
            and not token_race["readLoading"]
            and token_race["statusHidden"], str(token_race))

    # workspace 切换：同样使在途 PUT 失效，绝不清空新 workspace 的通知。
    await c.page.click("#githubNotifyBtn")
    await c.page.wait_for_selector("#githubNotifyPopover:not([hidden])")
    await c.page.locator("#githubNotifyMarkRead").click()
    await asyncio.wait_for(slow_put2_entered.wait(), timeout=2)
    await c.ev("if (typeof usageDashboardState === 'undefined') globalThis.usageDashboardState = {open: false};")
    await c.page.evaluate("""async () => {
      state.workspaces.push({id: 'ws-c', name: 'C', url: '', token: 'token-c'});
      await switchWorkspace('ws-c');
    }""")
    await c.page.wait_for_function(
        "() => githubNotify.enabled === true && githubNotify.items[0]"
        " && githubNotify.items[0].title === 'Workspace C 通知' && !githubNotify.loading")
    slow_put2_release.set()
    await c.page.wait_for_timeout(150)
    workspace_race = await c.ev("""() => ({
      items: githubNotify.items.map(i => i.title),
      badgeText: els.githubNotifyCount.textContent,
      badgeHidden: els.githubNotifyCount.hidden,
      readPending: githubNotify.readPending,
      readError: githubNotify.readError,
      readLoading: githubNotify.readLoading,
      popoverOpen: githubNotify.popoverOpen,
    })""")
    c.check("workspace 切换使在途旧 PUT 失效：新 workspace 通知/红点保留",
            len(puts) == 4 and len(posts) == 8
            and puts[3]["auth"] == "Bearer token-b"
            and workspace_race["items"] == ["Workspace C 通知"]
            and workspace_race["badgeText"] == "1"
            and not workspace_race["badgeHidden"]
            and not workspace_race["readPending"]
            and workspace_race["readError"] is None
            and not workspace_race["readLoading"]
            and not workspace_race["popoverOpen"], str(workspace_race))

    await c.page.wait_for_timeout(200)
    c.check("全程没有自动 PUT（仅四次真实点击各一次）且无自动重试",
            len(puts) == 4
            and all(p["method"] == "PUT" and p["body"] in (None, "") for p in puts),
            f"puts={puts}")



async def run_github_notifications_read_pending_manual_retry(c):
    """受理（200 JSON read_pending:true）只表受理不清列表、不自动重发，也不永久
    禁用；下一轮成功 POST 后用户可再次主动点击，即便仍未确认也显示准确提示；
    缺失 read_pending 的空列表不清等待，HTTP 202 查询不产生写入状态。"""
    c.sessions = [S("root-a", None, "根会话A")]
    posts = []
    puts = []
    state = {"n": 0, "p": 0}
    u1 = N("u1", reason="mention", title="无人接手 U1")
    d1 = N("d1", reason="comment", title="已投递 D", delivered=True)
    fresh = N("n4", reason="mention", title="202 查询刷新线程")

    async def manual_refresh():
        await c.page.evaluate("async () => { await githubNotifyLoad(); }")
        await c.page.wait_for_function("() => !githubNotify.loading")

    async def on_notify(route, url, method):
        if method == "PUT":
            state["p"] += 1
            puts.append({"method": method, "body": route.request.post_data,
                         "auth": route.request.headers.get("authorization"),
                         "url": url})
            # 后端实际 PUT 均返回 200 JSON read_pending（受理未确认）。
            body = payload([], retry=3600.0, has_more=False, read_pending=True)
            await route.fulfill(status=200, content_type="application/json",
                                body=json.dumps(body, ensure_ascii=False))
            return
        state["n"] += 1
        n = state["n"]
        posts.append({"n": n, "method": method})
        if n == 1:
            body = payload([u1, d1], retry=3600.0, has_more=False,
                           read_pending=False)
        elif n == 2:
            # 下一轮成功 POST：旧线程不再进入增量，且缺 read_pending 字段。
            body = payload([], retry=3600.0, has_more=False)
        elif n == 3:
            body = payload([], retry=3600.0, has_more=False, read_pending=False)
        else:
            # HTTP 202 的查询响应仍必须按普通 POST 解析刷新，绝不当成写入受理。
            body = payload([fresh], retry=3600.0, has_more=False,
                           read_pending=False)
            await route.fulfill(status=202, content_type="application/json",
                                body=json.dumps(body, ensure_ascii=False))
            return
        await route.fulfill(status=200, content_type="application/json",
                            body=json.dumps(body, ensure_ascii=False))

    c.extra_handlers.append((notify_pred, on_notify))
    await start_once(c)
    await c.page.wait_for_function(
        "() => githubNotify.enabled === true && githubNotify.items.length === 2")
    await c.page.click("#githubNotifyBtn")
    await c.page.wait_for_selector("#githubNotifyPopover:not([hidden])")
    c.check("初始两条未读（红点 1）且未发生 PUT",
            len(posts) == 1 and len(puts) == 0
            and await c.ev("githubNotifyRedCount() === 1")
            and not await c.ev("els.githubNotifyMarkRead.disabled"), "")

    await c.page.locator("#githubNotifyMarkRead").click()
    await c.page.wait_for_function(
        "() => githubNotify.readPending === true && !githubNotify.readLoading")
    first_pending = await c.ev("""() => ({
      items: githubNotify.items.map(i => i.title),
      rows: document.querySelectorAll('#githubNotifyList .notify-item').length,
      badgeText: els.githubNotifyCount.textContent,
      badgeHidden: els.githubNotifyCount.hidden,
      markDisabled: els.githubNotifyMarkRead.disabled,
      markTitle: els.githubNotifyMarkRead.title,
      status: els.githubNotifyReadStatus.textContent,
      statusHidden: els.githubNotifyReadStatus.hidden,
      readPending: githubNotify.readPending,
    })""")
    c.check("200 JSON read_pending:true 只表受理：不清列表/红点，显示准确等待提示且按钮不再永久禁用",
            len(puts) == 1 and len(posts) == 1
            and first_pending["items"] == ["无人接手 U1", "已投递 D"]
            and first_pending["rows"] == 2
            and first_pending["badgeText"] == "1"
            and not first_pending["badgeHidden"]
            and not first_pending["markDisabled"]
            and "可稍后再次手动提交" in first_pending["markTitle"]
            and "不会自动重发" in first_pending["markTitle"]
            and not first_pending["statusHidden"]
            and "已受理" in first_pending["status"]
            and "等待 GitHub 确认" in first_pending["status"]
            and "保留未确认" in first_pending["status"]
            and "不会自动重发" in first_pending["status"]
            and "已确认" not in first_pending["status"]
            and first_pending["readPending"], str(first_pending))

    await manual_refresh()
    await c.page.wait_for_function(
        "() => githubNotify.items.length === 0 && githubNotify.readPending === true"
        " && !githubNotify.loading")
    after_post = await c.ev("""() => ({
      rows: document.querySelectorAll('#githubNotifyList .notify-item').length,
      badgeHidden: els.githubNotifyCount.hidden,
      markDisabled: els.githubNotifyMarkRead.disabled,
      status: els.githubNotifyReadStatus.textContent,
      statusHidden: els.githubNotifyReadStatus.hidden,
      readPending: githubNotify.readPending,
    })""")
    c.check("受理后下一轮 POST 空列表缺 read_pending 不清等待，按钮仍可手动点击，无自动 PUT",
            len(puts) == 1 and len(posts) == 2
            and after_post["rows"] == 0 and after_post["badgeHidden"]
            and not after_post["markDisabled"]
            and after_post["readPending"] and not after_post["statusHidden"]
            and "等待 GitHub 确认" in after_post["status"]
            and "已确认" not in after_post["status"], str(after_post))

    await c.page.locator("#githubNotifyMarkRead").click()
    await c.page.wait_for_function(
        "() => !githubNotify.readLoading && githubNotify.readPending === true"
        " && els.githubNotifyMarkRead.getAttribute('aria-busy') === 'false'")
    second_pending = await c.ev("""() => ({
      rows: document.querySelectorAll('#githubNotifyList .notify-item').length,
      badgeText: els.githubNotifyCount.textContent,
      markDisabled: els.githubNotifyMarkRead.disabled,
      status: els.githubNotifyReadStatus.textContent,
      statusHidden: els.githubNotifyReadStatus.hidden,
      readPending: githubNotify.readPending,
      readError: githubNotify.readError,
    })""")
    c.check("仍未确认时用户主动再次点击发第二次 PUT（不伪报确认/不清列表），仍无自动重发",
            len(puts) == 2 and len(posts) == 2
            and puts[1]["method"] == "PUT"
            and puts[1]["body"] in (None, "")
            and puts[1]["auth"] == "Bearer test-token-123"
            and second_pending["rows"] == 0
            and second_pending["badgeText"] == ""
            and not second_pending["markDisabled"]
            and second_pending["readPending"]
            and second_pending["readError"] is None
            and not second_pending["statusHidden"]
            and "等待 GitHub 确认" in second_pending["status"]
            and "已受理" in second_pending["status"]
            and "已确认" not in second_pending["status"], str(second_pending))

    await manual_refresh()
    await c.page.wait_for_function(
        "() => githubNotify.readPending === false && !githubNotify.loading")
    confirmed = await c.ev("""() => ({
      statusHidden: els.githubNotifyReadStatus.hidden,
      readPending: githubNotify.readPending,
      markDisabled: els.githubNotifyMarkRead.disabled,
    })""")
    c.check("明确 read_pending:false 后才显示确认完成；之后无自动写入（仅两次用户点击）",
            len(puts) == 2 and len(posts) == 3
            and confirmed["statusHidden"] and not confirmed["readPending"]
            and not confirmed["markDisabled"], f"puts={puts} confirmed={confirmed}")

    await manual_refresh()
    await c.page.wait_for_function(
        "() => githubNotify.items.length === 1"
        " && githubNotify.items[0].title === '202 查询刷新线程'"
        " && !githubNotify.loading")
    after_202 = await c.ev("""() => ({
      rows: document.querySelectorAll('#githubNotifyList .notify-item').length,
      titles: [...document.querySelectorAll('#githubNotifyList .notify-title')]
        .map(e => e.textContent),
      readPending: githubNotify.readPending,
      readError: githubNotify.readError,
      statusHidden: els.githubNotifyReadStatus.hidden,
      statusText: els.githubNotifyReadStatus.textContent,
      errorHidden: els.githubNotifyError.hidden,
      markDisabled: els.githubNotifyMarkRead.disabled,
      busy: els.githubNotifyMarkRead.getAttribute('aria-busy'),
    })""")
    c.check("POST 查询 HTTP 202 仍按普通刷新解析（不改写 readPending/等待状态，不提前返回）",
            len(puts) == 2 and len(posts) == 4
            and after_202["rows"] == 1
            and after_202["titles"] == ["202 查询刷新线程"]
            and after_202["readPending"] is False
            and after_202["readError"] is None
            and after_202["statusHidden"]
            and "已受理" not in after_202["statusText"]
            and "等待 GitHub 确认" not in after_202["statusText"]
            and after_202["errorHidden"] and not after_202["markDisabled"]
            and after_202["busy"] == "false", str(after_202))


async def run_github_notifications_timer_resume_after_put(c):
    """真实定时器到期清 timer/nextAt 后发慢 POST；用户 PUT 先成功/受理并使慢
    POST 失效时，必须恢复排程且不重置既有节奏、不自动重发 PUT。"""
    c.sessions = [S("root-a", None, "根会话A")]
    posts = []
    puts = []
    state = {"n": 0, "p": 0}
    u1 = N("u1", reason="mention", title="无人接手 U1")
    u2 = N("u2", reason="comment", title="定时器恢复 U2")
    stale = N("old", reason="comment", title="慢 POST 旧快照")
    slow_entered = asyncio.Event()
    slow_release = asyncio.Event()
    slow_done = asyncio.Event()

    async def on_notify(route, url, method):
        if method == "PUT":
            state["p"] += 1
            p = state["p"]
            puts.append({"method": method, "body": route.request.post_data,
                         "auth": route.request.headers.get("authorization"),
                         "url": url})
            pending = p >= 2
            body = payload([] if pending else [u1], retry=5.0,
                           has_more=False, read_pending=pending)
            await route.fulfill(status=200, content_type="application/json",
                                body=json.dumps(body, ensure_ascii=False))
            return
        state["n"] += 1
        n = state["n"]
        posts.append(n)
        if n == 2:
            slow_entered.set()
            await slow_release.wait()
            body = payload([stale], retry=5.0, has_more=False,
                           read_pending=False)
            await route.fulfill(status=200, content_type="application/json",
                                body=json.dumps(body, ensure_ascii=False))
            slow_done.set()
            return
        body = payload([u1] if n == 1 else [u2], retry=5.0,
                       has_more=False, read_pending=False)
        await route.fulfill(status=200, content_type="application/json",
                            body=json.dumps(body, ensure_ascii=False))

    await c.page.clock.install()
    c.extra_handlers.append((notify_pred, on_notify))
    await start_once(c)
    await c.page.wait_for_function(
        "() => githubNotify.enabled === true && githubNotify.items.length === 1"
        " && githubNotify.timer !== null")
    await c.ev("stopPolling(); stopTaskPolling();")
    await c.page.click("#githubNotifyBtn")
    await c.page.wait_for_selector("#githubNotifyPopover:not([hidden])")
    initial = await c.ev(
        "({now: Date.now(), nextAt: githubNotify.nextAt,"
        " timer: githubNotify.timer !== null})")
    c.check("初始已排定下一次刷新且无写入",
            len(posts) == 1 and len(puts) == 0
            and initial["timer"] and initial["nextAt"] > initial["now"], str(initial))

    await c.page.locator("#githubNotifyMarkRead").click()
    await c.page.wait_for_function(
        "() => !githubNotify.readLoading && githubNotify.readPending === false"
        " && els.githubNotifyReadStatus.hidden === true")
    after_p1 = await c.ev(
        "({nextAt: githubNotify.nextAt, timer: githubNotify.timer !== null})")
    c.check("PUT 成功时已有定时器/nextAt 节奏不被重置",
            len(puts) == 1 and len(posts) == 1
            and after_p1["timer"] and after_p1["nextAt"] == initial["nextAt"],
            f"initial={initial} after={after_p1}")

    await c.ev("""() => {
      window.__notifyFetchDone = 0;
      const orig = window.fetch;
      window.fetch = (...args) => Promise.resolve(orig(...args)).then((res) => {
        if (String(args[0]).split('?')[0].endsWith('/api/github/notifications')) {
          window.__notifyFetchDone += 1;
        }
        return res;
      });
    }""")
    await c.page.clock.run_for(5000)
    await asyncio.wait_for(slow_entered.wait(), timeout=2)
    expired = await c.ev(
        "({timer: githubNotify.timer === null, nextAt: githubNotify.nextAt,"
        " loading: githubNotify.loading})")
    c.check("虚拟定时器到期清 timer/nextAt 并触发慢 POST",
            len(posts) == 2 and len(puts) == 1
            and expired["timer"] and expired["nextAt"] == 0
            and expired["loading"], str(expired))

    await c.page.locator("#githubNotifyMarkRead").click()
    await c.page.wait_for_function(
        "() => !githubNotify.readLoading && githubNotify.readPending === true"
        " && githubNotify.timer !== null")
    after_p2 = await c.ev("""() => ({
      now: Date.now(), nextAt: githubNotify.nextAt,
      timer: githubNotify.timer !== null,
      items: githubNotify.items.map(i => i.title),
      readPending: githubNotify.readPending,
    })""")
    c.check("PUT 受理使到期慢 POST 失效后恢复排程（新 timer/nextAt 在未来），未自动 PUT",
            len(puts) == 2 and len(posts) == 2
            and after_p2["readPending"] and after_p2["items"] == ["无人接手 U1"]
            and after_p2["timer"]
            and after_p2["now"] < after_p2["nextAt"] <= after_p2["now"] + 6000,
            str(after_p2))

    slow_release.set()
    await asyncio.wait_for(slow_done.wait(), timeout=2)
    await c.page.wait_for_function("() => window.__notifyFetchDone >= 2")
    after_slow = await c.ev("""() => ({
      timer: githubNotify.timer !== null,
      nextAt: githubNotify.nextAt,
      items: githubNotify.items.map(i => i.title),
      readPending: githubNotify.readPending,
    })""")
    c.check("慢 POST 旧响应返回后不覆盖 PUT/不清除恢复后的排程",
            len(posts) == 2 and len(puts) == 2
            and after_slow["timer"]
            and after_slow["nextAt"] == after_p2["nextAt"]
            and after_slow["items"] == ["无人接手 U1"]
            and after_slow["readPending"], str(after_slow))

    await c.page.clock.run_for(5000)
    await c.page.wait_for_function(
        "() => githubNotify.items.length === 1"
        " && githubNotify.items[0].title === '定时器恢复 U2'"
        " && !githubNotify.loading")
    after_next = await c.ev("""() => ({
      timer: githubNotify.timer !== null,
      readPending: githubNotify.readPending,
      items: githubNotify.items.map(i => i.title),
    })""")
    c.check("恢复排程后下一轮定时刷新正常到达并更新，全程无自动 PUT",
            len(posts) == 3 and len(puts) == 2
            and after_next["timer"] and not after_next["readPending"]
            and after_next["items"] == ["定时器恢复 U2"], str(after_next))


async def run_github_notifications_initial_failure_retry(c):
    """首次 POST 超时/网络/HTTP 错误不永久停查：至少 60s 后页面可见时重探；
    隐藏暂停、切换/鉴权失效安全；重探成功启用入口并恢复节奏。"""
    c.sessions = [S("root-a", None, "根会话A")]
    posts = []
    state = {"n": 0}
    item1 = N("u1", reason="mention", title="重探成功 U1")
    item2 = N("u2", reason="comment", title="网络重探成功 U2")
    item3 = N("u3", reason="comment", title="超时重探成功 U3")
    timeout_entered = asyncio.Event()
    timeout_release = asyncio.Event()

    async def on_notify(route, url, method):
        state["n"] += 1
        n = state["n"]
        posts.append(n)
        if n == 1:
            await route.fulfill(status=500, content_type="application/json", body="{}")
            return
        if n == 2:
            body = payload([item1], retry=3600.0, has_more=False, read_pending=False)
            await route.fulfill(status=200, content_type="application/json",
                                body=json.dumps(body, ensure_ascii=False))
            return
        if n == 3:
            await route.abort()
            return
        if n == 4:
            body = payload([item2], retry=3600.0, has_more=False, read_pending=False)
            await route.fulfill(status=200, content_type="application/json",
                                body=json.dumps(body, ensure_ascii=False))
            return
        if n == 5:
            timeout_entered.set()
            await timeout_release.wait()
            try:
                body = payload([item3], retry=3600.0, has_more=False, read_pending=False)
                await route.fulfill(status=200, content_type="application/json",
                                    body=json.dumps(body, ensure_ascii=False))
            except Exception:
                pass
            return
        body = payload([item3], retry=3600.0, has_more=False, read_pending=False)
        await route.fulfill(status=200, content_type="application/json",
                            body=json.dumps(body, ensure_ascii=False))

    await c.page.clock.install()
    c.extra_handlers.append((notify_pred, on_notify))
    await start_once(c)
    await c.page.wait_for_function(
        "() => githubNotify.initialRetry === true && !githubNotify.loading")
    await c.ev("stopPolling(); stopTaskPolling();")
    failed = await c.ev("""() => ({
      now: Date.now(), nextAt: githubNotify.nextAt,
      timer: githubNotify.timer !== null,
      enabled: githubNotify.enabled,
      btnHidden: els.githubNotifyBtn.hidden,
    })""")
    c.check("首次 HTTP 错误不永久停查：保持无入口但至少 60s 后重探的 timer 已排定",
            len(posts) == 1 and not failed["enabled"] and failed["btnHidden"]
            and failed["timer"] and failed["nextAt"] - failed["now"] >= 59000,
            str(failed))

    await c.page.clock.run_for(59000)
    c.check("未满 60s 不提前重探",
            len(posts) == 1
            and await c.ev("githubNotify.initialRetry === true"
                           " && githubNotify.timer !== null"), str(posts))

    await c.ev("""() => {
      window.__notifyHidden = true;
      Object.defineProperty(document, 'hidden', {
        configurable: true, get: () => window.__notifyHidden,
      });
      document.dispatchEvent(new Event('visibilitychange'));
    }""")
    c.check("页面隐藏清除重探 timer", await c.ev("githubNotify.timer === null"), "")
    await c.page.clock.run_for(10000)
    c.check("隐藏期间不发起重探", len(posts) == 1, str(posts))
    await c.ev("""() => {
      window.__notifyHidden = false;
      document.dispatchEvent(new Event('visibilitychange'));
    }""")
    await c.page.wait_for_function(
        "() => githubNotify.enabled === true && githubNotify.items.length === 1"
        " && !githubNotify.loading")
    await c.ev("stopPolling(); stopTaskPolling();")
    visible_retry = await c.ev("""() => ({
      initialRetry: githubNotify.initialRetry,
      items: githubNotify.items.map(i => i.title),
      btnHidden: els.githubNotifyBtn.hidden,
      timer: githubNotify.timer !== null,
    })""")
    c.check("页面恢复可见后重探成功：启用入口/清除 initialRetry/恢复正常排程",
            len(posts) == 2 and not visible_retry["initialRetry"]
            and visible_retry["items"] == ["重探成功 U1"]
            and not visible_retry["btnHidden"]
            and visible_retry["timer"], str(visible_retry))

    # 网络失败：reset(true) 后首次查询被 abort，同样 60s 后重探成功。
    await c.ev("githubNotifyReset(true);")
    await c.page.wait_for_function(
        "() => githubNotify.initialRetry === true && !githubNotify.loading")
    await c.ev("stopPolling(); stopTaskPolling();")
    net_failed = await c.ev("""() => ({
      now: Date.now(), nextAt: githubNotify.nextAt,
      timer: githubNotify.timer !== null,
      enabled: githubNotify.enabled,
      btnHidden: els.githubNotifyBtn.hidden,
    })""")
    c.check("首次网络失败同样保持无入口并排定 >=60s 重探",
            len(posts) == 3 and not net_failed["enabled"] and net_failed["btnHidden"]
            and net_failed["timer"]
            and net_failed["nextAt"] - net_failed["now"] >= 59000,
            str(net_failed))
    await c.page.clock.run_for(60000)
    await c.page.wait_for_function(
        "() => githubNotify.enabled === true && githubNotify.items.length === 1"
        " && githubNotify.items[0].title === '网络重探成功 U2'"
        " && !githubNotify.loading")
    await c.ev("stopPolling(); stopTaskPolling();")
    c.check("网络失败满 60s 后重探成功并恢复（无额外请求）",
            len(posts) == 4 and await c.ev("githubNotify.initialRetry === false"
                                           " && !els.githubNotifyBtn.hidden"), str(posts))

    # 超时失败（30s AbortController 超时）同样进入 60s 重探。
    await c.ev("githubNotifyReset(true);")
    await asyncio.wait_for(timeout_entered.wait(), timeout=2)
    await c.page.clock.run_for(30000)
    await c.page.wait_for_function(
        "() => githubNotify.initialRetry === true && !githubNotify.loading")
    await c.ev("stopPolling(); stopTaskPolling();")
    timeout_failed = await c.ev("""() => ({
      now: Date.now(), nextAt: githubNotify.nextAt,
      timer: githubNotify.timer !== null,
      enabled: githubNotify.enabled,
      btnHidden: els.githubNotifyBtn.hidden,
    })""")
    c.check("首次请求超时同样不永久停查：无入口并排定 >=60s 重探",
            len(posts) == 5 and not timeout_failed["enabled"]
            and timeout_failed["btnHidden"] and timeout_failed["timer"]
            and timeout_failed["nextAt"] - timeout_failed["now"] >= 59000,
            str(timeout_failed))
    timeout_release.set()
    await c.page.clock.run_for(60000)
    await c.page.wait_for_function(
        "() => githubNotify.enabled === true && githubNotify.items.length === 1"
        " && githubNotify.items[0].title === '超时重探成功 U3'"
        " && !githubNotify.loading")
    c.check("超时失败满 60s 后重探成功（无自动 PUT）",
            len(posts) == 6 and len([p for p in posts if p == 5]) == 1
            and await c.ev("githubNotify.initialRetry === false"
                           " && !els.githubNotifyBtn.hidden"), str(posts))


async def run_github_notifications_initial_failure_stop(c):
    """明确禁用/404/405/缺 enabled 不兼容仍永久停查：虚拟时钟推进 60s 不重试。"""
    c.sessions = [S("root-a", None, "根会话A")]
    posts = []
    mode = {"v": "disabled"}

    async def on_notify(route, url, method):
        posts.append(mode["v"])
        if mode["v"] == "disabled":
            body = payload([], enabled=False)
            await route.fulfill(status=200, content_type="application/json",
                                body=json.dumps(body, ensure_ascii=False))
        elif mode["v"] == "404":
            await route.fulfill(status=404, content_type="application/json", body="{}")
        elif mode["v"] == "405":
            await route.fulfill(status=405, content_type="application/json", body="{}")
        else:
            await route.fulfill(status=200, content_type="application/json",
                                body=json.dumps({"items": [], "enabled": "yes"},
                                                ensure_ascii=False))

    await c.page.clock.install()
    c.extra_handlers.append((notify_pred, on_notify))
    await start_once(c)
    await c.page.wait_for_function(
        "() => typeof githubNotify !== 'undefined'"
        " && githubNotify.enabled === false && !githubNotify.loading")
    await c.ev("stopPolling(); stopTaskPolling();")
    stopped = await c.ev("""() => ({
      initialRetry: githubNotify.initialRetry,
      timer: githubNotify.timer === null,
      nextAt: githubNotify.nextAt,
      btnHidden: els.githubNotifyBtn.hidden,
    })""")
    c.check("enabled:false 不排程且无入口",
            posts == ["disabled"] and not stopped["initialRetry"]
            and stopped["timer"] and stopped["nextAt"] == 0
            and stopped["btnHidden"], str(stopped))
    await c.page.clock.run_for(60000)
    c.check("enabled:false 推进 60s 仍不重试", posts == ["disabled"], str(posts))

    expected = 1
    for m in ("404", "405", "missing"):
        mode["v"] = m
        await c.ev("githubNotifyReset(true);")
        await c.page.wait_for_function("() => !githubNotify.loading")
        await c.ev("stopPolling(); stopTaskPolling();")
        expected += 1
        cur = await c.ev("""() => ({
          initialRetry: githubNotify.initialRetry,
          timer: githubNotify.timer === null,
          nextAt: githubNotify.nextAt,
          btnHidden: els.githubNotifyBtn.hidden,
          enabled: githubNotify.enabled,
        })""")
        c.check("%s 明确不兼容/旧版：停查且无入口、无重探 timer" % m,
                len(posts) == expected and posts[-1] == m
                and not cur["enabled"] and not cur["initialRetry"]
                and cur["timer"] and cur["nextAt"] == 0
                and cur["btnHidden"], str(cur))
        await c.page.clock.run_for(60000)
        c.check("%s 推进 60s 不重试" % m, len(posts) == expected, str(posts))


async def run_github_notifications_mobile(c):
    """390px 移动端不横向溢出；键盘可开合。"""
    c.mobile = True
    c.viewport = {"width": 390, "height": 844}
    c.sessions = [S("root-a", None, "根会话A")]
    calls = []
    long_repo = "acme/a-very-long-repository-name-without-breaks-0123456789"
    long_title = "一个非常长的通知标题 without-breaks-0123456789-abcdefghijklmnopqrstuvwxyz"
    mobile_raw = {
        "id": "thread-9001",
        "unread": True,
        "reason": "mention",
        "updated_at": "2026-01-02T03:04:05Z",
        "last_read_at": "2026-01-01T22:00:00Z",
        "latest_comment_url": "https://api.github.com/repos/%s/issues/comments/123456789" % long_repo,
        "subject": {
            "title": long_title,
            "type": "PullRequest",
            "url": "https://api.github.com/repos/%s/pulls/42" % long_repo,
        },
        "repository": {"full_name": long_repo,
                       "html_url": "https://github.com/" + long_repo},
        "note": "移动端原始字段 without-breaks-" + "0123456789" * 12,
    }
    body = payload([
        N("thread-9001", reason="mention", repo=long_repo, title=long_title,
          kind="PullRequest", url="https://github.com/" + long_repo + "/pull/42",
          raw=mobile_raw, delivered=True),
        N("2", reason="team_mention", title="团队通知", kind="Issue",
          delivery_pending=True),
        N("3", reason="future_reason", title="未知原因通知", kind="Discussion"),
    ], retry=3600.0, has_more=True)
    puts = []

    async def on_notify(route, url, method):
        if method == "PUT":
            puts.append({"method": method, "url": url,
                         "body": route.request.post_data,
                         "auth": route.request.headers.get("authorization")})
            put_body = payload([], retry=3600.0, has_more=False, read_pending=False)
            await route.fulfill(status=200, content_type="application/json",
                                body=json.dumps(put_body, ensure_ascii=False))
            return
        calls.append(1)
        await route.fulfill(status=200, content_type="application/json",
                            body=json.dumps(body, ensure_ascii=False))

    c.extra_handlers.append((notify_pred, on_notify))
    await start_once(c)
    await c.page.wait_for_function("() => typeof githubNotify !== 'undefined' && githubNotify.enabled === true")
    await c.page.wait_for_selector("#githubNotifyBtn:not([hidden])")

    box = await c.page.locator("#githubNotifyBtn").bounding_box()
    c.check("390px 入口图标在视口内",
            box and box["x"] >= 0 and box["x"] + box["width"] <= 390, str(box))
    c.check("390px 页面不横向溢出",
            await c.ev("document.documentElement.scrollWidth <= window.innerWidth"), "")

    await c.page.locator("#githubNotifyBtn").click()
    await c.page.wait_for_selector("#githubNotifyPopover:not([hidden])")
    pop = await c.ev("""() => {
      const r = els.githubNotifyPopover.getBoundingClientRect();
      return {left: r.left, right: r.right, width: r.width,
              visible: !els.githubNotifyPopover.hidden,
              pageOverflow: document.documentElement.scrollWidth > window.innerWidth,
              popOverflow: els.githubNotifyPopover.scrollWidth > els.githubNotifyPopover.clientWidth + 1};
    }""")
    c.check("390px 弹层在视口内且不横向溢出",
            pop["visible"] and pop["left"] >= 0 and pop["right"] <= 390.5
            and not pop["pageOverflow"] and not pop["popOverflow"], str(pop))
    c.check("390px 长仓库/标题/原因全部可见",
            await c.ev("document.querySelectorAll('#githubNotifyList .notify-item').length") == 3
            and long_repo in await c.ev("els.githubNotifyList.textContent")
            and "提到了你" in await c.ev("els.githubNotifyList.textContent")
            and "future_reason" in await c.ev("els.githubNotifyList.textContent"), "")
    c.check("390px 首屏显示 PR #42（非线程 ID）与完整长标题",
            await c.ev("document.querySelector('#githubNotifyList .notify-ref').textContent") == "PR #42"
            and await c.ev("!document.querySelector('#githubNotifyList .notify-item-head').textContent.includes('9001')")
            and await c.ev("document.querySelector('#githubNotifyList .notify-title').textContent === %s"
                           % json.dumps(long_title)), "")
    await c.page.locator("#githubNotifyList .notify-item").nth(0).locator(".notify-detail-toggle").click()
    mobile_detail = await c.ev("""() => {
      const item = document.querySelectorAll('#githubNotifyList .notify-item')[0];
      const detail = item.querySelector('.notify-detail');
      const r = els.githubNotifyPopover.getBoundingClientRect();
      return {visible: !detail.hidden, text: detail.textContent,
              popOverflow: els.githubNotifyPopover.scrollWidth > els.githubNotifyPopover.clientWidth + 1,
              detailOverflow: detail.scrollWidth > detail.clientWidth + 1,
              pageOverflow: document.documentElement.scrollWidth > window.innerWidth,
              left: r.left, right: r.right};
    }""")
    c.check("390px 展开详情/原始字段可见且不横向溢出",
            mobile_detail["visible"]
            and "移动端原始字段" in mobile_detail["text"]
            and "2026-01-01T22:00:00Z" in mobile_detail["text"]
            and not mobile_detail["popOverflow"]
            and not mobile_detail["detailOverflow"]
            and not mobile_detail["pageOverflow"]
            and mobile_detail["left"] >= 0 and mobile_detail["right"] <= 390.5,
            str(mobile_detail["text"][:120]))

    await c.page.keyboard.press("Escape")
    c.check("移动端 Esc/键盘关闭并恢复焦点",
            await c.ev("!githubNotify.popoverOpen && document.activeElement.id === 'githubNotifyBtn'"), "")
    await c.page.keyboard.press("Enter")
    c.check("移动端 Enter 打开", await c.ev("githubNotify.popoverOpen"), "")
    await c.page.locator("#githubNotifyClose").click()
    c.check("移动端关闭按钮可用", await c.ev("!githubNotify.popoverOpen"), "")

    # 更窄的 320px：入口与弹层依然不把页面撑宽。
    await c.page.set_viewport_size({"width": 320, "height": 568})
    await c.page.wait_for_timeout(100)
    box320 = await c.page.locator("#githubNotifyBtn").bounding_box()
    c.check("320px 入口仍在视口内且页面不溢出",
            box320 and box320["x"] >= 0 and box320["x"] + box320["width"] <= 320
            and await c.ev("document.documentElement.scrollWidth <= window.innerWidth"), str(box320))
    await c.page.locator("#githubNotifyBtn").click()
    await c.page.wait_for_selector("#githubNotifyPopover:not([hidden])")
    c.check("320px 弹层不横向溢出",
            await c.ev("els.githubNotifyPopover.getBoundingClientRect().left >= 0"
                       " && els.githubNotifyPopover.getBoundingClientRect().right <= 320.5"
                       " && document.documentElement.scrollWidth <= window.innerWidth"), "")
    await c.page.locator("#githubNotifyList .notify-item").nth(0).locator(".notify-detail-toggle").click()
    c.check("320px 展开详情仍不横向溢出",
            await c.ev("""() => {
              const item = document.querySelectorAll('#githubNotifyList .notify-item')[0];
              const detail = item.querySelector('.notify-detail');
              return !detail.hidden
                && detail.textContent.includes('移动端原始字段')
                && detail.scrollWidth <= detail.clientWidth + 1
                && els.githubNotifyPopover.scrollWidth <= els.githubNotifyPopover.clientWidth + 1
                && document.documentElement.scrollWidth <= window.innerWidth;
            }"""), "")

    mark_mobile = await c.ev("""() => {
      const b = els.githubNotifyMarkRead;
      const r = b.getBoundingClientRect();
      return {text: b.textContent.trim(), disabled: b.disabled,
              inHead: !!b.closest('.notify-popover-head'),
              left: r.left, right: r.right, top: r.top, bottom: r.bottom,
              delivery: [...document.querySelectorAll('#githubNotifyList .notify-delivery')]
                .map(e => e.textContent.trim()),
              badge: els.githubNotifyCount.textContent,
              popOverflow: els.githubNotifyPopover.scrollWidth
                > els.githubNotifyPopover.clientWidth + 1};
    }""")
    c.check("320px 头部「全部已读」可见/可用/不溢出，投递标签与红点正确",
            mark_mobile["text"] == "全部已读" and not mark_mobile["disabled"]
            and mark_mobile["inHead"]
            and mark_mobile["left"] >= 0 and mark_mobile["right"] <= 320.5
            and mark_mobile["top"] >= 0 and mark_mobile["bottom"] <= 568.5
            and mark_mobile["delivery"] == ["已投递", "待匹配", "无人接手"]
            and mark_mobile["badge"] == "1+"
            and not mark_mobile["popOverflow"], str(mark_mobile))
    await c.page.locator("#githubNotifyMarkRead").click()
    await c.page.wait_for_function(
        "() => !githubNotify.readLoading && githubNotify.items.length === 0")
    mobile_read = await c.ev("""() => ({
      rows: document.querySelectorAll('#githubNotifyList .notify-item').length,
      text: els.githubNotifyList.textContent.trim(),
      badgeHidden: els.githubNotifyCount.hidden,
      badgeText: els.githubNotifyCount.textContent,
      markDisabled: els.githubNotifyMarkRead.disabled,
      statusHidden: els.githubNotifyReadStatus.hidden,
      popOverflow: els.githubNotifyPopover.scrollWidth
        > els.githubNotifyPopover.clientWidth + 1,
      pageOverflow: document.documentElement.scrollWidth > window.innerWidth,
      moreHidden: els.githubNotifyMore.hidden,
      inbox: els.githubNotifyInbox.getAttribute('href'),
      open: githubNotify.popoverOpen,
    })""")
    c.check("320px 点击「全部已读」单次 PUT（无 body）成功清空列表/徽标并保留 GitHub 入口",
            len(calls) == 1 and len(puts) == 1
            and puts[0]["method"] == "PUT" and puts[0]["body"] in (None, "")
            and puts[0]["auth"] == "Bearer test-token-123"
            and puts[0]["url"].split("?", 1)[0].endswith("/api/github/notifications")
            and mobile_read["rows"] == 0
            and mobile_read["text"] == "暂无未读通知"
            and mobile_read["badgeHidden"] and mobile_read["badgeText"] == ""
            and not mobile_read["markDisabled"] and mobile_read["statusHidden"]
            and not mobile_read["popOverflow"]
            and not mobile_read["pageOverflow"] and mobile_read["open"]
            and mobile_read["inbox"] == "https://github.com/notifications",
            f"puts={puts} state={mobile_read}")


CASES = [
    {"name": "github_notifications_unread",
     "desc": "GitHub 通知：一次查询/未读徽标/弹层全部原因与链接安全/键盘",
     "run": run_github_notifications_unread},
    {"name": "github_notifications_disabled",
     "desc": "GitHub 通知：enabled:false 无入口且不重试",
     "run": run_github_notifications_disabled},
    {"name": "github_notifications_unsupported",
     "desc": "GitHub 通知：旧版 404 / 缺 enabled 无入口且不重试",
     "run": run_github_notifications_unsupported},
    {"name": "github_notifications_throttle",
     "desc": "GitHub 通知：按 retry_after_secs 节流 + 页面隐藏暂停/恢复补齐",
     "run": run_github_notifications_throttle_visibility},
    {"name": "github_notifications_error_payload",
     "desc": "GitHub 通知：合法 enabled+error 接收 items/has_more、成功时间仅无错更新",
     "run": run_github_notifications_error_payload},
    {"name": "github_notifications_transport_error",
     "desc": "GitHub 通知：HTTP 失败保留上次并至少 60 秒后再试",
     "run": run_github_notifications_transport_error},
    {"name": "github_notifications_network_error",
     "desc": "GitHub 通知：网络失败保留上次并至少 60 秒后再试",
     "run": run_github_notifications_network_error},
    {"name": "github_notifications_hidden_start",
     "desc": "GitHub 通知：初始隐藏页等待可见再探测，禁用不重试",
     "run": run_github_notifications_hidden_start},
    {"name": "github_notifications_workspace_reset",
     "desc": "GitHub 通知：切换工作区清空旧数据/定时器并拒收过期响应",
     "run": run_github_notifications_workspace_reset},
    {"name": "github_notifications_auth_reset",
     "desc": "GitHub 通知：鉴权变化清空旧数据/定时器并拒收旧响应",
     "run": run_github_notifications_auth_reset},
    {"name": "github_notifications_details",
     "desc": "GitHub 通知：规范链接编号/完整长标题/展开原始字段/恶意纯文本/旧DTO降级/无额外请求",
     "run": run_github_notifications_details},
    {"name": "github_notifications_refresh_state",
     "desc": "GitHub 通知：刷新乱序/内容更新/移除/错误保留 DOM 展开状态，无全局表与额外请求",
     "run": run_github_notifications_refresh_state},
    {"name": "github_notifications_delivery_and_mark_read",
     "desc": "GitHub 通知：红点只计无人接手、全部未读可见含详情、单次 PUT 全部已读/受理中/错误",
     "run": run_github_notifications_delivery_and_mark_read},
    {"name": "github_notifications_read_pending_manual_retry",
     "desc": "GitHub 通知：read_pending 受理不永久禁用，下一轮 POST 后可手动再次提交、无自动重发",
     "run": run_github_notifications_read_pending_manual_retry},
    {"name": "github_notifications_timer_resume_after_put",
     "desc": "GitHub 通知：定时器到期慢 POST 遇 PUT 失效后恢复排程、不重置节奏、无自动 PUT（虚拟时钟）",
     "run": run_github_notifications_timer_resume_after_put},
    {"name": "github_notifications_initial_failure_retry",
     "desc": "GitHub 通知：首次 POST HTTP/网络/超时失败不永久停查，>=60s 可见重探（虚拟时钟）",
     "run": run_github_notifications_initial_failure_retry},
    {"name": "github_notifications_initial_failure_stop",
     "desc": "GitHub 通知：明确禁用/404/405/缺 enabled 仍停查，60s 虚拟时钟不重试",
     "run": run_github_notifications_initial_failure_stop},
    {"name": "github_notifications_mark_read_races",
     "desc": "GitHub 通知：慢 POST 不覆盖 PUT、token/workspace 切换使在途 PUT 失效、无自动 PUT",
     "run": run_github_notifications_mark_read_races},
    {"name": "github_notifications_mobile",
     "desc": "GitHub 通知：390px 移动端不溢出 + 键盘开合",
     "mobile": True, "viewport": {"width": 390, "height": 844},
     "run": run_github_notifications_mobile},
]
