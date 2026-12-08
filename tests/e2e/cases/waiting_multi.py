#!/usr/bin/env python3
"""阻塞式 WaitingInput 的「一问一卡」用例（一次问多个问题）。

  * waiting_multi —— 一个 `WaitingInput` 状态帧带两个问题：每问渲染一张卡
    （题干 + 它自己的选项/输入框），点选项只填这张卡不提交；少答一处时提交
    按钮 disabled；两处都答完才允许一次提交，POST body 是结构化的
    `{answers:[{id,text}...], call_id}`（不再借 `text` 字段）。
"""
import json

import common


async def run_waiting_multi(c):
    c.sessions = [
        {"id": "wait-multi", "title": "多问题会话", "status": "WaitingInput",
         "entry_count": 1, "active": True, "busy": False},
    ]
    c.sse_body = (
        'event: status\ndata: {"status":"WaitingInput","call_id":"call-multi",'
        '"questions":[{"id":"region","prompt":"部署到哪个区域？","free_text":true,'
        '"options":[{"id":"cn-east","label":"华东"},{"id":"cn-north","label":"华北"}]},'
        '{"id":"window","prompt":"什么时候上线？"}]}\n\n'
    )

    # 第一次提交被拒（409），第二次才接受：4xx 之后卡片必须仍可编辑，否则纯
    # 文本卡只能原样重发同一条错误答案。
    attempts = {"n": 0}

    async def prompt_handler(route, url, method):
        body = route.request.post_data or ""
        c.records["prompt"].append((url, body))
        attempts["n"] += 1
        if attempts["n"] == 1:
            return await route.fulfill(status=409, content_type="text/plain",
                                       body="input request already answered")
        return await route.fulfill(status=202, content_type="application/json", body="{}")

    c.extra_handlers.append((
        lambda url, method: method == "POST" and url.endswith("/prompt"),
        prompt_handler,
    ))

    await c.start()
    await c.open_sidebar()
    await c.page.locator("#sidebarTree .tree-row", has_text="多问题会话").first \
        .locator(".tree-id").click()
    await c.page.wait_for_function("() => state.status === 'WaitingInput'")

    cards = c.page.locator("#waitingInputQuestions .pending-question-card")
    prompts = await c.page.locator("#waitingInputQuestions .waiting-input-question").all_text_contents()
    c.check("一问一卡：两个问题渲染两张卡",
            await cards.count() == 2 and prompts == ["部署到哪个区域？", "什么时候上线？"],
            "%s / %s" % (await cards.count(), prompts))

    region = cards.nth(0)
    window = cards.nth(1)
    c.check("每张卡带自己的作答控件",
            await region.locator(".pending-question-option").count() == 2
            and await region.locator(".pending-question-input").count() == 1
            and await window.locator(".pending-question-input").count() == 1
            and await window.locator(".pending-question-option").count() == 0, "")

    send = c.page.locator("#sendBtn")
    c.check("少答一处时提交按钮 disabled",
            await send.is_disabled() and await send.text_content() == "提交全部回答",
            await send.text_content())
    c.check("多问时 composer 不作答", await c.page.locator("#promptInput").is_disabled(), "")

    # 点选项只填这一张卡，绝不提交（其余问题还没答）。
    await region.locator(".pending-question-option").first.click()
    c.check("点选项只填卡片不提交",
            await send.is_disabled() and c.records["prompt"] == []
            and "chosen" in (await region.locator(".pending-question-option").first.get_attribute("class") or ""),
            "%s %s" % (await send.is_disabled(), c.records["prompt"]))

    # 选中态必须是看得见的：只看 class 会在"只改了边框色、和 hover 分不出"
    # 的回归里照样变绿，所以这里比的是 computed style 与无障碍状态。先把指针
    # 移开——否则量到的是 :hover，选中态会被 hover 掩盖（这正是第一版修复的
    # 失败原因）。
    await c.page.mouse.move(0, 0)
    chosen_style = await region.locator(".pending-question-option").first.evaluate(
        "el => { const s = getComputedStyle(el);"
        " return {bg: s.backgroundColor, color: s.color, shadow: s.boxShadow,"
        " weight: s.fontWeight, mark: getComputedStyle(el, \"::before\").content}; }")
    other_style = await region.locator(".pending-question-option").nth(1).evaluate(
        "el => { const s = getComputedStyle(el);"
        " return {bg: s.backgroundColor, color: s.color, shadow: s.boxShadow}; }")
    c.check("选中项有可见高亮（填充/文字/内环/勾号，和未选中项不同）",
            chosen_style["bg"] != other_style["bg"]
            and chosen_style["shadow"] != other_style["shadow"]
            and "✓" in (chosen_style["mark"] or "")
            and await region.locator(".pending-question-option").first.get_attribute("aria-pressed") == "true"
            and await region.locator(".pending-question-option").nth(1).get_attribute("aria-pressed") == "false",
            "%s vs %s" % (chosen_style, other_style))

    # 填写自由文本即放弃刚点选的选项：高亮和 aria 都要退回未选中。
    await region.locator(".pending-question-input").fill("自己写一个")
    c.check("输入自由文本后选中态清除",
            "chosen" not in (await region.locator(".pending-question-option").first.get_attribute("class") or "")
            and await region.locator(".pending-question-option").first.get_attribute("aria-pressed") == "false", "")
    await region.locator(".pending-question-input").fill("")
    await region.locator(".pending-question-option").first.click()

    # 第二张卡还空着：按钮仍然 disabled，回车也不会提交半份答案。
    await window.locator(".pending-question-input").press("Enter")
    c.check("只填一张卡仍不可提交",
            await send.is_disabled() and c.records["prompt"] == [],
            "%s %s" % (await send.is_disabled(), c.records["prompt"]))

    await window.locator(".pending-question-input").fill("明天上午")
    c.check("所有卡答完才可提交", await send.is_enabled(), "")

    # 第一次提交：409（被另一端抢先）。
    await send.click()
    await c.page.wait_for_function("() => !document.getElementById('waitingInputError').hidden")
    c.check("4xx 后错误可见、卡片仍可编辑",
            "HTTP 409" in (await c.page.locator("#waitingInputError").text_content())
            and await window.locator(".pending-question-input").is_editable(),
            await c.page.locator("#waitingInputError").text_content())
    bodies = [json.loads(body) for _, body in c.records["prompt"]]
    c.check("提交的 body 是 {answers:[{id,text}...], call_id}",
            bodies == [{"answers": [{"id": "region", "text": "cn-east"},
                                    {"id": "window", "text": "明天上午"}],
                        "call_id": "call-multi"}],
            repr(bodies))

    # 改写文本后再提交：第二次 POST 必须是改后的值（不是原样重发）。
    await window.locator(".pending-question-input").fill("改过的答案")
    await send.click()
    await c.page.wait_for_function("() => (state.waitingSubmit || {}).accepted === true")
    retried = [json.loads(body) for _, body in c.records["prompt"]]
    c.check("4xx 后改写文本再提交：第二次 POST 是改后的值",
            len(retried) == 2 and retried[1] == {
                "answers": [{"id": "region", "text": "cn-east"},
                            {"id": "window", "text": "改过的答案"}],
                "call_id": "call-multi"},
            repr(retried))
    c.check("提交后按钮显示已回答且不可再点",
            await send.text_content() == "已回答" and await send.is_disabled(), "")


CASES = [
    {"name": "waiting_multi", "desc": "一次问多个问题：一问一卡，全部答完才一次提交 answers",
     "run": run_waiting_multi},
]
