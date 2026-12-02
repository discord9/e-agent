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

    # 第二张卡还空着：按钮仍然 disabled，回车也不会提交半份答案。
    await window.locator(".pending-question-input").press("Enter")
    c.check("只填一张卡仍不可提交",
            await send.is_disabled() and c.records["prompt"] == [],
            "%s %s" % (await send.is_disabled(), c.records["prompt"]))

    await window.locator(".pending-question-input").fill("明天上午")
    c.check("所有卡答完才可提交", await send.is_enabled(), "")

    await send.click()
    await c.page.wait_for_function("() => (state.waitingSubmit || {}).accepted === true")
    bodies = [json.loads(body) for _, body in c.records["prompt"]]
    c.check("提交的 body 是 {answers:[{id,text}...], call_id}",
            bodies == [{"answers": [{"id": "region", "text": "cn-east"},
                                    {"id": "window", "text": "明天上午"}],
                        "call_id": "call-multi"}],
            repr(bodies))
    c.check("提交后按钮显示已回答且不可再点",
            await send.text_content() == "已回答" and await send.is_disabled(), "")


CASES = [
    {"name": "waiting_multi", "desc": "一次问多个问题：一问一卡，全部答完才一次提交 answers",
     "run": run_waiting_multi},
]
