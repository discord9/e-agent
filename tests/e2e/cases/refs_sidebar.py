#!/usr/bin/env python3
"""侧边栏链接行用例：状态点是「最后一次已知状态」，年龄按渲染时刻现算。

  * refs_sidebar_marks —— 列表行 `refs[]` 带 `state` + `state_age_secs`：
      - 三个 GitHub PR 渲染 `●47●23●31`，每颗点都有状态类（ready / open+blocked /
        approved，不是 unknown 空心灰环）；普通 link（非 PR/issue）不画点；
      - 观测 185 秒那条 tooltip 含「3 分钟前」，且**不含**「上次观测」；
      - 观测 5 秒那条不写分钟数（60 秒内不写，避免每 2 秒变字）；
      - 观测 400 秒那条仍然有色，但带 `stale`（轻微降透明度）且 tooltip 写
        「上次观测 · 6 分钟前」；
      - 没有 refs 的行完全没有 `.tree-refs`。

  * refs_sidebar_live_age —— 年龄是**渲染时**算的，且不进树签名：
      - 全量响应给 age=5 的链接，之后紧凑轮询**不返回**它：把注入时钟推进
        120 秒后，它的 tooltip 必须自己变成「2 分钟前」（响应里的相对秒数不会
        再被送来，冻结的 5 秒会一直是「没有分钟数」）；
      - 同一轮里另一条链接的 `state_age_secs` 从 5 变 70（跨过一分钟桶），树
        不应该重建：两条链接行还是原来那两个 DOM 节点（年龄只改 title/class）。

为什么这两条放在 e2e：它们要的是**真实产品链路**——mock 的 `/api/sessions`
响应经过会话缓存合并、侧边栏树渲染、逐轮轮询，才谈得上「没被返回的行不重置」
和「只改 title 不重建树」。时钟通过 `window.__eagentRefClock` 注入（`sessions.js`
的 sidebarRefNow 测试缝），因为真实等 60/300 秒既慢又不稳。

回归背景：`GET /api/sessions` 只读 60 秒内的新鲜观测，所以侧边栏的每颗点在会话
打开约 60 秒后一起变灰（顶部胶囊保留自己的响应，看起来「顶部有色、侧边栏掉
色」）。颜色是最后一次观测，年龄只写进 tooltip。
"""
import json


def S(id_, title, refs=None, parent=None, active=True, entry_count=2):
    d = {"id": id_, "model": "flash", "role": "main", "status": "Idle",
         "busy": False, "parent_session_id": parent, "title": title,
         "entry_count": entry_count, "created_at": "2026-01-01T00:00:00Z",
         "active": active}
    if refs is not None:
        d["refs"] = refs
    return d


def REF(number, state, age, kind="pr", blocked=False):
    row = {"url": "https://github.com/acme/widget/pull/%d" % number,
           "label": "acme/widget#%d" % number, "short": "#%d" % number,
           "kind": kind, "state": state, "state_age_secs": age}
    # 第二根轴：`blocked` 为 true 时饼的右半多一块橙色（false 由服务端省略）。
    if blocked:
        row["blocked"] = True
    return row


# 观测年龄：185 秒（3 分钟前）、5 秒（不写）、400 秒（超过 5 分钟 → stale）。
MARKS = [REF(47, "ready", 185), REF(23, "open", 5, blocked=True),
         REF(31, "approved", 400),
         # 普通链接：非 PR/issue，不进这一行（没有编号、也没有点）。
         {"url": "https://gitlab.example.com/acme/widget/-/merge_requests/9",
          "label": "gitlab.example.com/acme/widget#9", "short": "acme/widget#9",
          "kind": "link", "state": "open", "state_age_secs": 400}]

# 计时用：权威全量里这三条链接都是 age=5。紧凑轮询**不返回**「计时的会话」
# （它的观测时刻必须保留、继续变老），而「翻分钟的会话」和「同链接的会话」会
# 带着 age=70 回来（前者跨过一分钟桶，后者和「计时的会话」**同一个 URL**：
# 观测时刻属于「这一行」，不能按裸 URL 共享）。
TIMED = [REF(32, "open", 5)]
CROSSING = [REF(33, "ready", 5)]
SAMEDUP = [REF(32, "open", 5)]   # 和 TIMED 完全同 URL，另一条行
# 状态会变的那一行：权威全量给 READY/400s（老且 stale），紧凑窗口改成
# OPEN+blocked/5s，再下一轮窗口把它整个省略——它必须保持 OPEN+blocked（用它
# 自己的观测时刻），不能退回底本里的 READY。
FLAKY_READY = [REF(34, "ready", 400)]
FLAKY_OPEN = [REF(34, "open", 5, blocked=True)]

SESSIONS = [
    S("refs-marks", "带链接的会话", refs=MARKS),
    S("refs-none", "没有链接的会话"),
    S("refs-timed", "计时的会话", refs=TIMED),
    S("refs-crossing", "翻分钟的会话", refs=CROSSING),
    S("refs-sameurl", "同链接的会话", refs=SAMEDUP),
    S("refs-flaky", "改状态的会话", refs=FLAKY_READY),
]

TOTALS = {"roots": 6, "archived": 0, "historical_children": 0, "all": 6}


async def run_refs_sidebar(c):
    # 三个阶段：
    #   1) authoritative：裸数组（权威全量）→ 建立全量底本，每条链接都带
    #      自己的 state_age_secs。
    #   2) window-a：紧凑响应带回「翻分钟的会话」「同链接的会话」（年龄都变老）
    #      和「改状态的会话」（state READY→OPEN+blocked）；「计时的会话」不再被返回
    #      （它的观测时刻必须保留、继续变老），哪怕「同链接的会话」返回的是
    #      **同一个 URL**——共用 URL 做键就会把它的年龄顶成 70 秒。
    #   3) window-b：紧凑响应把「改状态的会话」整个省略：它必须还是 OPEN+blocked
    #      （窗口行写回了全量底本），而不是退回底本里的 READY。
    phase = {"value": "authoritative"}
    clock = {"t": 1000}

    def sessions_payload():
        if phase["value"] == "authoritative":
            return SESSIONS
        rows = [
            S("refs-crossing", "翻分钟的会话", refs=[REF(33, "ready", 70)]),
            S("refs-sameurl", "同链接的会话", refs=[REF(32, "open", 70)]),
        ]
        if phase["value"] == "window-a":
            rows.append(S("refs-flaky", "改状态的会话", refs=FLAKY_OPEN))
        return {"partial": True, "totals": TOTALS, "child_counts": {}, "summaries": {},
                "sessions": rows}

    c.sessions = sessions_payload
    # 注入可控单调时钟：所有观测时刻都按 T 记录，年龄 = now - observed_at。
    await c.page.add_init_script(
        "window.__eagentT = 1000; window.__eagentRefClock = () => window.__eagentT;")
    await c.start()
    await c.open_sidebar()
    tree = c.page.locator("#sidebarTree")

    # ---------- 一、状态色 + 年龄文案（含 stale） ----------
    row = tree.locator(".tree-row", has_text="带链接的会话").first
    await row.wait_for(state="visible", timeout=5000)
    line = row.locator(".tree-refs")
    c.check("带链接的行渲染一条 .tree-refs", await line.count() == 1, "")

    numbers = await line.locator(".tree-ref-n").all_text_contents()
    c.check("只画 GitHub PR/issue 的编号：●47●23●31",
            numbers == ["47", "23", "31"], str(numbers))
    c.check("行内纯文本就是 472331（点不带文字）",
            (await line.text_content()).strip() == "472331",
            repr(await line.text_content()))

    dots = line.locator(".tree-ref-dot")
    n_dots = await dots.count()
    c.check("三颗点（普通 link 不画点）", n_dots == 3, f"dots={n_dots}")
    classes = [await dots.nth(i).get_attribute("class") for i in range(n_dots)]
    c.check("三颗点都带状态颜色类且都不是 unknown",
            n_dots == 3 and all(cls and "unknown" not in cls for cls in classes)
            and "ready" in (classes[0] or "") and "open" in (classes[1] or "")
            and "blocked" in (classes[1] or "")
            and "approved" in (classes[2] or ""), str(classes))
    # 两轴：填色 = 芯（实心/空心），第二轴 = 橙块。open 是空心（透明背景 +
    # ::before 一圈 1.5px 蓝环带），ready/approved 是实心；open + blocked 还要有
    # ::after 上右半块 #d97706 的 conic-gradient。
    styles = [await dots.nth(i).evaluate(
        "el => { const s = getComputedStyle(el); return s.backgroundColor + '|' + s.opacity + '|' + getComputedStyle(el, '::before').borderTopColor + '|' + getComputedStyle(el, '::after').backgroundImage; }")
        for i in range(n_dots)]
    bg = [f.split("|")[0] for f in styles]
    c.check("ready/approved 实心、open 空心（透明背景 + 蓝环带）—— 都不是 unknown 的灰环",
            bg[0] == "rgb(133, 153, 0)" and bg[2] != "rgba(0, 0, 0, 0)"
            and bg[1] == "rgba(0, 0, 0, 0)" and styles[1].split("|")[2] == "rgb(38, 139, 210)",
            str(styles))
    c.check("open + blocked 在 ::after 上画出右半块 #d97706 的橙块",
            "conic-gradient" in styles[1].split("|")[3]
            and "rgb(217, 119, 6)" in styles[1].split("|")[3],
            str(styles))
    c.check("超过 5 分钟那颗点带 stale 类（颜色保留、只是调淡）",
            n_dots == 3 and "stale" in (classes[2] or "")
            and "stale" not in (classes[0] or "") and "stale" not in (classes[1] or ""),
            str(classes))
    c.check("stale 只降透明度，不换颜色",
            float(styles[2].split("|")[1]) < float(styles[1].split("|")[1])
            and bg[2] == "rgb(38, 139, 210)", str(styles))

    items = line.locator(".tree-ref")
    tips = [await items.nth(i).get_attribute("title") for i in range(await items.count())]
    c.check("过期的 #47 tooltip 含「3 分钟前」且不写「上次观测」",
            len(tips) == 3 and "3 分钟前" in (tips[0] or "") and "上次观测" not in (tips[0] or ""),
            str(tips))
    c.check("新鲜的 #23 tooltip 不写分钟数（60 秒内不写，避免每 2 秒变字）",
            len(tips) == 3 and "分钟前" not in (tips[1] or ""), str(tips))
    c.check("超过 5 分钟的 #31 tooltip 写成「上次观测 · 6 分钟前」",
            len(tips) == 3 and "上次观测" in (tips[2] or "") and "6 分钟前" in (tips[2] or ""),
            str(tips))
    c.check("#47 的 tooltip 仍以完整编号开头",
            len(tips) == 3 and (tips[0] or "").startswith("#47"), str(tips))

    plain = tree.locator(".tree-row", has_text="没有链接的会话").first
    c.check("没有 refs 的行不出现 .tree-refs",
            await plain.count() == 1 and await plain.locator(".tree-refs").count() == 0, "")

    # ---------- 一之二、权威全量里的 READY/400s ----------
    flaky = tree.locator(".tree-row", has_text="改状态的会话").first
    flaky_ref = flaky.locator(".tree-ref").first
    await flaky_ref.wait_for(state="attached", timeout=5000)
    flaky_dot = flaky_ref.locator(".tree-ref-dot")
    c.check("权威全量：改状态的会话是 ready + stale（400 秒）",
            "ready" in (await flaky_dot.get_attribute("class") or "")
            and "stale" in (await flaky_dot.get_attribute("class") or "")
            and "上次观测" in (await flaky_ref.get_attribute("title") or ""),
            str(await flaky_dot.get_attribute("class")) + " | "
            + str(await flaky_ref.get_attribute("title")))

    # ---------- 二、年龄现算 + 只改 title 不重建树 ----------
    timed = tree.locator(".tree-row", has_text="计时的会话").first
    crossing = tree.locator(".tree-row", has_text="翻分钟的会话").first
    timed_ref = timed.locator(".tree-ref").first
    crossing_ref = crossing.locator(".tree-ref").first
    await timed_ref.wait_for(state="attached", timeout=5000)
    c.check("计时行初始 age=5：tooltip 不写分钟数",
            "分钟前" not in (await timed_ref.get_attribute("title") or ""),
            await timed_ref.get_attribute("title") or "")

    # 时钟推进 120 秒 + 切到紧凑轮询：「计时的会话」不再被返回，
    # 「翻分钟的会话」age 5→70，「同链接的会话」（同一个 #32 URL）也被返回成 70，
    # 「改状态的会话」READY→OPEN+blocked。
    clock["t"] = 1120
    await c.page.evaluate("window.__eagentT = 1120; true")
    phase["value"] = "window-a"

    # #32 的观测时刻还是 995：现在应显示「2 分钟前」——它根本没被重新返回过。
    # 而同一个 URL 的另一行（同链接的会话）被重新返回成 70 秒：两条行各有自己的
    # 观测时刻，不能互相顶掉。
    same_ref = tree.locator(".tree-row", has_text="同链接的会话").first.locator(".tree-ref").first
    await same_ref.wait_for(state="attached", timeout=5000)
    await c.page.wait_for_function("""() => {
      const rows = [...document.querySelectorAll('#sidebarTree .tree-row')];
      const ref = (label) => {
        const row = rows.find((r) => r.textContent.includes(label));
        return row && row.querySelector('.tree-ref');
      };
      const timed = ref('计时的会话'), crossing = ref('翻分钟的会话'), same = ref('同链接的会话');
      const flakyRow = rows.find((r) => r.textContent.includes('改状态的会话'));
      const flakyDot = flakyRow && flakyRow.querySelector('.tree-ref-dot');
      return !!timed && !!crossing && !!same && !!flakyDot
        && (timed.title || '').includes('2 分钟前')
        && (crossing.title || '').includes('1 分钟前')
        && (same.title || '').includes('1 分钟前')
        && (flakyDot.className || '').includes('open')
        && (flakyDot.className || '').includes('blocked')
        && !(flakyDot.className || '').includes('stale');
    }""", timeout=15000)
    c.check("紧凑轮询没返回的链接：年龄自己长大（2 分钟前），不是冻结的 5 秒",
            "2 分钟前" in (await timed_ref.get_attribute("title") or ""),
            await timed_ref.get_attribute("title") or "")
    c.check("被重新返回的链接用新年龄（age 70 → 1 分钟前）",
            "1 分钟前" in (await crossing_ref.get_attribute("title") or ""),
            await crossing_ref.get_attribute("title") or "")
    c.check("同一 URL 的另一行有自己的观测时刻（它被返回成 70 秒，不顶替 125 秒那一行）",
            "1 分钟前" in (await same_ref.get_attribute("title") or "")
            and "2 分钟前" in (await timed_ref.get_attribute("title") or ""),
            "same=" + str(await same_ref.get_attribute("title"))
            + " timed=" + str(await timed_ref.get_attribute("title")))
    # 记住这一刻的节点：下一轮只有「年龄 + 一条行被省略」，树必须原样保留。
    await c.page.evaluate("""() => {
      window.__kept = [...document.querySelectorAll('#sidebarTree .tree-row')]
        .filter((r) => r.textContent.includes('计时的会话')
                    || r.textContent.includes('翻分钟的会话')
                    || r.textContent.includes('改状态的会话'))
        .map((r) => r.querySelector('.tree-ref'));
    }""")
    c.check("（准备）三条链接的节点已记录",
            await c.ev("Array.isArray(window.__kept) && window.__kept.length === 3"),
            str(await c.ev("window.__kept && window.__kept.length")))

    # ---- 第三阶段：紧凑响应把「改状态的会话」整个省略 ----
    # 它的 refs 已经写回全量底本（OPEN+blocked/5s），所以这里必须还是它，年龄按它
    # 自己的观测时刻算（2 秒后 ≈ 7 秒：不写分钟数，也不 stale），而不是退回底本
    # 里的 READY/400s。
    clock["t"] = 1122
    await c.page.evaluate("window.__eagentT = 1122; true")
    phase["value"] = "window-b"
    await c.page.wait_for_function("""() => {
      const rows = [...document.querySelectorAll('#sidebarTree .tree-row')];
      const row = rows.find((r) => r.textContent.includes('改状态的会话'));
      const dot = row && row.querySelector('.tree-ref-dot');
      const item = row && row.querySelector('.tree-ref');
      if (!dot || !item) return false;
      return (dot.className || '').includes('open')
        && (dot.className || '').includes('blocked')
        && !(dot.className || '').includes('ready')
        && !(dot.className || '').includes('stale')
        && !(item.title || '').includes('分钟前');
    }""", timeout=15000)
    flaky_class = await flaky_dot.get_attribute("class")
    flaky_title = await flaky_ref.get_attribute("title")
    c.check("紧凑窗口改过的状态写回了全量底本：该行退出窗口后仍是 open+blocked（不是 ready）",
            "open" in (flaky_class or "") and "blocked" in (flaky_class or "")
            and "ready" not in (flaky_class or ""),
            str(flaky_class))
    c.check("…并且用它自己的观测时刻（≈7 秒：无分钟数、不再 stale）",
            "分钟前" not in (flaky_title or "") and "stale" not in (flaky_class or ""),
            str(flaky_title) + " | " + str(flaky_class))
    c.check("年龄变化不重建树：三个 .tree-ref 节点仍是原来的 DOM 节点",
            await c.ev("window.__kept.every((n) => n && n.isConnected)"),
            str(await c.ev("window.__kept.map((n) => !!(n && n.isConnected))")))
    c.check("整行节点也没被替换（滚动/展开状态不受年龄影响）",
            await c.ev("window.__kept.every((n) => n && n.isConnected"
                       " && n.closest('.tree-row'))"),
            "")


CASES = [
    {"name": "refs_sidebar", "desc": "侧边栏链接行：最后已知状态不掉色 + 渲染时现算年龄（含 stale）+ 年龄不进树签名",
     "run": run_refs_sidebar},
]
