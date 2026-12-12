#!/usr/bin/env python3
"""模型面板（models.toml）用例：勾选 → PUT / 去勾 → DELETE / 缺省保存。

全部走 route 拦截 mock 端点，断言发出去的请求与面板状态：
  * 勾选 provider 模型 -> PUT /api/models {scope, profile, model}（只带 model）
  * 去勾 -> DELETE /api/models/<URL-encoded profile>?scope=
  * 已定义 profile 显示来源标签；legacy（config.toml）来源只读
  * 保存 [defaults] -> PUT /api/model-defaults?scope=
  * 写成功后 /api/models 的自动补全缓存失效（下一次 /model 补全重新 GET）
"""
import json

import common

MODEL_ID = "deepseek-chat"
PROVIDER = "deepseek"
PROFILE = PROVIDER + "/" + MODEL_ID


def definitions(profile_source=None):
    """`GET /api/models/definitions` 的 mock 载荷：一个 provider + 一条定义。"""
    defs = []
    if profile_source:
        defs.append({"profile": PROFILE, "source": profile_source,
                     "fields": {"model": MODEL_ID}})
    defs.append({"profile": "p1/legacy", "source": "global-config",
                 "fields": {"model": "legacy-model"}})
    return {
        "definitions": defs,
        "defaults": {"global": None, "project": {"vision": False, "thinking": True}},
        "providers": [{"name": PROVIDER, "base_url": "http://mock/v1", "chatgpt": False}],
    }


async def run_models_panel(c):
    state = {"definitions": definitions(), "writes": [], "deletes": [],
             "defaults": [], "upstream": [], "definitions_calls": 0}

    def is_models_api(url, method):
        base = url.split("?")[0]
        return (base.endswith("/api/models/definitions")
                or base.endswith("/api/models")
                or "/api/models/" in base
                or base.endswith("/api/model-defaults")
                or "/api/providers/" in base and base.endswith("/models"))

    async def handler(route, url, method):
        """Handles one models API request; returns True when fulfilled."""
        base = url.split("?")[0]
        if base.endswith("/api/models/definitions"):
            state["definitions_calls"] += 1
            await route.fulfill(status=200, content_type="application/json",
                                body=json.dumps(state["definitions"]))
            return True
        if base.endswith("/api/models") and method == "PUT":
            body = json.loads(route.request.post_data or "{}")
            state["writes"].append(body)
            state["definitions"] = definitions("project-models")
            await route.fulfill(status=200, content_type="application/json",
                                body=json.dumps({"profile": body.get("profile"),
                                                 "source": "project-models",
                                                 "effective_source": "project-models"}))
            return True
        if "/api/models/" in base and method == "DELETE":
            state["deletes"].append(url)
            state["definitions"] = definitions()
            await route.fulfill(
                status=200, content_type="application/json",
                body=json.dumps({"deleted_from": "project-models",
                                 "effective_source_after": None}))
            return True
        if base.endswith("/api/model-defaults") and method == "PUT":
            state["defaults"].append((url, json.loads(route.request.post_data or "{}")))
            await route.fulfill(status=200, content_type="application/json",
                                body=json.dumps({"source": "project",
                                                 "defaults": {"vision": True}}))
            return True
        if "/api/providers/" in base and base.endswith("/models"):
            state["upstream"].append(url)
            await route.fulfill(
                status=200, content_type="application/json",
                body=json.dumps({"data": [{"id": MODEL_ID}, {"id": "deepseek-reasoner"}]}))
            return True
        return False

    async def dispatch(route, url, method):
        if await handler(route, url, method):
            return None
        return await route.fulfill(status=404, content_type="application/json", body="{}")

    c.extra_handlers = [(is_models_api, dispatch)]
    await c.start(wait_rows=0)

    # 打开面板：按钮存在、点开后加载定义与上游列表
    c.check("顶部有「模型」按钮", await c.page.locator("#modelsPopoverBtn").count() == 1)
    await c.page.click("#modelsPopoverBtn")
    await c.page.wait_for_selector("#modelsPopover:not([hidden])", timeout=4000)
    await c.page.wait_for_function(
        "() => document.querySelectorAll('#modelsProviderList input[type=checkbox]').length >= 2",
        timeout=5000)
    c.check("面板按 provider 分组列出 /models 的每个 id",
            await c.page.locator('#modelsProviderList input[data-profile="%s"]' % PROFILE).count() == 1)
    c.check("legacy 来源只读并标注手动迁移",
            await c.page.locator('#modelsDefinitionList .models-definition-row[data-profile="p1/legacy"]').count() == 1
            and "手动迁移" in await c.page.locator('#modelsDefinitionList').inner_text())

    # 先把 /model 自动补全缓存填充起来（真实流程里输入 /model 时发生），
    # 之后写成功必须把它清空。
    await c.ev("loadModelProfiles().then(() => true)")
    cached_before = await c.ev("modelProfileCache !== null")
    c.check("/model 补全缓存已填充（失效断言的前提）", bool(cached_before))

    # 勾选 -> PUT {scope, profile, model}
    box = c.page.locator('#modelsProviderList input[data-profile="%s"]' % PROFILE)
    await box.check()
    await c.page.wait_for_function(
        "() => document.querySelectorAll('#modelsDefinitionList .models-definition-row').length >= 2",
        timeout=5000)
    c.check("勾选发出 PUT /api/models（只带 model）",
            len(state["writes"]) == 1
            and state["writes"][0].get("profile") == PROFILE
            and state["writes"][0].get("model") == MODEL_ID
            and state["writes"][0].get("scope") == "project"
            and set(state["writes"][0].keys()) == {"scope", "profile", "model"},
            str(state["writes"]))
    c.check("勾选后定义列表出现该 profile（来源标签 = 项目 models.toml）",
            PROFILE in await c.page.locator("#modelsDefinitionList").inner_text()
            and "项目 models.toml" in await c.page.locator("#modelsDefinitionList").inner_text())

    # 去勾 -> DELETE（URL-encoded，含 scope）
    await c.page.locator('#modelsProviderList input[data-profile="%s"]' % PROFILE).uncheck()
    await c.page.wait_for_function(
        "() => document.querySelectorAll('#modelsDefinitionList .models-definition-row').length === 1",
        timeout=5000)
    c.check("去勾发出 DELETE /api/models/<encoded>?scope=project",
            len(state["deletes"]) == 1
            and "deepseek%2Fdeepseek-chat" in state["deletes"][0]
            and "scope=project" in state["deletes"][0],
            str(state["deletes"]))
    c.check("去勾后该 profile 从列表消失",
            PROFILE not in await c.page.locator("#modelsDefinitionList").inner_text())

    # 缺省值保存 -> PUT /api/model-defaults?scope=
    await c.page.select_option("#modelsDefaultVision", "true")
    await c.page.fill("#modelsDefaultEffort", "max")
    await c.page.click("#modelsDefaultsSave")
    await c.page.wait_for_timeout(600)
    c.check("保存缺省值发出 PUT /api/model-defaults?scope=project",
            len(state["defaults"]) == 1
            and state["defaults"][0][0].endswith("/api/model-defaults?scope=project")
            and state["defaults"][0][1].get("vision") is True
            and state["defaults"][0][1].get("reasoning_effort") == "max",
            str(state["defaults"]))

    # 写成功后 /api/models 的自动补全缓存失效
    c.check("每次写成功后重新读取 definitions（缓存失效）",
            state["definitions_calls"] >= 3, str(state["definitions_calls"]))
    cleared = await c.ev("modelProfilePromise === null && modelProfileCache === null")
    c.check("写成功后自动补全缓存被清空（下一次 /model 补全重新请求）", bool(cleared))


CASES = [
    {
        "name": "models_panel",
        "desc": "模型面板：勾选 PUT / 去勾 DELETE / 缺省保存 / 来源标签",
        "run": run_models_panel,
    },
]
