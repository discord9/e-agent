/* =============================================================================
 * app.js — 核心：全局状态（state）、常量、DOM 引用（els）、通用工具函数、
 * 认证（api/token）。共享的状态/常量/工具必须在本文件最先声明。
 *
 * 加载顺序（server.rs 与 test_harness.py 按同一清单拼接进同一个 <script>）：
 *   app.js → render.js → sessions.js → tasks.js → sse.js
 * 同一 script 内顶层 function 声明全部提升（hoisting），跨文件互调无需
 * export/import；顶层 const/let 按拼接顺序初始化，因此 state/els/常量
 * 必须位于最前。事件绑定与启动（init）在最后一个文件 sse.js 尾部执行，
 * 保证所有定义就绪后再绑定/启动。
 * =============================================================================*/


"use strict";

/* 历史分页：每页条数。长会话分块加载/渲染，避免一次渲染上千条 DOM
   导致移动/桌面浏览器滚动卡死。 */
const HISTORY_PAGE = 200;

/* 长文本「预览 + 展开全文」阈值：超过则默认折叠为预览 + 展开按钮。
   工具参数原 600 也统一为此值（预览 + 一键展开的成本相同，统一更可预期）。 */
const LONG_TEXT_THRESHOLD = 300;

/* 消息列表上限：els.messages 直接子块超过该数时，把最早的一批「已完成」
   块折叠进顶部占位 details（.older-collapse）。只约束渲染块数，不删数据、
   不动后端（历史仍可滚动分页加载）。 */
const MAX_MESSAGE_BLOCKS = 300;

/* 输入框默认 placeholder；applyStatus 在 Finished 之外的状态恢复它
   （openSession 每次 applyStatus("Idle") 都会重置输入区）。 */
const PROMPT_PLACEHOLDER = "输入消息：Enter 发送，Shift+Enter 换行…";

/* =====================================================================
 * 全局状态
 * ===================================================================*/
const state = {
  // 全局回退 token（独立稳定，不随激活 workspace 变化）：初始化读 legacy
  // eagent_token 键；顶部 tokenInput 写它；workspace 单独配置的 token 优先。
  globalToken: localStorage.getItem("eagent_token") || "",
  // 激活 workspace 的派生 token（= ws.token || globalToken；兼容既有引用
  // state.token 的代码，切换/输入时重新派生；绝不作全局回退使用）。
  token: "",
  workspaces: [],            // [{id,name,url,token}] 多服务器实例（initWorkspaces 填充）
  workspace: null,           // 当前激活的 workspace 对象（state.token 是其派生字段）
  sessionId: null,           // 当前打开的会话
  status: "Idle",
  waitingInput: null,        // 当前展示的 {callId, questions}；回答严格绑定此 call_id
  waitingSubmit: null,       // 在途回答的捕获快照；用于禁用/去重与 stale 防护
  waitingDrafts: {},         // wsId:sessionId:callId[:question] -> draft；新问题绝不继承旧问题草稿
  waitingChoices: {},        // 同键 -> 多问里点选的选项 id（点选不自动提交，只填这张卡）
  pendingQuestions: null,    // 异步待回答问题 [{callId, questions}]（不阻塞会话；每卡独立 call_id）
  pendingCards: new Map(),   // callId -> {root,input,button,status,pending,submitted}
  lastStatusPayload: {},     // wsId:sessionId -> latest SSE status payload，切回缓存时重建等待面板
  initSource: null,          // "history" | "snapshot" | null —— 初始渲染来源
  pollTimer: null,
  pollGen: 0,              // 轮询代次：stopPolling 递增，使在途轮询的续调度失效
  lastValidateSig: null,     // 上一轮校验问题签名（相同则不再刷 banner）
  validateBannerUp: false,   // 当前 banner 是否由校验提示占用（恢复数据后只清自己的）
  sse: { ctrl: null, retryTimer: null, stopped: false, gen: 0 },
  acc: null,                 // 增量渲染累积器（见 newAccumulator）
  nextBeforeSeq: null,       // 历史分页游标：下一段更早历史的 before_seq（loadHistory 响应里取；null=没有更多）
  nextOlderSession: null,    // 该游标所属的会话 id（zero-copy fork 的继承前缀：更早的行存在源会话里；null=本会话）
  webOlderPages: [],         // Web bootstrap head 之前已加载的 {entries,locations} 物理页
  webHeadLocations: [],      // 当前 Web bootstrap head 的 EntryLocation 元数据
  webHeadEntries: [],        // 当前 Web bootstrap head；用于填补重连时的物理 gap
  webGapCursor: null,        // 新 head 与已加载旧页之间尚未读取的物理区间
  webGapAnchor: null,        // 当前已加载 gap 中最早页的第一个物理位置
  sessionRefs: null,         // {id, supported, refs, editorOpen, kind, draft, error, busy} 当前会话 PR/issue 链接；
                             // supported=false（JSONL）时整个编辑区隐藏，而不是显示空列表
  chatRefStatusByUrl: {},    // 圆点的「上一次观测」记忆：键 = workspace.id + "\n" + url（上限 256 条，
                             // 按写入顺序淘汰）。切换/重开会话时先用它把 chips 的圆点画上，再让后台那一次
                             // 请求校正（服务端 60 秒缓存省掉的是 GitHub 调用，不是这一次往返）。按 workspace
                             // 分键：同一个 URL 在不同 workspace 的 server 上可以有不同观测，不能互相播种
  sessionUsage: null,        // 当前会话持久化累计用量 {input_tokens, output_tokens}（含子会话，重启不清零）；
                             // 打开会话时拉 /usage 填充，切换/关闭时置 null；null → 用量行回退 live 进程计数
  lastUsage: null,           // 最近一次 live Usage 事件（applyUsage 记录）：context_input/context_window 来源；
                             // /usage 响应到达时 refreshUsageLine 按它重刷；切换/关闭会话时置 null
  // GoalBar 的续跑投影：GET /goal 的 continuation 与 SSE GoalContinuation 共用同一份状态。
  // goalContinuation=null 表示「未知/旧服务没提供」而不是 off（旧服务绝不误报）。
  goalSnapshot: null,        // 当前显示的 goal 快照（null=无 goal / 换会话清空）
  goalContinuation: null,    // 归一化后的 {state,unit,total,remaining,reason} | null
  goalVersion: 0,            // goal 快照更新代次（防慢 GET 覆盖较新的 SSE/快照状态）
  goalContVersion: 0,        // continuation 更新代次（同上，按字段独立守卫）
  goalConn: -1,              // 最新 GET /goal 发起时所属的连接代次（只由 fetchGoal 写入）
  goalGetSeq: 0,             // 最新 GET /goal 请求身份（迟到的旧请求响应据此丢弃）
  goalLiveConn: -1,          // 本连接代次上是否已应用 live GoalUpdated（早期快照不得覆盖它）
  goalContLiveConn: -1,      // 本连接代次上是否已应用 live GoalContinuation
  goalCommandSeq: 0,         // 最新 /goal POST 命令身份（同会话迟到 POST 不得覆盖较新输入/回执）
  goalContinueReceipt: null, // /goal continue 待观察回执 {sid,wid,ep,expect,accepted,applied}
  usagePreCompaction: false, // 用量行标注“（压缩前）”：压缩成功（Display "compacted: …"；旧 Notice 兼容）后置 true，
                             // 下一次普通模型轮的 fresh Usage 到达时清 false。压缩自身发出的旧基线
                             // Usage 不清除它（见 sse.js 的 compactionUsagePending 挂起逻辑）。
  compactionUsagePending: false, // 压缩成功 Display（旧 Notice 兼容）之后、压缩自身旧基线 Usage 到达之前：挂起“下一次
                             // Usage 清除标注”的动作——紧跟在 Display（旧 Notice 兼容）后的那条 Usage 展示的正是压缩前
                             // 的旧值，不是普通轮的新值（runner 的 compact_operation 先 emit 投影
                             // Display（旧 Notice 兼容），再 apply_usage 旧基线）。
  loadingOlder: false,       // 是否正在加载更早历史（防重入）
  olderDone: false,          // 更早历史已全部加载（next_before_seq 为 null）
  lastList: [],              // 最近一次轮询拿到的激活 workspace 会话缓存
                             //（聚合模式下 = 激活 workspace 的列表；所有既有单服务器路径不变）
  workspaceLists: {},        // workspaceId -> session[]：每台服务器各自的 /api/sessions 缓存
                             //（聚合侧边栏的数据源；由各自 pollWorkspaceSessions 刷新）
  workspaceErrors: {},       // workspaceId -> error string|null：轮询失败标记（侧边栏显示「无法连接」）
  queue: [],                 // 排队提示（FIFO；最多显示 3 条 + "+N"）
  queueExpanded: false,      // 排队条是否展开显示全部（默认收起）
  queues: {},                // wsId:sessionId -> queued prompt 快照（方案 B：切走保存、切回恢复；可能过期）
  pendingPrompts: new Map(), // wsId:sessionId -> in-flight/accepted prompt records (not queue snapshots)
  latestLocalPrompts: new Map(), // wsId:sessionId -> latest normal prompt submitted locally
  composerImages: [],        // current composer image attachments [{mime,data,bytes,width,height,url,...}] (memory only)
  composerAudios: [],        // current composer audio attachments [{name,mime,data,bytes}] (memory only)
  composerVideos: [],        // current composer video attachments [{name,mime,data,bytes}] (memory only, max 1)
  deepLink: { pending: null, handled: false, probing: false, attemptEpoch: -1 },
  // URL ?session= 深链：pending=待打开 id；handled=已消费（一次性）；
  // probing+attemptEpoch=深链 attempt 标记（防重复发起 + SSE 404 恢复判定）
  sessionStates: {},         // wsId:sessionId -> {html, scrollTop, nextBeforeSeq, olderDone, draft}：切走时保存，切回时恢复（不重新加载历史）
  sidebar: {                 // 会话侧边栏
    open: false,             // 是否打开
    expanded: new Set(),     // 已展开的主会话 id（会话树；重绘时保留）
    filter: "",              // 筛选关键词（已小写化）；空 = 默认显示
    filterRefs: new Map(),  // wsId → Set(会话 id)：该 workspace 里「链接了这个 PR/issue 的会话」（title/id 匹配之外的并集项）
    filterRefGen: 0,        // 数字筛选的请求代次：输入变化/切 workspace 都 +1，迟到的旧响应据此丢弃
    filterRefTimer: null,    // 数字筛选的防抖定时器（不为每个按键查一次）
    filterRefFailed: false,  // 链接号查询真的失败了（HTTP/网络）：筛选框下挂一行状态，别装作「没有命中」
    showAllWs: new Set(),   // 每 workspace 独立：已展开全部主会话的 wsId 集合（超出 15 条限制时）
    draggingPin: false,      // 置顶拖拽进行中：轮询期间跳过树重绘，防被 capture 的行节点被重建打断（同 renameActive）
  },
  tasks: {                   // 运行中任务（composer 折叠条/面板 + 消息列表输出块）
    list: [],                // 多 workspace 聚合的最近一次 /api/tasks 全量结果
                             //（每任务带 _ws 标记；面板按激活 workspace 过滤，
                             //  侧边栏环绕点消费全量）
    byWorkspace: {},         // workspaceId -> task[]：各 workspace 独立的 /api/tasks
                             // 缓存（聚合轮询的 stale 保留 + 面板过滤数据源）
    finished: [],            // 已完成任务（GET /api/tasks/finished，来自持久化
                             // session_entries，newest first；每项带 _ws 标记；
                             // 「已完成」小节展开时才按需拉取，不随任务拉取刷新）
    finishedByWorkspace: {}, // workspaceId -> finished[]：已完成列表的 per-workspace
                             // 缓存（stale 保留 + 面板过滤数据源）
    cancelling: new Set(),   // 正在取消的任务 id（防重复点击）
    composerOpen: false,     // composer 任务面板展开状态（默认收起）
    finishedCollapsed: true, // 已完成分组折叠状态（默认折叠；header 切换，页面生命周期内保持，刷新重置）
    pollers: new Map(),      // 展开中 bash 行的 output 轮询句柄（key=session_id:id → interval id）
    streams: new Map(),      // 展开中 delegate 行的 SSE AbortController（key=session_id:id）
    streamText: new Map(),   // 展开中 delegate 行的已累积流式文本（key → string，重绘恢复用）
    degraded: new Set(),     // bash 行 output 端点 404/不可用 → 降级静态尾部（key；重绘不再重启轮询）
  },
  renameActive: false,       // 行内重命名进行中：轮询期间跳过树重绘，防编辑框被冲掉
  wsCreatePending: new Set(),// 侧边栏组头「+」在途新建（wsId 集合）：请求期间按钮禁用/忽略重复点击
};

/* 常用 DOM 引用 */
const $ = (id) => document.getElementById(id);
const els = {
  topActions: $("topActions"), backParentBtn: $("backParentBtn"), connState: $("connState"),
  banner: $("banner"), bannerText: $("bannerText"), bannerClose: $("bannerClose"),
  tokenInput: $("tokenInput"), tokenToggle: $("tokenToggle"),
  chatView: $("chatView"), chatEmpty: $("chatEmpty"),
  chatBusy: $("chatBusy"), chatSessionId: $("chatSessionId"), chatRefs: $("chatRefs"),
  chatStatus: $("chatStatus"), usageInfo: $("usageInfo"),
  messages: $("messages"), promptInput: $("promptInput"), queueBar: $("queueBar"),
  composerAttachments: $("composerAttachments"), imageInput: $("imageInput"),
  audioInput: $("audioInput"), videoInput: $("videoInput"),
  goalBar: $("goalBar"), goalPanel: $("goalPanel"),
  waitingInputPanel: $("waitingInputPanel"), waitingInputQuestions: $("waitingInputQuestions"),
  waitingInputStatus: $("waitingInputStatus"), waitingInputError: $("waitingInputError"),
  pendingQuestionsPanel: $("pendingQuestionsPanel"), pendingQuestionsList: $("pendingQuestionsList"),
  promptLabel: $("promptLabel"),
  slashMenu: $("slashMenu"), forkMenu: $("forkMenu"),
  composerMeta: $("composerMeta"),
  jumpBottomBtn: $("jumpBottomBtn"),
  sendBtn: $("sendBtn"), cancelBtn: $("cancelBtn"), compactBtn: $("compactBtn"),
  sidebarBtn: $("sidebarBtn"), sidebarOverlay: $("sidebarOverlay"),
  sidebar: $("sidebar"), sidebarCloseBtn: $("sidebarCloseBtn"),
  sidebarFilter: $("sidebarFilter"),
  sidebarFilterHint: $("sidebarFilterHint"),
  sidebarTree: $("sidebarTree"),
  tasksToggleBar: $("tasksToggleBar"), composerTasks: $("composerTasks"),
  workspaceSelect: $("workspaceSelect"), workspaceAddBtn: $("workspaceAddBtn"),
  workspaceRemoveBtn: $("workspaceRemoveBtn"), workspaceEditor: $("workspaceEditor"),
  wsNameInput: $("wsNameInput"), wsUrlInput: $("wsUrlInput"), wsTokenInput: $("wsTokenInput"),
  wsSaveBtn: $("wsSaveBtn"), wsCancelBtn: $("wsCancelBtn"),
  usageDashboardBtn: $("usageDashboardBtn"), usageDashboard: $("usageDashboard"),
  usageTitle: $("usageTitle"), usageScopeNote: $("usageScopeNote"), usageUpdatedAt: $("usageUpdatedAt"),
  usageRefreshBtn: $("usageRefreshBtn"), usageCloseBtn: $("usageCloseBtn"),
  githubNotifyBtn: $("githubNotifyBtn"), githubNotifyCount: $("githubNotifyCount"),
  githubNotifyPopover: $("githubNotifyPopover"), githubNotifyClose: $("githubNotifyClose"),
  githubNotifyError: $("githubNotifyError"), githubNotifyList: $("githubNotifyList"),
  githubNotifyUpdated: $("githubNotifyUpdated"), githubNotifyMore: $("githubNotifyMore"),
  githubNotifyInbox: $("githubNotifyInbox"), githubNotifyMarkRead: $("githubNotifyMarkRead"),
  githubNotifyReadStatus: $("githubNotifyReadStatus"),
  usageFilters: $("usageFilters"), usageFrom: $("usageFrom"), usageTo: $("usageTo"),
  usageRootSession: $("usageRootSession"), usageModel: $("usageModel"),
  usageRole: $("usageRole"), usageKind: $("usageKind"), usageBucket: $("usageBucket"),
  usageResetBtn: $("usageResetBtn"),
  usageStatus: $("usageStatus"), usageContent: $("usageContent"), usageKpis: $("usageKpis"),
  usageTable: $("usageTable"), usageTableNote: $("usageTableNote"),
};

/* =====================================================================
 * 小工具
 * ===================================================================*/
function escapeHtml(s) {
  return String(s).replace(/[&<>"']/g, (c) => ({
    "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;",
  }[c]));
}

function el(tag, cls, text) {
  const e = document.createElement(tag);
  if (cls) e.className = cls;
  if (text != null) e.textContent = text;
  return e;
}

/* 图钉 SVG（fill 继承 currentColor——emoji 📌 不吃 color，状态色
   （灰⇄金）必须用 SVG 才能切换）。返回 innerHTML 字符串。 */
function pinSvg() {
  return '<svg class="pin-icon" viewBox="0 0 24 24" width="16" height="16" ' +
    'aria-hidden="true" focusable="false" fill="currentColor">' +
    '<path d="M8 2h8a1 1 0 0 1 .7 1.7l-1.2 1.2v4.35c0 .8.32 1.56.88 2.12l1.54 1.54A1.22 1.22 0 0 1 17.06 15H12.8L12 22.25 11.2 15H6.94a1.22 1.22 0 0 1-.86-2.09l1.54-1.54a3 3 0 0 0 .88-2.12V4.9L7.3 3.7A1 1 0 0 1 8 2Z"/>' +
    '</svg>';
}

/* 归档盒 SVG（fill 继承 currentColor，状态色灰⇄暗红跟随 .on）。
   返回 innerHTML 字符串。 */
function archiveSvg() {
  return '<svg class="archive-icon" viewBox="0 0 24 24" width="16" height="16" ' +
    'aria-hidden="true" focusable="false" fill="currentColor">' +
    '<path d="M3 4.5A1.5 1.5 0 0 1 4.5 3h15A1.5 1.5 0 0 1 21 4.5V6a1.5 1.5 0 0 1-1.5 1.5h-15A1.5 1.5 0 0 1 3 6V4.5ZM4.5 9h15l-1.1 10.2a2 2 0 0 1-2 1.8h-8.8a2 2 0 0 1-2-1.8L4.5 9Zm7.5 3a1 1 0 0 0-1 1v1h-1a1 1 0 0 0 0 2h4a1 1 0 0 0 0-2h-1v-1a1 1 0 0 0-1-1Z"/>' +
    '</svg>';
}

function truncate(s, n) {
  s = String(s);
  return s.length > n ? s.slice(0, n) + "\n… (省略 " + (s.length - n) + " 字符)" : s;
}

function fmtTime(iso) {
  if (!iso) return "";
  const d = new Date(iso);
  if (isNaN(d.getTime())) return String(iso);
  return d.toLocaleString("zh-CN", { hour12: false });
}

let bannerTimer = null;         // 非 warn 提示自动消失计时器（新 setBanner 时先清旧计时器）

function setBanner(msg, isWarn) {
  if (bannerTimer) { clearTimeout(bannerTimer); bannerTimer = null; }
  els.bannerText.textContent = msg;
  els.banner.className = "banner" + (isWarn ? " warn" : "");
  els.banner.hidden = !msg;
  if (msg && !isWarn) {
    bannerTimer = setTimeout(() => { bannerTimer = null; setBanner(""); }, 5000);
  }
}
els.bannerClose.addEventListener("click", () => setBanner(""));

/* 从事件载荷中提取字符串正文：后端字段名可能不同，做防御性兼容 */
function pickText(payload, keys) {
  if (typeof payload === "string") return payload;
  if (!payload || typeof payload !== "object") return "";
  for (const k of keys) {
    if (typeof payload[k] === "string") return payload[k];
  }
  for (const v of Object.values(payload)) {
    if (typeof v === "string") return v;
  }
  return "";
}

/* =====================================================================
 * 多工作区（多服务器实例）
 * 每个 workspace = {id, name, url, token}：url 是另一台 e-agent 实例的
 * 根地址（去尾部斜杠；空 = 同源相对路径），token 是该实例的访问令牌。
 * 持久化：localStorage "eagent.workspaces"（JSON 数组）+
 * "eagent.activeWorkspace"（激活 id）。state.workspace 是激活对象；
 * state.globalToken 是全局回退 token（独立稳定，持久化在 legacy
 * eagent_token 键）；state.token 是派生字段 = 激活 workspace 的 token ||
 * 全局（既有代码全部读 state.token，保持兼容）。
 * ===================================================================*/
function normalizeWorkspaceUrl(url) {
  return String(url || "").trim().replace(/\/+$/, "");
}

/* Launcher bootstrap is a bounded, credential-free JSON fragment.  It is
   consumed once before transport startup; it is never fetched or watched. */
const MULTI_MANIFEST_VERSION = 1;
const MULTI_FRAGMENT_PREFIX = "#eagent-workspaces=";
const MULTI_MAX_BYTES = 16 * 1024;
const MULTI_MAX_RECORDS = 32;
const MULTI_BAD_IDS = new Set(["__proto__", "prototype", "constructor"]);

function launcherOwnedId(source, id) {
  // A source-bound namespace means a launcher cannot overwrite manual IDs.
  return "launcher-" + source.replace(/[^A-Za-z0-9]/g, "_") + "-" + id;
}
function safeLauncherId(id) {
  return typeof id === "string" && /^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$/.test(id)
    && !MULTI_BAD_IDS.has(id.toLowerCase());
}
function safeLauncherName(name) {
  return typeof name === "string" && name === name.trim() && Array.from(name).length > 0
    && Array.from(name).length <= 120
    && !/[\x00-\x1f\x7f]/.test(name);
}
function strictLoopbackOrigin(text) {
  // Exact grammar avoids URL parser normalization (localhost, path, userinfo,
  // whitespace, IPv6 and leading-zero ports are all rejected).
  if (typeof text !== "string" || /[\\\s]/.test(text)) return null;
  const match = /^http:\/\/127\.0\.0\.1:([1-9][0-9]{0,4})$/.exec(text);
  if (!match) return null;
  const port = Number(match[1]);
  return Number.isInteger(port) && port <= 65535 && port !== 80 ? { origin: text, port } : null;
}

function readLauncherPayload() {
  const hash = String(location.hash || "");
  if (!hash.startsWith(MULTI_FRAGMENT_PREFIX)) return null;
  // Always consume the fragment before validation/prompting, preserving deep link query.
  history.replaceState(null, "", (location.pathname || "/") + (location.search || ""));
  let bytes, value;
  try {
    bytes = decodeURIComponent(hash.slice(MULTI_FRAGMENT_PREFIX.length));
    if (new TextEncoder().encode(bytes).length > MULTI_MAX_BYTES) return null;
    value = JSON.parse(bytes);
  } catch (e) { return null; }
  if (!value || typeof value !== "object" || Array.isArray(value)
      || Object.keys(value).length !== 4 || Object.keys(value).some(k => !["version", "source", "primary", "workspaces"].includes(k))
      || value.version !== MULTI_MANIFEST_VERSION || !safeLauncherId(value.primary)
      || !Array.isArray(value.workspaces) || !value.workspaces.length || value.workspaces.length > MULTI_MAX_RECORDS) return null;
  const source = strictLoopbackOrigin(value.source);
  if (!source || source.origin !== value.source) return null;
  const ids = new Set(), ports = new Set(), workspaces = [];
  for (const item of value.workspaces) {
    if (!item || typeof item !== "object" || Array.isArray(item) || Object.keys(item).length !== 3
      || Object.keys(item).some(k => !["id", "name", "url"].includes(k)) || !safeLauncherId(item.id)
      || !safeLauncherName(item.name) || ids.has(item.id)) return null;
    const endpoint = strictLoopbackOrigin(item.url);
    if (!endpoint || endpoint.port === source.port || ports.has(endpoint.port)) return null;
    ids.add(item.id); ports.add(endpoint.port);
    workspaces.push({ id: item.id, name: item.name, url: endpoint.origin });
  }
  if (!ids.has(value.primary) || !workspaces.some(w => w.url === location.origin)) return null;
  return { source: source.origin, primary: value.primary, workspaces };
}
function launcherImportPlan(payload) {
  const additions = [], changes = [], skips = [];
  for (const incoming of payload.workspaces) {
    const ownedId = launcherOwnedId(payload.source, incoming.id);
    // Empty manual URLs are this UI's same-origin endpoint; compare the
    // effective normalized endpoint before deciding whether to import.
    const sameEndpoint = state.workspaces.find(ws =>
      normalizeWorkspaceUrl(ws.url || location.origin) === incoming.url);
    const existing = state.workspaces.find(ws => ws.id === ownedId);
    if (sameEndpoint && (!existing || existing !== sameEndpoint)) { skips.push(incoming); continue; }
    if (existing && (!existing.launcherSource || existing.launcherSource !== payload.source)) return null;
    if (existing) {
      if (existing.name !== incoming.name || existing.url !== incoming.url) changes.push({ existing, incoming });
      else skips.push(incoming);
    } else additions.push({ id: ownedId, name: incoming.name, url: incoming.url, token: "", launcherSource: payload.source });
  }
  return { additions, changes, skips };
}
function importLauncherWorkspaces() {
  const payload = readLauncherPayload();
  if (!payload) return;
  const plan = launcherImportPlan(payload);
  if (!plan) { setBanner("无法导入启动器工作区；现有工作区仍可使用", true); return; }
  if (plan.additions.length || plan.changes.length) {
    const details = plan.additions.map(w => "新增: " + w.name + " " + w.url)
      .concat(plan.changes.map(c => "更新: " + c.existing.name + " → " + c.incoming.name + " " + c.incoming.url))
      .concat(plan.skips.map(w => "跳过现有端点: " + w.name)).join("\n");
    if (!window.confirm("导入自 " + payload.source + " 的工作区？\n" + details
        + "\n警告：现有全局或每工作区凭据将发送到导入的端点。")) return;
  }
  const oldActive = state.workspace && state.workspace.id;
  for (const change of plan.changes) { change.existing.name = change.incoming.name; change.existing.url = change.incoming.url; }
  state.workspaces.push(...plan.additions);
  const primary = launcherOwnedId(payload.source, payload.primary);
  state.workspace = state.workspaces.find(ws => ws.id === oldActive)
    || state.workspaces.find(ws => ws.id === primary) || state.workspaces[0];
  state.token = state.workspace.token || state.globalToken;
  if (plan.additions.length || plan.changes.length) saveWorkspaces();
  renderWorkspaceSelect();
}

function saveWorkspaces() {
  try {
    localStorage.setItem("eagent.workspaces", JSON.stringify(state.workspaces));
    localStorage.setItem("eagent.activeWorkspace", state.workspace.id);
  } catch (e) { /* localStorage 不可用（隐私模式等）：静默，功能退化为本次会话内 */ }
}

/* 启动时加载；从未保存过 → 建默认条目 {id:"default", name:"默认", url:"",
   token:""}（token 留空 → 回退全局 state.globalToken；legacy eagent_token
   由 globalToken 持有，既有单服务器行为完全不变）。 */
function initWorkspaces() {
  let list = null;
  try {
    const raw = localStorage.getItem("eagent.workspaces");
    if (raw) {
      const parsed = JSON.parse(raw);
      if (Array.isArray(parsed) && parsed.length) list = parsed;
    }
  } catch (e) { list = null; }
  if (!list) list = [{ id: "default", name: "默认", url: "", token: "" }];
  // legacy 迁移（幂等）：老版本把顶部 tokenInput 同步进 workspace（ws.token 是
  // eagent_token 的副本）；升级后 ws.token 优先于 globalToken，顶部输入不再能
  // 替换它。凡 ws.token === legacy eagent_token 的一律清空 → 回退 globalToken
  // （顶部输入即改 globalToken，重新生效）；legacy 值本身由 state.globalToken
  // （模块加载时读 eagent_token 键）持有。保存后持久化也落盘清空结果。
  let legacy = "";
  try { legacy = localStorage.getItem("eagent_token") || ""; } catch (e) { /* 隐私模式等 */ }
  for (const ws of list) {
    if (!ws.id) ws.id = "ws-" + Math.random().toString(36).slice(2, 10);
    if (!ws.name) ws.name = ws.url || "默认";
    ws.url = normalizeWorkspaceUrl(ws.url);
    if (!ws.token) ws.token = "";
    else if (legacy && ws.token === legacy) ws.token = "";   // 旧版全局输入的副本：回退全局
  }
  state.workspaces = list;
  state.workspaceLists = {};     // 重新加载：丢弃旧缓存（轮询会重新填充）
  state.workspaceErrors = {};
  let active = null;
  try {
    const activeId = localStorage.getItem("eagent.activeWorkspace");
    active = list.find((w) => w.id === activeId) || null;
  } catch (e) { active = null; }
  if (!active) active = list[0];
  state.workspace = active;
  state.token = active.token || state.globalToken;   // 派生：激活 ws 的 token 优先，否则全局
  saveWorkspaces();
  renderWorkspaceSelect();
}

/* 激活 workspace 的 base url（已去尾部斜杠；空 = 同源相对路径） */
function workspaceBaseUrl() {
  const ws = state.workspace;
  return (ws && ws.url) ? ws.url : "";
}

/* 相对 API 路径 → 完整 URL：base（无尾斜杠）+ 以 "/" 开头的 path。
   空 base → 原样返回（同源相对请求，既有行为不变）。 */
function fullUrl(path) {
  const base = workspaceBaseUrl();
  if (!base) return path;
  return base + (path.startsWith("/") ? path : "/" + path);
}

function renderWorkspaceSelect() {
  if (!els.workspaceSelect) return;
  els.workspaceSelect.innerHTML = "";
  for (const ws of state.workspaces) {
    const opt = document.createElement("option");
    opt.value = ws.id;
    opt.textContent = ws.name;
    if (ws === state.workspace) opt.selected = true;
    els.workspaceSelect.appendChild(opt);
  }
  if (els.workspaceRemoveBtn) {
    els.workspaceRemoveBtn.disabled = state.workspaces.length <= 1;   // 唯一一个时禁止删除
  }
}

/* 跨 workspace 打开/恢复的竞态防护：每次 openSessionIn/resumeSessionIn 递增
   一个 token，切换完成后只认自己那次（更新的打开/切换会使旧 token 失效），
   防止「快速点击两个不同服务器的会话」时过期续开覆盖新打开。 */
let sessionOpenEpoch = 0;

/* 切换工作区：清空当前会话并回到聊天空状态，重跑启动加载序列。
   async：聚合模式下 cross-server 打开先 await 它再 openSession。其它
   workspace 的侧边栏缓存保留，切换后立即渲染、不等轮询。 */
async function switchWorkspace(id, epoch) {
  const ws = state.workspaces.find((w) => w.id === id);
  if (!ws || ws === state.workspace) return;
  // 直接切换（入口：下拉/侧边栏/增删服务器）声明新代次，使一切在途打开/
  // 恢复/历史加载失效；openSessionIn/resumeSessionIn 嵌套调用时传入共享的
  // 代次（claimed），不在此递增——一次动作只有一个 action epoch。
  const claimed = (epoch === undefined) ? ++sessionOpenEpoch : epoch;
  // Invalidate an open dashboard before changing workspace: its response must
  // not be allowed to paint into the newly active workspace.
  if (usageDashboardState.open) closeUsageDashboard(false);
  if (typeof closeQuotaPopover === "function") closeQuotaPopover(false);
  stopPolling();
  stopTaskRows();
  closeForkMenu();
  stopSSE();
  saveSessionState();        // 切 workspace 前保存当前会话视图/草稿（per-ws 键，
                             // 跨 workspace 保留；须在 stopSSE 后、清空 sessionId 前）
  // 收起等待面板，但要按「只是切走」处理（false）：旧 workspace 的这次请求可能
  // 仍然开着，切回后再打开那个会话时面板由它的状态帧重建——还没提交的点选答案
  // 必须还在。下面的 applyStatus("Idle") 是本函数自己生成的 UI 状态，不能让它
  // 走「请求已结束」的路径去释放旧请求的点选。
  clearWaitingInput(false);
  // ---- 清空当前工作区的会话/聊天状态（其它 workspace 的聚合缓存保留） ----
  // tasks.list / tasks.byWorkspace / sidebar.expanded 保留：聚合任务缓存每项带
  // _ws 标记，面板与侧边栏环绕点均按激活 ws 过滤，跨 ws 不污染；expanded 键是
  // "wsId:s.id" 前缀，跨 ws 不冲突。保留后侧边栏 busy dot 与 subagent 展开状态
  // 在切换瞬间不消失，等 pollTasks/pollSessions 刷新。
  state.sessionId = null;
  // 切换工作区时一并清掉旧会话的链接，避免跨工作区读取。
  clearChatRefs();
  state.sessionUsage = null;   // 累计用量不跨 workspace 携带
  state.lastUsage = null;      // live Usage 缓存同样不跨 workspace 携带
  state.lastList = (state.workspaceLists[ws.id] !== undefined) ? state.workspaceLists[ws.id] : [];
  state.queue.length = 0;
  state.queueExpanded = false;
  state.acc = null;
  state.nextBeforeSeq = null;
  state.loadingOlder = false;
  state.olderDone = false;
  state.initSource = null;           // 旧工作区的历史/快照来源标志不跨工作区保留
  state.deepLink.pending = null;
  state.deepLink.handled = true;
  state.deepLink.probing = false;    // 切换即终止深链 attempt（标记清掉，防残留污染后续 404 分类）
  state.deepLink.attemptEpoch = -1;
  state.tasks.cancelling = new Set();
  state.tasks.pollers = new Map();
  state.tasks.streams = new Map();
  state.tasks.streamText = new Map();
  state.tasks.degraded = new Set();
  state.tasks.composerOpen = false;
  lastTasksSig = "";              // 任务面板签名跟随 workspace 重置（DOM 已清空）
  lastTasksRenderedSig = "";
  state.sidebar.filter = "";
  // 链接号并集按 workspace 存，切换后一并作废：旧服务器回来的响应属于旧
  // 视图，代次 +1 让在途请求整批失效（筛选用的是各 workspace 自己的 API）。
  state.sidebar.filterRefs = new Map();
  state.sidebar.filterRefFailed = false;
  renderSidebarFilterHint();
  state.sidebar.filterRefGen += 1;
  if (state.sidebar.filterRefTimer) {
    clearTimeout(state.sidebar.filterRefTimer);
    state.sidebar.filterRefTimer = null;
  }
  state.sidebar.showAllWs = new Set();
  // ---- 切换激活 workspace；state.token 派生跟随（全局 token 独立不变） ----
  state.workspace = ws;
  state.token = ws.token || state.globalToken;
  saveWorkspaces();
  // 个人 GitHub 通知属于当前 Web 服务而不是会话：切换即清空旧数据/定时器、
  // 拒收过期响应，并按新 workspace + 鉴权重新加载一次。
  githubNotifyReset(true);
  // 注意：不写 localStorage eagent_token——它是全局 token（state.globalToken）
  // 的持久化键。旧逻辑在这里用激活 workspace 的 token 覆盖它：A 有 token、
  // B 留空时 B 的后台轮询误用 A 的 token（workspaceToken 回退到激活派生值）；
  // 一旦切到 B，state.token 变空，B 的 history/SSE/任务又全失去认证。
  // 全局回退必须独立稳定（review：token 全局回退设计缺陷）。
  // ---- 清空当前会话，保留唯一的聊天内容区 ----
  els.chatView.classList.remove("hidden");
  els.chatView.classList.add("no-session");
  updateCurrentSessionBusy();
  els.topActions.hidden = false;
  els.backParentBtn.hidden = true;
  els.messages.innerHTML = "";
  els.promptInput.value = "";
  resetComposerImagesForSwitch();
  els.promptInput.placeholder = PROMPT_PLACEHOLDER;
  els.sidebarTree.innerHTML = "";
  els.sidebarFilter.value = "";
  els.queueBar.hidden = true;
  els.tasksToggleBar.hidden = true;
  els.composerTasks.hidden = true;
  els.composerTasks.innerHTML = "";
  els.usageInfo.textContent = "";
  els.composerMeta.hidden = true;
  els.composerMeta.textContent = "";
  renderGoalBar(null);              // 切 workspace：旧会话 goal/续跑投影不残留
  els.tokenInput.value = state.globalToken;   // 顶部输入框编辑的是全局 token
  applyStatus("Idle");               // 重置状态条/按钮/placeholder
  syncDocumentTitle();               // 新 workspace 空会话：标签页回到默认标题
  closeWorkspaceEditor();
  renderWorkspaceSelect();
  refreshBanner();
  updateTokenToggle();
  history.replaceState(null, "", "/");   // 丢弃可能指向旧工作区会话的 ?session= 深链
  // ---- 侧边栏立即重绘（用各 workspace 缓存列表，不等轮询） ----
  renderSidebarTree(true);
  // ---- 重跑启动加载序列（与 init() 的加载部分一致） ----
  startPolling();
  pollSessions();   // 立即轮询经 runPollRound 与定时轮询共用 in-flight 守卫
  pollTasks();
}

function openWorkspaceEditor() {
  els.wsNameInput.value = "";
  els.wsUrlInput.value = "";
  els.wsTokenInput.value = "";
  els.workspaceEditor.hidden = false;
  els.wsNameInput.focus();
}
function closeWorkspaceEditor() {
  if (els.workspaceEditor) els.workspaceEditor.hidden = true;
}

/* 「+」面板保存：新增一个 workspace 并立即激活（url 留空 = 同源） */
function saveWorkspaceFromEditor() {
  const ws = {
    id: "ws-" + Math.random().toString(36).slice(2, 10),
    name: els.wsNameInput.value.trim() || "服务器",
    url: normalizeWorkspaceUrl(els.wsUrlInput.value),
    token: els.wsTokenInput.value.trim(),
  };
  state.workspaces.push(ws);
  saveWorkspaces();
  closeWorkspaceEditor();
  switchWorkspace(ws.id);
}

/* 「×」删除当前 workspace（仅剩一个时按钮禁用，switchWorkspace 里再挡一道） */
function removeActiveWorkspace() {
  removeWorkspace(state.workspace);
}

/* 删除指定 workspace（顶部 × 与聚合侧边栏组头的 × 共用）。删除后若删的
   是激活 workspace，切到相邻一个；其它 workspace 的删除不打断当前视图，
   只清理其聚合缓存并重绘侧边栏。 */
function removeWorkspace(ws) {
  if (state.workspaces.length <= 1) return;
  const idx = state.workspaces.indexOf(ws);
  if (idx < 0) return;
  const wasActive = ws === state.workspace;
  state.workspaces.splice(idx, 1);
  delete state.workspaceLists[ws.id];    // 清理聚合缓存：被删服务器不再显示
  delete state.workspaceErrors[ws.id];
  delete state.tasks.byWorkspace[ws.id];
  delete state.tasks.finishedByWorkspace[ws.id];
  state.tasks.list = (state.tasks.list || []).filter((t) => t._ws !== ws.id);
  state.tasks.finished = (state.tasks.finished || []).filter((t) => t._ws !== ws.id);
  removePinOrder(ws.id);                 // 清理该服务器所有置顶显示顺序
  saveWorkspaces();
  if (wasActive) {
    const next = state.workspaces[Math.max(0, idx - 1)] || state.workspaces[0];
    switchWorkspace(next.id);
  } else {
    renderSidebarTree(true);   // 侧边栏立即移除该分组
    renderWorkspaceSelect();
  }
}

els.workspaceSelect.addEventListener("change", () => switchWorkspace(els.workspaceSelect.value));
els.workspaceAddBtn.addEventListener("click", openWorkspaceEditor);
els.workspaceRemoveBtn.addEventListener("click", removeActiveWorkspace);
els.wsSaveBtn.addEventListener("click", saveWorkspaceFromEditor);
els.wsCancelBtn.addEventListener("click", closeWorkspaceEditor);

/* 启动即加载（须在下方 token 区块读取 state.token 之前执行：
   els.tokenInput.value 要跟随激活 workspace 的 token） */
initWorkspaces();

/* =====================================================================
 * Token 与认证
 * ===================================================================*/
let tokenBoxOpen = false;          // token 输入框展开状态（默认折叠，只显示按钮）
let tokenBlurTimer = null;         // 失焦延迟收起句柄（防止「点进去正要输入就收起」）

/* 折叠按钮文案/高亮跟随「生效 token」状态（激活 workspace 的 token 或全局） */
function updateTokenToggle() {
  if (!els.tokenToggle) return;
  const set = !!(state.workspace ? workspaceToken(state.workspace) : state.globalToken);
  els.tokenToggle.textContent = set ? "🔑 已设置" : "🔑 Token";
  els.tokenToggle.classList.toggle("set", set);
  els.tokenToggle.title = set ? "已设置 Token（点击展开 / 收起）" : "点击展开 Token 输入";
}

function setTokenBoxOpen(open) {
  tokenBoxOpen = open;
  els.tokenInput.hidden = !open;
  if (tokenBlurTimer) { clearTimeout(tokenBlurTimer); tokenBlurTimer = null; }
}

els.tokenInput.value = state.globalToken;
els.tokenInput.addEventListener("input", () => {
  // 顶部输入框写全局 token（独立于各 workspace 的 token；workspace 未单独
  // 配置 token 时自动回退全局，因此激活 workspace 无需额外同步字段）。
  const prevEffectiveToken = state.token;
  state.globalToken = els.tokenInput.value.trim();
  if (state.workspace) state.token = state.workspace.token || state.globalToken;  // 重新派生激活 token
  if (state.globalToken) localStorage.setItem("eagent_token", state.globalToken);
  else localStorage.removeItem("eagent_token");
  refreshBanner();
  restartTransport();   // token 变化 → 重启轮询 / SSE
  // 鉴权变化：清空旧通知/定时器并拒收过期响应；生效 token 没变时不重复请求。
  if (state.token !== prevEffectiveToken) githubNotifyReset(true);
  updateTokenToggle();  // 按钮文案跟随设置状态
});
els.tokenToggle.addEventListener("click", () => {
  if (tokenBoxOpen) { setTokenBoxOpen(false); els.tokenInput.blur(); }
  else { setTokenBoxOpen(true); els.tokenInput.focus(); }
});
/* 失焦延迟收起：blur 后短暂停留，期间重新聚焦（点进输入框）则取消收起 */
els.tokenInput.addEventListener("focus", () => {
  if (tokenBlurTimer) { clearTimeout(tokenBlurTimer); tokenBlurTimer = null; }
});
els.tokenInput.addEventListener("blur", () => {
  tokenBlurTimer = setTimeout(() => setTokenBoxOpen(false), 150);
});
setTokenBoxOpen(false);   // 默认折叠：只留按钮，不挤顶栏
updateTokenToggle();

function refreshBanner() {
  if (!workspaceToken(state.workspace)) {
    setBanner("⚠ 未配置访问令牌：请在右上角输入 Token，所有请求需要 Authorization: Bearer <token>。", true);
  } else {
    setBanner("");
  }
}

/* workspace 的生效 token：优先 workspace 自身 token；未单独配置时回退全局
   state.globalToken（独立稳定，切换 workspace 不清空/覆盖；背景 workspace
   轮询与激活 workspace 的 history/SSE/任务共用同一回退）。聚合模式下仍允许
   per-workspace token 覆盖（ws.token 优先），但默认不再要求每个实例单独填。 */
function workspaceToken(ws) {
  if (ws && ws.token) return ws.token;
  return state.globalToken || "";
}

/* 指定 workspace 的请求入口：base url 与 token 各自独立
   （空 base = 同源相对请求；空 token = 不带 Authorization header） */
async function apiFor(ws, path, opts = {}) {
  const headers = Object.assign({}, opts.headers || {});
  const token = workspaceToken(ws);
  if (token) headers["Authorization"] = "Bearer " + token;
  if (opts.body && !headers["Content-Type"]) headers["Content-Type"] = "application/json";
  const base = (ws && ws.url) ? ws.url : "";
  const url = base ? base + (path.startsWith("/") ? path : "/" + path) : path;
  // cache: "no-store" 禁止浏览器 HTTP 缓存复用 API 响应：旧实例/旧连接的
  // 响应一旦被缓存，实例切换/退出后前端仍会读到 stale 数据（多 workspace
  // 误标根因）。放在 opts 之后合并，调用方无法覆盖。
  return fetch(url, Object.assign({}, opts, { headers, cache: "no-store" }));
}

/* 统一请求入口（激活 workspace）：自动附带 Authorization header；路径自动
   前缀激活 workspace 的 base url（空 base = 同源相对请求，既有行为不变） */
async function api(path, opts = {}) {
  return apiFor(state.workspace, path, opts);
}

/* =====================================================================
 * 个人 GitHub 通知（顶栏入口 + 弹层）
 * 按当前 Web 服务（激活 workspace）查询一次，不按会话、不逐条请求；
 * 服务端仅返回服务启动后增量窗口内的未读通知并带 delivered/delivery_pending，
 * 红点只计 !delivered && !delivery_pending 的无人接手线程。只有用户点「全部已读」
 * 才通过 apiFor PUT /api/github/notifications（无 body、单次、作用于同一
 * 服务全部 GitHub 通知含未展示历史）提交已读；受理中保留未确认项、不自动
 * 重发写入，错误保留列表和红点。enabled:false / 旧版不支持（404/405/缺
 * enabled 字段）→ 无入口且不重试；启用后仅在页面可见时按服务端
 * retry_after_secs 调度下一次；合法 enabled:true 带 error 也消费
 * items/has_more，仅传输失败/无可用列表保留上次结果并提示，失败重试至少
 * 间隔 60 秒；初始隐藏页等到可见再探测。页面不直接创建会话或发模型请求，
 * 但共享通知刷新可向已关联的活跃会话触发自动投递。
 * ===================================================================*/
const GITHUB_INBOX_URL = "https://github.com/notifications";
const GITHUB_NOTIFY_DEFAULT_RETRY = 60;
const GITHUB_NOTIFY_TIMEOUT_MS = 30 * 1000;
const GITHUB_NOTIFY_REASONS = {
  assign: "被指派",
  author: "你创建的",
  ci_activity: "CI 活动",
  comment: "评论",
  invitation: "邀请",
  manual: "手动订阅",
  mention: "提到了你",
  review_requested: "请求评审",
  review_submitted: "评审已提交",
  security_alert: "安全警报",
  state_change: "状态变化",
  subscribed: "已订阅",
  team_mention: "提到了你的团队",
};
const GITHUB_NOTIFY_PRIORITY = new Set([
  "mention", "team_mention", "author", "review_requested",
]);
let githubNotifyDetailSeq = 0;
const githubNotify = {
  enabled: false,
  items: [],
  hasMore: false,
  error: null,
  updatedAt: 0,
  retained: false,
  retryAfter: GITHUB_NOTIFY_DEFAULT_RETRY,
  nextAt: 0,
  timer: null,
  request: 0,
  controller: null,
  loading: false,
  popoverOpen: false,
  bound: false,
  pendingProbe: false,
  readPending: false,
  readLoading: false,
  readError: null,
  readRequest: 0,
  readController: null,
  initialRetry: false,
};

/* 只接受 GitHub 的 https 原帖链接；javascript:/data:/其他主机一律拒绝，
   条目仍会显示（只是没有可点击链接）。 */
function githubNotifySafeUrl(value) {
  if (typeof value !== "string") return "";
  const raw = value.trim();
  if (!raw || /[\u0000-\u001f\u007f]/.test(raw)) return "";
  let parsed;
  try { parsed = new URL(raw); } catch (e) { return ""; }
  if (parsed.protocol !== "https:" || parsed.hostname !== "github.com"
      || parsed.port || parsed.username || parsed.password) return "";
  return parsed.href;
}

function githubNotifyRepoPart(part) {
  return typeof part === "string" && part !== "" && part !== "."
    && part !== ".." && /^[A-Za-z0-9._-]+$/.test(part);
}

/* 列表里的 PR #N / Issue #N 只从验证过的 github.com 规范链接
   /owner/repo/pull/N 或 /owner/repo/issues/N 派生，绝不使用通知线程 id。
   带查询/片段、非规范数字或仓库与条目不一致时一律不显示编号。 */
function githubNotifyCanonicalRef(url, repo) {
  if (!url) return null;
  let parsed;
  try { parsed = new URL(url); } catch (e) { return null; }
  if (parsed.protocol !== "https:" || parsed.hostname !== "github.com"
      || parsed.port || parsed.username || parsed.password
      || parsed.search || parsed.hash) return null;
  const match = /^\/([^/]+)\/([^/]+)\/(pull|issues)\/([1-9][0-9]{0,17})$/
    .exec(parsed.pathname);
  if (!match) return null;
  const owner = match[1];
  const name = match[2];
  if (!githubNotifyRepoPart(owner) || !githubNotifyRepoPart(name)) return null;
  if (repo) {
    const parts = repo.split("/");
    if (parts.length !== 2 || !githubNotifyRepoPart(parts[0])
        || !githubNotifyRepoPart(parts[1])
        || parts[0].toLowerCase() !== owner.toLowerCase()
        || parts[1].toLowerCase() !== name.toLowerCase()) return null;
  }
  const kind = match[3];
  return {
    fullName: owner + "/" + name,
    kind,
    number: match[4],
    label: (kind === "pull" ? "PR #" : "Issue #") + match[4],
  };
}

function githubNotifyReasonLabel(reason) {
  const raw = typeof reason === "string" ? reason : "";
  if (!raw) return "其他通知";
  return Object.prototype.hasOwnProperty.call(GITHUB_NOTIFY_REASONS, raw)
    ? GITHUB_NOTIFY_REASONS[raw] : raw;
}

function githubNotifyReasonValue(reason) {
  return typeof reason === "string" ? reason : "";
}

function githubNotifyReasonDetail(reason) {
  const raw = githubNotifyReasonValue(reason);
  if (!raw) return "其他通知（未提供）";
  const label = githubNotifyReasonLabel(raw);
  return label === raw ? raw : label + "（" + raw + "）";
}

function githubNotifyTimeText(iso) {
  if (!iso) return "";
  const d = new Date(iso);
  if (isNaN(d.getTime())) return String(iso);
  const diff = Date.now() - d.getTime();
  if (diff >= 0 && diff < 60 * 1000) return "刚刚";
  if (diff >= 0 && diff < 60 * 60 * 1000) return Math.floor(diff / 60000) + " 分钟前";
  if (diff >= 0 && diff < 24 * 60 * 60 * 1000) return Math.floor(diff / 3600000) + " 小时前";
  return fmtTime(iso);
}

function githubNotifyNormalizeItem(raw, index) {
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) return null;
  const str = (v) => typeof v === "string" ? v : (v == null ? "" : String(v));
  const url = githubNotifySafeUrl(raw.url);
  const repo = str(raw.repo);
  const rawObject = raw.raw && typeof raw.raw === "object" && !Array.isArray(raw.raw)
    ? raw.raw : null;
  const ref = githubNotifyCanonicalRef(url, repo);
  return {
    id: str(raw.id) || "item-" + index,
    threadId: str(raw.id),
    repo: repo || (ref ? ref.fullName : ""),
    title: str(raw.title),
    reason: str(raw.reason),
    kind: str(raw.kind),
    url,
    ref,
    updated_at: str(raw.updated_at),
    delivered: raw.delivered === true,
    deliveryPending: raw.delivery_pending === true,
    raw: rawObject,
  };
}

/* 投递状态：delivered（至少一个 Agent 已接收）/ delivery_pending（初次
   尝试中）/ 无人接手（既未投递也不在初次尝试中，计入红点）。缺省均 false。 */
function githubNotifyDeliveryInfo(item) {
  if (item && item.delivered === true) {
    return { state: "delivered", label: "已投递",
             title: "至少一个 Agent 已接收此通知" };
  }
  if (item && item.deliveryPending === true) {
    return { state: "pending", label: "待匹配",
             title: "初次投递尝试中，尚未确认已有 Agent 接收" };
  }
  return { state: "unclaimed", label: "无人接手",
           title: "尚未投递给任何 Agent，也不在初次匹配中（计入红点）" };
}

/* 红点只计 !delivered && !delivery_pending；delivered/pending 仍保留在列表
   与完整详情中，只是不计入红点。 */
function githubNotifyRedCount() {
  return githubNotify.items.filter((item) =>
    !item.delivered && !item.deliveryPending).length;
}

/* PUT 已成功或受理后，此前在途的 POST 响应必须失效，避免慢 POST 覆盖已读
   结果；保留共享轮询定时器，只让旧响应过期并释放 loading 以允许后续刷新。
   若失败的正是一个刚到期（已清 timer/nextAt）的慢 POST，则恢复下一次排程，
   已有定时器/节奏不被重置。 */
function githubNotifyInvalidatePendingPost() {
  githubNotify.request += 1;
  githubNotify.loading = false;
  githubNotify.controller = null;
  githubNotifyEnsureScheduled();
}

/* 没有有效定时器时恢复排程；已有 timer 或未到期的 nextAt 保持不变。 */
function githubNotifyEnsureScheduled() {
  if (!githubNotify.enabled || githubNotify.timer !== null) return;
  if (typeof document !== "undefined" && document.hidden) {
    if (!githubNotify.nextAt) {
      githubNotify.nextAt = Date.now() + Math.round(githubNotify.retryAfter * 1000);
    }
    return;
  }
  const remaining = githubNotify.nextAt ? githubNotify.nextAt - Date.now() : 0;
  if (remaining > 0) githubNotifyArmTimer(remaining);
  else githubNotifyScheduleNext();
}

function githubNotifyRawGet(raw, key) {
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) return undefined;
  return Object.prototype.hasOwnProperty.call(raw, key) ? raw[key] : undefined;
}

function githubNotifyRawShow(value) {
  if (value == null) return "";
  if (typeof value === "string") return value;
  if (typeof value === "number" || typeof value === "boolean") return String(value);
  return "";
}

function githubNotifyLatestCommentUrl(raw) {
  const direct = githubNotifyRawShow(githubNotifyRawGet(raw, "latest_comment_url")).trim();
  if (direct) return direct;
  const subject = githubNotifyRawGet(raw, "subject");
  return githubNotifyRawShow(githubNotifyRawGet(subject, "latest_comment_url")).trim();
}

function githubNotifyLinkNode(text, cls) {
  const safe = githubNotifySafeUrl(text);
  if (!safe) return null;
  const link = el("a", cls, text);
  link.setAttribute("href", safe);
  link.setAttribute("target", "_blank");
  link.setAttribute("rel", "noopener noreferrer");
  return link;
}

function githubNotifyNormalizeRetry(value, fallback) {
  const num = Number(value);
  if (Number.isFinite(num) && num > 0) return num;
  return (Number.isFinite(fallback) && fallback > 0) ? fallback : GITHUB_NOTIFY_DEFAULT_RETRY;
}

function githubNotifyClearTimer() {
  if (githubNotify.timer !== null) {
    clearTimeout(githubNotify.timer);
    githubNotify.timer = null;
  }
}

function githubNotifyArmTimer(delayMs) {
  githubNotifyClearTimer();
  if (!githubNotify.enabled && !githubNotify.initialRetry) return;
  if (typeof document !== "undefined" && document.hidden) return;
  githubNotify.timer = setTimeout(() => {
    githubNotify.timer = null;
    githubNotify.nextAt = 0;
    void githubNotifyLoad();
  }, Math.max(1, Math.round(delayMs)));
}

function githubNotifyScheduleNext() {
  githubNotifyClearTimer();
  if (!githubNotify.enabled) return;
  githubNotify.nextAt = Date.now() + Math.round(githubNotify.retryAfter * 1000);
  if (typeof document !== "undefined" && document.hidden) return;
  githubNotifyArmTimer(githubNotify.retryAfter * 1000);
}

function githubNotifyOnVisibilityChange() {
  if (typeof document !== "undefined" && document.hidden) {
    githubNotifyClearTimer();
    return;
  }
  if (githubNotify.pendingProbe) {
    githubNotify.pendingProbe = false;
    if (workspaceToken(state.workspace)) void githubNotifyLoad();
    return;
  }
  if ((!githubNotify.enabled && !githubNotify.initialRetry)
      || githubNotify.timer !== null) return;
  const remaining = githubNotify.nextAt ? githubNotify.nextAt - Date.now() : 0;
  if (remaining <= 0) void githubNotifyLoad();
  else githubNotifyArmTimer(remaining);
}

/* 首次查询的暂时失败（超时/网络/HTTP 错误）：保持无入口，但不中止探测；
   至少 60 秒后且页面可见时再尝试；下一次成功才启用入口并恢复正常节奏。 */
function githubNotifyScheduleInitialRetry() {
  githubNotify.initialRetry = true;
  githubNotify.retryAfter = Math.max(
    githubNotify.retryAfter, GITHUB_NOTIFY_DEFAULT_RETRY);
  githubNotify.nextAt = Date.now() + Math.round(githubNotify.retryAfter * 1000);
  if (typeof document !== "undefined" && document.hidden) return;
  githubNotifyArmTimer(githubNotify.retryAfter * 1000);
}

/* 清空当前 workspace 的通知视图和定时器，并让在途响应失效。
   reload=true 时按当前 workspace + token 重新加载一次（仅已认证才请求）。 */
function githubNotifyReset(reload) {
  githubNotify.request += 1;
  if (githubNotify.controller) {
    try { githubNotify.controller.abort(); } catch (e) { /* 忽略 */ }
    githubNotify.controller = null;
  }
  githubNotify.readRequest += 1;
  // 不再中止在途写入：让服务端请求自然完成，但响应因 readRequest 代次过期
  // 而绝不会写入新 token/workspace 的界面状态（避免慢 PUT 覆盖刷新）。
  githubNotify.readController = null;
  githubNotifyClearTimer();
  githubNotify.enabled = false;
  githubNotify.items = [];
  githubNotify.hasMore = false;
  githubNotify.error = null;
  githubNotify.updatedAt = 0;
  githubNotify.retained = false;
  githubNotify.retryAfter = GITHUB_NOTIFY_DEFAULT_RETRY;
  githubNotify.nextAt = 0;
  githubNotify.loading = false;
  githubNotify.pendingProbe = false;
  githubNotify.initialRetry = false;
  githubNotify.readPending = false;
  githubNotify.readLoading = false;
  githubNotify.readError = null;
  githubNotifyClosePopover(false);
  githubNotifyRender();
  if (reload && workspaceToken(state.workspace)) {
    if (typeof document !== "undefined" && document.hidden) githubNotify.pendingProbe = true;
    else void githubNotifyLoad();
  }
}

function githubNotifyDetailRow(dl, label, value) {
  dl.append(el("dt", "notify-fact-label", label));
  const dd = el("dd", "notify-fact-value");
  if (value && typeof value === "object" && typeof value.nodeType === "number") {
    dd.append(value);
  } else {
    dd.textContent = value;
  }
  dl.append(dd);
  return dd;
}

/* 展开详情才渲染：摘要字段直接可读，随后是完整的原始对象树（不截断）。
   raw 缺失（旧版服务端）只显示摘要并明确说明缺少原始字段。 */
function githubNotifyRenderDetail(detail, item) {
  const raw = item.raw;
  const facts = el("dl", "notify-detail-facts");
  const updated = item.updated_at
    || githubNotifyRawShow(githubNotifyRawGet(raw, "updated_at"));
  githubNotifyDetailRow(facts, "完整时间", updated || "未提供");
  githubNotifyDetailRow(facts, "投递状态", githubNotifyDeliveryInfo(item).label);
  const reason = item.reason
    || githubNotifyRawShow(githubNotifyRawGet(raw, "reason"));
  githubNotifyDetailRow(facts, "原因", githubNotifyReasonDetail(reason));
  const threadId = item.threadId
    || githubNotifyRawShow(githubNotifyRawGet(raw, "id")) || "未提供";
  githubNotifyDetailRow(facts, "线程 ID", threadId);
  const lastRead = raw
    ? (githubNotifyRawShow(githubNotifyRawGet(raw, "last_read_at")) || "未提供")
    : "旧版服务端未提供";
  githubNotifyDetailRow(facts, "上次阅读", lastRead);
  const latest = githubNotifyLatestCommentUrl(raw);
  if (latest) {
    const link = githubNotifyLinkNode(latest, "notify-fact-link");
    githubNotifyDetailRow(facts, "最新评论定位", link || latest);
  }
  detail.append(facts);
  if (!raw) {
    detail.append(el("p", "notify-detail-note",
      "旧版服务端未提供原始字段（item.raw），以上信息来自条目字段。"));
    return;
  }
  detail.append(el("div", "notify-raw-title", "完整原始字段"));
  detail.append(githubNotifyRawValueTree(raw));
}

function githubNotifyRawValueTree(value) {
  const list = el("ul", "notify-raw-tree");
  githubNotifyRawAppend(list, value);
  return list;
}

function githubNotifyRawAppend(list, value) {
  if (Array.isArray(value)) {
    if (!value.length) {
      list.append(el("li", "notify-raw-empty", "（空数组）"));
      return;
    }
    value.forEach((entry, i) => list.append(githubNotifyRawEntry(String(i), entry)));
    return;
  }
  if (value && typeof value === "object") {
    const keys = Object.keys(value);
    if (!keys.length) {
      list.append(el("li", "notify-raw-empty", "（空对象）"));
      return;
    }
    for (const key of keys) list.append(githubNotifyRawEntry(key, value[key]));
    return;
  }
  list.append(githubNotifyRawScalar(value));
}

function githubNotifyRawEntry(key, value) {
  const li = el("li", "notify-raw-entry");
  li.append(el("span", "notify-raw-key", key));
  if (value && typeof value === "object") li.append(githubNotifyRawValueTree(value));
  else li.append(githubNotifyRawScalar(value));
  return li;
}

function githubNotifyRawScalar(value) {
  if (value === null || value === undefined) {
    return el("span", "notify-raw-value notify-raw-null", "null");
  }
  if (typeof value === "string") {
    if (!value) return el("span", "notify-raw-value notify-raw-null", "（空字符串）");
    const link = githubNotifyLinkNode(value, "notify-raw-value notify-raw-link");
    return link || el("span", "notify-raw-value", value);
  }
  if (typeof value === "boolean") {
    return el("span", "notify-raw-value", value ? "true" : "false");
  }
  return el("span", "notify-raw-value", String(value));
}

/* 只从当前 DOM 已展开的条目读取真实线程 ID（不是编号/下标）：用于
   刷新/失败重绘前快照，重绘后只恢复仍存在的线程；不维护全局展开表。 */
function githubNotifyExpandedThreadIds() {
  const ids = new Set();
  const list = els.githubNotifyList;
  if (!list) return ids;
  for (const row of list.querySelectorAll(".notify-item")) {
    const toggle = row.querySelector(".notify-detail-toggle");
    if (!toggle || toggle.getAttribute("aria-expanded") !== "true") continue;
    const id = row.getAttribute("data-notify-thread") || "";
    if (id) ids.add(id);
  }
  return ids;
}

function githubNotifyRenderItem(item, expandedThreads) {
  const li = el("li", "notify-item");
  if (item.threadId) li.setAttribute("data-notify-thread", item.threadId);
  const expanded = !!item.threadId && !!expandedThreads
    && expandedThreads.has(item.threadId);
  const head = el("div", "notify-item-head");
  head.append(el("span", "notify-repo", item.repo || "未知仓库"));
  if (item.ref) {
    const ref = el("span", "notify-ref", item.ref.label);
    ref.setAttribute("data-ref-kind", item.ref.kind);
    ref.setAttribute("data-ref-number", item.ref.number);
    ref.title = "来自规范 GitHub 链接：" + item.url;
    head.append(ref);
  }
  if (item.kind && !(item.ref && (item.kind === "PullRequest" || item.kind === "Issue"))) {
    const kind = el("span", "notify-kind", item.kind);
    kind.title = "类型：" + item.kind;
    head.append(kind);
  }
  const rawReason = githubNotifyReasonValue(item.reason);
  const reason = el("span",
    "notify-reason" + (GITHUB_NOTIFY_PRIORITY.has(rawReason) ? " priority" : ""),
    githubNotifyReasonLabel(item.reason));
  reason.title = "原因：" + (rawReason || "未知");
  if (GITHUB_NOTIFY_PRIORITY.has(rawReason)) reason.setAttribute("data-priority", "true");
  head.append(reason);
  const delivery = githubNotifyDeliveryInfo(item);
  const deliveryNode = el("span", "notify-delivery " + delivery.state, delivery.label);
  deliveryNode.setAttribute("data-delivery", delivery.state);
  deliveryNode.title = delivery.title;
  head.append(deliveryNode);
  const time = el("span", "notify-time", githubNotifyTimeText(item.updated_at));
  if (item.updated_at) time.title = item.updated_at;
  head.append(time);
  li.append(head);

  const title = el(item.url ? "a" : "span", "notify-title", item.title || "(无标题)");
  if (item.url) {
    title.setAttribute("href", item.url);
    title.setAttribute("target", "_blank");
    title.setAttribute("rel", "noopener noreferrer");
  }
  li.append(title);

  const foot = el("div", "notify-item-foot");
  const detailId = "githubNotifyDetail" + (++githubNotifyDetailSeq);
  const detail = el("div", "notify-detail");
  detail.id = detailId;
  detail.hidden = !expanded;
  if (expanded) githubNotifyRenderDetail(detail, item);
  const detailTitle = item.title || item.repo || item.id;
  const toggle = el("button", "notify-detail-toggle", expanded ? "收起" : "详情");
  toggle.type = "button";
  toggle.setAttribute("aria-expanded", expanded ? "true" : "false");
  toggle.setAttribute("aria-controls", detailId);
  toggle.setAttribute("aria-label",
    (expanded ? "收起通知详情：" : "展开通知详情：") + detailTitle);
  toggle.addEventListener("click", () => {
    const open = toggle.getAttribute("aria-expanded") !== "true";
    toggle.setAttribute("aria-expanded", open ? "true" : "false");
    toggle.setAttribute("aria-label",
      (open ? "收起通知详情：" : "展开通知详情：") + detailTitle);
    toggle.textContent = open ? "收起" : "详情";
    if (open) {
      if (!detail.firstChild) githubNotifyRenderDetail(detail, item);
      detail.hidden = false;
    } else {
      detail.hidden = true;
    }
  });
  foot.append(toggle);
  if (item.url) {
    const open = el("a", "notify-open", "打开原帖");
    open.setAttribute("href", item.url);
    open.setAttribute("target", "_blank");
    open.setAttribute("rel", "noopener noreferrer");
    open.setAttribute("aria-label",
      "在新标签页打开原帖：" + (item.title || item.repo || item.url));
    foot.append(open);
  } else {
    const disabled = el("span", "notify-open disabled", "链接不可用");
    disabled.setAttribute("aria-disabled", "true");
    foot.append(disabled);
  }
  li.append(foot);
  li.append(detail);
  return li;
}

function githubNotifyRenderButton() {
  const btn = els.githubNotifyBtn;
  if (!btn) return;
  btn.hidden = !githubNotify.enabled;
  const count = githubNotifyRedCount();
  const badge = els.githubNotifyCount;
  if (badge) {
    badge.textContent = count > 0
      ? (githubNotify.hasMore ? count + "+" : String(count)) : "";
    badge.hidden = count <= 0;
  }
  const parts = ["GitHub 通知"];
  if (count > 0) parts.push(count + (githubNotify.hasMore ? "+" : "") + " 个无人接手的未读线程");
  else if (githubNotify.enabled) parts.push("没有无人接手的未读线程");
  if (githubNotify.error) parts.push(githubNotify.retained ? "刷新失败，保留上次结果" : "刷新失败");
  const label = parts.join("，");
  btn.setAttribute("aria-label", label);
  btn.title = label;
  btn.classList.toggle("has-error", !!githubNotify.error);
  btn.setAttribute("aria-expanded", githubNotify.popoverOpen ? "true" : "false");
  if (!githubNotify.enabled && githubNotify.popoverOpen) githubNotifyClosePopover(false);
}

function githubNotifyRender(keepExpanded) {
  if (!els.githubNotifyBtn) return;
  githubNotifyRenderButton();
  if (!els.githubNotifyPopover) return;
  if (els.githubNotifyMarkRead) {
    // 仅写入在途时禁用（防双击）；read_pending 受理后仍允许用户再次主动提交，
    // 不因旧线程不再进入增量列表而永久禁用。
    els.githubNotifyMarkRead.disabled = !githubNotify.enabled || githubNotify.readLoading;
    els.githubNotifyMarkRead.setAttribute("aria-busy",
      githubNotify.readLoading ? "true" : "false");
    els.githubNotifyMarkRead.title = githubNotify.readPending
      ? "已受理但等待 GitHub 确认；可稍后再次手动提交，不会自动重发写入"
      : "将整个 GitHub 账号的通知标为已读（包括未展示的历史）";
  }
  if (els.githubNotifyReadStatus) {
    let status = "";
    if (githubNotify.readError) {
      status = "全部已读失败：" + githubNotify.readError
        + "（保留未读列表与红点，不会自动重试）";
    } else if (githubNotify.readLoading) {
      status = "正在提交全部已读…";
    } else if (githubNotify.readPending) {
      status = "服务端已受理，等待 GitHub 确认（保留未确认的通知，不会自动重发）";
    }
    els.githubNotifyReadStatus.textContent = status;
    els.githubNotifyReadStatus.hidden = !status;
    els.githubNotifyReadStatus.classList.toggle("error", !!githubNotify.readError);
  }
  if (els.githubNotifyError) {
    const err = githubNotify.error ? String(githubNotify.error) : "";
    els.githubNotifyError.textContent = err
      ? (githubNotify.retained ? "刷新失败，保留上次结果：" : "刷新失败：") + err
      : "";
    els.githubNotifyError.hidden = !err;
  }
  if (els.githubNotifyUpdated) {
    els.githubNotifyUpdated.textContent = githubNotify.updatedAt
      ? "更新于 " + new Date(githubNotify.updatedAt).toLocaleTimeString("zh-CN", {
        hour12: false, hour: "2-digit", minute: "2-digit",
      })
      : "";
  }
  if (els.githubNotifyMore) els.githubNotifyMore.hidden = !githubNotify.hasMore;
  const list = els.githubNotifyList;
  if (!list) return;
  const expandedThreads = keepExpanded
    ? githubNotifyExpandedThreadIds() : new Set();
  list.replaceChildren();
  if (!githubNotify.enabled) return;
  if (!githubNotify.items.length) {
    list.append(el("li", "notify-empty", "暂无未读通知"));
    return;
  }
  for (const item of githubNotify.items) {
    list.append(githubNotifyRenderItem(item, expandedThreads));
  }
}

function githubNotifyOpenPopover() {
  if (!githubNotify.enabled || !els.githubNotifyPopover) return;
  githubNotify.popoverOpen = true;
  els.githubNotifyPopover.hidden = false;
  if (els.githubNotifyBtn) els.githubNotifyBtn.setAttribute("aria-expanded", "true");
  githubNotifyRender();
  if (els.githubNotifyClose) els.githubNotifyClose.focus();
}

function githubNotifyClosePopover(restoreFocus = true) {
  if (!els.githubNotifyPopover) return;
  const wasOpen = githubNotify.popoverOpen;
  githubNotify.popoverOpen = false;
  els.githubNotifyPopover.hidden = true;
  if (els.githubNotifyBtn) {
    els.githubNotifyBtn.setAttribute("aria-expanded", "false");
    if (restoreFocus && wasOpen && !els.githubNotifyBtn.hidden) els.githubNotifyBtn.focus();
  }
}

async function githubNotifyLoad() {
  if (!els.githubNotifyBtn) return;
  const workspace = state.workspace;
  const token = workspaceToken(workspace);
  if (!token) {
    if (githubNotify.enabled || githubNotify.initialRetry) githubNotifyReset(false);
    return;
  }
  if (githubNotify.loading) return;
  githubNotify.pendingProbe = false;
  const request = ++githubNotify.request;
  githubNotify.loading = true;
  const controller = new AbortController();
  githubNotify.controller = controller;
  let timedOut = false;
  const timeout = setTimeout(() => {
    timedOut = true;
    try { controller.abort(); } catch (e) { /* 忽略 */ }
  }, GITHUB_NOTIFY_TIMEOUT_MS);
  const stale = () => request !== githubNotify.request
    || state.workspace !== workspace || workspaceToken(workspace) !== token;
  try {
    const res = await apiFor(workspace, "/api/github/notifications", {
      method: "POST", signal: controller.signal,
    });
    if (stale()) return;
    // 旧版服务端没有这个路由：无入口、不重试。
    if (res.status === 404 || res.status === 405) {
      githubNotifyReset(false);
      return;
    }
    if (!res.ok) throw new Error("HTTP " + res.status);
    let data;
    try { data = await res.json(); } catch (e) { throw new Error("响应解析失败"); }
    if (stale()) return;
    // 契约要求 enabled 必须是布尔值；缺失/不兼容按旧版处理：无入口不重试。
    if (!data || typeof data !== "object" || typeof data.enabled !== "boolean") {
      githubNotifyReset(false);
      return;
    }
    if (!data.enabled) {
      githubNotifyReset(false);
      return;
    }
    const serverError = (typeof data.error === "string" && data.error.trim())
      ? data.error.trim() : null;
    const usableItems = Array.isArray(data.items);
    githubNotify.enabled = true;
    githubNotify.initialRetry = false;
    // 合法 enabled:true 即使带 error 也接收服务端 items / has_more（包括合法空页）；
    // 仅当响应没有可用列表时保留上次本地结果。
    if (usableItems) {
      githubNotify.items = data.items
        .map(githubNotifyNormalizeItem).filter(Boolean);
      githubNotify.hasMore = data.has_more === true;
    }
    // 成功时间只在无错的合法响应上更新；错误响应保留上次时间。
    if (!serverError && usableItems) githubNotify.updatedAt = Date.now();
    githubNotify.retained = !usableItems && githubNotify.items.length > 0;
    githubNotify.error = serverError || (usableItems ? null : "响应缺少通知列表");
    if (typeof data.read_pending === "boolean") {
      githubNotify.readPending = data.read_pending;
    }
    githubNotify.retryAfter = githubNotifyNormalizeRetry(
      data.retry_after_secs, githubNotify.retryAfter);
    githubNotifyRender(true);
    githubNotifyScheduleNext();
  } catch (error) {
    if (stale()) return;
    const detail = timedOut ? "请求超时"
      : (error && error.message ? error.message : "网络错误");
    // 首次查询暂时失败（超时/网络/HTTP 错误）保持无入口，但至少 60 秒后
    // 页面可见时再探测；明确禁用/404/405/不兼容已在上方 reset 停止。
    if (!githubNotify.enabled) {
      githubNotify.error = detail;
      githubNotifyScheduleInitialRetry();
      githubNotifyRender();
      return;
    }
    githubNotify.error = detail;
    githubNotify.retained = githubNotify.items.length > 0;
    // 传输/HTTP 失败不得沿用上次可能极短的 retry_after_secs（例如 1 秒）：
    // 下一次重试至少间隔 60 秒（上次剩余值更长则保留）。
    githubNotify.retryAfter = Math.max(
      githubNotify.retryAfter, GITHUB_NOTIFY_DEFAULT_RETRY);
    githubNotifyRender(true);
    githubNotifyScheduleNext();
  } finally {
    clearTimeout(timeout);
    if (request === githubNotify.request) {
      githubNotify.loading = false;
      if (githubNotify.controller === controller) githubNotify.controller = null;
    }
  }
}

/* 只有用户点击「全部已读」才走这里：一次 PUT /api/github/notifications，
   无 body；同一服务的全部 GitHub 通知（含未展示历史）。失败/受理中不清空
   本地列表与红点；不自动重发；token/workspace 切换使在途写入失效。 */
async function githubNotifyMarkAllRead() {
  if (!els.githubNotifyBtn || !githubNotify.enabled) return;
  if (githubNotify.readLoading) return;
  const workspace = state.workspace;
  const token = workspaceToken(workspace);
  if (!token) return;
  const writeRequest = ++githubNotify.readRequest;
  githubNotify.readLoading = true;
  githubNotify.readError = null;
  githubNotifyRender(true);
  const controller = new AbortController();
  githubNotify.readController = controller;
  let timedOut = false;
  const timeout = setTimeout(() => {
    timedOut = true;
    try { controller.abort(); } catch (e) { /* 忽略 */ }
  }, GITHUB_NOTIFY_TIMEOUT_MS);
  const stale = () => writeRequest !== githubNotify.readRequest
    || state.workspace !== workspace || workspaceToken(workspace) !== token;
  try {
    const res = await apiFor(workspace, "/api/github/notifications", {
      method: "PUT", signal: controller.signal,
    });
    if (stale()) return;
    if (!res.ok) throw new Error("HTTP " + res.status);
    let data;
    try { data = await res.json(); } catch (e) { throw new Error("响应解析失败"); }
    if (stale()) return;
    if (!data || typeof data !== "object" || Array.isArray(data)
        || typeof data.enabled !== "boolean") {
      throw new Error("响应格式无效");
    }
    const serverError = (typeof data.error === "string" && data.error.trim())
      ? data.error.trim() : null;
    if (serverError) throw new Error(serverError);
    if (data.enabled !== true) throw new Error("服务端已禁用通知");
    // 后端实际 PUT 均返回 200 JSON read_pending；只有明确 false 才算确认成功，
    // 其余（true/缺失）一律按受理未确认处理，保留列表与红点，不伪报确认。
    if (data.read_pending !== false) {
      githubNotify.readPending = true;
      githubNotify.readError = null;
      githubNotifyInvalidatePendingPost();
      return;
    }
    const usableItems = Array.isArray(data.items);
    if (!usableItems) throw new Error("响应缺少通知列表");
    githubNotify.enabled = true;
    githubNotify.items = data.items.map(githubNotifyNormalizeItem).filter(Boolean);
    githubNotify.hasMore = data.has_more === true;
    githubNotify.error = null;
    githubNotify.retained = false;
    githubNotify.updatedAt = Date.now();
    githubNotify.readPending = false;
    githubNotify.readError = null;
    githubNotify.retryAfter = githubNotifyNormalizeRetry(
      data.retry_after_secs, githubNotify.retryAfter);
    githubNotifyInvalidatePendingPost();
  } catch (error) {
    if (stale()) return;
    githubNotify.readError = timedOut ? "请求超时"
      : (error && error.message ? error.message : "网络错误");
  } finally {
    clearTimeout(timeout);
    if (writeRequest === githubNotify.readRequest) {
      githubNotify.readLoading = false;
      if (githubNotify.readController === controller) githubNotify.readController = null;
      githubNotifyRender(true);
    }
  }
}

function initGithubNotifications() {
  if (!els.githubNotifyBtn || !els.githubNotifyPopover) return;
  if (!githubNotify.bound) {
    githubNotify.bound = true;
    if (els.githubNotifyInbox) els.githubNotifyInbox.setAttribute("href", GITHUB_INBOX_URL);
    els.githubNotifyBtn.addEventListener("click", () => {
      if (githubNotify.popoverOpen) githubNotifyClosePopover();
      else githubNotifyOpenPopover();
    });
    if (els.githubNotifyClose) {
      els.githubNotifyClose.addEventListener("click", () => githubNotifyClosePopover());
    }
    if (els.githubNotifyMarkRead) {
      els.githubNotifyMarkRead.addEventListener("click", () => {
        void githubNotifyMarkAllRead();
      });
    }
    document.addEventListener("click", (event) => {
      if (!githubNotify.popoverOpen) return;
      const target = event && event.target;
      if (!target || typeof target.closest !== "function") return;
      if (target.closest("#githubNotifyPopover") || target.closest("#githubNotifyBtn")) return;
      githubNotifyClosePopover(false);
    });
  }
  githubNotifyReset(true);
}

/* =====================================================================
 * 会话状态标签
 * ===================================================================*/
const STATUS_LABEL = {
  Idle: "空闲", Busy: "处理中", WaitingInput: "等待回答",
  Compacting: "压缩中", Finished: "已完成",
};
function statusLabel(s) {
  if (s && s.startsWith("Failed")) return "失败";
  return STATUS_LABEL[s] || (s || "未知");
}
function statusChipClass(s) {
  if (s === "Busy") return "busy";
  if (s === "WaitingInput") return "waiting";
  if (s === "Compacting") return "compacting";
  if (s === "Finished") return "finished";
  if (s && s.startsWith("Finished")) return "finished";
  if (s && s.startsWith("Failed")) return "error";
  return "idle";
}

/* oracle#95 双正交谓词：
   isRunningStatus —— 真实 Busy/Compacting（正在消耗/占用资源）；
   isSessionLive —— registry 存活（active !== false；旧 server 无 active
   字段 → undefined 视为 live，兼容规则不动）。 */
function isRunningStatus(status) { return status === "Busy" || status === "Compacting"; }
function isSessionLive(s) { return !!s && s.active !== false; }

function shortId(id) {
  return id && id.length > 8 ? id.slice(0, 8) + "…" : (id || "");
}
