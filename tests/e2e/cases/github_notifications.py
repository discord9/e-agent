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
  * 移动端 390px 不溢出 + 键盘 Esc/焦点恢复。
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
      url=None, updated_at="2026-01-02T03:04:05Z"):
    return {
        "id": id_,
        "repo": repo,
        "title": title if title is not None else ("通知标题 " + id_),
        "reason": reason,
        "kind": kind,
        "url": url if url is not None else ("https://github.com/acme/widget/issues/" + id_),
        "updated_at": updated_at,
    }


def payload(items, enabled=True, retry=3600.0, has_more=False, error=None):
    return {
        "enabled": enabled,
        "items": items,
        "retry_after_secs": retry,
        "has_more": has_more,
        "error": error,
    }


def notify_pred(url, method):
    return method == "POST" and url.split("?", 1)[0].endswith("/api/github/notifications")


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
                                body=json.dumps(payload([N("a", title="工作区A通知")], retry=0.25)))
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
    await c.page.wait_for_timeout(500)
    c.check("旧工作区 0.25s 定时器被清除（无额外请求）", len(calls) == 2, str(calls))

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
                                body=json.dumps(payload([N("old", title="旧 token 通知")], retry=0.2)))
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
    await c.page.wait_for_timeout(450)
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


async def run_github_notifications_mobile(c):
    """390px 移动端不横向溢出；键盘可开合。"""
    c.mobile = True
    c.viewport = {"width": 390, "height": 844}
    c.sessions = [S("root-a", None, "根会话A")]
    calls = []
    long_repo = "acme/a-very-long-repository-name-without-breaks-0123456789"
    body = payload([
        N("1", reason="mention", repo=long_repo,
          title="一个非常长的通知标题 without-breaks-0123456789-abcdefghijklmnopqrstuvwxyz",
          kind="PullRequest"),
        N("2", reason="team_mention", title="团队通知", kind="Issue"),
        N("3", reason="future_reason", title="未知原因通知", kind="Discussion"),
    ], retry=3600.0, has_more=True)

    async def on_notify(route, url, method):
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
    {"name": "github_notifications_mobile",
     "desc": "GitHub 通知：390px 移动端不溢出 + 键盘开合",
     "mobile": True, "viewport": {"width": 390, "height": 844},
     "run": run_github_notifications_mobile},
]
