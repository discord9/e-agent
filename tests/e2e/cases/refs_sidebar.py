#!/usr/bin/env python3
"""侧边栏链接行用例：状态点是「最后一次已知状态」，不因观测过期掉色。

  * refs_sidebar —— 列表行 `refs[]` 带 `state` + `state_age_secs`：
                      - 两个 GitHub PR 渲染 `●47●23` 且两颗点都有颜色类
                        （ready / needs，不是 unknown 空心灰环）；
                      - 观测 185 秒的那条 tooltip 含「3 分钟前」，
                        5 秒的那条不含（60 秒内不写，避免每 2 秒变字）；
                      - 普通 link（非 PR/issue）不画点；
                      - 没有 refs 的行完全没有 `.tree-refs`。

回归背景：`GET /api/sessions` 只读 60 秒内的新鲜观测，所以侧边栏的每颗点在
会话打开约 60 秒后一起变灰（顶部胶囊保留自己的响应，看起来「顶部有色、侧边栏
掉色」）。颜色是最后一次观测，年龄只写进 tooltip。
"""
def S(id_, title, refs=None, parent=None, active=True, entry_count=2):
    d = {"id": id_, "model": "flash", "role": "main", "status": "Idle",
         "busy": False, "parent_session_id": parent, "title": title,
         "entry_count": entry_count, "created_at": "2026-01-01T00:00:00Z",
         "active": active}
    if refs is not None:
        d["refs"] = refs
    return d


# 一条观测于 185 秒前（= 3 分钟前，早已超过 60 秒的芯片窗口）、一条 5 秒前、
# 一条普通链接（非 PR/issue，不进这一行）。
REFS = [
    {"url": "https://github.com/acme/widget/pull/47", "label": "acme/widget#47",
     "short": "#47", "kind": "pr", "state": "ready", "state_age_secs": 185},
    {"url": "https://github.com/acme/widget/pull/23", "label": "acme/widget#23",
     "short": "#23", "kind": "pr", "state": "needs", "state_age_secs": 5},
    {"url": "https://gitlab.example.com/acme/widget/-/merge_requests/9",
     "label": "gitlab.example.com/acme/widget#9", "short": "acme/widget#9",
     "kind": "link", "state": "open", "state_age_secs": 185},
]

SESSIONS = [
    S("refs-old", "带链接的会话", refs=REFS),
    S("refs-none", "没有链接的会话"),
]


async def run_refs_sidebar(c):
    c.sessions = SESSIONS
    await c.start()
    await c.open_sidebar()
    tree = c.page.locator("#sidebarTree")
    row = tree.locator(".tree-row", has_text="带链接的会话").first
    await row.wait_for(state="visible", timeout=5000)

    line = row.locator(".tree-refs")
    c.check("带链接的行渲染一条 .tree-refs",
            await line.count() == 1, "")

    # ---------- 编号：●47●23（普通 link 不画） ----------
    numbers = await line.locator(".tree-ref-n").all_text_contents()
    c.check("只画 GitHub PR/issue 的编号：●47●23",
            numbers == ["47", "23"], str(numbers))
    c.check("行内纯文本就是 4723（点不带文字）",
            (await line.text_content()).strip() == "4723",
            repr(await line.text_content()))

    # ---------- 颜色：两颗点都是状态色，不是 unknown 空心灰环 ----------
    dots = line.locator(".tree-ref-dot")
    n_dots = await dots.count()
    c.check("两颗点（第三条 link 不画点）", n_dots == 2, f"dots={n_dots}")
    classes = [await dots.nth(i).get_attribute("class") for i in range(n_dots)]
    c.check("两颗点都带状态颜色类且都不是 unknown",
            all(cls and "unknown" not in cls for cls in classes)
            and "ready" in (classes[0] or "") and "needs" in (classes[1] or ""),
            str(classes))
    # 颜色不是只有 class：真渲染出来才有色（unknown 是透明的空心环）。
    fills = [await dots.nth(i).evaluate(
        "el => { const s = getComputedStyle(el); return s.backgroundColor + '|' + s.boxShadow; }")
        for i in range(n_dots)]
    c.check("两颗点真的上了色（背景不透明、不是 unknown 的空心环）",
            all(not f.startswith("rgba(0, 0, 0, 0)") for f in fills),
            str(fills))

    # ---------- tooltip：过期那条约写出年龄，新鲜那条不写 ----------
    items = line.locator(".tree-ref")
    tips = [await items.nth(i).get_attribute("title") for i in range(await items.count())]
    c.check("过期的 #47 tooltip 含「3 分钟前」",
            len(tips) == 2 and "3 分钟前" in (tips[0] or ""), str(tips))
    c.check("新鲜的 #23 tooltip 不写分钟数（60 秒内不写，避免每 2 秒变字）",
            len(tips) == 2 and "分钟前" not in (tips[1] or ""), str(tips))
    c.check("#47 的 tooltip 仍以完整编号开头",
            len(tips) == 2 and (tips[0] or "").startswith("#47"), str(tips))

    # ---------- 没有 refs 的行：没有链接行 ----------
    plain = tree.locator(".tree-row", has_text="没有链接的会话").first
    c.check("没有 refs 的行不出现 .tree-refs",
            await plain.count() == 1 and await plain.locator(".tree-refs").count() == 0, "")


CASES = [
    {"name": "refs_sidebar", "desc": "侧边栏链接行：最后一次已知状态不掉色 + 年龄进 tooltip",
     "run": run_refs_sidebar},
]
