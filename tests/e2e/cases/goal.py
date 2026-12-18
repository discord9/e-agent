#!/usr/bin/env python3
"""Session goal 用例（oracle 三轮终审修复后的 Web 契约）：

  * goal_menu        —— slash 菜单含 /goal；输入框 title 提示含 /goal
  * goal_crud        —— /goal set → pause → resume → clear 全程 POST /goal
                        （不 POST /prompt）；resume body {"action":"resume"}；
                        202 只宣称「请求已接受」；GoalBar 从 GET /goal 刷新
  * goal_sse         —— SSE GoalUpdated live 事件（wire 契约）刷新 GoalBar + notice
  * goal_switch      —— 会话切换/恢复：GET /goal 重新初始化 GoalBar；切换开始
                        立即清空旧 GoalBar
  * goal_resume      —— 历史会话（active=false）resume：POST /api/sessions
                        {id} → openSession → GET /goal 初始化 GoalBar
  * goal_stale_get   —— 旧会话延迟 GET /goal 响应绝不覆盖新会话 GoalBar
  * goal_resync      —— SSE resync 重放把 wire goal_updated 映射到 GoalUpdated：
                        set 刷新 GoalBar，clear（goal:null）隐藏 GoalBar
  * goal_resync_clear—— resync 只含 clear 墓碑：GoalBar 隐藏 + notice
  * goal_finished_409—— POST /goal 409：错误 banner、输入保留、无 accepted、无 prompt
  * goal_post_stale_202 —— A 发 set 后切 B：A 迟到 202 对 B 完全 no-op
                        （B 专属 banner/draft/GoalBar/会话身份快照逐字段不变、
                        无额外 GET B、无 prompt）
  * goal_post_stale_409 —— A 迟到 409 对 B 同样完全 no-op（快照逐字段不变）
  * goal_continue_command —— /goal continue 参数（含 10R/100T 大小写兼容）→
                        正确 POST body + 正安全整数校验 + 帮助口径 + 排队回执
  * goal_continuation_ui / stale / mobile —— 续跑状态常显/面板/窄屏与慢中继时序
  * goal_null_stopped_get —— GET goal:null + continuation.stopped 同一响应不被
                        goal 更新吞掉、bar 可见并展示停止原因；旧 GET 不覆盖新 live
  * goal_history_continuation —— 历史 goal_continuation 条目渲染可读 notice，
                        不落入未知 JSON
  * goal_continuation_reconnect —— 新连接 snapshot/replay 可用新 stopped 覆盖旧
                        缓存 armed；同连接早期 snapshot 不覆盖新 live；缺失基线时
                        用当前 GET /goal 对账
  * goal_continue_timing —— SSE 比 POST 202 回执更早到达仍升级为已开启；跨会话
                        迟到 202/旧会话 SSE 对 B 完全 no-op
"""
import asyncio
import json

import common


def S(id_, parent=None, title=None, active=True):
    return {"id": id_, "model": "flash", "role": "fixer" if parent else "main",
            "status": "Idle", "busy": False, "active": active,
            "parent_session_id": parent, "title": title,
            "entry_count": 2, "created_at": "2026-01-01T00:00:00Z"}


def goal_bar_text(c):
    return c.ev("(els.goalBar.hidden ? '' : els.goalBar.textContent) || ''")


def banner_text(c):
    return c.ev("els.banner.textContent")


async def capture_b_snapshot(c):
    """B 的完整渲染快照（迟到响应到达前后必须逐字段完全相同）：

    banner（text/class/hidden）、prompt draft、GoalBar（text/class/hidden）、
    会话渲染身份（sessionId/workspace/epoch/status）。任何一项变化都算
    no-op 被破坏 —— 包括 banner 被清空或被换成任意「良性的」文案。
    """
    return await c.ev("""() => ({
        sessionId: state.sessionId,
        workspace: state.workspace.id,
        epoch: sessionOpenEpoch,
        status: state.status,
        prompt: els.promptInput.value,
        bannerText: els.bannerText.textContent,
        bannerClass: els.banner.className,
        bannerHidden: els.banner.hidden,
        goalBarText: els.goalBar.textContent,
        goalBarClass: els.goalBar.className,
        goalBarHidden: els.goalBar.hidden,
    })""")


async def open_main(c, sid="main-idle"):
    await c.open_sidebar()
    await c.page.locator("#sidebarTree .tree-row", has_text=sid).first.locator(".tree-id").click()
    await c.page.wait_for_function("() => state.sessionId === '" + sid + "'")
    await c.close_sidebar()


async def switch_to(c, sid):
    await c.open_sidebar()
    await c.page.locator("#sidebarTree .tree-row", has_text=sid).first.locator(".tree-id").click()
    await c.page.wait_for_function("() => state.sessionId === '" + sid + "'")
    await c.close_sidebar()


def snap(objective, status="active", revision=1, sid="goal-1", criteria=None):
    return {"id": sid, "revision": revision, "objective": objective,
            "success_criteria": criteria or [], "status": status,
            "progress": "", "evidence": [], "blocked_reason": None}


def cont(state, unit=None, total=None, remaining=None, reason=None):
    return {"state": state, "unit": unit, "total": total,
            "remaining": remaining, "reason": reason}


def goal_post_bodies(c):
    out = []
    for _url, body in c.records["goal"]:
        try:
            out.append(json.loads(body or "{}"))
        except Exception:
            out.append(body)
    return out


async def send_line(c, text):
    await c.page.fill("#promptInput", text)
    await c.page.press("#promptInput", "Enter")
    await c.page.wait_for_timeout(350)


async def run_goal_menu(c):
    c.sessions = [S("main-idle", None, "主会话")]
    await c.start()
    await open_main(c)
    # slash 菜单含 /goal：输入 "/go" 弹出候选（需先打开会话，输入框才可见）
    await c.page.fill("#promptInput", "/go")
    await c.page.wait_for_timeout(300)
    names = await c.ev("""() => Array.from(els.slashMenu.querySelectorAll('.slash-name'))
                          .map((n) => n.textContent)""")
    c.check("slash 菜单含 /goal", "/goal" in names, str(names))
    title_attr = await c.page.get_attribute("#promptInput", "title")
    c.check("输入框 title 提示含 /goal", "/goal" in (title_attr or ""), title_attr or "None")
    await c.page.fill("#promptInput", "")


async def run_goal_crud(c):
    c.sessions = [S("main-idle", None, "主会话")]
    await c.start()
    await open_main(c)

    # ---------- /goal 裸命令 -> GET /goal + 提示（不 POST） ----------
    await c.page.fill("#promptInput", "/goal")
    await c.page.click("#sendBtn")
    await c.page.wait_for_timeout(500)
    c.check("/goal 裸命令：GET 显示「无 goal」+ 不发 POST",
            "当前无 goal" in await banner_text(c) and len(c.records["goal"]) == 0
            and len(c.records["prompt"]) == 0, await banner_text(c))

    # ---------- /goal set 新目标 -> POST /goal（不 POST /prompt） ----------
    await c.page.fill("#promptInput", "/goal set 修复 oracle blockers")
    await c.page.press("#promptInput", "Enter")
    await c.page.wait_for_timeout(600)
    ok = (len(c.records["goal"]) == 1
          and c.records["goal"][0][0].endswith("/main-idle/goal")
          and json.loads(c.records["goal"][0][1]) ==
              {"action": "set", "objective": "修复 oracle blockers"}
          and len(c.records["prompt"]) == 0)
    c.check("/goal set：POST /goal body 正确（不 POST /prompt）", ok,
            str(c.records["goal"]) + " prompt=" + str(c.records["prompt"]))
    c.check("/goal set：202 文案只宣称「请求已接受」",
            "请求已接受" in await banner_text(c) and "已创建" not in await banner_text(c),
            await banner_text(c))
    c.check("/goal set：GoalBar 显示新 goal",
            "修复 oracle blockers" in await goal_bar_text(c)
            and "[active]" in await goal_bar_text(c), await goal_bar_text(c))
    c.check("/goal set：输入框清空", await c.ev("els.promptInput.value") == "", "")

    # ---------- /goal pause -> POST /goal action=pause ----------
    await c.page.fill("#promptInput", "/goal pause")
    await c.page.press("#promptInput", "Enter")
    await c.page.wait_for_timeout(500)
    ok = (len(c.records["goal"]) == 2
          and json.loads(c.records["goal"][1][1]) == {"action": "pause"})
    c.check("/goal pause：POST /goal action=pause", ok, str(c.records["goal"]))
    c.check("/goal pause：GoalBar 显示 paused",
            "[paused]" in await goal_bar_text(c), await goal_bar_text(c))

    # ---------- /goal resume -> POST /goal action=resume，bar 回 active ----------
    await c.page.fill("#promptInput", "/goal resume")
    await c.page.press("#promptInput", "Enter")
    await c.page.wait_for_timeout(500)
    ok = (len(c.records["goal"]) == 3
          and json.loads(c.records["goal"][2][1]) == {"action": "resume"}
          and len(c.records["prompt"]) == 0)
    c.check("/goal resume：POST /goal action=resume（不 POST /prompt）", ok,
            str(c.records["goal"]) + " prompt=" + str(c.records["prompt"]))
    c.check("/goal resume：GoalBar 回 active",
            "[active]" in await goal_bar_text(c), await goal_bar_text(c))

    # ---------- /goal clear -> POST /goal action=clear，GoalBar 隐藏 ----------
    await c.page.fill("#promptInput", "/goal clear")
    await c.page.press("#promptInput", "Enter")
    await c.page.wait_for_timeout(500)
    ok = (len(c.records["goal"]) == 4
          and json.loads(c.records["goal"][3][1]) == {"action": "clear"})
    c.check("/goal clear：POST /goal action=clear", ok, str(c.records["goal"]))
    c.check("/goal clear：GoalBar 隐藏", await c.ev("els.goalBar.hidden"), "")

    # ---------- 裸 /goal set 显示用法 ----------
    await c.page.fill("#promptInput", "/goal set")
    await c.page.press("#promptInput", "Enter")
    await c.page.wait_for_timeout(400)
    c.check("/goal set 裸命令：用法 banner + 不发 POST",
            "用法：/goal set <目标>" in await banner_text(c) and len(c.records["goal"]) == 4,
            await banner_text(c))


async def run_goal_sse(c):
    c.sessions = [S("main-idle", None, "主会话")]
    # live wire 契约：event: GoalUpdated + 扁平 payload {"goal": snapshot}
    c.sse_body = "\n\n".join([
        "event: GoalUpdated\ndata: {\"goal\":{\"id\":\"goal-sse\",\"revision\":1,"
        "\"objective\":\"SSE 推送的 goal\",\"success_criteria\":[],\"status\":\"active\","
        "\"progress\":\"\",\"evidence\":[],\"blocked_reason\":null}}",
    ]) + "\n\n"
    await c.start()
    await open_main(c)
    await c.page.wait_for_timeout(800)
    c.check("SSE GoalUpdated live：GoalBar 更新", "SSE 推送的 goal" in await goal_bar_text(c),
            await goal_bar_text(c))
    c.check("SSE GoalUpdated live：notice 行",
            "SSE 推送的 goal" in await c.ev("els.messages.textContent"), "")


async def run_goal_panel(c):
    """点击 GoalBar 展开面板：objective / progress / blocked_reason / 全部
    criteria / evidence / 底行 id·rev·status 都在；再点收起；键盘 Enter/Space
    等价；SSE 推新 progress 时展开的面板文字跟着变、面板不关。"""
    c.sessions = [S("main-idle", None, "主会话")]
    c.goals["main-idle"] = {
        "id": "goal-panel", "revision": 4,
        "objective": "让网页端看到 agent 记在 goal 里的全部内容",
        "success_criteria": ["点击展开", "面板里有 progress", "再点收起", "第四条也要在"],
        "status": "blocked", "progress": "第 3 步：画展开面板",
        "evidence": ["gjs harness 通过", "e2e 通过"],
        "blocked_reason": "等另一个 PR 修 goal_sse 抖动",
    }
    await c.start()
    await open_main(c)
    await c.page.wait_for_function(
        "() => !els.goalBar.hidden && els.goalBar.textContent.includes('点击展开')")
    bar = c.page.locator("#goalBar")
    panel = c.page.locator("#goalPanel")
    bar_line = await goal_bar_text(c)
    c.check("goal 面板默认收起", not await panel.is_visible(),
            "panel.hidden=" + str(await c.ev("els.goalPanel.hidden")))
    c.check("GoalBar 仍是单行（[status] + 前两条 criteria + rev）",
            "[blocked]" in bar_line and "点击展开" in bar_line
            and "第四条也要在" not in bar_line and "(rev 4)" in bar_line, bar_line)
    await bar.click()
    await c.page.wait_for_function("() => !els.goalPanel.hidden")
    panel_text = await panel.text_content()
    c.check("点击 bar：面板可见，progress / evidence / blocked_reason 三条都在",
            await panel.is_visible()
            and "第 3 步：画展开面板" in panel_text
            and "gjs harness 通过" in panel_text and "e2e 通过" in panel_text
            and "等另一个 PR 修 goal_sse 抖动" in panel_text, panel_text)
    c.check("面板显示全部 success_criteria（不只前两条）",
            "再点收起" in panel_text and "第四条也要在" in panel_text, panel_text)
    c.check("面板底行是 id · rev · status",
            "goal-panel · rev 4 · blocked" in panel_text, panel_text)
    c.check("展开不改 bar 的单行文案（宽度/位置/文案不变）",
            await goal_bar_text(c) == bar_line, await goal_bar_text(c))
    c.check("展开后 aria-expanded=true",
            await c.ev("els.goalBar.getAttribute('aria-expanded')") == "true", "")
    await bar.click()
    await c.page.wait_for_function("() => els.goalPanel.hidden")
    c.check("再点 bar：面板收起",
            not await panel.is_visible()
            and await c.ev("els.goalBar.getAttribute('aria-expanded')") == "false", "")
    # 键盘可达：bar 是 role=button + tabindex=0，Enter / Space 与点击等价
    await bar.focus()
    await c.page.keyboard.press("Enter")
    c.check("键盘 Enter 展开面板", await c.ev("els.goalPanel.hidden") is False, "")
    await c.page.keyboard.press("Space")
    c.check("键盘 Space 收起面板", await c.ev("els.goalPanel.hidden") is True, "")
    # SSE 推一个新 progress：展开中的面板文字变，面板不关
    await bar.click()
    await c.page.wait_for_function("() => !els.goalPanel.hidden")
    await c.page.evaluate(
        "(g) => handleSSEBlock('event: GoalUpdated\\ndata: ' + JSON.stringify({goal: g})"
        " + '\\n\\n', state.sessionId, state.workspace.id, sessionOpenEpoch)",
        {"id": "goal-panel", "revision": 5,
         "objective": "让网页端看到 agent 记在 goal 里的全部内容",
         "success_criteria": ["点击展开", "面板里有 progress"], "status": "active",
         "progress": "第 4 步：SSE 推来的新进度", "evidence": [], "blocked_reason": None})
    await c.page.wait_for_timeout(300)
    panel_text = await panel.text_content()
    c.check("SSE 推新 progress：展开的面板文字变，且面板不关",
            await panel.is_visible()
            and "第 4 步：SSE 推来的新进度" in panel_text
            and "第 3 步：画展开面板" not in panel_text
            and "rev 5 · active" in panel_text
            and "等另一个 PR 修 goal_sse 抖动" not in panel_text, panel_text)
    c.check("SSE 同时刷新 bar 单行（rev 5）",
            "(rev 5)" in await goal_bar_text(c)
            and "[active]" in await goal_bar_text(c), await goal_bar_text(c))


async def run_goal_switch(c):
    c.sessions = [S("main-idle", None, "主会话"), S("other-sess", None, "另一会话")]
    await c.start()
    await open_main(c)
    # 先无 goal：GoalBar 隐藏
    c.check("切换前：无 goal 时 GoalBar 隐藏", await c.ev("els.goalBar.hidden"), "")
    # 给 other-sess 预置一个 goal（模拟服务器已有快照）
    c.goals["other-sess"] = snap("另一个会话的目标", status="blocked", revision=3,
                                 sid="goal-other", criteria=["跑通"])
    await switch_to(c, "other-sess")
    await c.page.wait_for_timeout(500)
    c.check("会话切换：GET /goal 初始化 GoalBar（含完整字段）",
            "另一个会话的目标" in await goal_bar_text(c)
            and "[blocked]" in await goal_bar_text(c)
            and "rev 3" in await goal_bar_text(c),
            await goal_bar_text(c))
    # 切回 main-idle（无 goal）：GoalBar 隐藏（GET /goal 返回 null）
    await switch_to(c, "main-idle")
    await c.page.wait_for_timeout(500)
    c.check("会话切回：无 goal 的会话 GoalBar 隐藏",
            await c.ev("els.goalBar.hidden"), await goal_bar_text(c))


async def run_goal_resume(c):
    # 历史会话（active=false）：点击 → POST /api/sessions {id} 恢复 →
    # openSession → GET /goal 初始化 GoalBar（恢复路径的只读初始化）。
    c.sessions = [S("main-idle", None, "主会话"), S("old-sess", None, "历史会话", active=False)]
    c.goals["old-sess"] = snap("历史会话的目标", status="paused", revision=2, sid="goal-old")
    await c.start()
    await open_main(c)
    c.check("恢复前：main-idle 无 goal 时 GoalBar 隐藏", await c.ev("els.goalBar.hidden"), "")
    await switch_to(c, "old-sess")
    await c.page.wait_for_timeout(600)
    c.check("resume：POST /api/sessions 恢复历史会话",
            any("old-sess" in (p or "") for p in c.records["create"]),
            str(c.records["create"]))
    c.check("resume：GoalBar 从 GET /goal 初始化",
            "历史会话的目标" in await goal_bar_text(c)
            and "[paused]" in await goal_bar_text(c), await goal_bar_text(c))


async def run_goal_stale_get(c):
    # 旧会话的 GET /goal 延迟响应：切到新会话后到达，必须被 stale guard
    # 丢弃，绝不覆盖新会话的 GoalBar。A 的第一次 GET（openSession 初始化）
    # 不延迟（先让 A 的 GoalBar 显示出来），第二次（/goal 裸命令再拉）延迟
    # 1s；B 的 GET 全部延迟 0.6s，保证「切换瞬间旧 GoalBar 已清空」可观测。
    c.sessions = [S("main-idle", None, "主会话"), S("other-sess", None, "另一会话")]
    c.goals["main-idle"] = snap("A 的旧目标")
    c.goals["other-sess"] = snap("B 的新目标", sid="goal-b")
    c.goal_delay["main-idle"] = (1, 1.0)     # 第 2 次起 GET /goal 延迟 1s
    c.goal_delay["other-sess"] = (0, 0.6)    # 所有 GET /goal 延迟 0.6s
    await c.start()
    await open_main(c)                       # 打开 A：首次 GET 无延迟 → bar 显示 A
    c.check("stale 前置：A 的 GoalBar 已显示",
            "A 的旧目标" in await goal_bar_text(c), await goal_bar_text(c))
    # 触发 A 的第二次 GET /goal（延迟 1s），随后立即切到 B
    await c.page.fill("#promptInput", "/goal")
    await c.page.click("#sendBtn")
    await c.page.wait_for_timeout(100)
    await switch_to(c, "other-sess")
    # 切换开始即清空旧 GoalBar；B 的 GET 还在途（0.6s）→ 此刻必然隐藏
    c.check("切换瞬间：旧 GoalBar 立即清空",
            await c.ev("els.goalBar.hidden"), await goal_bar_text(c))
    # B 的 GET（0.6s）先返回 → B 的 goal
    await c.page.wait_for_timeout(700)
    c.check("stale GET：B 先返回，GoalBar 显示 B", "B 的新目标" in await goal_bar_text(c),
            await goal_bar_text(c))
    # 越过 A 的 1s 延迟：A 的陈旧响应到达即被丢弃
    await c.page.wait_for_timeout(800)
    c.check("stale GET：A 的延迟响应被丢弃，不覆盖 B",
            "B 的新目标" in await goal_bar_text(c)
            and "A 的旧目标" not in await goal_bar_text(c),
            await goal_bar_text(c))


async def run_goal_resync(c):
    # resync 重放把 wire goal_updated 映射到 GoalUpdated：先 live set 显示
    # goal，再 resync clear（goal:null）→ GoalBar 隐藏 + 「goal cleared」notice
    #（重放也走 applyLiveEvent，set/clear 都更新 GoalBar）。
    c.sessions = [S("main-idle", None, "主会话")]
    c.sse_body = "\n\n".join([
        "event: GoalUpdated\ndata: {\"goal\":{\"id\":\"goal-r\",\"revision\":1,"
        "\"objective\":\"resync 前的 goal\",\"success_criteria\":[],\"status\":\"active\","
        "\"progress\":\"\",\"evidence\":[],\"blocked_reason\":null}}",
        "event: resync\ndata: [{\"type\":\"goal_updated\",\"data\":{\"goal\":null}},"
        "{\"type\":\"goal_updated\",\"data\":{\"goal\":{\"id\":\"goal-r2\",\"revision\":2,"
        "\"objective\":\"resync 后的 goal\",\"success_criteria\":[],\"status\":\"active\","
        "\"progress\":\"\",\"evidence\":[],\"blocked_reason\":null}}}]",
    ]) + "\n\n"
    await c.start()
    await open_main(c)
    await c.page.wait_for_timeout(800)
    # resync 重放的两个 goal_updated：先 clear 再 set → 最终 bar = set 的 goal
    c.check("SSE resync：wire goal_updated 映射到 GoalUpdated（set 刷新 GoalBar）",
            "resync 后的 goal" in await goal_bar_text(c)
            and "resync 前的 goal" not in await goal_bar_text(c),
            await goal_bar_text(c))
    c.check("SSE resync：重放 notice 行含 goal 状态",
            "resync 后的 goal" in await c.ev("els.messages.textContent")
            and "goal cleared" in await c.ev("els.messages.textContent"),
            "")


async def run_goal_resync_clear(c):
    # resync 只含 clear 墓碑：GoalBar 隐藏 + notice「goal cleared」。
    c.sessions = [S("main-idle", None, "主会话")]
    c.sse_body = "\n\n".join([
        "event: GoalUpdated\ndata: {\"goal\":{\"id\":\"goal-c\",\"revision\":1,"
        "\"objective\":\"将被清除的 goal\",\"success_criteria\":[],\"status\":\"active\","
        "\"progress\":\"\",\"evidence\":[],\"blocked_reason\":null}}",
        "event: resync\ndata: [{\"type\":\"goal_updated\",\"data\":{\"goal\":null}}]",
    ]) + "\n\n"
    await c.start()
    await open_main(c)
    await c.page.wait_for_timeout(800)
    c.check("SSE resync clear：GoalBar 隐藏", await c.ev("els.goalBar.hidden"),
            await goal_bar_text(c))
    c.check("SSE resync clear：notice「goal cleared」",
            "goal cleared" in await c.ev("els.messages.textContent"), "")


async def run_goal_finished_409(c):
    # finished/closed 服务端 → POST /goal 409：错误 banner、输入保留、
    # 无「请求已接受」、无 /prompt（mock 空 body → banner 显示 HTTP 409）。
    c.sessions = [S("main-idle", None, "主会话")]
    c.goal_post_status = 409
    await c.start()
    await open_main(c)
    await c.page.fill("#promptInput", "/goal set 被拒绝的目标")
    await c.page.press("#promptInput", "Enter")
    await c.page.wait_for_timeout(600)
    c.check("409：POST /goal 已发出（不 POST /prompt）",
            len(c.records["goal"]) == 1
            and c.records["goal"][0][0].endswith("/main-idle/goal")
            and len(c.records["prompt"]) == 0, str(c.records["goal"]))
    c.check("409：错误 banner（HTTP 409）",
            "⚠" in await banner_text(c) and "409" in await banner_text(c),
            await banner_text(c))
    c.check("409：输入保留（未清空）",
            await c.ev("els.promptInput.value") == "/goal set 被拒绝的目标",
            await c.ev("els.promptInput.value"))
    c.check("409：无「请求已接受」", "请求已接受" not in await banner_text(c),
            await banner_text(c))


async def run_goal_post_stale_202(c):
    # A 发 /goal set（POST 延迟 1.5s）后切到 B：给 B 装上专属非空 banner，
    # 抓取 B 的完整渲染快照；A 的迟到 202 必须让 B 逐字段完全不变
    # （banner 被清空/换成任何文案、draft 被清、GoalBar 被换、会话身份
    # 变化都直接 FAIL），且无额外 GET B、无 /prompt。
    c.sessions = [S("main-idle", None, "主会话"), S("other-sess", None, "另一会话")]
    c.goals["other-sess"] = snap("B 自己的目标", sid="goal-b")
    c.goal_post_delay = 1.5
    await c.start()
    await open_main(c)                      # A
    await c.page.fill("#promptInput", "/goal set 迟到的目标")
    await c.page.press("#promptInput", "Enter")
    await c.page.wait_for_timeout(100)      # POST 已发出（mock 延迟 1.5s）
    await switch_to(c, "other-sess")        # 迟到 202 到达前切到 B
    # 等 B 的 GoalBar 由 GET /goal 初始化完成，再装专属 banner、抓快照
    await c.page.wait_for_function(
        "() => !els.goalBar.hidden && els.goalBar.textContent.includes('B 自己的目标')")
    await c.page.fill("#promptInput", "B 的草稿")
    await c.ev('setBanner("B 专属 banner：等待 A 的迟到 202", true)')  # warn：永不自动消失
    await c.page.wait_for_timeout(100)
    before = await capture_b_snapshot(c)
    c.check("迟到 202：前置：B 的专属 banner 已安装且非空",
            before["bannerText"] == "B 专属 banner：等待 A 的迟到 202"
            and before["bannerHidden"] is False
            and before["bannerClass"] == "banner warn",
            json.dumps(before, ensure_ascii=False))
    await c.page.wait_for_timeout(1900)     # 越过 A 的迟到 202
    after = await capture_b_snapshot(c)
    c.check("迟到 202：B 渲染快照完全不变（banner 文本/class/可见性、draft、GoalBar、会话身份）",
            after == before, json.dumps(after, ensure_ascii=False))
    c.check("迟到 202：mutation 只发给 A（1 次 set）",
            len(c.records["goal"]) == 1
            and c.records["goal"][0][0].endswith("/main-idle/goal")
            and json.loads(c.records["goal"][0][1]) ==
                {"action": "set", "objective": "迟到的目标"},
            str(c.records["goal"]))
    c.check("迟到 202：无额外 GET B（仅切换那 1 次）",
            len([u for u in c.records["goal_get"] if u.endswith("/other-sess/goal")]) == 1,
            str(c.records["goal_get"]))
    c.check("迟到 202：无 /prompt", len(c.records["prompt"]) == 0,
            str(c.records["prompt"]))


async def run_goal_post_stale_409(c):
    # 同 202：A 发 set（POST 延迟 + 返回 409）后切到 B；B 的专属非空
    # banner、draft、GoalBar、会话身份在 A 的迟到 409 后逐字段完全不变，
    # 无任何错误 banner、无额外 GET B、无 /prompt。
    c.sessions = [S("main-idle", None, "主会话"), S("other-sess", None, "另一会话")]
    c.goals["other-sess"] = snap("B 的目标", sid="goal-b")
    c.goal_post_status = 409
    c.goal_post_delay = 1.5
    await c.start()
    await open_main(c)                      # A
    await c.page.fill("#promptInput", "/goal set 会被拒绝的目标")
    await c.page.press("#promptInput", "Enter")
    await c.page.wait_for_timeout(100)      # POST 已发出（mock 延迟 + 409）
    await switch_to(c, "other-sess")
    await c.page.wait_for_function(
        "() => !els.goalBar.hidden && els.goalBar.textContent.includes('B 的目标')")
    await c.page.fill("#promptInput", "B 的草稿")
    await c.ev('setBanner("B 专属 banner：等待 A 的迟到 409", true)')  # warn：永不自动消失
    await c.page.wait_for_timeout(100)
    before = await capture_b_snapshot(c)
    c.check("迟到 409：前置：B 的专属 banner 已安装且非空",
            before["bannerText"] == "B 专属 banner：等待 A 的迟到 409"
            and before["bannerHidden"] is False
            and before["bannerClass"] == "banner warn",
            json.dumps(before, ensure_ascii=False))
    await c.page.wait_for_timeout(1900)     # 越过 A 的迟到 409
    after = await capture_b_snapshot(c)
    c.check("迟到 409：B 渲染快照完全不变（banner 文本/class/可见性、draft、GoalBar、会话身份）",
            after == before, json.dumps(after, ensure_ascii=False))
    c.check("迟到 409：mutation 只发给 A（1 次 set）",
            len(c.records["goal"]) == 1
            and c.records["goal"][0][0].endswith("/main-idle/goal")
            and json.loads(c.records["goal"][0][1]) ==
                {"action": "set", "objective": "会被拒绝的目标"},
            str(c.records["goal"]))
    c.check("迟到 409：无额外 GET B（仅切换那 1 次）",
            len([u for u in c.records["goal_get"] if u.endswith("/other-sess/goal")]) == 1,
            str(c.records["goal_get"]))
    c.check("迟到 409：无 /prompt", len(c.records["prompt"]) == 0,
            str(c.records["prompt"]))


async def run_goal_continue_command(c):
    """Web /goal continue：空=不限；10r=回合；t/裸数字=token；
    k/m/b（大小写兼容）=十进制千/百万/十亿 token；正安全整数校验；
    无效给出原因且不 POST；回执区分排队与开启；帮助明确口径。"""
    c.sessions = [S("main-idle", None, "主会话")]
    c.goals["main-idle"] = snap("续跑命令目标")
    c.goal_continuations["main-idle"] = cont("off")
    await c.start()
    await open_main(c)
    await c.page.wait_for_function(
        "() => !els.goalBar.hidden && els.goalBar.textContent.includes('续跑：关')")

    await send_line(c, "/goal continue")
    bodies = goal_post_bodies(c)
    c.check("/goal continue 空参数：POST {action:continue}（不限）",
            bool(bodies) and bodies[-1] == {"action": "continue"}, str(bodies[-1:]))
    banner = await banner_text(c)
    c.check("/goal continue 空参数：回执只宣称排队，不冒充已开启",
            "排队" in banner and "已开启" not in banner, banner)

    before = len(goal_post_bodies(c))
    await send_line(c, "/goal continue 10r")
    bodies = goal_post_bodies(c)
    c.check("/goal continue 10r → turns:10（自动回合）",
            len(bodies) == before + 1 and bodies[-1] == {"action": "continue", "turns": 10},
            str(bodies[-1:]))

    before = len(goal_post_bodies(c))
    await send_line(c, "/goal continue 10R")
    bodies = goal_post_bodies(c)
    c.check("/goal continue 10R → turns:10（大写 R 与后端一致）",
            len(bodies) == before + 1 and bodies[-1] == {"action": "continue", "turns": 10},
            str(bodies[-1:]))

    before = len(goal_post_bodies(c))
    await send_line(c, "/goal continue 100T")
    bodies = goal_post_bodies(c)
    c.check("/goal continue 100T → budget:100（大写 T 与后端一致）",
            len(bodies) == before + 1 and bodies[-1] == {"action": "continue", "budget": 100},
            str(bodies[-1:]))

    before = len(goal_post_bodies(c))
    await send_line(c, "/goal continue 100000t")
    bodies = goal_post_bodies(c)
    c.check("/goal continue 100000t → budget:100000（旧 token 字段）",
            len(bodies) == before + 1 and bodies[-1] == {"action": "continue", "budget": 100000},
            str(bodies[-1:]))

    before = len(goal_post_bodies(c))
    await send_line(c, "/goal continue 100000")
    bodies = goal_post_bodies(c)
    c.check("/goal continue 裸数字 → budget:100000",
            len(bodies) == before + 1 and bodies[-1] == {"action": "continue", "budget": 100000},
            str(bodies[-1:]))

    for arg, expected in [("10k", 10000), ("10K", 10000),
                          ("500m", 500000000), ("500M", 500000000),
                          ("2b", 2000000000), ("2B", 2000000000)]:
        before = len(goal_post_bodies(c))
        await send_line(c, "/goal continue " + arg)
        bodies = goal_post_bodies(c)
        ok = (len(bodies) == before + 1
              and bodies[-1] == {"action": "continue", "budget": expected})
        c.check("/goal continue %s → 数值 budget %d" % (arg, expected), ok, str(bodies[-1:]))
        c.check("/goal continue %s 回执写明数值上限" % arg,
                ("token 上限 " + str(expected)) in await banner_text(c), await banner_text(c))

    for arg in ["0", "-1", "1.5", "9007199254740992", "10x", "10r 2",
                "0k", "0m", "0b", "9007199254745k", "9007199255m", "9007199255b",
                "10kt", "10km", "10mb", "10kb", "10rk", "10.5m", "10 k",
                "9007199254740992R", "100000000000000000000T", "10RR", "10TT"]:
        before = len(goal_post_bodies(c))
        await send_line(c, "/goal continue " + arg)
        bodies = goal_post_bodies(c)
        banner = await banner_text(c)
        kept = await c.ev("els.promptInput.value")
        c.check("无效 /goal continue %s：不 POST、给出正安全整数原因、保留输入" % arg,
                len(bodies) == before and "正安全整数" in banner
                and kept == "/goal continue " + arg,
                banner + " | kept=" + repr(kept))

    await c.page.fill("#promptInput", "/help goal")
    await c.page.click("#sendBtn")
    await c.page.wait_for_function(
        "() => els.messages.textContent.includes('不是 API 账单')")
    msg = await c.ev("els.messages.textContent")
    c.check("/help goal 明确 k/m/b、r/t/空与净新增 Token 预算口径",
            all(x in msg for x in ["r=自动回合上限", "k/m/b", "500m", "2b",
                                   "留空=不限", "净新增 Token 预算（估算）",
                                   "不重复扣历史上下文", "不是 API 账单"]), msg[:1200])


async def run_goal_continuation_ui(c):
    """GoalBar 常显续跑状态（off/armed/waiting/stopped、预算余额/总量/单位/
    不限、关闭原因）；展开面板与 /goal 查看同一摘要；SSE GoalContinuation
    直传 payload 刷新；旧服务无 continuation 字段时不误报。"""
    c.sessions = [S("main-idle", None, "主会话"), S("other-sess", None, "另一会话")]
    c.goals["main-idle"] = snap("续跑界面目标")
    c.goal_continuations["main-idle"] = cont("armed", "tokens", 100000, 90000)
    c.goals["other-sess"] = snap("旧服务目标", sid="goal-old")
    # other-sess 故意没有 goal_continuations 条目：旧服务 GET /goal 不含 continuation
    await c.start()
    await open_main(c)
    await c.page.wait_for_function(
        "() => !els.goalBar.hidden && els.goalBar.textContent.includes('续跑：已开启')")
    bar_text = await goal_bar_text(c)
    c.check("GoalBar 常显已开启 + 余额/总量/token + 净新增预算口径",
            "续跑：已开启" in bar_text and "余额 90000 / 总量 100000 tokens" in bar_text
            and "净新增 Token 预算（估算）" in bar_text, bar_text)
    c.check("GoalBar 拆成目标正文与续跑状态两个 span",
            await c.ev("!!els.goalBar.querySelector('.goal-bar-main')"
                       " && !!els.goalBar.querySelector('.goal-bar-cont')"), "")

    bar = c.page.locator("#goalBar")
    panel = c.page.locator("#goalPanel")
    await bar.click()
    await c.page.wait_for_function("() => !els.goalPanel.hidden")
    panel_text = await panel.text_content()
    c.check("展开面板含同一份续跑摘要与完整目标正文",
            "续跑：已开启" in panel_text and "余额 90000 / 总量 100000 tokens" in panel_text
            and "续跑界面目标" in panel_text, panel_text)

    await c.page.fill("#promptInput", "/goal")
    await c.page.click("#sendBtn")
    await c.page.wait_for_function(
        "() => els.bannerText.textContent.includes('当前 goal：')")
    banner = await banner_text(c)
    c.check("/goal 查看与 GoalBar/面板续跑摘要一致",
            "当前 goal：" in banner and "续跑：已开启" in banner
            and "余额 90000 / 总量 100000 tokens" in banner, banner)

    await c.page.evaluate(
        "(p) => handleSSEBlock('event: GoalContinuation\\ndata: ' + JSON.stringify(p)"
        " + '\\n\\n', state.sessionId, state.workspace.id, sessionOpenEpoch)",
        cont("waiting", "turns", 10, 3))
    await c.page.wait_for_timeout(150)
    bar_text = await goal_bar_text(c)
    panel_text = await panel.text_content()
    panel_hidden = await c.ev("els.goalPanel.hidden")
    c.check("SSE 等待后台（回合）刷新 bar 与展开面板且面板不收起",
            "续跑：等待后台" in bar_text and "余额 3 / 总量 10 回合" in bar_text
            and "等待后台" in panel_text and panel_hidden is False, bar_text)

    await c.page.evaluate(
        "(p) => handleSSEBlock('event: GoalContinuation\\ndata: ' + JSON.stringify(p)"
        " + '\\n\\n', state.sessionId, state.workspace.id, sessionOpenEpoch)",
        cont("stopped", "tokens", 100000, 0, "token cap exhausted"))
    await c.page.wait_for_timeout(150)
    bar_text = await goal_bar_text(c)
    panel_text = await panel.text_content()
    c.check("停止状态显示余额 0 / 总量与关闭原因（bar + 面板）",
            "续跑：已停止" in bar_text and "余额 0 / 总量 100000 tokens" in bar_text
            and "原因：token cap exhausted" in bar_text
            and "原因：token cap exhausted" in panel_text, bar_text)

    await c.page.evaluate(
        "(p) => handleSSEBlock('event: GoalContinuation\\ndata: ' + JSON.stringify(p)"
        " + '\\n\\n', state.sessionId, state.workspace.id, sessionOpenEpoch)",
        cont("armed", None, None, None))
    await c.page.wait_for_timeout(150)
    bar_text = await goal_bar_text(c)
    c.check("无上限续跑显示不限", "续跑：已开启" in bar_text and "预算 不限" in bar_text, bar_text)

    await c.page.evaluate(
        "(p) => handleSSEBlock('event: GoalContinuation\\ndata: ' + JSON.stringify(p)"
        " + '\\n\\n', state.sessionId, state.workspace.id, sessionOpenEpoch)",
        cont("off"))
    await c.page.wait_for_timeout(150)
    c.check("off 状态仍常显「续跑：关」",
            "续跑：关" in await goal_bar_text(c), await goal_bar_text(c))

    await switch_to(c, "other-sess")
    await c.page.wait_for_function(
        "() => !els.goalBar.hidden && els.goalBar.textContent.includes('旧服务目标')")
    old_text = await goal_bar_text(c)
    c.check("旧服务无 continuation 字段：GoalBar 不误报续跑状态",
            "旧服务目标" in old_text and "续跑" not in old_text, old_text)


async def run_goal_continuation_stale(c):
    """慢 GET /goal、snapshot 重放、会话切换不覆盖较新续跑状态。"""
    c.sessions = [S("main-idle", None, "主会话"), S("other-sess", None, "另一会话")]
    c.goals["main-idle"] = snap("主目标")
    c.goals["other-sess"] = snap("另一目标", sid="goal-other")
    c.goal_continuations["main-idle"] = cont("armed", "tokens", 100000, 90000)
    c.goal_continuations["other-sess"] = cont("off")
    c.goal_delay["main-idle"] = (1, 1.0)   # 第 2 次 GET /goal 起延迟 1s
    await c.start()
    await open_main(c)
    await c.page.wait_for_function(
        "() => !els.goalBar.hidden && els.goalBar.textContent.includes('余额 90000')")

    # 触发慢 GET（/goal 查看），期间 SSE 推来较新的 stopped 状态
    c.goal_continuations["main-idle"] = cont("armed", "tokens", 100000, 80000)
    await c.page.fill("#promptInput", "/goal")
    await c.page.click("#sendBtn")
    await c.page.wait_for_timeout(100)
    await c.page.evaluate(
        "(p) => handleSSEBlock('event: GoalContinuation\\ndata: ' + JSON.stringify(p)"
        " + '\\n\\n', state.sessionId, state.workspace.id, sessionOpenEpoch)",
        cont("stopped", "tokens", 100000, 0, "newer stop"))
    await c.page.wait_for_timeout(1200)   # 越过慢 GET 的 1s 延迟
    bar_text = await goal_bar_text(c)
    c.check("慢 GET /goal 迟到不覆盖较新的 SSE 停止状态",
            "续跑：已停止" in bar_text and "原因：newer stop" in bar_text
            and "余额 90000" not in bar_text and "余额 80000" not in bar_text
            and "已开启" not in bar_text, bar_text)

    # snapshot 重放旧的 armed 续跑状态不覆盖当前较新 stopped
    await c.page.evaluate(
        "(p) => handleSSEBlock('event: snapshot\\ndata: ' + JSON.stringify("
        "[{type:'goal_continuation', data:p}]) + '\\n\\n', state.sessionId,"
        " state.workspace.id, sessionOpenEpoch)",
        cont("armed", "tokens", 100000, 90000))
    await c.page.wait_for_timeout(150)
    bar_text = await goal_bar_text(c)
    c.check("SSE snapshot 重放旧状态不覆盖较新续跑状态",
            "续跑：已停止" in bar_text and "原因：newer stop" in bar_text
            and "已开启" not in bar_text, bar_text)

    # 切到 other-sess：旧主会话续跑状态立即清空，新会话显示自己的 off
    await switch_to(c, "other-sess")
    await c.page.wait_for_function(
        "() => !els.goalBar.hidden && els.goalBar.textContent.includes('另一目标')")
    bar_text = await goal_bar_text(c)
    c.check("切会话清空旧续跑状态并显示新会话自己的状态",
            "续跑：关" in bar_text and "newer stop" not in bar_text
            and "余额 0" not in bar_text, bar_text)


async def run_goal_continuation_mobile(c):
    """390px 窄屏：续跑状态换行完整可读（不被省略号裁掉），目标正文仍可点击展开。

    viewport 由 CASES 的 spec 属性在创建浏览器 context 前设置（见 regression.py
    run_one/mobile.py 同款做法），用例内只确认 window.innerWidth == 390。"""
    c.sessions = [S("main-idle", None, "主会话")]
    c.goals["main-idle"] = snap("窄屏目标正文需要点击展开才能完整看到")
    c.goal_continuations["main-idle"] = cont("waiting", "tokens", 1000, 900)
    await c.start()
    await open_main(c)
    await c.page.wait_for_function(
        "() => !els.goalBar.hidden && els.goalBar.textContent.includes('续跑：等待后台')")
    info = await c.ev("""() => {
      const bar = els.goalBar;
      const cont = bar.querySelector('.goal-bar-cont');
      const r = bar.getBoundingClientRect();
      const cr = cont ? cont.getBoundingClientRect() : null;
      const cs = cont ? getComputedStyle(cont) : null;
      return {
        text: bar.textContent,
        contText: cont ? cont.textContent : '',
        whiteSpace: cs ? cs.whiteSpace : '',
        barScrollW: bar.scrollWidth,
        barClientW: bar.clientWidth,
        barRight: r.right,
        contLeft: cr ? cr.left : null,
        contRight: cr ? cr.right : null,
        innerW: window.innerWidth,
      };
    }""")
    c.check("窄屏视口生效：window.innerWidth == 390", info["innerW"] == 390,
            str(info["innerW"]))
    c.check("窄屏 GoalBar 续跑状态完整渲染（等待后台 + 余额/总量/token）",
            "续跑：等待后台" in info["contText"]
            and "余额 900 / 总量 1000 tokens" in info["contText"], str(info))
    c.check("窄屏续跑状态换行不裁切、不横向溢出",
            info["whiteSpace"] == "normal"
            and info["barScrollW"] <= info["barClientW"] + 1
            and info["contLeft"] is not None and info["contLeft"] >= -1
            and info["contRight"] <= info["innerW"] + 1, str(info))
    await c.page.locator("#goalBar").click()
    await c.page.wait_for_function("() => !els.goalPanel.hidden")
    panel_text = await c.page.locator("#goalPanel").text_content()
    c.check("窄屏点击仍展开完整目标正文与续跑面板",
            "窄屏目标正文需要点击展开才能完整看到" in panel_text
            and "续跑：等待后台" in panel_text, panel_text)


async def run_goal_null_stopped_get(c):
    """GET /goal 的 goal:null + continuation.stopped 同一响应：不得被 goal 更新
    代次吞掉，且 bar 即使没有 goal 也显示停止原因；旧 GET 迟到不覆盖更新 live。"""
    c.sessions = [S("main-idle", None, "主会话")]
    c.goals["main-idle"] = None
    c.goal_continuations["main-idle"] = cont("stopped", "tokens", 100000, 0, "goal cleared")
    await c.start()
    await open_main(c)
    await c.page.wait_for_function(
        "() => !els.goalBar.hidden && els.goalBar.textContent.includes('续跑：已停止')")
    bar = await goal_bar_text(c)
    c.check("GET goal:null + stopped：bar 可见且显示停止原因（未被 goal 更新吞掉）",
            "续跑：已停止" in bar and "原因：goal cleared" in bar
            and await c.ev("state.goalSnapshot === null")
            and await c.ev("state.goalContinuation && state.goalContinuation.state === 'stopped'"),
            bar)
    await c.page.locator("#goalBar").click()
    await c.page.wait_for_function("() => !els.goalPanel.hidden")
    panel = await c.page.locator("#goalPanel").text_content()
    c.check("无 goal 时展开面板仍显示续跑停止原因",
            "原因：goal cleared" in panel and "续跑：已停止" in panel, panel)

    # 慢 GET（旧 stopped reason）迟到：不得覆盖更新的 live 停止原因，也不得隐藏 bar
    c.goal_delay["main-idle"] = (0, 1.0)
    c.goal_continuations["main-idle"] = cont("stopped", "tokens", 100000, 0, "old get stop")
    await c.page.fill("#promptInput", "/goal")
    await c.page.click("#sendBtn")
    await c.page.wait_for_timeout(100)
    await c.page.evaluate(
        "(p) => handleSSEBlock('event: GoalContinuation\\ndata: ' + JSON.stringify(p)"
        " + '\\n\\n', state.sessionId, state.workspace.id, sessionOpenEpoch)",
        cont("stopped", "tokens", 100000, 0, "newer live stop"))
    await c.page.wait_for_timeout(1200)
    bar = await goal_bar_text(c)
    c.check("旧 GET goal:null+stopped 不覆盖更新 live 停止原因且 bar 保持可见",
            "原因：newer live stop" in bar and "old get stop" not in bar
            and await c.ev("els.goalBar.hidden === false"), bar)


async def run_goal_history_continuation(c):
    """历史 goal_continuation 条目渲染为可读 notice，绝不落入「未知条目」JSON。"""
    c.sessions = [S("main-idle", None, "主会话")]
    c.goals["main-idle"] = snap("历史续跑目标")
    c.goal_continuations["main-idle"] = cont("off")
    c.history = {
        "entries": [
            {"type": "goal_continuation",
             "continuation": cont("armed", "tokens", 100, 100)},
            {"type": "goal_continuation",
             "continuation": cont("stopped", "tokens", 100, 0, "cap gone")},
            {"type": "message", "message": {"User": {"content": "后一条消息"}}},
        ],
        "next_before_seq": None,
    }
    await c.start()
    await open_main(c)
    await c.page.wait_for_function("() => els.messages.textContent.includes('后一条消息')")
    text = await c.ev("els.messages.textContent")
    c.check("历史 goal_continuation 渲染可读 notice（非未知 JSON）",
            "continuation" in text and "cap gone" in text
            and "未知条目" not in text and '"continuation"' not in text,
            text[:600])


async def run_goal_continuation_reconnect(c):
    """连接代次：新连接 snapshot 用新 stopped 覆盖旧缓存 armed；同一连接的
    早期 snapshot 不覆盖更新 live；新连接无 continuation 基线时用 GET 对账。"""
    c.sessions = [S("main-idle", None, "主会话")]
    c.goals["main-idle"] = snap("重连目标")
    c.goal_continuations["main-idle"] = cont("armed", "tokens", 1000, 900)
    await c.start()
    await open_main(c)
    await c.page.wait_for_function(
        "() => !els.goalBar.hidden && els.goalBar.textContent.includes('余额 900')")

    # 新连接 snapshot 携带新 stopped（模拟断线期间续跑已停止）
    c.sse_body = "event: snapshot\ndata: " + json.dumps([
        {"type": "goal_continuation", "data": cont("stopped", "tokens", 1000, 0, "missed while away")},
    ]) + "\n\n"
    await c.page.evaluate("() => connectSSE(state.sessionId, state.workspace.id, sessionOpenEpoch, true)")
    await c.page.wait_for_function(
        "() => !els.goalBar.hidden && els.goalBar.textContent.includes('原因：missed while away')")
    bar = await goal_bar_text(c)
    c.check("新连接 snapshot 用新 stopped 覆盖旧缓存 armed",
            "续跑：已停止" in bar and "原因：missed while away" in bar
            and "已开启" not in bar and "余额 900" not in bar, bar)
    await c.page.evaluate("stopSSE()")

    # 同一连接上：先 live waiting，再注入早期 snapshot 旧 armed → 不覆盖 live
    await c.page.evaluate(
        "(p) => handleSSEBlock('event: GoalContinuation\\ndata: ' + JSON.stringify(p)"
        " + '\\n\\n', state.sessionId, state.workspace.id, sessionOpenEpoch)",
        cont("waiting", "turns", 10, 3))
    await c.page.evaluate(
        "(p) => handleSSEBlock('event: snapshot\\ndata: ' + JSON.stringify(["
        "{type:'goal_continuation', data:p}]) + '\\n\\n', state.sessionId,"
        " state.workspace.id, sessionOpenEpoch)",
        cont("armed", "tokens", 1000, 900))
    await c.page.wait_for_timeout(150)
    bar = await goal_bar_text(c)
    c.check("同一连接早期 snapshot 旧 armed 不覆盖更新 live waiting",
            "续跑：等待后台" in bar and "余额 3 / 总量 10 回合" in bar
            and "余额 900" not in bar, bar)

    # 新连接没有任何 continuation 基线：无法判断缓存新旧 → 当前 GET /goal 对账
    c.goal_continuations["main-idle"] = cont("stopped", "tokens", 1000, 0, "reconciled by get")
    c.sse_body = "retry: 3000\n\n"
    gets_before = len([u for u in c.records["goal_get"] if u.endswith("/main-idle/goal")])
    await c.page.evaluate("() => connectSSE(state.sessionId, state.workspace.id, sessionOpenEpoch, true)")
    await c.page.wait_for_function(
        "() => els.goalBar.textContent.includes('原因：reconciled by get')")
    gets_after = len([u for u in c.records["goal_get"] if u.endswith("/main-idle/goal")])
    bar = await goal_bar_text(c)
    c.check("新连接无 continuation 基线时用当前 GET /goal 对账",
            "续跑：已停止" in bar and "原因：reconciled by get" in bar
            and gets_after == gets_before + 1,
            bar + " gets=" + str(gets_before) + "->" + str(gets_after))
    await c.page.evaluate("stopSSE()")


async def run_goal_continue_timing(c):
    """SSE GoalContinuation 比 POST 202 回执更早到达仍能升级为已开启；
    跨会话：A 迟到 202 与旧会话 SSE 对 B 完全 no-op。"""
    c.sessions = [S("main-idle", None, "主会话"), S("other-sess", None, "另一会话")]
    c.goals["main-idle"] = snap("时序目标")
    c.goal_continuations["main-idle"] = cont("off")
    c.goals["other-sess"] = snap("B 的目标", sid="goal-b")
    c.goal_continuations["other-sess"] = cont("off")
    c.goal_post_delay = 1.5
    await c.start()
    await open_main(c)
    await c.page.wait_for_function(
        "() => !els.goalBar.hidden && els.goalBar.textContent.includes('续跑：关')")

    # 服务端应用后 GET 会看到 armed；POST 响应本身延迟 1.5s
    c.goal_continuations["main-idle"] = cont("armed", "turns", 10, 10)
    await c.page.fill("#promptInput", "/goal continue 10R")
    await c.page.press("#promptInput", "Enter")
    await c.page.wait_for_timeout(150)       # POST 在途（回执尚未到达）
    await c.page.evaluate(
        "(p) => handleSSEBlock('event: GoalContinuation\\ndata: ' + JSON.stringify(p)"
        " + '\\n\\n', state.sessionId, state.workspace.id, sessionOpenEpoch)",
        cont("armed", "turns", 10, 10))
    await c.page.wait_for_timeout(1700)      # 越过 POST 202 与随后的 GET /goal
    banner = await banner_text(c)
    bar = await goal_bar_text(c)
    c.check("SSE 比 POST 回执早：202 到达后回执升级为已开启（不停留在排队）",
            "已开启" in banner and "排队" not in banner
            and "总量 10 回合" in banner, banner)
    c.check("SSE 比 POST 回执早：GoalBar 显示 armed 回合预算",
            "续跑：已开启" in bar and "余额 10 / 总量 10 回合" in bar, bar)
    c.check("10R POST body 与后端一致", goal_post_bodies(c)[-1] ==
            {"action": "continue", "turns": 10}, str(goal_post_bodies(c)[-1:]))

    # 跨会话：A 发延迟 continue 后切到 B；A 迟到 202 + 旧会话 SSE 对 B no-op
    await c.page.fill("#promptInput", "/goal continue 10r")
    await c.page.press("#promptInput", "Enter")
    await c.page.wait_for_timeout(100)       # POST 在途（延迟 1.5s）
    old = await c.ev("({sid: state.sessionId, wid: state.workspace.id, ep: sessionOpenEpoch})")
    await switch_to(c, "other-sess")
    await c.page.wait_for_function(
        "() => !els.goalBar.hidden && els.goalBar.textContent.includes('B 的目标')")
    await c.page.fill("#promptInput", "B 的草稿")
    await c.ev('setBanner("B 专属 banner：等待 A 的迟到 continue", true)')
    await c.page.wait_for_timeout(100)
    before = await capture_b_snapshot(c)
    await c.page.evaluate(
        "(arg) => handleSSEBlock('event: GoalContinuation\\ndata: '"
        " + JSON.stringify(arg.cont) + '\\n\\n', arg.old.sid, arg.old.wid, arg.old.ep)",
        {"cont": cont("stopped", "turns", 10, 0, "old session stop"), "old": old})
    await c.page.wait_for_timeout(1900)      # 越过 A 的迟到 202
    after = await capture_b_snapshot(c)
    c.check("跨会话迟到 continue 202 + 旧会话 SSE：B 渲染快照完全不变",
            after == before, json.dumps(after, ensure_ascii=False))
    c.check("跨会话迟到 continue：无额外 GET B（仅切换那 1 次）",
            len([u for u in c.records["goal_get"] if u.endswith("/other-sess/goal")]) == 1,
            str(c.records["goal_get"]))


async def run_goal_crossgen_old_get(c):
    """实际 bootstrap（无 continuation 基线）+ 跨代在途旧 GET：新连接必须发出
    当前 GET；旧 GET 迟到的 armed 载荷由最新请求身份丢弃，不得覆盖 stopped。"""
    c.sessions = [S("main-idle", None, "主会话")]
    c.goals["main-idle"] = snap("跨代目标")
    release = asyncio.Event()
    calls = {"n": 0}

    async def handler(route, url, method):
        calls["n"] += 1
        if calls["n"] == 1:
            body = {"goal": c.goals["main-idle"],
                    "continuation": cont("armed", "tokens", 1000, 900)}
        elif calls["n"] == 2:
            await release.wait()
            body = {"goal": c.goals["main-idle"],
                    "continuation": cont("armed", "tokens", 1000, 900, "old armed")}
        elif calls["n"] == 3:
            body = {"goal": c.goals["main-idle"],
                    "continuation": cont("stopped", "tokens", 1000, 0, "cross-gen stopped")}
        elif calls["n"] == 4:
            await route.fulfill(status=500, content_type="text/plain", body="boom")
            return
        else:
            body = {"goal": None,
                    "continuation": cont("stopped", "tokens", 1000, 0, "cross-gen stopped")}
        await route.fulfill(status=200, content_type="application/json", body=json.dumps(body))

    c.extra_handlers.append(
        (lambda url, method: method == "GET" and url.endswith("/main-idle/goal"), handler))
    await c.start()
    await open_main(c)
    await c.page.wait_for_function(
        "() => els.goalBar.textContent.includes('余额 900 / 总量 1000 tokens')")
    # 旧 GET A（第 2 次）在途：/goal 裸命令触发并等待 release
    await c.page.fill("#promptInput", "/goal")
    await c.page.click("#sendBtn")
    await c.page.wait_for_timeout(150)
    # 同会话新连接 G2：bootstrap 没有 continuation 基线
    await c.page.evaluate("() => connectSSE(state.sessionId, state.workspace.id, sessionOpenEpoch, true)")
    await c.page.wait_for_function(
        "() => els.goalBar.textContent.includes('原因：cross-gen stopped')")
    c.check("新连接 bootstrap 无基线：不被在途旧 GET 阻塞，发出当前 GET",
            calls["n"] == 3, "calls=" + str(calls["n"]))
    await c.ev('setBanner("跨代后 banner 保持不变", true)')
    banner_before = await banner_text(c)
    release.set()
    await c.page.wait_for_timeout(300)
    bar = await goal_bar_text(c)
    banner_after = await banner_text(c)
    c.check("跨代旧 GET 迟到的 armed 不覆盖当前 stopped",
            "原因：cross-gen stopped" in bar and "已开启" not in bar, bar)
    c.check("被淘汰的旧 /goal 请求回调完全 no-op：banner 保持不变",
            banner_after == banner_before and "当前无 goal" not in banner_after,
            banner_after)
    # 当前真实 HTTP 失败：显式查询失败提示，不误报无 goal，不改写已有 bar
    await c.page.fill("#promptInput", "/goal")
    await c.page.click("#sendBtn")
    await c.page.wait_for_function(
        "() => els.bannerText.textContent.includes('查询 goal 失败')")
    banner = await banner_text(c)
    bar = await goal_bar_text(c)
    c.check("当前 /goal 请求失败：显式提示查询失败，不报无目标",
            "查询 goal 失败" in banner and "HTTP 500" in banner
            and "当前无 goal" not in banner, banner)
    c.check("查询失败不改写已有 stopped bar",
            "原因：cross-gen stopped" in bar and "已开启" not in bar, bar)
    # 成功且确认 goal:null 才报无目标（续跑仍 stopped 时 bar 保留原因）
    await c.page.fill("#promptInput", "/goal")
    await c.page.click("#sendBtn")
    await c.page.wait_for_function(
        "() => els.bannerText.textContent.includes('当前无 goal')")
    banner = await banner_text(c)
    bar = await goal_bar_text(c)
    c.check("成功且确认 goal:null 才报无目标（保留续跑停止原因）",
            "当前无 goal" in banner and "查询 goal 失败" not in banner
            and "原因：cross-gen stopped" in bar, banner + " | " + bar)
    await c.page.evaluate("stopSSE()")


async def run_goal_receipt_attribution(c):
    """回执归因：GET/快照/replay 不是 /goal continue 已应用凭证；真实 live 才
    升级。含 10r→20r 慢 202 遇旧 snapshot、重复预算、迟到 202 不清较新输入。"""
    c.sessions = [S("main-idle", None, "主会话")]
    c.goals["main-idle"] = snap("回执归因目标")
    c.goal_continuations["main-idle"] = cont("armed", "turns", 10, 10)
    c.goal_post_delay = 1.5
    await c.start()
    await open_main(c)
    await c.page.wait_for_function(
        "() => els.goalBar.textContent.includes('余额 10 / 总量 10 回合')")

    # 10r→20r 慢 202 期间注入旧 snapshot 10r
    await c.page.fill("#promptInput", "/goal continue 20r")
    await c.page.press("#promptInput", "Enter")
    await c.page.wait_for_timeout(120)
    await c.page.evaluate(
        "(p) => handleSSEBlock('event: snapshot\\ndata: ' + JSON.stringify(["
        "{type:'goal_continuation', data:p}]) + '\\n\\n', state.sessionId,"
        " state.workspace.id, sessionOpenEpoch)",
        cont("armed", "turns", 10, 10))
    await c.page.wait_for_timeout(1700)
    banner = await banner_text(c)
    bar = await goal_bar_text(c)
    c.check("慢 202 遇旧 snapshot/replay 10r：只报已接受，不误报已开启 10r",
            "请求已接受" in banner and "排队" in banner and "已开启" not in banner, banner)
    c.check("GoalBar 独立展示当前 10r 状态（不因回执未归因而丢状态）",
            "余额 10 / 总量 10 回合" in bar, bar)
    await c.page.evaluate(
        "(p) => handleSSEBlock('event: GoalContinuation\\ndata: ' + JSON.stringify(p)"
        " + '\\n\\n', state.sessionId, state.workspace.id, sessionOpenEpoch)",
        cont("armed", "turns", 20, 20))
    await c.page.wait_for_timeout(150)
    banner = await banner_text(c)
    c.check("真实 live 20r 才升级为已开启 20r",
            "已开启" in banner and "20 回合" in banner, banner)

    # 重复预算 20r：旧/当前 GET 20r 不是凭证，真 live 才升级
    c.goal_continuations["main-idle"] = cont("armed", "turns", 20, 20)
    await c.page.fill("#promptInput", "/goal continue 20r")
    await c.page.press("#promptInput", "Enter")
    await c.page.wait_for_timeout(1700)
    banner = await banner_text(c)
    c.check("重复预算：GET 20r 不冒充本次命令已应用",
            "请求已接受" in banner and "排队" in banner and "已开启" not in banner, banner)
    await c.page.evaluate(
        "(p) => handleSSEBlock('event: GoalContinuation\\ndata: ' + JSON.stringify(p)"
        " + '\\n\\n', state.sessionId, state.workspace.id, sessionOpenEpoch)",
        cont("armed", "turns", 20, 20))
    await c.page.wait_for_timeout(150)
    banner = await banner_text(c)
    c.check("重复预算：真实 live 20r 才升级为已开启",
            "已开启" in banner and "20 回合" in banner, banner)

    # 同额度重开：旧授权 3/10 → 2/10 的扣减不是本次应用凭证。
    async def live(remaining):
        await c.page.evaluate(
            "(p) => handleSSEBlock('event: GoalContinuation\\ndata: ' + JSON.stringify(p)"
            " + '\\n\\n', state.sessionId, state.workspace.id, sessionOpenEpoch)",
            cont("armed", "turns", 10, remaining))

    for before in (True, False):
        when = "202 前" if before else "202 后"
        await live(3)
        c.goal_continuations["main-idle"] = cont("armed", "turns", 10, 2 if before else 3)
        await c.page.fill("#promptInput", "/goal continue 10r")
        async with c.page.expect_request(lambda r: r.method == "POST" and r.url.endswith("/goal")):
            await c.page.press("#promptInput", "Enter")
        if before:
            await live(2)
            c.check("旧扣减抵达时 202 仍在途", await c.ev("els.promptInput.value") == "/goal continue 10r")
        await c.page.wait_for_function("() => els.promptInput.value === ''")
        if not before:
            await live(2)
        banner = await banner_text(c)
        bar = await goal_bar_text(c)
        c.check(when + "旧扣减不升级回执",
                "请求已接受" in banner and "排队" in banner and "已开启" not in banner, banner)
        c.check(when + "旧扣减刷新 GoalBar", "余额 2 / 总量 10 回合" in bar, bar)
        await live(10)
        banner = await banner_text(c)
        bar = await goal_bar_text(c)
        c.check(when + "旧扣减之后，满额 live 才升级回执并刷新余额",
                "已开启" in banner and "排队" not in banner and "余额 10 / 总量 10 回合" in bar,
                banner + bar)

    # 同会话迟到 POST 202 不清空较新的输入草稿
    await c.page.fill("#promptInput", "/goal continue 10r")
    await c.page.press("#promptInput", "Enter")
    await c.page.wait_for_timeout(120)
    await c.page.fill("#promptInput", "较新的草稿")
    await c.page.wait_for_timeout(1700)
    kept = await c.ev("els.promptInput.value")
    c.check("同会话迟到 POST 202 不清空较新输入", kept == "较新的草稿", repr(kept))


CASES = [
    {"name": "goal_menu", "desc": "slash 菜单含 /goal + 输入框 title 提示", "run": run_goal_menu},
    {"name": "goal_crud", "desc": "/goal set→pause→resume→clear 走 POST /goal（不 POST /prompt）+ GoalBar + 202 文案",
     "run": run_goal_crud},
    {"name": "goal_sse", "desc": "SSE GoalUpdated live 事件（wire 契约）刷新 GoalBar + notice", "run": run_goal_sse},
    {"name": "goal_panel", "desc": "点击 GoalBar 展开面板（progress/evidence/blocked_reason/全部 criteria）+ 再点收起 + 键盘 + SSE 更新面板",
     "run": run_goal_panel},
    {"name": "goal_switch", "desc": "会话切换从 GET /goal 初始化 GoalBar + 切换即清空", "run": run_goal_switch},
    {"name": "goal_resume", "desc": "历史会话 resume 后 GET /goal 初始化 GoalBar", "run": run_goal_resume},
    {"name": "goal_stale_get", "desc": "旧会话延迟 GET /goal 不覆盖新会话 GoalBar", "run": run_goal_stale_get},
    {"name": "goal_resync", "desc": "SSE resync 把 goal_updated 映射到 GoalUpdated（set/clear）", "run": run_goal_resync},
    {"name": "goal_resync_clear", "desc": "SSE resync clear 墓碑隐藏 GoalBar", "run": run_goal_resync_clear},
    {"name": "goal_finished_409", "desc": "POST /goal 409：错误 banner、输入保留、无 accepted、无 prompt",
     "run": run_goal_finished_409},
    {"name": "goal_post_stale_202", "desc": "A 迟到 202 对 B 完全 no-op（draft/banner/bar 保留、无额外 GET B）",
     "run": run_goal_post_stale_202},
    {"name": "goal_post_stale_409", "desc": "A 迟到 409 对 B 完全 no-op", "run": run_goal_post_stale_409},
    {"name": "goal_continue_command", "desc": "/goal continue 参数（空/10r/t/裸数字/k/m/b 大小写）→ 正确 POST body + 无效原因 + 帮助口径 + 排队回执",
     "run": run_goal_continue_command},
    {"name": "goal_continuation_ui", "desc": "GoalBar/面板常显续跑状态（off/armed/waiting/stopped、预算/不限/原因）、/goal 一致、SSE 直传、旧服务不误报",
     "run": run_goal_continuation_ui},
    {"name": "goal_continuation_stale", "desc": "慢 GET/snapshot/切会话不覆盖较新续跑状态",
     "run": run_goal_continuation_stale},
    {"name": "goal_continuation_mobile", "desc": "390px 窄屏续跑状态换行可读且目标正文仍可展开",
     "viewport": {"width": 390, "height": 800}, "run": run_goal_continuation_mobile},
    {"name": "goal_null_stopped_get", "desc": "GET goal:null + continuation.stopped 同响应不被 goal 更新吞掉、bar 可见并显示停止原因；旧 GET 不覆盖新 live",
     "run": run_goal_null_stopped_get},
    {"name": "goal_history_continuation", "desc": "历史 goal_continuation 条目渲染可读 notice（非未知 JSON）",
     "run": run_goal_history_continuation},
    {"name": "goal_continuation_reconnect", "desc": "新连接 snapshot/replay 用新 stopped 覆盖旧缓存 armed；同连接早期 snapshot 不覆盖新 live；缺失基线用 GET 对账",
     "run": run_goal_continuation_reconnect},
    {"name": "goal_continue_timing", "desc": "SSE 比 POST 202 回执早仍升级已开启；跨会话迟到 202/旧会话 SSE 对 B no-op",
     "run": run_goal_continue_timing},
    {"name": "goal_crossgen_old_get", "desc": "实际 bootstrap 无 continuation + 跨代在途旧 GET：新连接发当前 GET，旧 GET armed 不覆盖 stopped",
     "run": run_goal_crossgen_old_get},
    {"name": "goal_receipt_attribution", "desc": "GET/快照/replay 不是 continue 应用凭证；真 live 才升级；重复预算；迟到 202 不清较新输入",
     "run": run_goal_receipt_attribution},
]
