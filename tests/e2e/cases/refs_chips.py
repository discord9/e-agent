#!/usr/bin/env python3
"""标题栏胶囊（`.chat-refs` chips）用例：

  * refs_chips —— 会话打开的胶囊条 + 缓存读取 + 停止监视 + 浮层焦点 + 滚轮：

      1. 打开会话：`/refs` 里每条链接一个 chip；点类来自 `/refs/status`
         （ready 实心绿饼、open 空心蓝环带、draft 灰饼、open+blocked 空心蓝环带 +
         右半橙块、merged 紫饼）。断言的是**计算样式**（背景色 / `::before` 环带的
         边框色 / `::after` 的 conic-gradient），不是只看 class：`blocked` 为 true
         时 `::after` 必须画出含 `rgb(217, 119, 6)` 的 `conic-gradient`，而终态
         （merged）即使后端带 `blocked:true` 也不许画橙块（`::after` 背景 `none`）。
      2. 打开时只发 `cache_only=1`（`/refs` 首读 + SSE 建连成功补读），会话列表轮询不发状态请求。
         缓存读取就地更新点、tooltip 和浮层，↻ 才发 `refresh=1`，👁 只触发一次检查。
      3. 停止监视：响应带 `watching:"stopped"` + `reason` → 点变 unknown（空心灰）、
         不再有 `blocked` 橙块、tooltip 与浮层只说停止原因、旧徽章（未解决评论）消失，
         旧的状态行/检查失败行一起撤掉。
      4. 浮层焦点：hover 打开浮层、把焦点放进浮层里的链接，读取一次缓存后
         `document.activeElement` 还是同一个节点（就地同步、行不重排）。
      5. 滚轮：胶囊条溢出时在条上 `mouse.wheel(0, 240)` 横向滚动 `scrollLeft` 增大；
         在 `.chat-ref-actions`（按钮行）上滚轮不动条带。
      6. 切换到只有普通链接的会话，仍只发 `cache_only=1` 读取。
      7. stack：一组**各自独立**的 chip —— `(⧉ 10811): (● 10803) -> (● 10804)`
         `-> (● 10691) -> (● 10810)`。stack 自己一颗（`.chat-ref-chip.stack`、
         自己的点），紧跟一个纯文本 `:`，之后每层一颗**真正的 PR chip**
         （`.chat-ref-chip.pr`、自己的 `data-ref-url`、自己的 `×`、链到 `/pull/N`），
         层间是纯文本 `→`。每一层都是这条会话真的链接（读到 stack 文档的 `layers`
         之后，前端对每一层各自 `POST /api/sessions/{id}/refs` 一次，已经在
         `refs` 里的不重复发），所以层 chip 的点来自 `/refs/status` 里**它自己那
         一条**，缓存读取改一层就只动那一颗。被关掉一层的 stack 里，stack 自己是
         `open + blocked`（空心蓝环带 + 右半橙块），层 chip 各自照常画自己的点。

  * refs_chips_resume —— #142 active:false 会话恢复：POST /api/sessions 201
      后旧列表仍标 active:false，也必须进入 live `?view=web` SSE（不是
      `/history` + 裸 `/events`）；web SSE 的 `refs-status` 只触发 cache_only
      读取并就地更新顶部 chip（ready「可合」→ merged「已合并」）。

  * refs_chips_hint —— SSE 建连成功后的 cache-only 补读与 `refs-status` 事件：
      首开（fetchChatRefs 首读 + SSE 建连补读）、restartTransport（不调
      fetchChatRefs，只重建流）、断线重连都只补一次 cache_only；事件就地更新
      胶囊/浮层并保留焦点、侧栏关闭也工作；Notice 文本不触发；双链接乱序手动
      刷新/交错手动/错误都会把手动期间的补读延后并合并，再 cache-only 读最终
      缓存校正；会话切换后旧响应/旧事件不污染；全程不 refresh=1、不 watch、不轮询。
      8. `[ref_abbr]`：配了简称的跨仓库仓库，它的 PR chip 正文印 `EE#123`、
         浮层身份行 / `aria-label` 仍是完整 `owner/repo#123`；一条跨仓库的简称
         stack（`EE⧉66`）的每一层同样是**真链接**，所以层 chip 直接印后端给的
         `EE#63 → EE#64`（`ref_short` 的答案），浮层身份行同样保留完整
         `owner/repo#63`。

为什么放在 e2e：这些断言要的是**真实产品链路** —— mock 的 `/refs`、`/refs/status`
响应经过胶囊渲染、`pollRound` 的 2 秒 tick、`applyChatRefStatus` 的就地同步，
才谈得上「同一个 DOM 节点」「浮层焦点不丢」「只发 cache_only」。计算样式更是只有
真实 Chromium 才算得出来。

"""
import asyncio
import json
import time
from urllib.parse import parse_qs, urlparse

MAIN = "chips-main"     # 带状态链接 + 一串普通链接（后者顺便把条带撑到溢出）
PLAIN = "chips-plain"   # 只有普通链接：打开时只发 cache_only 缓存读

REPO = "https://github.com/acme/widget"
URL_A = REPO + "/pull/1"   # ready
URL_B = REPO + "/pull/2"   # open
URL_C = REPO + "/pull/3"   # draft
URL_D = REPO + "/pull/4"   # open + blocked（缓存读取后改成「停止监视」）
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
    {"url": "https://docs.acme.dev/rfc/%02d-refs-chips" % n, "kind": "link",
     "label": "docs.acme.dev/rfc/%02d" % n, "short": "docs/rfc-%02d-chips" % n}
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
    {"url": "https://docs.acme.dev/guide/web-ui", "kind": "link",
     "label": "docs.acme.dev/guide/web-ui", "short": "guide/web-ui"},
    {"url": "https://docs.acme.dev/guide/refs", "kind": "link",
     "label": "docs.acme.dev/guide/refs", "short": "guide/refs"},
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
      phase 2：#1 从 ready 改成 open + blocked（缓存读取就地更新）
      phase 3：#4 变成「停止监视」（缓存里那个 open+blocked 照旧一起送来）
      phase 4：#5 merged → closed（只为一拍可观察的缓存读取，验证浮层焦点）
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
    polls = {"n": 0}  # /api/sessions 轮询次数（确保列表轮询在跑，但链接状态未跟随轮询）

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
    watches = []
    release_watch = asyncio.Event()
    watch_result = {"state": "completed", "checked": 2, "baselines": 2,
                    "failed": 0, "changed": False}

    async def on_watch(route, url, method):
        watches.append(url)
        await release_watch.wait()
        return await route.fulfill(status=200, content_type="application/json",
                                   body=json.dumps(watch_result))

    c.extra_handlers = [
        (lambda url, method: method == "POST" and url.split("?")[0].endswith("/refs/watch"), on_watch),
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

    async def read_cache():
        # Exercise in-place updates without restoring a periodic reader.
        await c.ev("() => fetchChatRefStatuses(state.sessionId)")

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
    # mock 的 SSE 会整段 fulfill 后立刻结束；停掉自动重连，让本用例的请求计数只由
    # 显式操作决定（重连补读由 refs_chips_hint 单独覆盖）。
    await c.ev("stopSSE()")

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
    posts_before = len(main_posts)
    await wait_py(lambda: len(reqs) >= 1)
    open_count = len(reqs)
    open_reqs = list(reqs)
    ticks = polls["n"]
    ticked = await wait_py(lambda: polls["n"] >= ticks + 2)
    c.check("打开时状态只发 cache_only（fetchChatRefs 首读；SSE 建连时 refs 已就绪则补读），"
            "列表轮询不增加、不自动检查",
            ticked and not watches and len(reqs) == open_count
            and 1 <= open_count <= 2
            and all(r == {"sid": MAIN, "cache_only": True, "refresh": False} for r in open_reqs),
            req_brief(reqs))
    c.check("…不重复关联已有层",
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
    # 二、缓存读取：ready → open+blocked，点/tooltip/浮层状态行就地变，只发 cache_only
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

    phase["n"] = 2
    await read_cache()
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
    c.check("缓存读取：点类就地改成 chat-ref-dot open blocked（同一次响应，不重建条带）",
            after["dotCls"] == "chat-ref-dot open blocked", after["dotCls"])
    dA2 = await dot(URL_A)
    c.check("缓存读取：点变成空心蓝环带 + 右半橙块（计算样式真的跟着变，不只是 class）",
            dA2["bg"] == TRANSPARENT and dA2["ringColor"] == BLUE
            and has_orange_block(dA2), str(dA2))
    c.check("缓存读取：chip 的 tooltip 文案变成「进行中 · 合并冲突」（不再说「可合」）",
            "进行中" in after["title"] and "合并冲突" in after["title"]
            and "可合" not in after["title"], after["title"])
    c.check("缓存读取：开着的浮层状态行就地改成「进行中 · 合并冲突」",
            kept["rowText"].strip() == "进行中 · 合并冲突", repr(kept["rowText"]))
    c.check("就地更新：chip / 点 / 浮层状态行都还是原来那几个 DOM 节点",
            kept["chip"] and kept["dot"] and kept["row"], str(kept))
    c.check("浮层一直开着（缓存读取不关浮层）", after["popHidden"] is False, str(after["popHidden"]))

    main_reqs = [r for r in reqs if r["sid"] == MAIN]
    c.check("打开会话（首读及可能的 SSE 建连补读）与主动读取缓存均带 cache_only=1，没有隐式刷新",
            len(main_reqs) == open_count + 1
            and all(r["cache_only"] and not r["refresh"] for r in reqs),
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

    phase["n"] = 3
    await read_cache()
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
    # 四、浮层焦点：读取一次缓存，activeElement 仍是同一个节点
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

    phase["n"] = 4   # #5 merged → closed：一排里最靠后的一条，可观察「整轮缓存读取跑完」
    await read_cache()
    await c.page.wait_for_function("""() => {
      const dot = document.querySelector('.chat-ref-chip[data-ref-url="%s"] .chat-ref-dot');
      return !!dot && (dot.className || '').indexOf('closed') >= 0;
    }""" % URL_E, timeout=8000)
    focus1 = await c.ev("""() => ({
      same: !!window.__focused && document.activeElement === window.__focused,
      cls: document.activeElement && document.activeElement.className,
      popHidden: document.querySelector('.chat-ref-chip[data-ref-url="%s"] .chat-ref-popover').hidden,
    })""" % URL_B)
    c.check("读取缓存之后 document.activeElement 仍是同一个浮层链接节点（不重建、不重排）",
            focus1["same"] and focus1["cls"] == "chat-ref-popover-label", str(focus1))
    c.check("…浮层也还开着（缓存读取不关正在看的浮层）", focus1["popHidden"] is False, str(focus1))

    # =====================================================================
    # 四之二、缓存读取改某一层：那颗层 chip 的点就地变（不重建、不多发请求）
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

    n_reqs_before = len(reqs)
    phase["n"] = 5
    await read_cache()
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
    c.check("缓存读取：只改一层 → 那颗层 chip 的点就地变成 merged（同一颗点节点、同一颗 chip）",
            layer_after["sameChip"] and layer_after["sameDot"]
            and layer_after["dot"] == "chat-ref-dot merged",
            str(layer_after))
    c.check("缓存读取：紫实心 %s（计算样式真的跟着变），其余三层的点一个都没动" % VIOLET,
            d_layer["bg"] == VIOLET and d_layer["w"] == "8px" and d_layer["h"] == "8px"
            and layer_after["others"] == ["chat-ref-dot draft"] * 3, str(d_layer))
    c.check("缓存读取：层 chip 的 tooltip 变成「已合并」；stack 自己那颗仍是 draft（同一颗 chip）",
            layer_after["title"] == "已合并" and layer_after["sameStackChip"]
            and layer_after["stackDot"] == "chat-ref-dot draft", str(layer_after))
    layer_reqs = reqs[n_reqs_before:]
    c.check("缓存读取：层 chip 的更新不多发一个请求（这次只有 cache_only=1 的状态读）",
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

    # 上一节的滚轮把指针移到了 chip / 浮层上，详情浮层可能仍开着并盖住下一节
    # 的按钮。先用真实用户操作点击浮层外的空白聊天区退出它，确认浮层确实关闭
    # 后，第六节再常规点击 ↻（不强制点击、不绕过可见性）。
    await c.page.set_viewport_size({"width": 1280, "height": 900})
    await c.page.mouse.click(640, 630)
    await c.page.wait_for_function(
        "() => [...document.querySelectorAll('.chat-ref-popover')]"
        ".every((pop) => pop.hidden) && activeChatRefPopover === null",
        timeout=4000)
    dismissed = await c.ev("""() => ({
      visible: [...document.querySelectorAll('.chat-ref-popover')]
        .filter((pop) => !pop.hidden).length,
      active: activeChatRefPopover === null,
    })""")
    c.check("（准备）点击浮层外空白处退出详情浮层（已确认关闭，不挡住后续按钮）",
            dismissed["visible"] == 0 and dismissed["active"], str(dismissed))

    # =====================================================================
    # 六、仅手动操作才可检查 GitHub。
    before = len(reqs)
    await c.page.locator(".chat-ref-refresh").click()
    await c.page.wait_for_function("() => !state.sessionRefs.refreshing")
    c.check("↻ 只发一次 refresh=1，不启动检查",
            not watches and reqs[before:] == [{"sid": MAIN, "cache_only": False, "refresh": True}],
            req_brief(reqs[before:]))
    before = len(reqs)
    await c.page.locator(".chat-ref-watch").click()
    await wait_py(lambda: len(watches) == 1)
    c.check("👁 等待完成回执，未提前读取缓存",
            len(watches) == 1 and watches[0].endswith("/refs/watch?wait=1")
            and len(reqs) == before and await c.page.locator(".chat-ref-watch").is_disabled(),
            str(watches))
    release_watch.set()
    await c.page.wait_for_function("() => !state.sessionRefs.checking")
    await wait_py(lambda: len(reqs) > before)
    c.check("👁 报告基线，随后只读缓存一次",
            "建立基线 2 项" in await c.page.locator("#bannerText").text_content()
            and reqs[before:] == [{"sid": MAIN, "cache_only": True, "refresh": False}],
            req_brief(reqs[before:]))
    await c.page.mouse.click(640, 630)  # 横幅改变布局时，移开指针关闭悬浮详情。
    watch_result.update(state="partial", checked=1, baselines=0, failed=1, changed=True)
    await c.page.locator(".chat-ref-watch").click()
    await c.page.wait_for_function("() => !state.sessionRefs.checking")
    await wait_py(lambda: len(reqs) == before + 2)
    message = await c.page.locator("#bannerText").text_content()
    c.check("👁 部分失败不掩盖已将变更通知加入队列",
            "1 项检查失败" in message and "已将变更通知加入队列" in message
            and "已通知 agent" not in message, message)
    await c.page.mouse.click(640, 630)
    release_watch.clear()
    await c.page.locator(".chat-ref-watch").click()
    await wait_py(lambda: len(watches) == 3)
    before = len(reqs)
    await c.page.locator("#sidebarTree .tree-row", has_text="只有普通链接").first \
        .locator(".tree-id").click()
    await c.page.wait_for_function("() => state.sessionId === 'chips-plain'")
    await c.page.wait_for_function(
        "n => document.querySelectorAll('.chat-ref-chip').length === n", arg=len(PLAIN_REFS))
    await c.ev("() => setBanner('new-session')")
    release_watch.set()
    await c.ev("stopSSE()")
    polls_before = polls["n"]
    ticked = await wait_py(lambda: polls["n"] >= polls_before + 2)
    switched_reqs = reqs[before:]
    c.check("切换会话后状态只发 cache_only（首读及可能的 SSE 建连补读），不随列表轮询发请求",
            ticked and len(watches) == 3
            and "1 项检查失败" not in await c.page.locator("#bannerText").text_content()
            and 1 <= len(switched_reqs) <= 2
            and all(r == {"sid": PLAIN, "cache_only": True, "refresh": False}
                    for r in switched_reqs),
            req_brief(switched_reqs))
    plain_dots2 = await c.page.eval_on_selector_all(
        ".chat-ref-chip.link .chat-ref-dot", "els => els.length")
    c.check("/refs/status 回了空 statuses：普通链接没有点，胶囊照常可用",
            plain_dots2 == 0 and await c.page.locator(".chat-ref-chip").count() == len(PLAIN_REFS),
            "dots=%d chips=%d" % (plain_dots2, await c.page.locator(".chat-ref-chip").count()))




# ── refs_chips_hint：SSE 建连成功后的 cache-only 补读 & refs-status 信号 ──
HINT = "chips-hint"
HINT_OTHER = "chips-hint-other"
HINT_URL_A = REPO + "/pull/21"
HINT_URL_B = REPO + "/pull/22"
HINT_OTHER_URL = REPO + "/pull/23"


def hint_ref(url, n):
    return {"url": url, "kind": "pr", "label": "acme/widget#%d" % n,
            "short": "#%d" % n}


HINT_REFS = [hint_ref(HINT_URL_A, 21), hint_ref(HINT_URL_B, 22)]
HINT_OTHER_REFS = [hint_ref(HINT_OTHER_URL, 23)]
HINT_SESSIONS = [
    {"id": HINT, "model": "flash", "role": "main", "status": "Idle", "busy": False,
     "parent_session_id": None, "title": "提示会话", "entry_count": 2,
     "created_at": "2026-01-01T00:00:00Z", "active": True},
    {"id": HINT_OTHER, "model": "flash", "role": "main", "status": "Idle",
     "busy": False, "parent_session_id": None, "title": "另一会话",
     "entry_count": 2, "created_at": "2026-01-01T00:00:00Z", "active": True},
]


async def run_refs_chips_hint(c):
    """SSE 建连成功（首开/重连/restartTransport）若 refs 已支持就补读一次
    cache-only；`event: refs-status` 也只做这一件事，且就地更新/保留焦点。
    """
    reqs, watches, gates = [], [], {}
    world = {
        HINT: {HINT_URL_A: ST("ready", "可合"), HINT_URL_B: ST("draft", "草稿")},
        HINT_OTHER: {HINT_OTHER_URL: ST("open", "进行中")},
    }
    refs_by_sid = {HINT: list(HINT_REFS), HINT_OTHER: list(HINT_OTHER_REFS)}
    events_gate = {"hold": True, "started": asyncio.Event(), "release": asyncio.Event()}

    async def on_events(route, url, method):
        if events_gate["hold"]:
            events_gate["started"].set()
            await events_gate["release"].wait()
        body = ("event: bootstrap\ndata: " + json.dumps({
            "entries": [], "locations": [], "next_before_seq": None, "replay": [],
        }) + "\n\nretry: 3000\n\n")
        return await route.fulfill(status=200, headers={"content-type": "text/event-stream"},
                                   body=body)

    async def on_status(route, url, method):
        q = parse_qs(urlparse(url).query)
        sid = url.split("/api/sessions/", 1)[1].split("/refs", 1)[0]
        cache_only = q.get("cache_only", [""])[0] == "1"
        refresh = q.get("refresh", [""])[0] == "1"
        reqs.append({"sid": sid, "cache_only": cache_only, "refresh": refresh})
        key = "manualUrl" if refresh and q.get("url") else ("manualAll" if refresh else "cache")
        gate = gates.get(key)
        if gate and gate["sid"] == sid:
            gate["started"].set()
            await gate["release"].wait()
            status = gate.get("status", 200)
            body = json.dumps({"supported": True, "statuses": gate["body"]})
            gate["done"].set()
            return await route.fulfill(status=status, content_type="application/json",
                                       body="" if status != 200 else body)
        body = json.dumps({"supported": True, "statuses": world.get(sid, {})})
        return await route.fulfill(status=200, content_type="application/json", body=body)

    async def on_refs(route, url, method):
        sid = url.split("/api/sessions/", 1)[1].split("/refs", 1)[0]
        return await route.fulfill(
            status=200, content_type="application/json",
            body=json.dumps({"supported": True, "refs": refs_by_sid.get(sid, [])}))

    async def on_watch(route, url, method):
        watches.append(url)
        return await route.fulfill(status=202, content_type="application/json",
                                   body=json.dumps({"state": "woken"}))

    c.sessions = HINT_SESSIONS
    c.history = {"entries": [], "next_before_seq": None}
    c.extra_handlers = [
        (lambda url, method: method == "POST" and url.split("?")[0].endswith("/refs/watch"), on_watch),
        (lambda url, method: method == "GET" and url.split("?")[0].endswith("/events"),
         on_events),
        (lambda url, method: method == "GET" and url.split("?")[0].endswith("/refs/status"),
         on_status),
        (lambda url, method: method == "GET" and url.split("?")[0].endswith("/refs"),
         on_refs),
    ]

    async def wait_py(cond, timeout=10.0):
        t0 = time.monotonic()
        while time.monotonic() - t0 < timeout:
            if cond():
                return True
            await c.page.wait_for_timeout(40)
        return cond()

    async def push_block(block, sid=None, ws=None, ep=None):
        await c.page.evaluate(
            "(arg) => handleSSEBlock(arg.block, arg.id, arg.ws, arg.ep)",
            {"block": block,
             "id": sid or await c.ev("state.sessionId"),
             "ws": ws or await c.ev("state.workspace.id"),
             "ep": await c.ev("sessionOpenEpoch") if ep is None else ep})

    async def push_hint():
        await push_block("event: refs-status\ndata: {}\n\n")

    async def open_hint(title, sid, chips):
        await c.page.locator("#sidebarTree .tree-row", has_text=title).first \
            .locator(".tree-id").click()
        await c.page.wait_for_function("id => state.sessionId === id", arg=sid)
        await c.page.wait_for_function(
            "n => document.querySelectorAll('.chat-ref-chip').length === n", arg=chips)
        await c.page.wait_for_function("() => state.initSource === 'history'", timeout=8000)
        await c.ev("stopSSE()")

    def dot_js(url, cls):
        return ("""() => {
          const d = document.querySelector('.chat-ref-chip[data-ref-url="%s"] .chat-ref-dot');
          return !!d && d.className === '%s';
        }""" % (url, cls))

    # 一、首开：先让 fetchChatRefs 的缓存首读落地并把 SSE 响应挂起，再放行建连，
    # 确定性验证「首读早于 SSE 订阅」的空隙由建连成功后的补读接住
    await c.start(wait_rows=len(HINT_SESSIONS))
    await c.open_sidebar()
    await c.page.locator("#sidebarTree .tree-row", has_text="提示会话").first \
        .locator(".tree-id").click()
    await c.page.wait_for_function("id => state.sessionId === id", arg=HINT)
    await c.page.wait_for_function(
        "n => document.querySelectorAll('.chat-ref-chip').length === n", arg=len(HINT_REFS))
    await c.page.wait_for_function(dot_js(HINT_URL_A, "chat-ref-dot ready"))
    await wait_py(lambda: len(reqs) >= 1)
    await asyncio.wait_for(events_gate["started"].wait(), timeout=5)
    events_gate["hold"] = False
    events_gate["release"].set()
    await c.page.wait_for_function("() => state.initSource === 'history'", timeout=8000)
    await wait_py(lambda: len(reqs) >= 2)
    await c.ev("stopSSE()")
    c.check("首开：fetchChatRefs 首读 + SSE 建连成功补读都是 cache_only，无 watch/refresh",
            reqs == [{"sid": HINT, "cache_only": True, "refresh": False}] * 2
            and not watches, "reqs=%s watches=%d" % (req_brief(reqs), len(watches)))

    # 二、refs-status 事件：侧栏关闭，只补一次 cache_only，就地点/浮层/保留焦点
    await c.close_sidebar()
    await c.page.wait_for_function("() => !state.sidebar.open")
    chip_a = c.page.locator('.chat-ref-chip[data-ref-url="%s"]' % HINT_URL_A)
    await chip_a.hover()
    pop_a = chip_a.locator(".chat-ref-popover")
    await pop_a.wait_for(state="visible", timeout=4000)
    await pop_a.locator(".chat-ref-popover-label").focus()
    await c.ev("""() => {
      const chip = document.querySelector('.chat-ref-chip[data-ref-url="%s"]');
      window.__hChip = chip;
      window.__hDot = chip.querySelector('.chat-ref-dot');
      window.__hRow = chip.querySelector('.chat-ref-popover .chat-ref-popover-state');
      window.__hFocus = document.activeElement;
    }""" % HINT_URL_A)
    world[HINT][HINT_URL_A] = ST("open", "进行中 · 合并冲突", blocked=True, unresolved=2)
    before = len(reqs)
    await push_hint()
    await c.page.wait_for_function(dot_js(HINT_URL_A, "chat-ref-dot open blocked"))
    after = await c.ev("""() => {
      const chip = document.querySelector('.chat-ref-chip[data-ref-url="%s"]');
      const row = chip && chip.querySelector('.chat-ref-popover .chat-ref-popover-state');
      const pop = chip && chip.querySelector('.chat-ref-popover');
      return {
        sameChip: chip === window.__hChip,
        sameDot: chip.querySelector('.chat-ref-dot') === window.__hDot,
        sameRow: row === window.__hRow,
        sameFocus: document.activeElement === window.__hFocus
          && !!(document.activeElement && document.activeElement.closest('.chat-ref-popover')),
        row: row ? row.textContent : '',
        popOpen: !!pop && !pop.hidden,
        sidebarOpen: state.sidebar.open,
      };
    }""" % HINT_URL_A)
    c.check("refs-status 事件：侧栏关闭时只补一次 cache_only，就地更新且浮层/焦点不变",
            reqs[before:] == [{"sid": HINT, "cache_only": True, "refresh": False}]
            and not watches and after["sameChip"] and after["sameDot"] and after["sameRow"]
            and after["sameFocus"] and after["popOpen"] and after["sidebarOpen"] is False
            and after["row"].strip() == "进行中 · 合并冲突",
            "reqs=%s state=%s" % (req_brief(reqs[before:]), after))

    # 三、Notice 文本不被解析成 refs-status；不轮询（静置后无新请求）
    before = len(reqs)
    world[HINT][HINT_URL_B] = ST("closed", "已关闭")
    notice_block = ("event: Notice\ndata: " + json.dumps({
        "text": "[自动检测 · 非用户消息] PR acme/widget#21 refs-status PR 通知",
    }, ensure_ascii=False) + "\n\n")
    await push_block(notice_block)
    await c.page.wait_for_timeout(300)
    c.check("Notice 文本不触发状态读取（静置无新请求）",
            len(reqs) == before and not watches
            and (await c.ev("""() => {
              const d = document.querySelector('.chat-ref-chip[data-ref-url="%s"] .chat-ref-dot');
              return d ? d.className : '';
            }""" % HINT_URL_B)) == "chat-ref-dot draft",
            "reqs=%s watches=%d" % (req_brief(reqs[before:]), len(watches)))

    # 四、restartTransport 只重建流、不调 fetchChatRefs：建连成功补读要接住
    before = len(reqs)
    await c.ev("restartTransport()")
    await c.page.wait_for_function(dot_js(HINT_URL_B, "chat-ref-dot closed"),
                                   timeout=8000)
    await c.ev("stopSSE()")
    c.check("restartTransport：SSE 建连成功补读一次 cache_only（不是 refresh/watch）",
            reqs[before:] == [{"sid": HINT, "cache_only": True, "refresh": False}]
            and not watches, req_brief(reqs[before:]))

    # 五、直接重连（同一条 connectSSE 成功路径）也补读 cache-only
    world[HINT][HINT_URL_A] = ST("closed", "已关闭")
    before = len(reqs)
    await c.ev("connectSSE(state.sessionId, state.workspace.id, sessionOpenEpoch, true)")
    await c.page.wait_for_function(dot_js(HINT_URL_A, "chat-ref-dot closed"),
                                   timeout=8000)
    await c.ev("stopSSE()")
    c.check("断线重连：SSE 建连成功补读一次 cache_only（无 watch/refresh）",
            reqs[before:] == [{"sid": HINT, "cache_only": True, "refresh": False}]
            and not watches, req_brief(reqs[before:]))

    # 六、双链接乱序手动整表：A 已读旧值还在等 B 时收到 refs-status；
    # 缓存补读必须等到手动结束，再读最终缓存把 A 校正（不让迟到手动结果盖回 A）
    world[HINT][HINT_URL_A] = ST("ready", "可合")
    world[HINT][HINT_URL_B] = ST("draft", "草稿")
    manual_gate = {"sid": HINT, "started": asyncio.Event(),
                   "release": asyncio.Event(), "done": asyncio.Event(),
                   "body": {HINT_URL_A: ST("draft", "草稿"),
                            HINT_URL_B: ST("open", "进行中")}}
    cache_gate = {"sid": HINT, "started": asyncio.Event(),
                  "release": asyncio.Event(), "done": asyncio.Event(),
                  "body": {HINT_URL_A: ST("merged", "已合并"),
                           HINT_URL_B: ST("open", "进行中")}}
    gates["manualAll"], gates["cache"] = manual_gate, cache_gate
    before = len(reqs)
    await c.ev("() => { window.__hManual = refreshAllChatRefStatuses(); }")
    await asyncio.wait_for(manual_gate["started"].wait(), timeout=5)
    await push_hint()
    await c.page.wait_for_timeout(150)
    c.check("手动全量在途收到 refs-status：先不发 cache-only（延后到手动结束）",
            reqs[before:] == [{"sid": HINT, "cache_only": False, "refresh": True}]
            and not cache_gate["started"].is_set(),
            req_brief(reqs[before:]))
    manual_gate["release"].set()
    await asyncio.wait_for(manual_gate["done"].wait(), timeout=5)
    await asyncio.wait_for(cache_gate["started"].wait(), timeout=5)
    interim = await c.ev("""() => ({
      dotA: (document.querySelector('.chat-ref-chip[data-ref-url="%s"] .chat-ref-dot') || {}).className,
      dotB: (document.querySelector('.chat-ref-chip[data-ref-url="%s"] .chat-ref-dot') || {}).className,
    })""" % (HINT_URL_A, HINT_URL_B))
    cache_gate["release"].set()
    await asyncio.wait_for(cache_gate["done"].wait(), timeout=5)
    await c.page.wait_for_function(dot_js(HINT_URL_A, "chat-ref-dot merged"))
    final = await c.ev("""() => ({
      a: state.sessionRefs.statuses[%s] && state.sessionRefs.statuses[%s].state,
      b: state.sessionRefs.statuses[%s] && state.sessionRefs.statuses[%s].state,
      dotA: (document.querySelector('.chat-ref-chip[data-ref-url="%s"] .chat-ref-dot') || {}).className,
      dotB: (document.querySelector('.chat-ref-chip[data-ref-url="%s"] .chat-ref-dot') || {}).className,
    })""" % (json.dumps(HINT_URL_A), json.dumps(HINT_URL_A),
             json.dumps(HINT_URL_B), json.dumps(HINT_URL_B),
             HINT_URL_A, HINT_URL_B))
    c.check("双链接乱序：手动旧 A 落地后由结束后的 cache-only 最终缓存校正，B 不回退",
            interim["dotA"] == "chat-ref-dot draft" and interim["dotB"] == "chat-ref-dot open"
            and final["a"] == "merged" and final["b"] == "open"
            and final["dotA"] == "chat-ref-dot merged" and final["dotB"] == "chat-ref-dot open"
            and reqs[before:] == [{"sid": HINT, "cache_only": False, "refresh": True},
                                  {"sid": HINT, "cache_only": True, "refresh": False}]
            and not watches, "%s interim=%s final=%s" % (req_brief(reqs[before:]), interim, final))

    # 6b、交错手动 + 错误：单条重试先结束不能提前补读；整表最后失败仍要补读一次
    world[HINT][HINT_URL_A] = ST("ready", "可合")
    world[HINT][HINT_URL_B] = ST("draft", "草稿")
    full_gate = {"sid": HINT, "status": 500, "started": asyncio.Event(),
                 "release": asyncio.Event(), "done": asyncio.Event(), "body": {}}
    url_gate = {"sid": HINT, "started": asyncio.Event(),
                "release": asyncio.Event(), "done": asyncio.Event(),
                "body": {HINT_URL_A: ST("draft", "草稿")}}
    cache_gate = {"sid": HINT, "started": asyncio.Event(),
                  "release": asyncio.Event(), "done": asyncio.Event(),
                  "body": {HINT_URL_A: ST("merged", "已合并"),
                           HINT_URL_B: ST("closed", "已关闭")}}
    gates["manualAll"], gates["manualUrl"], gates["cache"] = full_gate, url_gate, cache_gate
    before = len(reqs)
    await c.ev("() => { window.__hFull = refreshAllChatRefStatuses(); }")
    await asyncio.wait_for(full_gate["started"].wait(), timeout=5)
    await c.page.evaluate("(u) => { window.__hRetry = refreshChatRefStatus({url: u}); }", HINT_URL_A)
    await asyncio.wait_for(url_gate["started"].wait(), timeout=5)
    await push_hint()
    await c.page.wait_for_timeout(120)
    c.check("交错手动在途：不发 cache-only（等到最后一个手动请求结束）",
            reqs[before:] == [{"sid": HINT, "cache_only": False, "refresh": True},
                              {"sid": HINT, "cache_only": False, "refresh": True}]
            and not cache_gate["started"].is_set(),
            req_brief(reqs[before:]))
    url_gate["release"].set()
    await asyncio.wait_for(url_gate["done"].wait(), timeout=5)
    await c.page.wait_for_timeout(120)
    early = await c.ev("() => state.sessionRefs.retrying === ''")
    c.check("单条重试先结束：整表刷新仍在途时不提前补读",
            early and not cache_gate["started"].is_set(),
            "retrying=%r cacheStarted=%s" % (early, cache_gate["started"].is_set()))
    full_gate["release"].set()
    await asyncio.wait_for(full_gate["done"].wait(), timeout=5)
    await asyncio.wait_for(cache_gate["started"].wait(), timeout=5)
    cache_gate["release"].set()
    await asyncio.wait_for(cache_gate["done"].wait(), timeout=5)
    await c.page.wait_for_function(dot_js(HINT_URL_A, "chat-ref-dot merged"))
    final2 = await c.ev("""() => ({
      a: state.sessionRefs.statuses[%s] && state.sessionRefs.statuses[%s].state,
      restoring: state.sessionRefs.refreshing || state.sessionRefs.retrying,
    })""" % (json.dumps(HINT_URL_A), json.dumps(HINT_URL_A)))
    c.check("整表手动失败后仍补读一次最终缓存并落地（无 stuck busy）",
            final2["a"] == "merged" and final2["restoring"] == ""
            and reqs[before:] == [{"sid": HINT, "cache_only": False, "refresh": True},
                                  {"sid": HINT, "cache_only": False, "refresh": True},
                                  {"sid": HINT, "cache_only": True, "refresh": False}]
            and not watches, "%s %s" % (req_brief(reqs[before:]), final2))
    gates.clear()

    # 七、会话切换：旧会话在途缓存响应与陈旧 refs-status 块都不污染新会话
    ws_id = await c.ev("state.workspace.id")
    old_ep = await c.ev("sessionOpenEpoch")
    stale_gate = {"sid": HINT, "started": asyncio.Event(),
                  "release": asyncio.Event(), "done": asyncio.Event(),
                  "body": {HINT_URL_A: ST("draft", "草稿"),
                           HINT_URL_B: ST("merged", "已合并")}}
    gates["cache"] = stale_gate
    await push_hint()
    await asyncio.wait_for(stale_gate["started"].wait(), timeout=5)
    await c.open_sidebar()
    await open_hint("另一会话", HINT_OTHER, len(HINT_OTHER_REFS))
    await c.page.wait_for_function(dot_js(HINT_OTHER_URL, "chat-ref-dot open"))
    stale_gate["release"].set()
    await asyncio.wait_for(stale_gate["done"].wait(), timeout=5)
    await c.page.wait_for_timeout(200)
    gates.clear()
    switched = await c.ev("""() => ({
      sid: state.sessionId,
      refsSid: state.sessionRefs && state.sessionRefs.id,
      urls: [...document.querySelectorAll('.chat-ref-chip')].map((c) => c.getAttribute('data-ref-url')),
      dot: (document.querySelector('.chat-ref-chip[data-ref-url="%s"] .chat-ref-dot') || {}).className,
      stale: !!(state.sessionRefs && state.sessionRefs.statuses
        && state.sessionRefs.statuses[%s]),
    })""" % (HINT_OTHER_URL, json.dumps(HINT_URL_A)))
    reqs_before_stale = len(reqs)
    await push_block("event: refs-status\ndata: {}\n\n", HINT, ws_id, old_ep)
    await c.page.wait_for_timeout(200)
    c.check("会话切换：旧会话在途响应/陈旧 refs-status 均被拒绝，新会话保持原样",
            switched["sid"] == HINT_OTHER and switched["refsSid"] == HINT_OTHER
            and switched["urls"] == [HINT_OTHER_URL]
            and switched["dot"] == "chat-ref-dot open" and not switched["stale"]
            and len(reqs) == reqs_before_stale and not watches,
            "%s new=%s" % (switched, req_brief(reqs[reqs_before_stale:])))


# ── refs_chips_resume：#142 resume 后必须走 live ?view=web attach ──
RESUME = "chips-resume"
RESUME_URL = REPO + "/pull/51"
RESUME_REFS = [{"url": RESUME_URL, "kind": "pr",
                "label": "acme/widget#51", "short": "#51"}]
RESUME_SESSIONS = [
    {"id": RESUME, "model": "flash", "role": "main", "status": "Finished",
     "busy": False, "parent_session_id": None, "title": "历史恢复会话",
     "entry_count": 2, "created_at": "2026-01-01T00:00:00Z", "active": False},
]


async def run_refs_chips_resume(c):
    """active:false 的历史会话点击恢复：POST /api/sessions {id} 返回 201 后，
    旧列表里的行仍是 active:false，但恢复成功本身就是 live 证据——必须进入
    live `?view=web` SSE（不是 `/history` + 裸 `/events`）。

    web SSE 收到 `refs-status` 后只补一次 cache_only 读取并就地更新顶部 chip
    （同一颗 chip / 点节点）：ready「可合」→ merged「已合并」。mock 的会话
    列表全程保持 active:false（旧列表不会自己变新），所以修复前的实现会请求
    `/history` 与裸 `/events`，被 `?view=web` 断言抓住。
    """
    status_reqs, events_reqs, watches = [], [], []
    world = {"row": ST("ready", "可合")}
    gates = {"started": asyncio.Event(), "release": asyncio.Event()}

    async def on_events(route, url, method):
        events_reqs.append(url)
        gates["started"].set()
        await gates["release"].wait()
        body = ("event: bootstrap\ndata: " + json.dumps({
            "entries": [], "locations": [], "next_before_seq": None, "replay": [],
        }) + "\n\nevent: refs-status\ndata: {}\n\nretry: 3000\n\n")
        return await route.fulfill(status=200,
                                   headers={"content-type": "text/event-stream"},
                                   body=body)

    async def on_status(route, url, method):
        q = parse_qs(urlparse(url).query)
        status_reqs.append({"cache_only": q.get("cache_only", [""])[0] == "1",
                            "refresh": q.get("refresh", [""])[0] == "1"})
        body = json.dumps({"supported": True, "statuses": {RESUME_URL: world["row"]}})
        return await route.fulfill(status=200, content_type="application/json", body=body)

    async def on_refs(route, url, method):
        return await route.fulfill(
            status=200, content_type="application/json",
            body=json.dumps({"supported": True, "refs": RESUME_REFS}))

    async def on_watch(route, url, method):
        watches.append(url)
        return await route.fulfill(status=202, content_type="application/json",
                                   body=json.dumps({"state": "woken"}))

    c.sessions = RESUME_SESSIONS
    c.history = {"entries": [], "next_before_seq": None}
    c.extra_handlers = [
        (lambda url, method: method == "POST"
                               and url.split("?")[0].endswith("/refs/watch"), on_watch),
        (lambda url, method: method == "GET"
                               and url.split("?")[0].endswith("/events"), on_events),
        (lambda url, method: method == "GET"
                               and url.split("?")[0].endswith("/refs/status"), on_status),
        (lambda url, method: method == "GET"
                               and url.split("?")[0].endswith("/refs"), on_refs),
    ]

    async def wait_py(cond, timeout=10.0):
        t0 = time.monotonic()
        while time.monotonic() - t0 < timeout:
            if cond():
                return True
            await c.page.wait_for_timeout(40)
        return cond()

    await c.start(wait_rows=len(RESUME_SESSIONS))
    await c.open_sidebar()
    await c.page.locator("#sidebarTree .tree-row", has_text="历史恢复会话").first \
        .locator(".tree-id").click()
    await c.page.wait_for_function("id => state.sessionId === id", arg=RESUME)
    await wait_py(lambda: gates["started"].is_set())
    await c.page.wait_for_function(
        """u => !!(state.sessionRefs && state.sessionRefs.statuses
                   && state.sessionRefs.statuses[u]
                   && document.querySelector(
                        '.chat-ref-chip[data-ref-url="' + u + '"] .chat-ref-dot.ready'))""",
        arg=RESUME_URL)
    before_state = await c.page.evaluate("""u => {
      const chip = document.querySelector('.chat-ref-chip[data-ref-url="' + u + '"]');
      const dot = chip && chip.querySelector('.chat-ref-dot');
      window.__resumeChip = chip;
      window.__resumeDot = dot;
      return {dot: dot ? dot.className : '', title: chip ? chip.title : ''};
    }""", RESUME_URL)
    before = len(status_reqs)
    world["row"] = ST("merged", "已合并")
    gates["release"].set()
    await c.page.wait_for_function("""u => {
      const chip = document.querySelector('.chat-ref-chip[data-ref-url="' + u + '"]');
      const dot = chip && chip.querySelector('.chat-ref-dot');
      return !!dot && dot.className === 'chat-ref-dot merged';
    }""", arg=RESUME_URL)
    await wait_py(lambda: len(status_reqs) > before)
    await c.ev("stopSSE()")
    after = await c.page.evaluate("""u => {
      const chip = document.querySelector('.chat-ref-chip[data-ref-url="' + u + '"]');
      const dot = chip && chip.querySelector('.chat-ref-dot');
      return {
        sameChip: !!chip && chip === window.__resumeChip,
        sameDot: !!dot && dot === window.__resumeDot,
        dot: dot ? dot.className : '',
        title: chip ? chip.title : '',
      };
    }""", RESUME_URL)

    c.check("#142：active:false 恢复（POST 201）后走 live ?view=web（不读 /history、不发裸 /events）",
            c.records["create"] == ['{"id":"%s"}' % RESUME]
            and len(events_reqs) == 1
            and events_reqs[0].endswith("/api/sessions/%s/events?view=web" % RESUME)
            and not c.records["history"],
            "create=%r events=%r history=%r"
            % (c.records["create"], events_reqs, c.records["history"]))
    c.check("顶部 chip 先显示旧缓存状态，refs-status 后只做 cache_only 读取",
            before_state["dot"] == "chat-ref-dot ready" and before_state["title"] == "可合"
            and len(status_reqs) > before
            and all(r["cache_only"] and not r["refresh"] for r in status_reqs)
            and not watches,
            "before=%d status=%r watches=%r"
            % (before, status_reqs, watches))
    c.check("web SSE 的 refs-status 就地更新同一颗顶部 chip（可合 → 已合并）",
            after["sameChip"] and after["sameDot"]
            and after["dot"] == "chat-ref-dot merged" and after["title"] == "已合并",
            "%s -> %s" % (before_state, after))


CASES = [
    {"name": "refs_chips",
     "desc": "标题栏胶囊：/refs/status 状态点计算样式（blocked 右半橙块/终态无橙块）+ 手动刷新与缓存读取就地更新"
             "（点/tooltip/浮层状态行同一节点）+ 停止监视 + 浮层焦点 + 滚轮 + 无自动查询",
     "run": run_refs_chips},
    {"name": "refs_chips_hint",
     "desc": "SSE 建连成功（首开/restartTransport/断线重连）cache-only 补读 + refs-status 事件就地点/浮层/保留焦点"
             " + 侧栏关闭 + 不解析 Notice/不 refresh/不 watch + 双链接乱序/交错手动/错误/会话切换",
     "run": run_refs_chips_hint},
    {"name": "refs_chips_resume",
     "desc": "#142：active:false 恢复 POST 201 后走 live ?view=web SSE，refs-status 触发 cache_only 读取"
             "并就地更新顶部 chip（旧列表一直 active:false）",
     "run": run_refs_chips_resume},
]
