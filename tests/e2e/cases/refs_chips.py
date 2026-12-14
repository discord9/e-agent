#!/usr/bin/env python3
"""标题栏胶囊（`.chat-refs` chips）用例：

  * refs_chips —— 会话打开的胶囊条 + 2 秒心跳 + 停止监视 + 浮层焦点 + 滚轮：

      1. 打开会话：`/refs` 里每条链接一个 chip；点类来自 `/refs/status`
         （ready 实心绿饼、open 空心蓝环带、draft 灰饼、open+blocked 空心蓝环带 +
         右半橙块、merged 紫饼）。断言的是**计算样式**（背景色 / `::before` 环带的
         边框色 / `::after` 的 conic-gradient），不是只看 class：`blocked` 为 true
         时 `::after` 必须画出含 `rgb(217, 119, 6)` 的 `conic-gradient`，而终态
         （merged）即使后端带 `blocked:true` 也不许画橙块（`::after` 背景 `none`）。
      2. 心跳：服务端缓存把某条链接从 `ready` 改成 `open + blocked` 后，下一拍
         （`GET /refs/status?cache_only=1`）胶囊的点、tooltip、**开着的浮层状态行**
         都要就地变 —— chip / 点 / 状态行仍是原来那几个 DOM 节点（重建会关掉浮层、
         把键盘用户踢出去）。同一拍里不许出现别的状态请求（无 `refresh=1`、无裸
         请求），打开会话的那一次裸请求之后全部是 `cache_only=1`。
      3. 停止监视：响应带 `watching:"stopped"` + `reason` → 点变 unknown（空心灰）、
         不再有 `blocked` 橙块、tooltip 与浮层只说停止原因、旧徽章（未解决评论）消失，
         旧的状态行/检查失败行一起撤掉。
      4. 浮层焦点：hover 打开浮层、把焦点放进浮层里的链接，走一拍心跳后
         `document.activeElement` 还是同一个节点（就地同步、行不重排）。
      5. 滚轮：胶囊条溢出时在条上 `mouse.wheel(0, 240)` 横向滚动 `scrollLeft` 增大；
         在 `.chat-ref-actions`（按钮行）上滚轮不动条带。
      6. 只有普通链接（无 PR/issue）的会话：一拍 `cache_only` 状态请求都不发
         （对照：同一窗口里 `/api/sessions` 确实轮询了 ≥2 次，心跳真的在跑）；
         普通链接的 chip 只印 URL 路径的最后一段（`web-ui` / `refs`），完整的
         `host/path` 留在浮层身份行、`aria-label` 和 `×` 的 tooltip 里。
      7. stack：一组**各自独立**的 chip —— `(⧉ 10811): (● 10803) -> (● 10804)`
         `-> (● 10691) -> (● 10810)`。stack 自己一颗（`.chat-ref-chip.stack`、
         自己的点），紧跟一个纯文本 `:`，之后每层一颗**真正的 PR chip**
         （`.chat-ref-chip.pr`、自己的 `data-ref-url`、自己的 `×`、链到 `/pull/N`），
         层间是纯文本 `→`。每一层都是这条会话真的链接（读到 stack 文档的 `layers`
         之后，前端对每一层各自 `POST /api/sessions/{id}/refs` 一次，已经在
         `refs` 里的不重复发），所以层 chip 的点来自 `/refs/status` 里**它自己那
         一条**，心跳改一层就只动那一颗。被关掉一层的 stack 里，stack 自己是
         `open + blocked`（空心蓝环带 + 右半橙块），层 chip 各自照常画自己的点。
      8. `[ref_abbr]`：配了简称的跨仓库仓库，它的 PR chip 正文印 `EE#123`、
         浮层身份行 / `aria-label` 仍是完整 `owner/repo#123`；一条跨仓库的简称
         stack（`EE⧉66`）的每一层同样是**真链接**，所以层 chip 直接印后端给的
         `EE#63 → EE#64`（`ref_short` 的答案），浮层身份行同样保留完整
         `owner/repo#63`。

为什么放在 e2e：这些断言要的是**真实产品链路** —— mock 的 `/refs`、`/refs/status`
响应经过胶囊渲染、`pollRound` 的 2 秒 tick、`applyChatRefStatus` 的就地同步，
才谈得上「同一个 DOM 节点」「浮层焦点不丢」「只发 cache_only」。计算样式更是只有
真实 Chromium 才算得出来。

回归背景：#52/#53 之后胶囊与侧边栏共用同一个 class builder
（`chat-ref-dot <state> [blocked] [stale]`）和同一次 2 秒 `cache_only` 心跳
（`GET /api/sessions/{id}/refs/status?cache_only=1`）。此前胶囊行为只有 GJS harness
和两个 gitignore 的临时驱动覆盖，套件里没有。
"""
import json
import time
from urllib.parse import parse_qs, urlparse

MAIN = "chips-main"     # 带状态链接 + 一串普通链接（后者顺便把条带撑到溢出）
PLAIN = "chips-plain"   # 只有普通链接：不该发任何 cache_only 请求

REPO = "https://github.com/acme/widget"
URL_A = REPO + "/pull/1"   # ready
URL_B = REPO + "/pull/2"   # open
URL_C = REPO + "/pull/3"   # draft
URL_D = REPO + "/pull/4"   # open + blocked（心跳后改成「停止监视」）
URL_E = REPO + "/pull/5"   # merged（后端仍说 blocked:true —— 终态不画橙块）
# stack：自己号空间里的对象。它画成一组 chip：stack 自己一颗、`:`、每层一颗
# PR chip（`(⧉ 10811): (● 10803) → (● 10804) → …`），层间是纯文本 `→`。
URL_S = REPO + "/stack/10811"   # 4 层全 draft → draft，不 blocked
URL_T = REPO + "/stack/10802"   # 有一层被关掉没合 → open + blocked（右半橙块）
STACK_LAYERS = [
    {"number": 10803, "state": "draft", "draft": True},
    {"number": 10804, "state": "draft", "draft": True},
    {"number": 10691, "state": "draft", "draft": True},
    {"number": 10810, "state": "draft", "draft": True},
]
BLOCKED_STACK_LAYERS = [
    {"number": 10797, "state": "open", "draft": False},
    {"number": 10798, "state": "closed", "draft": False},
    {"number": 10799, "state": "draft", "draft": True},
]
# 每一层在 `refs` 里的样子：一条普通的 PR 链接（canonical URL 就是
# `https://github.com/<owner>/<repo>/pull/<n>`）。前端读到 stack 的 layers 之后
# 自己 POST 出这些条目 —— mock 的 `/refs` 初始**不含**它们，链接请求因此可观察。
ALL_STACK_LAYERS = STACK_LAYERS + BLOCKED_STACK_LAYERS


def layer_url(number):
    return REPO + "/pull/%d" % number


def layer_ref(number):
    return {"url": layer_url(number), "kind": "pr",
            "label": "acme/widget#%d" % number, "short": "#%d" % number}

# 五条 PR + 两条 stack + 六条普通链接：普通链接只为把条带撑到溢出（滚轮用例），
# 没有状态也没有点。
# `[ref_abbr]`：服务端给配了简称的仓库返回 `short` = `EE#123`，`label` 仍是完整
# 身份（`owner/repo#123`）。它排在最后：前面的序/计数断言都按位置取值。
URL_EE = "https://github.com/GreptimeTeam/greptimedb-enterprise/pull/123"
# 跨仓库的简称 stack：层 PR 和 stack 在**同一个仓库**，所以层 chip 也带简称
# （`EE#63 → EE#64`）；同仓库的 stack（上面两条）仍是 `#10803 → …`。
URL_EE_STACK = "https://github.com/GreptimeTeam/greptimedb-enterprise/stack/66"
EE_STACK_LAYERS = [
    {"number": 63, "state": "open", "draft": False},
    {"number": 64, "state": "draft", "draft": True},
]

MAIN_REFS = [
    {"url": URL_A, "kind": "pr", "label": "acme/widget#1", "short": "#1"},
    {"url": URL_B, "kind": "pr", "label": "acme/widget#2", "short": "#2"},
    {"url": URL_C, "kind": "pr", "label": "acme/widget#3", "short": "#3"},
    {"url": URL_D, "kind": "pr", "label": "acme/widget#4", "short": "#4"},
    {"url": URL_E, "kind": "pr", "label": "acme/widget#5", "short": "#5"},
    {"url": URL_S, "kind": "stack", "label": "acme/widget\u29c910811", "short": "\u29c910811"},
    {"url": URL_T, "kind": "stack", "label": "acme/widget\u29c910802", "short": "\u29c910802"},
] + [
    # 普通链接（kind=link）：chip 上印的是 URL 路径的最后一段，`label` 仍是完整的
    # `host/path`（tooltip / 浮层用）。服务端就是这么算的
    # （`session_store::link_chip_short`），mock 照抄，别让夹具说一套、真后端说另一套。
    {"url": "https://docs.acme.dev/rfc/%02d-refs-chips" % n, "kind": "link",
     "label": "docs.acme.dev/rfc/%02d-refs-chips" % n, "short": "%02d-refs-chips" % n}
    for n in range(1, 7)
] + [
    {"url": URL_EE, "kind": "pr",
     "label": "GreptimeTeam/greptimedb-enterprise#123", "short": "EE#123"},
    {"url": URL_EE_STACK, "kind": "stack",
     "label": "GreptimeTeam/greptimedb-enterprise\u29c966", "short": "EE\u29c966"},
]

# ── `[ref_abbr]` 的层：跨仓库 stack 的每一层同样是**真链接**，它的 `short` 由
# 后端 `ref_short` 给（跨仓库 + 配了简称 → `EE#63`），`label` 是完整身份
# （`GreptimeTeam/greptimedb-enterprise#63`）。前端不再需要任何前缀逻辑。
def ee_layer_url(number):
    return URL_EE_STACK.rsplit("/stack/", 1)[0] + "/pull/" + str(number)


def ee_layer_ref(number):
    return {"url": ee_layer_url(number), "kind": "pr",
            "label": "GreptimeTeam/greptimedb-enterprise#" + str(number),
            "short": "EE#" + str(number)}


def ref_for_layer_url(url):
    """哪一条层链接落进 `refs` 时是什么样（服务端会这么回答）。"""
    number = int(url.rsplit("/", 1)[1])
    if url.startswith(URL_EE_STACK.rsplit("/stack/", 1)[0] + "/"):
        return ee_layer_ref(number)
    return layer_ref(number)


# 层的 canonical PR URL，按前端关联的顺序（`refs` 顺序：URL_S → URL_T →
# URL_EE_STACK）。
ALL_LAYER_URLS = [layer_url(l["number"]) for l in ALL_STACK_LAYERS] \
    + [ee_layer_url(l["number"]) for l in EE_STACK_LAYERS]
ALL_LAYER_REFS = [ref_for_layer_url(url) for url in ALL_LAYER_URLS]
# (canonical URL, layer)：`/refs/status` 给每一层发一行状态。
ALL_LAYER_ROWS = [(layer_url(l["number"]), l) for l in ALL_STACK_LAYERS] \
    + [(ee_layer_url(l["number"]), l) for l in EE_STACK_LAYERS]
# 一层自己的状态词（层是真链接，chip 上那颗点读的是它自己那条 `/refs/status`）。
STATE_WORDS = {"draft": "草稿", "open": "进行中",
               "closed": "已关闭", "merged": "已合并"}

# 条带上的 chip 数（不是链接数）：普通链接/PR 一条一颗；stack 一条 = stack 自己
# 一颗 + 每一层一颗，而那一层是前端读到 `layers` 之后自己关联进来的**真链接**
# （见 `LINKED_MAIN_REFS`）。
LINKED_MAIN_REFS = MAIN_REFS + ALL_LAYER_REFS
MAIN_CHIPS = len(LINKED_MAIN_REFS)

PLAIN_REFS = [
    # chip 印路径的最后一段（`web-ui` / `refs`），完整 `host/path` 只在 `label` 里
    # ——tooltip / 浮层的身份行读的就是它。
    {"url": "https://docs.acme.dev/guide/web-ui", "kind": "link",
     "label": "docs.acme.dev/guide/web-ui", "short": "web-ui"},
    {"url": "https://docs.acme.dev/guide/refs", "kind": "link",
     "label": "docs.acme.dev/guide/refs", "short": "refs"},
]

SESSIONS = [
    {"id": MAIN, "model": "flash", "role": "main", "status": "Idle", "busy": False,
     "parent_session_id": None, "title": "带状态的胶囊", "entry_count": 2,
     "created_at": "2026-01-01T00:00:00Z", "active": True},
    {"id": PLAIN, "model": "flash", "role": "main", "status": "Idle", "busy": False,
     "parent_session_id": None, "title": "只有普通链接", "entry_count": 2,
     "created_at": "2026-01-01T00:00:00Z", "active": True},
]

# 状态点计算样式（Solarized 主题的具体取值）：绿 #859900、蓝 #268bd2、
# base1 #93a1a1（草稿灰）、紫 #6c71c4、base0 #839496（unknown 灰环带）、
# 暗红 #c5221f（closed）、橙块 #d97706。写成 rgb(...) 是因为
# getComputedStyle() 只会这么报。
GREEN = "rgb(133, 153, 0)"
BLUE = "rgb(38, 139, 210)"
GRAY_DRAFT = "rgb(147, 161, 161)"
VIOLET = "rgb(108, 113, 196)"
GRAY_UNKNOWN = "rgb(131, 148, 150)"
RED_CLOSED = "rgb(197, 34, 31)"
ORANGE = "rgb(217, 119, 6)"
TRANSPARENT = "rgba(0, 0, 0, 0)"

# 状态色在饼底（实心）或 `::before` 环带的 borderColor 上（空心），橙块在
# `::after` 的 conic-gradient 里 —— 三条都得从计算样式里读。环带写的是 1.5px，
# 但 Chromium 把边框宽度吸附到整数设备像素，DPR1 下 border-top-width 报 1px，
# 所以这里只断言「有一圈」（宽度非 0），像素值交给渲染图看。
STYLE_JS = """el => {
  const s = getComputedStyle(el);
  const ring = getComputedStyle(el, '::before');
  const pie = getComputedStyle(el, '::after');
  return {bg: s.backgroundColor, w: s.width, h: s.height,
          ringColor: ring.borderTopColor, ringWidth: ring.borderTopWidth,
          orange: pie.backgroundImage, os: s.outlineStyle};
}"""


def has_orange_block(style):
    """橙块 = `::after` 上从 12 点起 180deg 的 conic-gradient（右半），不是外环。"""
    img = style.get("orange") or ""
    return "conic-gradient" in img and ORANGE in img


def ST(state, line, **extra):
    """一条 `/refs/status` 状态：`state` 是「这是什么」，`blocked` 是「有什么挡着」。"""
    row = {"state": state, "state_line": line, "state_age_secs": 5}
    row.update(extra)
    return row


def statuses(phase):
    """服务端缓存里那一份状态。phase 只增不减 —— 每一拍就地改一处，便于定位。

      phase 1：初始（ready / open / draft / open+blocked / merged+blocked）
      phase 2：#1 从 ready 改成 open + blocked（心跳就地更新）
      phase 3：#4 变成「停止监视」（缓存里那个 open+blocked 照旧一起送来）
      phase 4：#5 merged → closed（只为一拍可观察的心跳，验证浮层焦点）
      phase 5：stack 10811 的第 2 层 draft → merged（层 chip 的点就地变）
    """
    out = {
        URL_A: ST("ready", "可合"),
        URL_B: ST("open", "进行中"),
        URL_C: ST("draft", "草稿"),
        URL_D: ST("open", "进行中 · 合并冲突", blocked=True,
                  failing=["ci/unit"], unresolved=3),
        # 终态 + 后端仍然带 blocked:true：胶囊不许画橙块（`chatRefDotClass` 的
        # 终态例外）。后端会这么送（缓存里的答案不因合并而清掉 blocked）。
        URL_E: ST("merged", "已合并", blocked=True),
        # stack 的 `layers` 和后端一样是底 → 顶的顺序；`state`/`state_line`
        # 是**整条 stack** 的那一份（前端不再自己算一遍）。
        URL_S: ST("draft", "草稿 · 4 层 · 4 草稿 · 底层 #10803 草稿",
                  layers=STACK_LAYERS),
        URL_T: ST("open", "进行中 · 层已关闭 · 3 层 · 底层 #10797 进行中",
                  blocked=True, blockers=["层已关闭"], layers=BLOCKED_STACK_LAYERS),
        # 配了 `[ref_abbr]` 的跨仓库 stack：它自己的 `short` 是 `EE⧉66`，层 chip
        # 的前缀跟着它（见 `chatRefAbbrPrefix`）。
        URL_EE_STACK: ST("open", "进行中 · 2 层 · 底层 #63 进行中",
                         layers=EE_STACK_LAYERS),
    }
    # 每一层自己的状态：层在前端是**真链接**，chip 上那颗点读的是这一条，不是
    # stack 文档里 `layers[i].state` 的投影（那条只决定 stack 自己那颗点）。
    # 两条同仓库 stack 的 7 层 + 跨仓库简称 stack（URL_EE_STACK）的 2 层。
    for url, layer in ALL_LAYER_ROWS:
        out[url] = ST(layer["state"], STATE_WORDS[layer["state"]])
    if phase >= 2:
        out[URL_A] = ST("open", "进行中 · 合并冲突", blocked=True,
                        failing=["ci/e2e"], unresolved=2)
    if phase >= 3:
        # 停止监视：服务端把缓存答案（还是那次 open+blocked）与 watching/reason
        # 一起送来，前端据此投影成 unknown + 原因那一行。
        out[URL_D] = ST("open", "进行中 · 合并冲突", blocked=True, unresolved=3,
                        watching="stopped", reason="无法完整读取：仓库不可见")
    if phase >= 4:
        out[URL_E] = ST("closed", "已关闭", blocked=True)
    if phase >= 5:
        # stack 10811 的第二层合并了：层的 state 变了，整条 stack 仍是 draft
        # （底层还没动）。层 chip 的点跟着那一层走，stack 自己那颗不变 —— 而层
        # chip 的点读的是**它自己那条链接**的状态（`refs` 里的 `/pull/10804`），
        # 所以那条也要跟着变：一条链接只有一份状态，chip 和侧栏说同一件事。
        out[URL_S] = ST("draft", "草稿 · 4 层 · 3 草稿 · 1 已合并 · 底层 #10803 草稿",
                        layers=[STACK_LAYERS[0], dict(STACK_LAYERS[1], state="merged"),
                                STACK_LAYERS[2], STACK_LAYERS[3]])
        out[layer_url(10804)] = ST("merged", "已合并")
    return out


def req_brief(rows):
    return str([("cache_only" if r["cache_only"] else
                 ("refresh" if r["refresh"] else "plain")) for r in rows])


async def run_refs_chips(c):
    phase = {"n": 1}
    reqs = []       # /refs/status 的每次请求（按到达顺序）
    polls = {"n": 0}  # /api/sessions 轮询次数（心跳是否真的在跑的对照）

    def sessions_payload():
        polls["n"] += 1
        return SESSIONS

    async def on_status(route, url, method):
        q = parse_qs(urlparse(url).query)
        sid = url.split("/api/sessions/", 1)[1].split("/refs", 1)[0]
        reqs.append({"sid": sid, "cache_only": q.get("cache_only", [""])[0] == "1",
                     "refresh": q.get("refresh", [""])[0] == "1"})
        body = {"supported": True,
                "statuses": statuses(phase["n"]) if sid == MAIN else {}}
        return await route.fulfill(status=200, content_type="application/json",
                                   body=json.dumps(body))

    # 每个会话当前存着的链接：POST 会往里加一条（服务端就是这样追加的），之后
    # 任何一次 GET `/refs` 都读到同一份 —— 前端「同一条 canonical URL 不发第二
    # 次」靠的正是这一份，而不是它自己的记忆。
    refs_by_sid = {MAIN: list(MAIN_REFS), PLAIN: list(PLAIN_REFS)}
    add_posts = []   # 每一次 POST /refs 的 body（关联层用的就是它）

    async def on_refs(route, url, method):
        sid = url.split("/api/sessions/", 1)[1].split("/refs", 1)[0]
        return await route.fulfill(
            status=200, content_type="application/json",
            body=json.dumps({"supported": True, "refs": refs_by_sid.get(sid, [])}))

    async def on_add_ref(route, url, method):
        """`POST /api/sessions/{id}/refs` —— 「关联一条链接」，和 `+ 链接`
        手动加一条走的是同一个端点：body 是一个选择器，服务端规范化 URL 之后
        返回整张新的链接表。"""
        sid = url.split("/api/sessions/", 1)[1].split("/refs", 1)[0]
        body = json.loads(route.request.post_data or "{}")
        add_posts.append({"sid": sid, "body": body})
        refs = refs_by_sid.setdefault(sid, [])
        only = body.get("url")
        if only and not any(r["url"] == only for r in refs):
            # 服务端给回来的就是那一行真 PR 链接：同仓库的 `#N`，跨仓库简称仓库
            # 的 `EE#N`（`ref_short` 的答案，label 是完整 `owner/repo#N`）。
            refs.append(ref_for_layer_url(only))
        return await route.fulfill(
            status=200, content_type="application/json",
            body=json.dumps({"supported": True, "refs": refs}))

    c.sessions = sessions_payload
    c.extra_handlers = [
        (lambda url, method: method == "GET" and url.split("?")[0].endswith("/refs/status"),
         on_status),
        (lambda url, method: method == "GET" and url.split("?")[0].endswith("/refs"),
         on_refs),
        (lambda url, method: method == "POST" and url.split("?")[0].endswith("/refs"),
         on_add_ref),
    ]

    # ---- 小工具 -----------------------------------------------------------
    async def wait_py(cond, timeout=10.0):
        t0 = time.monotonic()
        while time.monotonic() - t0 < timeout:
            if cond():
                return True
            await c.page.wait_for_timeout(40)
        return cond()

    async def wait_js(js, timeout=6.0):
        """轮询一段 JS，返回它第一次为真的值（超时返回最后一次的值）。"""
        t0 = time.monotonic()
        val = None
        while time.monotonic() - t0 < timeout:
            val = await c.ev(js)
            if val:
                return val
            await c.page.wait_for_timeout(40)
        return val

    def beats():
        return len([r for r in reqs if r["cache_only"]])

    async def hover(loc):
        """按坐标移动指针（等价 hover）：绕开「浮层可能盖住目标」的可操作性等待。"""
        box = await loc.bounding_box()
        await c.page.mouse.move(box["x"] + box["width"] / 2,
                                box["y"] + box["height"] / 2)

    def chip_of(url):
        return c.page.locator('.chat-ref-chip[data-ref-url="%s"]' % url)

    # 一条 stack 的层 chip：只取**那一条 stack 的组**里的 PR chip（别的 stack
    # 也有自己的层 chip，不能混进同一次断言）。
    def group_layers_js(body):
        return ("((url) => {"
                "  const chip = document.querySelector('.chat-ref-chip[data-ref-url=\"' + url + '\"]');"
                "  const group = chip && chip.closest('.chat-ref-stack-group');"
                + body + "})")

    async def dot(url):
        d = chip_of(url).locator(".chat-ref-dot")
        if await d.count() != 1:
            return {"present": await d.count()}
        info = await d.evaluate(STYLE_JS)
        info["cls"] = await d.get_attribute("class") or ""
        info["present"] = 1
        return info

    async def chip_info(url):
        return await c.ev("""() => {
          const chip = document.querySelector('.chat-ref-chip[data-ref-url="%s"]');
          const dot = chip && chip.querySelector('.chat-ref-dot');
          const pop = chip && chip.querySelector('.chat-ref-popover');
          const rows = pop ? [...pop.children].map((n) => (n.className || '') + '|' + n.textContent) : [];
          return {
            chip: !!chip, dotCls: (dot && dot.className) || '',
            title: (chip && chip.title) || '',
            popHidden: pop ? pop.hidden : null,
            popText: (pop && pop.textContent) || '',
            rows: rows,
            badges: chip ? chip.querySelectorAll('.chat-ref-badge').length : -1,
          };
        }""" % url)

    # =====================================================================
    # 一、打开会话：每条链接一个 chip，状态点来自 /refs/status（计算样式）
    # =====================================================================
    await c.start(wait_rows=len(SESSIONS))
    await c.open_sidebar()
    await c.page.locator("#sidebarTree .tree-row", has_text="带状态的胶囊").first \
        .locator(".tree-id").click()
    await c.page.wait_for_function("() => state.sessionId === 'chips-main'")
    strip = c.page.locator(".chat-ref-scroll")
    await strip.wait_for(state="attached", timeout=5000)
    await c.page.wait_for_function(
        "n => document.querySelectorAll('.chat-ref-chip').length === n", arg=MAIN_CHIPS)

    n_chips = await c.page.locator(".chat-ref-chip").count()
    c.check("胶囊条为 /refs 里的每条链接渲染 chip（%d 条链接 → %d 颗：两条 stack 各带"
            "自己的层 chip）" % (len(MAIN_REFS), MAIN_CHIPS),
            n_chips == MAIN_CHIPS, "chips=%d" % n_chips)
    order = await c.page.eval_on_selector_all(
        ".chat-ref-chip", "els => els.map((e) => e.getAttribute('data-ref-url'))")
    c.check("chip 顺序与 /refs 一致（前五条是五条 PR）",
            order[:5] == [URL_A, URL_B, URL_C, URL_D, URL_E], str(order[:5]))

    # ---- 层进 refs：每一层都是一个真的链接 -------------------------------
    # 读到一条 stack 的 `layers` 之后，前端把每一层各自关联进这个会话的 `refs`
    # （`POST /api/sessions/{id}/refs`，和 `+ 链接` 手动加一条同一个端点、同一份
    # 存储）。层因此不是替身：它有 `data-ref-url`、有自己的 `×`、有自己的状态，
    # 也自然出现在侧栏的链接行里。
    main_posts = [p["body"].get("url") for p in add_posts if p["sid"] == MAIN]
    c.check("前端为 stack 的每一层各发一次 POST /refs（%d 层 → %d 次，URL 就是那一层的"
            " canonical /pull/N，跨仓库 stack 也走同一条路）"
            % (len(ALL_LAYER_URLS), len(ALL_LAYER_URLS)),
            main_posts == ALL_LAYER_URLS, str(main_posts))
    c.check("…没有一条链接被画两次（%d 颗 chip = %d 条初始链接 + %d 层，各画在自己的组里）"
            % (MAIN_CHIPS, len(MAIN_REFS), len(ALL_LAYER_URLS)),
            len(order) == len(set(order)) == MAIN_CHIPS == len(LINKED_MAIN_REFS),
            "order=%d unique=%d chips=%d" % (len(order), len(set(order)), MAIN_CHIPS))
    layer_urls = list(ALL_LAYER_URLS)
    c.check("…链接表里每一层只有一条（同一条 canonical URL 不重复关联）",
            await c.ev("() => {"
                       "  const refs = (state.sessionRefs && state.sessionRefs.refs) || [];"
                       "  const layerUrls = %s;"
                       "  return layerUrls.every((u) =>"
                       "    refs.filter((r) => r.url === u).length === 1);"
                       "}" % json.dumps(layer_urls)),
            "refs=%r" % (await c.ev("() => ((state.sessionRefs || {}).refs || []).length"),))
    beat_before = beats()
    posts_before = len(main_posts)
    await wait_py(lambda: beats() > beat_before, timeout=10)
    c.check("…之后每一拍心跳都不再发关联请求（层已经在 refs 里，不重复发）",
            len([p for p in add_posts if p["sid"] == MAIN]) == posts_before,
            "posts=%d" % len([p for p in add_posts if p["sid"] == MAIN]))

    dA = await dot(URL_A)
    c.check("ready：#1 的点类是 chat-ref-dot ready，整圆实心绿 %s，直径 8px" % GREEN,
            dA["cls"] == "chat-ref-dot ready" and dA["bg"] == GREEN
            and dA["w"] == "8px" and dA["h"] == "8px", str(dA))
    dB = await dot(URL_B)
    c.check("open：#2 空心蓝（背景透明、1.5px 环带 %s 在 ::before 上）" % BLUE,
            dB["cls"] == "chat-ref-dot open" and dB["bg"] == TRANSPARENT
            and dB["ringColor"] == BLUE and dB["ringWidth"] != "0px", str(dB))
    dC = await dot(URL_C)
    c.check("draft：#3 灰实心 %s（不是 unknown 的空心灰环）" % GRAY_DRAFT,
            dC["cls"] == "chat-ref-dot draft" and dC["bg"] == GRAY_DRAFT, str(dC))
    dD = await dot(URL_D)
    c.check("open + blocked：#4 空心蓝环带 + 右半橙块 %s（::after 的 conic-gradient）" % ORANGE,
            dD["cls"] == "chat-ref-dot open blocked" and dD["bg"] == TRANSPARENT
            and dD["ringColor"] == BLUE and has_orange_block(dD), str(dD))
    dE = await dot(URL_E)
    c.check("merged：#5 紫实心 %s；终态即使后端带 blocked:true 也不画橙块"
            "（无 blocked 类、::after 背景 none、outline-style none）" % VIOLET,
            dE["cls"] == "chat-ref-dot merged" and dE["bg"] == VIOLET
            and "blocked" not in dE["cls"] and dE["orange"] == "none"
            and dE["os"] == "none", str(dE))
    plain_dots = await c.page.eval_on_selector_all(
        ".chat-ref-chip.link .chat-ref-dot", "els => els.length")
    c.check("普通链接（kind=link）没有状态点：从未观测不等于 unknown",
            plain_dots == 0, "dots=%d" % plain_dots)

    # ---- `[ref_abbr]`：短名只在 chip 正文，完整仓库名留在 tooltip/浮层 -----
    abbr = await c.page.evaluate("""() => {
      const chip = document.querySelector('.chat-ref-chip[data-ref-url="%s"]');
      if (!chip) return null;
      const link = chip.querySelector('.chat-ref-link');
      const pop = chip.querySelector('.chat-ref-popover-label');
      return {
        text: link ? link.textContent : null,
        aria: link ? link.getAttribute('aria-label') : null,
        pop: pop ? pop.textContent : null,
      };
    }""" % URL_EE)
    c.check("[ref_abbr] chip 正文印简称 `EE#123`（不是 owner/repo#123）",
            bool(abbr) and abbr["text"] == "EE#123", str(abbr))
    c.check("[ref_abbr] 完整仓库名保留在 tooltip（aria-label）与浮层标题行里",
            bool(abbr) and "greptimedb-enterprise" in (abbr["aria"] or "")
            and "greptimedb-enterprise" in (abbr["pop"] or ""), str(abbr))

    # ---- 跨仓库的简称 stack：它自己的 chip 和每一层（真链接）都带简称 ------
    # #72 之后层是真 PR 链接（前端 POST 进来的 `/refs` 行），所以层 chip 的
    # `short` 就是后端 `ref_short` 给出的 `EE#63` —— 前端不再有前缀逻辑。
    # 同仓库的 stack（URL_S）仍是 `#10803 → …`。
    abbr_stack = await c.page.evaluate("""() => {
      const chip = document.querySelector('.chat-ref-chip[data-ref-url="%s"]');
      const group = chip && chip.closest('.chat-ref-stack-group');
      if (!group || !chip) return null;
      const layers = [...group.querySelectorAll('.chat-ref-chip.pr')];
      const text = (n) => {
        const a = n.querySelector('.chat-ref-link');
        return a ? a.textContent : '';
      };
      const aria = (n) => {
        const a = n.querySelector('.chat-ref-link');
        return a ? a.getAttribute('aria-label') : '';
      };
      const identity = (n) => {
        const row = n.querySelector('.chat-ref-popover-label');
        return row ? row.textContent : '';
      };
      return {
        stack: text(chip),
        layers: layers.map(text),
        urls: layers.map((n) => n.getAttribute('data-ref-url')),
        arias: layers.map(aria),
        identities: layers.map(identity),
        removes: layers.map((n) => n.querySelectorAll('.chat-ref-remove').length),
        hrefs: layers
          .map((n) => (n.querySelector('.chat-ref-link') || {}).getAttribute
            ? n.querySelector('.chat-ref-link').getAttribute('href') : ''),
      };
    }""" % URL_EE_STACK)
    c.check("[ref_abbr] 跨仓库 stack 的 chip 印 `EE⧉ 66`",
            bool(abbr_stack) and abbr_stack["stack"] == "EE\u29c9 66", str(abbr_stack))
    c.check("[ref_abbr] 它的层是无简称前缀的**真 PR 链接**：`EE#63 → EE#64`，"
            "每条有自己的 data-ref-url 和 `×`",
            bool(abbr_stack) and abbr_stack["layers"] == ["EE#63", "EE#64"]
            and abbr_stack["urls"] == [ee_layer_url(63), ee_layer_url(64)]
            and abbr_stack["removes"] == [1, 1],
            str(abbr_stack))
    c.check("[ref_abbr] 层 chip 的浮层身份行是完整 `owner/repo#63`（不是裸 `#63`）",
            bool(abbr_stack) and abbr_stack["identities"]
            == ["GreptimeTeam/greptimedb-enterprise#63",
                "GreptimeTeam/greptimedb-enterprise#64"],
            str(abbr_stack))
    c.check("[ref_abbr] 层 chip 的 aria-label 也保留完整身份（短名只在 chip 正文）",
            bool(abbr_stack) and abbr_stack["arias"]
            == ["打开 GreptimeTeam/greptimedb-enterprise#63",
                "打开 GreptimeTeam/greptimedb-enterprise#64"],
            str(abbr_stack))
    c.check("[ref_abbr] 层 chip 仍链到那个仓库的真实 PR",
            bool(abbr_stack) and abbr_stack["hrefs"]
            == ["https://github.com/GreptimeTeam/greptimedb-enterprise/pull/63",
                "https://github.com/GreptimeTeam/greptimedb-enterprise/pull/64"],
            str(abbr_stack))

    # ---- stack：一组 chip（stack 自己一颗 + 每层一颗 PR chip）------------
    # 形状：`(⧉ 10811): (● 10803) -> (● 10804) -> (● 10691) -> (● 10810)`。
    # stack 自己一颗 chip（`.chat-ref-chip.stack`）、紧跟一个**纯文本** `:`、之后
    # 每层一颗今天的 PR chip（`.chat-ref-chip.pr`，自己的点、自己的状态、链到
    # /pull/N），层与层之间是**纯文本** `→`。四颗 chip 各自独立。
    stack = await c.ev("""() => {
      const chip = document.querySelector('.chat-ref-chip[data-ref-url="%s"]');
      const group = chip && chip.closest('.chat-ref-stack-group');
      if (!group || !chip) return null;
      const kids = [...group.childNodes];
      const textOf = (n) => (n.nodeType === 3 ? n.textContent : null);
      const layers = [...group.querySelectorAll('.chat-ref-chip.pr')];
      const info = (el) => ({
        text: (el.querySelector('.chat-ref-link') || {}).textContent || '',
        href: (el.querySelector('.chat-ref-link') || {}).getAttribute
          ? el.querySelector('.chat-ref-link').getAttribute('href') : '',
        target: (el.querySelector('.chat-ref-link') || {}).getAttribute
          ? el.querySelector('.chat-ref-link').getAttribute('target') : '',
        url: el.getAttribute('data-ref-url'),
        cls: el.className,
        dots: [...el.querySelectorAll('.chat-ref-dot')].map((d) => d.className),
        removes: el.querySelectorAll('.chat-ref-remove').length,
      });
      return {
        cls: chip.className,
        linkText: (chip.querySelector('.chat-ref-link') || {}).textContent || '',
        chipDots: chip.querySelectorAll('.chat-ref-dot').length,
        dotCls: (chip.querySelector('.chat-ref-dot') || {}).className || '',
        kidKinds: kids.map((n) => (n.nodeType === 3 ? 'text' : (n.className || 'el'))),
        // 紧跟 stack chip 的那个节点（应当是纯文本 `:`）
        colon: textOf(kids[1]),
        // 层之间的分隔（`→`），只在层 chip 之间
        arrows: kids.filter((n) => n.nodeType === 3).map((n) => n.textContent).slice(1),
        layers: layers.map(info),
      };
    }""" % URL_S)
    c.check("stack 是一组 chip：栈自己那颗 + `:` + 每层一颗 PR chip（`->` 只在层之间）",
            stack is not None and "chat-ref-chip" in stack["cls"]
            and "stack" in stack["cls"].split()
            and stack["kidKinds"] == ["chat-ref-chip stack", "text", "chat-ref-chip pr",
                                      "text", "chat-ref-chip pr", "text",
                                      "chat-ref-chip pr", "text", "chat-ref-chip pr"]
            and stack["colon"] == ":"
            and stack["arrows"] == ["→", "→", "→"], str(stack and stack["kidKinds"]))
    c.check("stack chip 的标签是 `⧉ 10811`（⧉ 与号之间有一个空格）",
            stack["linkText"] == "\u29c9 10811", repr(stack["linkText"]))
    c.check("每一层就是今天那颗 PR chip：`#N`、链到 /pull/N、新标签页打开",
            [(l["text"], l["href"], l["target"]) for l in stack["layers"]]
            == [("#%d" % n, layer_url(n), "_blank")
                for n in (10803, 10804, 10691, 10810)]
            and [l["cls"] for l in stack["layers"]] == ["chat-ref-chip pr"] * 4,
            str([(l["text"], l["href"]) for l in stack["layers"]]))
    c.check("每颗层 chip 都是**真链接**：`data-ref-url` 就是那条 PR 的 canonical URL",
            [l["url"] for l in stack["layers"]]
            == [layer_url(n) for n in (10803, 10804, 10691, 10810)],
            str([l["url"] for l in stack["layers"]]))
    c.check("每颗层 chip 自己的点来自它自己那条 `/refs/status`（4 层全 draft → 4 颗灰实心）",
            [l["dots"] for l in stack["layers"]]
            == [["chat-ref-dot draft"]] * 4, str([l["dots"] for l in stack["layers"]]))
    c.check("层 chip 各有自己的 `×`（层是真链接，可以单独取消）",
            [l["removes"] for l in stack["layers"]] == [1, 1, 1, 1],
            str([l["removes"] for l in stack["layers"]]))
    c.check("stack chip 自己只有一颗点（层 chip 不寄生在它身上）",
            stack["chipDots"] == 1 and stack["dotCls"] == "chat-ref-dot draft",
            "dots=%s cls=%s" % (stack["chipDots"], stack["dotCls"]))
    layer_dots = await c.ev(group_layers_js(
        "  if (!group) return [];"
        "  return [...group.querySelectorAll('.chat-ref-chip.pr .chat-ref-dot')].map((el) => {"
        "    const s = getComputedStyle(el);"
        "    return {cls: el.className, bg: s.backgroundColor, w: s.width, h: s.height};"
        "  });") + "(%r)" % URL_S)
    c.check("层 chip 的点在真实 Chromium 里也是那颗 8px 灰实心饼（%s）" % GRAY_DRAFT,
            len(layer_dots) == 4
            and all(d["cls"] == "chat-ref-dot draft" and d["bg"] == GRAY_DRAFT
                    and d["w"] == "8px" and d["h"] == "8px" for d in layer_dots),
            str(layer_dots))
    blocked_stack = await chip_info(URL_T)
    dT = await dot(URL_T)
    c.check("被关掉一层的 stack：stack 自己那颗是 open + 空心蓝环带 + 右半橙块 %s"
            "（::after 的 conic-gradient；层的点各在各的 chip 上，见下一条）" % ORANGE,
            dT["cls"] == "chat-ref-dot open blocked" and dT["bg"] == TRANSPARENT
            and dT["ringColor"] == BLUE and has_orange_block(dT)
            and dT["os"] == "none", str(dT))
    blocked_layers = await c.ev(group_layers_js(
        "  if (!group) return null;"
        "  return [...group.querySelectorAll('.chat-ref-chip.pr .chat-ref-dot')]"
        "    .map((d) => d.className);") + "(%r)" % URL_T)
    c.check("被关掉一层的 stack：层 chip 各自画自己的点（open 空心 / closed 暗红 / draft 灰）",
            blocked_layers == ["chat-ref-dot open", "chat-ref-dot closed",
                               "chat-ref-dot draft"], str(blocked_layers))
    c.check("…tooltip 与状态行说同一件事：进行中 · 层已关闭",
            "进行中" in blocked_stack["title"] and "层已关闭" in blocked_stack["title"],
            blocked_stack["title"])
    info_d = await chip_info(URL_D)
    c.check("（准备）#4 有未解决评论徽章 3 —— 供后面断言「停止监视后旧徽章消失」",
            info_d["badges"] == 1 and "3" in info_d["popText"],
            "badges=%d popover=%r" % (info_d["badges"], info_d["popText"]))

    # =====================================================================
    # 二、心跳：ready → open+blocked，点/tooltip/浮层状态行就地变，只发 cache_only
    # =====================================================================
    chip_a = chip_of(URL_A)
    pop_a = chip_a.locator(".chat-ref-popover")
    await hover(chip_a)
    await pop_a.wait_for(state="visible", timeout=4000)
    before_rows = await chip_info(URL_A)
    c.check("（准备）hover #1 打开浮层，状态行是 /refs/status 的 state_line「可合」",
            before_rows["popHidden"] is False and "|可合" in "".join(before_rows["rows"]),
            str(before_rows["rows"]))
    await c.ev("""() => {
      const chip = document.querySelector('.chat-ref-chip[data-ref-url="%s"]');
      window.__keptChip = chip;
      window.__keptDot = chip.querySelector('.chat-ref-dot');
      window.__keptStateRow = chip.querySelector('.chat-ref-popover .chat-ref-popover-state');
      return true;
    }""" % URL_A)

    beat_before = beats()
    phase["n"] = 2
    await wait_py(lambda: beats() > beat_before, timeout=10)
    await c.page.wait_for_function("""() => {
      const dot = document.querySelector('.chat-ref-chip[data-ref-url="%s"] .chat-ref-dot');
      return !!dot && (dot.className || '') === 'chat-ref-dot open blocked';
    }""" % URL_A, timeout=8000)

    kept = await c.ev("""() => {
      const chip = document.querySelector('.chat-ref-chip[data-ref-url="%s"]');
      const row = chip && chip.querySelector('.chat-ref-popover .chat-ref-popover-state');
      return {chip: chip === window.__keptChip, dot: (chip && chip.querySelector('.chat-ref-dot')) === window.__keptDot,
              row: !!row && row === window.__keptStateRow,
              rowText: row ? row.textContent : '', allRows: [...chip.querySelector('.chat-ref-popover').children].length};
    }""" % URL_A)
    after = await chip_info(URL_A)
    c.check("心跳：点类就地改成 chat-ref-dot open blocked（同一次响应，不重建条带）",
            after["dotCls"] == "chat-ref-dot open blocked", after["dotCls"])
    dA2 = await dot(URL_A)
    c.check("心跳：点变成空心蓝环带 + 右半橙块（计算样式真的跟着变，不只是 class）",
            dA2["bg"] == TRANSPARENT and dA2["ringColor"] == BLUE
            and has_orange_block(dA2), str(dA2))
    c.check("心跳：chip 的 tooltip 文案变成「进行中 · 合并冲突」（不再说「可合」）",
            "进行中" in after["title"] and "合并冲突" in after["title"]
            and "可合" not in after["title"], after["title"])
    c.check("心跳：开着的浮层状态行就地改成「进行中 · 合并冲突」",
            kept["rowText"].strip() == "进行中 · 合并冲突", repr(kept["rowText"]))
    c.check("就地更新：chip / 点 / 浮层状态行都还是原来那几个 DOM 节点",
            kept["chip"] and kept["dot"] and kept["row"], str(kept))
    c.check("浮层一直开着（心跳不关浮层）", after["popHidden"] is False, str(after["popHidden"]))

    main_reqs = [r for r in reqs if r["sid"] == MAIN]
    c.check("打开会话只发一次裸 /refs/status，之后每一拍都带 cache_only=1；全程没有 refresh=1",
            len(main_reqs) >= 2
            and [r["cache_only"] for r in main_reqs] == [False] + [True] * (len(main_reqs) - 1)
            and not any(r["refresh"] for r in reqs),
            "main=%s all=%s" % (req_brief(main_reqs), req_brief(reqs)))

    # =====================================================================
    # 三、停止监视：watching=stopped + reason → unknown 空心灰环带、无橙块、只说原因
    # =====================================================================
    chip_d = chip_of(URL_D)
    await hover(chip_d)
    await chip_d.locator(".chat-ref-popover").wait_for(state="visible", timeout=4000)
    pre_stop = await chip_info(URL_D)
    c.check("（准备）#4 浮层里有状态行 / 检查失败 / 未解决评论三行",
            "进行中 · 合并冲突" in pre_stop["popText"]
            and "检查失败 ci/unit" in pre_stop["popText"]
            and "未解决评论 3" in pre_stop["popText"], repr(pre_stop["popText"]))

    beat_before = beats()
    phase["n"] = 3
    await wait_py(lambda: beats() > beat_before, timeout=10)
    await c.page.wait_for_function("""() => {
      const dot = document.querySelector('.chat-ref-chip[data-ref-url="%s"] .chat-ref-dot');
      return !!dot && (dot.className || '').indexOf('unknown') >= 0;
    }""" % URL_D, timeout=8000)

    dD2 = await dot(URL_D)
    c.check("停止监视：点变 unknown（空心灰环带 %s），不再有橙块（::after 背景 none）" % GRAY_UNKNOWN,
            dD2["cls"] == "chat-ref-dot unknown" and dD2["bg"] == TRANSPARENT
            and dD2["ringColor"] == GRAY_UNKNOWN and dD2["orange"] == "none"
            and "blocked" not in dD2["cls"], str(dD2))
    stop = await chip_info(URL_D)
    c.check("停止监视：tooltip 只说停止原因（不再报「进行中/合并冲突」）",
            stop["title"] == "已停止监视：无法完整读取：仓库不可见", stop["title"])
    # 行集合：身份行 + 停止原因行 + `重试`（unknown 才有的「手动查一次」按钮，
    # 是动作而不是旧状态残影）。旧状态行 / 检查失败 / 未解决评论必须一起撤掉。
    c.check("停止监视：浮层撤掉旧状态行/检查失败/评论行，只剩身份行 + 停止原因（+ 重试按钮）",
            len(stop["rows"]) == 3
            and stop["rows"][0].startswith("chat-ref-popover-label|")
            and stop["rows"][1] == "chat-ref-popover-state|已停止监视：无法完整读取：仓库不可见"
            and stop["rows"][2].startswith("chat-ref-popover-links|")
            and "进行中" not in stop["popText"] and "检查失败" not in stop["popText"]
            and "未解决评论" not in stop["popText"], str(stop["rows"]))
    c.check("停止监视：旧徽章（未解决评论 3）消失", stop["badges"] == 0,
            "badges=%d popover=%r" % (stop["badges"], stop["popText"]))

    # =====================================================================
    # 四、浮层焦点：走一拍心跳，activeElement 仍是同一个节点
    # =====================================================================
    chip_b = chip_of(URL_B)
    await hover(chip_b)
    pop_b = chip_b.locator(".chat-ref-popover")
    await pop_b.wait_for(state="visible", timeout=4000)
    await pop_b.locator(".chat-ref-popover-label").focus()
    focus0 = await c.ev("""() => {
      window.__focused = document.activeElement;
      return {tag: document.activeElement.tagName,
              cls: document.activeElement.className,
              same: document.activeElement === window.__focused,
              inPopover: !!document.activeElement.closest('.chat-ref-popover')};
    }""")
    c.check("（准备）焦点在 #2 浮层里的身份链接上（.chat-ref-popover-label）",
            focus0["tag"] == "A" and focus0["cls"] == "chat-ref-popover-label"
            and focus0["inPopover"], str(focus0))

    beat_before = beats()
    phase["n"] = 4   # #5 merged → closed：一排里最靠后的一条，可观察「整轮心跳跑完」
    await wait_py(lambda: beats() > beat_before, timeout=10)
    await c.page.wait_for_function("""() => {
      const dot = document.querySelector('.chat-ref-chip[data-ref-url="%s"] .chat-ref-dot');
      return !!dot && (dot.className || '').indexOf('closed') >= 0;
    }""" % URL_E, timeout=8000)
    focus1 = await c.ev("""() => ({
      same: !!window.__focused && document.activeElement === window.__focused,
      cls: document.activeElement && document.activeElement.className,
      popHidden: document.querySelector('.chat-ref-chip[data-ref-url="%s"] .chat-ref-popover').hidden,
    })""" % URL_B)
    c.check("一拍心跳之后 document.activeElement 仍是同一个浮层链接节点（不重建、不重排）",
            focus1["same"] and focus1["cls"] == "chat-ref-popover-label", str(focus1))
    c.check("…浮层也还开着（心跳不关正在看的浮层）", focus1["popHidden"] is False, str(focus1))

    # =====================================================================
    # 四之二、心跳改某一层：那颗层 chip 的点就地变（不重建、不多发请求）
    # =====================================================================
    layer_before = await c.ev(group_layers_js(
        "  const chips = group ? [...group.querySelectorAll('.chat-ref-chip.pr')] : [];"
        "  window.__keptLayerChip = chips[1];"
        "  window.__keptLayerDot = chips[1].querySelector('.chat-ref-dot');"
        "  window.__keptStackChip = chip;"
        "  return {dot: window.__keptLayerDot.className,"
        "          stackCls: chip.querySelector('.chat-ref-dot').className,"
        "          n: chips.length};") + "(%r)" % URL_S)
    c.check("（准备）第 2 层是 draft，共 4 颗层 chip",
            layer_before["dot"] == "chat-ref-dot draft"
            and layer_before["stackCls"] == "chat-ref-dot draft"
            and layer_before["n"] == 4, str(layer_before))

    beat_before = beats()
    n_reqs_before = len(reqs)
    phase["n"] = 5
    await wait_py(lambda: beats() > beat_before, timeout=10)
    await c.page.wait_for_function(group_layers_js(
        "  const chips = group ? [...group.querySelectorAll('.chat-ref-chip.pr')] : [];"
        "  const dot = chips[1] && chips[1].querySelector('.chat-ref-dot');"
        "  return !!dot && (dot.className || '') === 'chat-ref-dot merged';"),
        arg=URL_S, timeout=8000)
    layer_after = await c.ev(group_layers_js(
        "  const chips = group ? [...group.querySelectorAll('.chat-ref-chip.pr')] : [];"
        "  return {sameChip: chips[1] === window.__keptLayerChip,"
        "          sameDot: !!chips[1]"
        "            && chips[1].querySelector('.chat-ref-dot') === window.__keptLayerDot,"
        "          dot: chips[1] && chips[1].querySelector('.chat-ref-dot').className,"
        "          title: chips[1] && chips[1].title,"
        "          others: [chips[0], chips[2], chips[3]]"
        "            .map((c) => c.querySelector('.chat-ref-dot').className),"
        "          sameStackChip: chip === window.__keptStackChip,"
        "          stackDot: chip.querySelector('.chat-ref-dot').className};")
        + "(%r)" % URL_S)
    d_layer = await c.ev(group_layers_js(
        "  const el = group && group.querySelectorAll('.chat-ref-chip.pr .chat-ref-dot')[1];"
        "  if (!el) return null;"
        "  const s = getComputedStyle(el);"
        "  return {bg: s.backgroundColor, w: s.width, h: s.height};") + "(%r)" % URL_S)
    c.check("心跳：只改一层 → 那颗层 chip 的点就地变成 merged（同一颗点节点、同一颗 chip）",
            layer_after["sameChip"] and layer_after["sameDot"]
            and layer_after["dot"] == "chat-ref-dot merged",
            str(layer_after))
    c.check("心跳：紫实心 %s（计算样式真的跟着变），其余三层的点一个都没动" % VIOLET,
            d_layer["bg"] == VIOLET and d_layer["w"] == "8px" and d_layer["h"] == "8px"
            and layer_after["others"] == ["chat-ref-dot draft"] * 3, str(d_layer))
    c.check("心跳：层 chip 的 tooltip 变成「已合并」；stack 自己那颗仍是 draft（同一颗 chip）",
            layer_after["title"] == "已合并" and layer_after["sameStackChip"]
            and layer_after["stackDot"] == "chat-ref-dot draft", str(layer_after))
    layer_reqs = reqs[n_reqs_before:]
    c.check("心跳：层 chip 的更新不多发一个请求（那一拍只有 cache_only=1 的状态读）",
            layer_reqs and all(r["cache_only"] and not r["refresh"] for r in layer_reqs),
            req_brief(layer_reqs))

    # =====================================================================
    # 五、滚轮：条带溢出时滚得动；按钮行上滚不动条带
    # =====================================================================
    await c.page.mouse.move(20, 700)          # 指针离开浮层
    await c.page.wait_for_timeout(260)        # 让 200ms 的 hover 关闭延迟过去
    await c.page.set_viewport_size({"width": 700, "height": 800})
    await c.page.wait_for_timeout(150)        # resize 后重新量一次条带
    size = await strip.evaluate("el => ({sw: el.scrollWidth, cw: el.clientWidth})")
    c.check("（准备）窄视口下胶囊条溢出（scrollWidth > clientWidth），滚轮才有东西可滚",
            size["sw"] > size["cw"], str(size))
    await c.ev("document.querySelector('.chat-ref-scroll').scrollLeft = 0")
    box = await strip.bounding_box()
    await c.page.mouse.move(box["x"] + 24, box["y"] + box["height"] / 2)
    await c.page.mouse.wheel(0, 240)
    moved = await wait_js("document.querySelector('.chat-ref-scroll').scrollLeft")
    c.check("在胶囊条上 mouse.wheel(0, 240) → scrollLeft 增大（垂直滚轮映射成横向）",
            isinstance(moved, (int, float)) and moved > 0, "scrollLeft=%r" % (moved,))

    await c.ev("document.querySelector('.chat-ref-scroll').scrollLeft = 0")
    abox = await c.page.locator(".chat-ref-actions").bounding_box()
    await c.page.mouse.move(abox["x"] + 6, abox["y"] + abox["height"] / 2)
    await c.page.mouse.wheel(0, 240)
    await c.page.wait_for_timeout(400)
    left = await c.ev("document.querySelector('.chat-ref-scroll').scrollLeft")
    c.check("在 .chat-ref-actions（按钮行）上滚轮：胶囊条不动（不劫持按钮行的滚轮）",
            left == 0, "scrollLeft=%r" % (left,))

    # =====================================================================
    # 六、只有普通链接的会话：一拍 cache_only 都不发
    # =====================================================================
    await c.page.set_viewport_size({"width": 1280, "height": 900})
    beat_total = beats()
    polls_before = polls["n"]
    await c.page.locator("#sidebarTree .tree-row", has_text="只有普通链接").first \
        .locator(".tree-id").click()
    await c.page.wait_for_function("() => state.sessionId === 'chips-plain'")
    await c.page.wait_for_function(
        "n => document.querySelectorAll('.chat-ref-chip').length === n", arg=len(PLAIN_REFS))
    # 对照：等 /api/sessions 至少再轮询两轮（= 两拍心跳），其间不得有 cache_only 请求。
    ticked = await wait_py(lambda: polls["n"] >= polls_before + 2, timeout=10)
    c.check("（对照）等待期间 /api/sessions 确实又轮询了 ≥2 轮 —— 心跳在跑，不是没启动",
            ticked, "polls %d → %d" % (polls_before, polls["n"]))
    plain_all = [r for r in reqs if r["sid"] == PLAIN]
    c.check("无 PR/issue 的会话：一拍 cache_only=1 状态请求都不发",
            beats() == beat_total and not [r for r in plain_all if r["cache_only"]],
            "cache_only %d → %d；plain=%s" % (beat_total, beats(), req_brief(plain_all)))
    c.check("…打开它时照旧读一次裸 /refs/status（缓存心跳才是被省掉的那个请求）",
            len(plain_all) == 1 and plain_all[0]["cache_only"] is False and not plain_all[0]["refresh"],
            req_brief(plain_all))
    plain_dots2 = await c.page.eval_on_selector_all(
        ".chat-ref-chip.link .chat-ref-dot", "els => els.length")
    c.check("/refs/status 回了空 statuses：普通链接没有点，胶囊照常可用",
            plain_dots2 == 0 and await c.page.locator(".chat-ref-chip").count() == len(PLAIN_REFS),
            "dots=%d chips=%d" % (plain_dots2, await c.page.locator(".chat-ref-chip").count()))

    # 普通链接的 chip 印**URL 路径的最后一段**：`docs.acme.dev/guide/web-ui` 这串
    # 会把 chip 撑成一条横幅，而读者要的是「这是哪一页」。完整 `host/path` 一个字
    # 都不丢：它是 `label`，浮层的身份行（hover 出来的 tooltip）和 `aria-label`、
    # `×` 的 tooltip 都是整串，且浮层那一行本身就是链接。
    plain_links = await c.page.eval_on_selector_all(
        ".chat-ref-chip.link",
        """els => els.map((chip) => {
          const a = chip.querySelector('.chat-ref-link');
          const label = chip.querySelector('.chat-ref-popover .chat-ref-popover-label');
          const remove = chip.querySelector('.chat-ref-remove');
          return {
            url: chip.getAttribute('data-ref-url'),
            text: a ? a.textContent : null,
            aria: a ? a.getAttribute('aria-label') : null,
            popover: label ? label.textContent : null,
            popoverHref: label ? label.getAttribute('href') : null,
            removeTip: remove ? remove.getAttribute('title') : null,
          };
        })""")
    by_url = {row["url"]: row for row in plain_links}
    ui_link = by_url.get("https://docs.acme.dev/guide/web-ui")
    c.check("普通链接的 chip 印路径最后一段（`web-ui`，不是 `docs.acme.dev/guide/web-ui`）",
            ui_link is not None and ui_link["text"] == "web-ui", str(ui_link))
    c.check("…完整 `host/path` 留在 tooltip：浮层身份行（就是那条链接）/ aria-label / `×` 的"
            " title 都是整串",
            ui_link is not None
            and ui_link["popover"] == "docs.acme.dev/guide/web-ui"
            and ui_link["popoverHref"] == "https://docs.acme.dev/guide/web-ui"
            and ui_link["aria"] == "打开 docs.acme.dev/guide/web-ui"
            and ui_link["removeTip"] == "移除链接 docs.acme.dev/guide/web-ui", str(ui_link))
    c.check("…每一条普通链接都只印尾段（`web-ui` / `refs`），整条 `host/path` 一颗都不出现",
            [row["text"] for row in plain_links] == ["web-ui", "refs"],
            str([row["text"] for row in plain_links]))


CASES = [
    {"name": "refs_chips",
     "desc": "标题栏胶囊：/refs/status 状态点计算样式（blocked 右半橙块/终态无橙块）+ 2 秒 cache_only 心跳就地更新"
             "（点/tooltip/浮层状态行同一节点）+ 停止监视 + 浮层焦点 + 滚轮 + 无 PR 不发请求"
             "+ 普通链接只印 URL 尾段（完整 host/path 在 tooltip）",
     "run": run_refs_chips},
]
