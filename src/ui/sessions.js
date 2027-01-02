/* =============================================================================
 * sessions.js — 会话字段校验与轮询（pollSessions）、对话视图流程
 * （loadHistory/loadOlder/openWith/openSession、
 * saveSessionState 缓存、发送/取消/压缩）、侧边栏会话树（renderSidebarTree
 * 及树节点/分组/重命名/置顶）、resolveSubagentSessionId。
 * 依赖 app.js + render.js；被 tasks.js（resolveSubagentSessionId）、
 * sse.js（handleSSEBlock 内的会话流程）调用。
 * =============================================================================*/

/* =====================================================================
 * API 响应字段校验（诊断辅助，非严格校验）
 * /api/sessions 字段全靠前端约定：加/漏字段容易出 bug（历史上出过
 * title 漏传、active 判定问题）。这里只做轻量类型检查：发现问题在
 * banner 黄条提示，不阻断渲染、不打断轮询。
 * ===================================================================*/
function validateSession(s) {
  const problems = [];
  if (!s || typeof s !== "object") return ["条目不是对象"];
  if (typeof s.id !== "string") problems.push("id 缺失或非字符串");
  if (typeof s.status !== "string") problems.push("status 缺失或非字符串");
  if (s.entry_count !== undefined && typeof s.entry_count !== "number") problems.push("entry_count 非数字");
  if (s.busy !== undefined && typeof s.busy !== "boolean") problems.push("busy 非布尔");
  if (s.long_delegate_wait !== undefined && typeof s.long_delegate_wait !== "boolean") problems.push("long_delegate_wait 非布尔");
  if (s.active !== undefined && typeof s.active !== "boolean") problems.push("active 非布尔");
  if (s.parent_session_id !== undefined && s.parent_session_id !== null && typeof s.parent_session_id !== "string") problems.push("parent_session_id 非字符串");
  if (s.model !== undefined && s.model !== null && typeof s.model !== "string") problems.push("model 非字符串");
  if (s.role !== undefined && s.role !== null && typeof s.role !== "string") problems.push("role 非字符串");
  if (s.title !== undefined && s.title !== null && typeof s.title !== "string") problems.push("title 非字符串");
  if (s.label !== undefined && s.label !== null && typeof s.label !== "string") problems.push("label 非字符串");
  if (s.pinned !== undefined && s.pinned !== null && typeof s.pinned !== "boolean") problems.push("pinned 非布尔");
  if (s.archived !== undefined && s.archived !== null && typeof s.archived !== "boolean") problems.push("archived 非布尔");
  return problems;
}

function validateSessions(list) {
  const problems = [];
  if (!Array.isArray(list)) return ["列表不是数组"];
  for (const s of list.slice(0, 3)) {          // 最多报前 3 个会话，避免刷屏
    const who = (s && typeof s.id === "string") ? shortId(s.id) : "?";
    for (const p of validateSession(s)) problems.push(who + ": " + p);
  }
  return problems;
}

/* 校验问题 → banner 黄条。同一批问题只报一次（签名相同跳过）；
   数据恢复正常后只清除自己占用的 banner，不碰其它提示。 */
function applyValidation(problems) {
  if (problems.length) {
    const sig = problems.join("|");
    if (sig !== state.lastValidateSig) {
      state.lastValidateSig = sig;
      state.validateBannerUp = true;
      const summary = problems.slice(0, 3).join("；") +
        (problems.length > 3 ? "；等 " + problems.length + " 处" : "");
      setBanner("⚠ 服务器返回数据异常：" + summary, true);
    }
  } else if (state.validateBannerUp) {
    state.validateBannerUp = false;
    state.lastValidateSig = null;
    setBanner("");
  }
}

/* 轮询请求超时：任一 workspace 请求永久 pending 会卡住整轮（渲染/深链/
   校验/后续调度全部停摆）。每个请求挂 AbortController + 10s 超时，超时
   按失败处理（保留旧列表 stale，标记 workspaceErrors）。 */
const POLL_TIMEOUT_MS = 30000;

/* 会话列表端点：轮询始终请求侧边栏窗口（mode=sidebar），响应自带分组
   计数，因此首屏不再拉完整列表；展开「归档」/「历史子会话」/「更早的
   会话」、搜索或显示全部时，才由 ensureFullSessions 按需补拉完整列表。
   完整列表是权威基线：它会替换可见缓存，而窗口只刷新已有基线。 */
const SESSIONS_PATH = "/api/sessions";
const SESSIONS_POLL_PATH = SESSIONS_PATH + "?mode=sidebar";

/* Sidebar snapshots are deliberately separate from on-demand full detail rows. */
const workspaceSidebarSnapshots = new Map();
const workspaceDetailLists = new Map();
const workspaceDetailsLoaded = new Set();
/* 摘要在轮询中变化 → 已加载的完整列表可能过期。只打标记、保留 loaded：自动
   渲染路径见到 stale 一律不请求（只显示「数据已变化，点击刷新」），只有用户
   显式动作才清除标记并重拉一次。 */
const workspaceDetailsStale = new Set();
const workspaceDetailRequestsPending = new Set();
const workspaceDetailErrors = new Set();
const workspaceListIdentities = new Map();

/* 深链 history 有界超时：恶劣网络下深链直接按 id probe history，同样挂
   10s 上限（复用 fetchWithTimeout）——只作用于深链路径（maybeHandleDeepLink
   命中分支 / attemptDeepLinkProbe），普通会话打开的网络语义不变。超时按
   失败处理 → 连 SSE 走 snapshot 兜底。 */
const DEEP_LINK_HISTORY_TIMEOUT_MS = POLL_TIMEOUT_MS;

async function fetchWithTimeout(ws, path, opts = {}) {
  const ctrl = new AbortController();
  const timer = setTimeout(() => ctrl.abort(), POLL_TIMEOUT_MS);
  try {
    return await apiFor(ws, path, Object.assign({}, opts, { signal: ctrl.signal }));
  } finally {
    clearTimeout(timer);   // 请求先完成：撤掉超时定时器（防迟到 abort）
  }
}

/* Poll endpoints must time out while consuming their body too: fetch() resolving
   headers does not mean res.json() will resolve. Deep-link/history deliberately
   keeps fetchWithTimeout's established response-only behavior. */
async function fetchPollJson(ws, path, opts = {}) {
  const ctrl = new AbortController();
  const timer = setTimeout(() => ctrl.abort(), POLL_TIMEOUT_MS);
  try {
    const res = await apiFor(ws, path, Object.assign({}, opts, { signal: ctrl.signal }));
    try {
      return { res, json: res.ok ? await res.json() : null };
    } catch (e) {
      if (e && e.name === "AbortError") throw e;
      return { res, json: null, formatError: true };
    }
  } finally {
    clearTimeout(timer);
  }
}

async function pollAllWorkspaces() {
  pruneWorkspaceSessionCaches();
  const wss = (state.workspaces || []).slice();
  await Promise.allSettled(wss.map((ws) => pollWorkspaceSessions(ws)));
}

function workspaceRequestCurrent(ws, identity) {
  return state.workspaces.includes(ws)
    && ws.url === identity.url && workspaceToken(ws) === identity.token;
}

const workspaceSessionRequests = new Map();

function pruneWorkspaceSessionCaches() {
  const identities = new Map((state.workspaces || []).map((ws) => [ws.id, workspaceIdentityKey(ws, workspaceToken(ws))]));
  const live = new Set(identities.values());
  for (const wsId of Object.keys(state.workspaceLists || {})) {
    const current = identities.get(wsId);
    const previous = workspaceListIdentities.get(wsId);
    if (previous && previous !== current) delete state.workspaceLists[wsId];
    if (current) workspaceListIdentities.set(wsId, current);
  }
  for (const key of workspaceSidebarSnapshots.keys()) if (!live.has(key)) workspaceSidebarSnapshots.delete(key);
  for (const key of workspaceDetailLists.keys()) if (!live.has(key)) workspaceDetailLists.delete(key);
  for (const key of workspaceDetailsLoaded) if (!live.has(key)) workspaceDetailsLoaded.delete(key);
  for (const key of workspaceDetailsStale) if (!live.has(key)) workspaceDetailsStale.delete(key);
  for (const key of workspaceDetailRequestsPending) if (!live.has(key)) workspaceDetailRequestsPending.delete(key);
  for (const key of workspaceDetailErrors) if (!live.has(key)) workspaceDetailErrors.delete(key);
  // 链接观测时刻按 (workspace, session, url) 记账：workspace 被移除后它的行
  // 再也不会被渲染，观测时刻一并清掉（不按年龄，只按「行还在不在」）。
  for (const key of [...sidebarRefObservedAt.keys()]) {
    if (!identities.has(key.split("\u0000")[0])) sidebarRefObservedAt.delete(key);
  }
}

/* 聚合轮询整轮收尾：深链、字段校验、当前会话元信息与侧边栏同步。
   侧边栏是唯一导航，因此即使抽屉关闭也持续刷新数据缓存；打开时强制
   重绘即可得到最新树。 */
let pollRenderQueued = false;
function afterPollRound() {
  if (pollRenderQueued) return;
  pollRenderQueued = true;
  Promise.resolve().then(() => {
    pollRenderQueued = false;
    maybeHandleDeepLink();
    applyValidation(validateSessions(state.lastList || []));
    if (state.sessionId) {
      updateComposerMeta();
      updateCurrentSessionBusy();
      syncDocumentTitle();   // 服务端后台生成的标题在轮询后同步到标签页
      const cur = (state.lastList || []).find((s) => s.id === state.sessionId);
      // 临时重试已安装（onclick 非空）：无论当前行是否存在/是否有父，都必须
      // 保持可用——否则一次轮询就会把重试控件藏掉。只在恢复父信息或导航时清。
      const retryHandler = els.backParentBtn.onclick;
      if (cur && cur.parent_session_id) {
        els.backParentBtn.hidden = false;
        els.backParentBtn.onclick = null;
        els.backParentBtn.title = "返回主会话";
      } else if (retryHandler) {
        els.backParentBtn.hidden = false;
        els.backParentBtn.title = "加载父会话信息失败，点击重试";
      } else if (cur) {
        els.backParentBtn.hidden = true;
      }
      else if (!workspaceDetailsLoaded.has(workspaceIdentityKey(state.workspace, workspaceToken(state.workspace)))) {
        els.backParentBtn.hidden = true;
      }
    }
    // 年龄/`上次观测` 只是标题和一个小 class：无论这一轮有没有重建树，都在
    // 现有的 `.tree-ref` 上就地重算（59→60 秒、5→6 分钟都不重建树）。侧栏收起
    // 时没有可见节点要改，整段跳过——打开时 openSidebar 本来就会强制重建。
    if (!els.sidebar.hidden) {
      renderSidebarTree();
      refreshSidebarRefTitles();
    }
  });
}

/* 兼容别名：既有调用点（switchWorkspace/restartTransport/init）
   语义不变——现在等于聚合轮询全部 workspace；每个 workspace 自己复用
   in-flight 请求，慢 peer 不阻塞健康 peer 的下一轮。 */
function pollSessions() {
  // 初始加载、workspace 切换和打开抽屉都需要立即刷新；周期调用只由
  // pollRound 的 shouldPollSessions 守卫续调度。
  return runPollRound();
}

/* 拉取单个 workspace 的会话列表（只更新缓存，不渲染）：
   - 成功 → state.workspaceLists[ws.id] = list（并清错误标记）
   - 失败（HTTP/网络/格式/认证）→ 保留旧列表（stale），标记
     state.workspaceErrors[ws.id]（侧边栏按错误类型显示状态）
   激活 workspace 额外同步 state.lastList（既有单服务器路径的唯一数据源）；
   渲染/深链/校验 banner 由 pollAllWorkspaces 整轮完成后统一执行一次
   （afterPollRound）——各 workspace 响应不再各自全量重建树。 */
function pollWorkspaceSessions(ws) {
  if (!workspaceToken(ws)) return Promise.resolve();
  const identity = { url: ws.url, token: workspaceToken(ws) };
  const key = ws.id + "\u0000" + identity.url + "\u0000" + identity.token;
  const active = workspaceSessionRequests.get(key);
  if (active) return active;
  let request;
  request = pollWorkspaceSessionsNow(ws, identity).then(
    (value) => {
      if (workspaceSessionRequests.get(key) === request) workspaceSessionRequests.delete(key);
      return value;
    },
    (err) => {
      if (workspaceSessionRequests.get(key) === request) workspaceSessionRequests.delete(key);
      throw err;
    }
  );
  workspaceSessionRequests.set(key, request);
  return request;
}

/* 待答状态以同 workspaceIdentityKey 的快照 pending_question_ids 为唯一
   来源。列表响应之间不靠全局序号：每个实际在途的列表请求自带一份“本请求
   期间确认的 sid->pending”，只有它自己成功应用时才叠加；一个请求成功应用
   后才把同身份更早的在途请求标为 pending 过时，失败/结束不否决其他请求。
   status 帧写入在途请求并立即更新同身份快照；首次列表失败没有快照时，
   只为当前身份建立保存已确认 ID 的空快照，不从旧行推导。 */
const workspaceListRequests = new Map(); // identityKey -> [request]

function beginWorkspaceListRequest(ws, identity) {
  const key = workspaceIdentityKey(ws, identity.token);
  // refs：本请求在途期间用户手动刷新过的链接状态。列表响应是刷新前发出的
  // 旧快照，成功应用时把这份**已落地**的观测盖回去（键 = URL，同一
  // workspace 内状态本来就是按 URL 共享的），避免旧 poll/full list 回滚胶囊
  // 与侧栏刚同步的结果。只记在现有请求上，不引入全局水位线。
  const request = {key, pending:new Map(), refs:new Map(), obsolete:false};
  const list = workspaceListRequests.get(key);
  if (list) list.push(request);
  else workspaceListRequests.set(key, [request]);
  return request;
}

function endWorkspaceListRequest(request) {
  const list = workspaceListRequests.get(request.key);
  if (!list) return;
  const at = list.indexOf(request);
  if (at >= 0) list.splice(at, 1);
  if (!list.length) workspaceListRequests.delete(request.key);
}

/* 新的请求成功应用后，同身份更早请求的 pending 覆盖层已过时；它们晚到的
   响应只更新行，不能反转这次结果。 */
function markEarlierListRequestsObsolete(request) {
  const list = workspaceListRequests.get(request.key) || [];
  const at = list.indexOf(request);
  for (let i = 0; i < at; i++) list[i].obsolete = true;
}

/* 手动刷新成功后，把简略投影记进**所有仍在途**的同身份列表请求：它们
   可能带着刷新前的旧行回来，应用时按 URL 覆盖（见 applyRequestRefOverlay）。
   已经落地/移除的请求不在 workspaceListRequests 里，天然不会重复。 */
function noteRequestLiveRefStatus(ws, url, brief) {
  const list = workspaceListRequests.get(workspaceIdentityKey(ws, workspaceToken(ws)));
  if (!list) return;
  for (const request of list) request.refs.set(url, brief);
}

/* 把在途请求记录的刷新覆盖写回它自己的响应行：只改已有的 ref，绝不新增
   链接（刷新期间被删掉的链接仍保持删除）。 */
function applyRequestRefOverlay(request, rows) {
  if (!request || !request.refs.size) return;
  for (const row of Array.isArray(rows) ? rows : []) {
    if (!row || !Array.isArray(row.refs)) continue;
    for (const ref of row.refs) {
      const brief = ref && request.refs.get(ref.url);
      if (brief) applySidebarRefBrief(ref, brief);
    }
  }
}

/* 新响应先落地、更早发出的列表后到时，把新响应里每条链接的简略状态记进
   那些更早的在途请求：复用同一个 request.refs 覆盖层，旧响应应用时只改
   同一 URL 的 refs 行，列表的其它完整行仍按它自己的快照保留。当前请求已经
   obsolete 就不往下游传（它本身就是旧答案）。 */
function noteEarlierRequestRefStatuses(request, rows) {
  const list = workspaceListRequests.get(request && request.key) || [];
  const at = list.indexOf(request);
  if (at <= 0 || request.obsolete) return;
  const briefs = new Map();
  for (const row of Array.isArray(rows) ? rows : []) {
    if (!row || !Array.isArray(row.refs)) continue;
    for (const ref of row.refs) {
      if (!ref || typeof ref.state !== "string" || !ref.state) continue;
      const age = Number(ref.state_age_secs);
      briefs.set(ref.url, {
        state: ref.state,
        blocked: !!ref.blocked,
        blockers: Array.isArray(ref.blockers) ? ref.blockers.slice() : [],
        state_age_secs: Number.isFinite(age) ? Math.max(0, age) : 0,
      });
    }
  }
  if (!briefs.size) return;
  for (let i = 0; i < at; i++) {
    for (const [url, brief] of briefs) list[i].refs.set(url, brief);
  }
}

function noteRequestLivePending(ws, sid, pending) {
  const list = workspaceListRequests.get(workspaceIdentityKey(ws, workspaceToken(ws)));
  if (!list) return;
  for (const request of list) {
    if (!request.obsolete) request.pending.set(sid, pending);
  }
}

/* 只把本请求在途期间确认的会话结果叠加到 pending ID 数组；行/列表数据
   保持服务端原样，不复制、不改写。 */
function applyRequestPendingOverlay(request, pendingIds) {
  if (!request.pending.size) return pendingIds;
  const nextPending = Array.isArray(pendingIds) ? pendingIds.slice() : [];
  for (const [sid, pending] of request.pending) {
    const at = nextPending.indexOf(sid);
    if (pending && at < 0) nextPending.push(sid);
    else if (!pending && at >= 0) nextPending.splice(at, 1);
  }
  return nextPending;
}

function statusPayloadPending(payload) {
  const status = payload && typeof payload.status === "string" ? payload.status : "";
  return !status.startsWith("Finished") && normalizePendingQuestions(payload).length > 0;
}

function rowPendingQuestion(s) {
  return !!s && s.pending_question === true
    && !(s.status && s.status.startsWith("Finished"));
}

/* status 帧到达即同步出现/清除徽标：Finished 是明确终态，其余按
   pending_questions 是否非空。树签名包含逐行 sidebarPending 的结果，重绘
   按签名去重。openSession 自己生成的临时 Idle 不走这里，永远不是权威。 */
function noteLivePendingQuestions(wsId, sid, payload) {
  const pending = statusPayloadPending(payload);
  const ws = (state.workspaces || []).find((w) => w.id === wsId);
  if (!ws) return;
  noteRequestLivePending(ws, sid, pending);
  const identityKey = workspaceIdentityKey(ws, workspaceToken(ws));
  let snapshot = workspaceSidebarSnapshots.get(identityKey);
  if (!snapshot) {
    // 首次列表持续失败/深链先于列表时没有快照：按当前身份建立一份只保存
    // 已确认 pending ID 的空快照（不从 lastList/旧行推导，避免旧身份或旧
    // 行字段混入）。之后列表恢复即使缺字段，也会保留这份结论。
    snapshot = {partial:false, sessions:[], totals:null, child_counts:null,
      summaries:{}, pending_question_ids:[]};
    workspaceSidebarSnapshots.set(identityKey, snapshot);
  }
  const ids = Array.isArray(snapshot.pending_question_ids)
    ? snapshot.pending_question_ids.slice() : [];
  const at = ids.indexOf(sid);
  if (pending && at < 0) ids.push(sid);
  else if (!pending && at >= 0) ids.splice(at, 1);
  snapshot.pending_question_ids = ids;
  if (state.workspace.id !== wsId || state.sessionId !== sid) return;
  renderSidebarTree();
}

/* 一次列表响应的待答结论。完整 ID 数组（含空数组）和每条都带
   pending_question 布尔的全量是“完整结论”：它代表整个集合，可以整体作废
   更早的在途请求。其余响应只对真正返回的行给出结论（显式布尔 / 明确
   Finished），缺失字段没有结论，不能作废更早请求。 */
function pendingResultForResponse(data, rows, previousPending) {
  if (!Array.isArray(data) && Array.isArray(data.pending_question_ids)) {
    return {complete:true, conclusions:new Map(),
      ids:data.pending_question_ids.filter((id) => typeof id === "string")};
  }
  if (!Array.isArray(rows)) return null;
  const complete = Array.isArray(data) && rows.every((row) =>
    row && typeof row.pending_question === "boolean");
  const ids = complete ? [] : (Array.isArray(previousPending) ? previousPending.slice() : []);
  const conclusions = new Map();
  for (const row of rows) {
    if (!row || typeof row.id !== "string") continue;
    const at = ids.indexOf(row.id);
    if (typeof row.pending_question === "boolean") {
      const pending = rowPendingQuestion(row);
      conclusions.set(row.id, pending);
      if (pending && at < 0) ids.push(row.id);
      else if (!pending && at >= 0) ids.splice(at, 1);
    } else if (typeof row.status === "string" && row.status.startsWith("Finished")) {
      conclusions.set(row.id, false);
      if (at >= 0) ids.splice(at, 1);
    }
  }
  return {ids, complete, conclusions};
}

/* 两个列表入口（紧凑轮询 / 全量）共用的合并：缺失字段保留上一份结论；
   本请求在途期间的 SSE 结论最后叠加（SSE 优先）；部分响应把自己的明确
   结论写进更早的在途请求的 pending Map，防止它们晚到时反转；只有完整
   结论才把更早请求整体作废。已过时的请求只保留更新请求的权威值。 */
function resolveListPending(request, data, rows, previousPending) {
  const previous = Array.isArray(previousPending) ? previousPending.slice() : null;
  if (request.obsolete) return previous;
  const result = pendingResultForResponse(data, rows, previousPending);
  let pendingIds = result ? result.ids : previous;
  pendingIds = applyRequestPendingOverlay(request, pendingIds);
  if (!result || result.complete) {
    if (result) markEarlierListRequestsObsolete(request);
    return pendingIds;
  }
  const list = workspaceListRequests.get(request.key) || [];
  const at = list.indexOf(request);
  for (let i = 0; i < at; i++) {
    const earlier = list[i];
    if (earlier.obsolete) continue;
    for (const [sid, pending] of result.conclusions) {
      // 在途 SSE 已经写过同一行时以 SSE 为准；它同样已写入更早请求。
      if (!request.pending.has(sid)) earlier.pending.set(sid, pending);
    }
  }
  return pendingIds;
}

/* 待答只认同身份快照里的 pending ID 数组：完整 ID 数组（含空数组 = 权威
   清空）、新全量显式布尔、SSE 明确清除/终态都会落到这里。缺失字段的旧列表
   保留上次已确认的数组，不再从行副本或旧身份列表回退。 */
function sidebarPending(snapshot, s) {
  return !!s && !!snapshot && Array.isArray(snapshot.pending_question_ids)
    && snapshot.pending_question_ids.includes(s.id);
}

/* 长等待 ID 的完整集合：紧凑响应自带数组（含空数组）是权威；全量行只在
   每行都给布尔时重算；缺字段保留上一份。窗口外行也按它覆盖。 */
function longWaitIdsForSnapshot(data, rows, previous) {
  if (!Array.isArray(data) && Array.isArray(data.long_delegate_wait_ids)) {
    return data.long_delegate_wait_ids.filter((id) => typeof id === "string");
  }
  if (Array.isArray(data) && Array.isArray(rows)
      && rows.every((row) => row && typeof row.long_delegate_wait === "boolean")) {
    return rows.filter((row) => row.long_delegate_wait)
      .map((row) => row.id).filter((id) => typeof id === "string");
  }
  return previous;
}

/* 长等待徽章只认快照的完整 ID 集合；旧 server 没有该数组时回退行布尔。 */
function sidebarLongDelegateWait(snapshot, s) {
  if (!s) return false;
  if (snapshot && Array.isArray(snapshot.long_delegate_wait_ids)) {
    return snapshot.long_delegate_wait_ids.includes(s.id);
  }
  return s.long_delegate_wait === true;
}

/* Full detail rows are durable cache entries; window rows are a replaceable
   snapshot. Fresh window data wins, while absence from the window never deletes
   a detail row. 待答布尔不在这里特判：快照的 pending_question_ids 在渲染与
   签名时覆盖行字段；旧服务端的窗口行自带显式 false/true，Object.assign 照样
   覆盖底本。 */
function mergePolledSessions(detailRows, windowRows) {
  const byId = new Map((detailRows || []).map((s) => [s.id, s]));
  for (const s of windowRows) byId.set(s.id, Object.assign({}, byId.get(s.id) || {}, s));
  return Array.from(byId.values());
}

/* 紧凑窗口带回的行是这一行**最新的** refs：就地写回全量底本。
   否则下一轮它退出窗口时，合并会拿底本里的旧 ref 配上新的观测时刻——一次
   READY/400s → OPEN+blocked/5s 的变化会退回「READY / 7s」（状态是旧的，时间新的，
   两处互相矛盾）。只写真正被返回的行：紧凑响应不代表其它行变了。 */
function foldWindowRowsIntoBaseline(baseline, windowRows) {
  if (!Array.isArray(baseline) || !Array.isArray(windowRows)) return;
  for (const row of windowRows) {
    if (!row || !row.id) continue;
    const at = baseline.findIndex((s) => s && s.id === row.id);
    if (at < 0) continue;                  // 底本还没有这一行：等它自己出现
    Object.assign(baseline[at], row);
  }
}

function workspaceSnapshotFor(ws) {
  return workspaceSidebarSnapshots.get(workspaceIdentityKey(ws, workspaceToken(ws))) || null;
}

async function pollWorkspaceSessionsNow(ws, identity) {
  if (!state.workspaceListPending) state.workspaceListPending = {};
  state.workspaceListPending[ws.id] = true;
  let list = null;
  let err = null;
  let lastObservedRows = null;
  const fullKey = workspaceIdentityKey(ws, identity.token);
  // 只有实际在途的请求记录自己期间的实时变更；成功应用时才作废旧请求。
  const request = beginWorkspaceListRequest(ws, identity);
  try {
    // Summary-bearing sidebar window is used from the first request and every
    // 2s poll; full rows are fetched only on explicit demand.
    const response = await fetchPollJson(ws, SESSIONS_POLL_PATH);
    const res = response.res;
    if (res.status === 401 || res.status === 403) {
      err = "auth";
    } else if (!res.ok) {
      err = "http" + res.status;
    } else if (response.formatError || !(Array.isArray(response.json)
      || (response.json && response.json.partial === true && Array.isArray(response.json.sessions)))) {
      err = "format";
    } else if (!workspaceRequestCurrent(ws, identity)) {
      return;
    } else {
      const data = response.json;
      const previousPending = (workspaceSidebarSnapshots.get(fullKey) || {}).pending_question_ids;
      const previousLongWait = (workspaceSidebarSnapshots.get(fullKey) || {}).long_delegate_wait_ids;
      const responseRows = Array.isArray(data) ? data : data.sessions;
      lastObservedRows = responseRows;
      // 刷新覆盖先落到响应行上，再参与观测时刻/合并/缓存写入。
      applyRequestRefOverlay(request, responseRows);
      noteEarlierRequestRefStatuses(request, responseRows);
      // 缺失字段保留上一份快照值（缺字段不是清空）；本请求在途期间确认的
      // 结论再叠加一次；完整结论才作废更早请求。两个列表入口共用同一处。
      const pendingIds = resolveListPending(request, data, responseRows, previousPending);
      const longWaitIds = longWaitIdsForSnapshot(data, responseRows, previousLongWait);
      const snapshot = Array.isArray(data) ? {
        partial: false, sessions: responseRows, totals: null, child_counts: null,
        summaries: {}, pending_question_ids: pendingIds,
        long_delegate_wait_ids: longWaitIds,
      } : {
        partial: true, sessions: responseRows,
        totals: data.totals || null, child_counts: data.child_counts || {},
        summaries: data.summaries || {},
        pending_question_ids: pendingIds,
        long_delegate_wait_ids: longWaitIds,
      };
      // 观测时刻只按**响应真正返回的行**记录：紧凑轮询没带回来的行继续从
      // 上一次观测算年龄（不重置、不变年轻）——这份快照之后会被合并进更大
      // 的列表，所以必须在这里、在合并之前记。
      noteSidebarRefObservations(ws.id, snapshot.sessions);
      // 摘要变化 → 标记已加载的完整列表过期（保留 loaded）。只打标记、不发
      // 请求：自动渲染见到 stale 只显示刷新控件，重拉必须由用户显式触发。
      // 错误标记保持粘性（真正失败仍需用户显式重试，不被轮询自动清除）。
      if (sidebarTotalsChanged((workspaceSidebarSnapshots.get(fullKey) || {}).totals, snapshot.totals)) {
        workspaceDetailsStale.add(fullKey);
      }
      workspaceSidebarSnapshots.set(fullKey, snapshot);
      if (snapshot.partial) {
        const baseline = workspaceDetailLists.get(fullKey);
        const observed = baseline !== undefined ? baseline : (state.workspaceLists[ws.id] || []);
        list = mergePolledSessions(observed, snapshot.sessions);
        // 窗口行写回底本：下一轮它退出窗口时不能再拿旧 ref 配新时刻。
        foldWindowRowsIntoBaseline(baseline, snapshot.sessions);
      } else {
        list = snapshot.sessions;
        workspaceDetailLists.set(fullKey, list);
        workspaceDetailsLoaded.add(fullKey);
        workspaceDetailsStale.delete(fullKey);   // 权威全量：最新，非过期
        // 裸数组同样是权威全量：会话不在里面 = 它没了，键跟着走（与显式全量
        // 路径 fetchAllSessionsNow 一致）。
        pruneSidebarRefObservations(ws.id, list);
      }
    }
  } catch (e) {
    // 超时（AbortError）和网络失败只在 workspace 侧边栏标记：保留旧列表
    // stale，但不占用全局 banner，避免把可继续使用的会话误报为致命故障。
    err = (e && e.name === "AbortError") ? "timeout" : "network";
  } finally {
    endWorkspaceListRequest(request);
  }
  // 在途请求守卫：请求发出后 workspace 被删除（removeWorkspace）→ 直接丢弃，
  // 绝不写回已删 workspace 的缓存/错误标记，也不重绘（聚合视图已随删除重绘，
  // 写回会让被删服务器"复活"在侧边栏里；review 发现 2）。
  if (!workspaceRequestCurrent(ws, identity)) return;
  if (err === "auth" && ws === state.workspace) setBanner("⚠ 认证失败：请检查 Token。");
  if (err === "format" && ws === state.workspace) {
    state.validateBannerUp = true;
    state.lastValidateSig = null;
    setBanner("⚠ 服务器返回异常格式（非数组 JSON）。", true);
  }
  if (list) {
    state.workspaceLists[ws.id] = list;
    state.workspaceErrors[ws.id] = null;
  } else {
    if (state.workspaceLists[ws.id] === undefined) state.workspaceLists[ws.id] = [];
    state.workspaceErrors[ws.id] = err;   // 保留旧列表（stale），标记错误
  }
  state.workspaceListPending[ws.id] = false;
  if (ws === state.workspace) state.lastList = state.workspaceLists[ws.id];
  // 反向同步只在响应真正带回当前会话的行时比较；compact 窗口没带的行
  // 保持现状（不是「状态没变」，也不是「状态被删」）。
  if (list && !request.obsolete) maybeSyncSidebarRefStatusesFromList(ws, lastObservedRows);
  afterPollRound();
}

const workspaceFullRequests = new Map();

function workspaceIdentityKey(ws, token) {
  return ws.id + "\u0000" + (ws.url || "") + "\u0000" + token;
}

/* 服务器摘要变化 = 底层会话集合变了（新建/归档/删除/子会话增减）。只用于
   失效已加载的完整列表缓存，让下一次用户按需动作重拉一次；不触发请求。 */
function sidebarTotalsChanged(prev, next) {
  if (!prev || !next) return false;   // 旧服务器裸数组无 totals：永不失效
  return prev.roots !== next.roots || prev.archived !== next.archived
    || prev.historical_children !== next.historical_children || prev.all !== next.all;
}

/* 完整列表按需补拉（展开「归档」/「历史子会话」/「更早的会话」时）：
   侧边栏小轮询只拉默认可见子集，缓存里缺少被过滤条目时取一次全量并进
   缓存。在途请求去重，失败静默（保留旧缓存，下次用户展开再试）。 */
function ensureFullSessions(wsId) {
  const ws = (state.workspaces || []).find((w) => w.id === wsId);
  if (!ws || !workspaceToken(ws)) return Promise.resolve(null);
  const key = workspaceIdentityKey(ws, workspaceToken(ws));
  // 已成功拉到过完整列表、且既没有失败标记也没有过期标记：直接复用缓存基线，
  // 绝不再发请求——展开/收起反复切换不得产生网络流量（此前只有 in-flight 去重）。
  // 过期身份走真正的重拉；本函数只被显式用户动作或已通过 stale 门禁的路径调用。
  if (workspaceDetailsLoaded.has(key) && !workspaceDetailErrors.has(key)
      && !workspaceDetailsStale.has(key)) {
    return Promise.resolve(workspaceDetailLists.get(key) || []);
  }
  return fetchAllSessions(ws).catch(() => {
    workspaceDetailErrors.add(key);
    return null;
  });
}

/* Render-time detail requests are single-flight and failure-sticky. The visible
   retry control clears the workspace identity's error before trying again. */
function requestFullSessionsForSidebar(wsId, container, loadingText, onSuccess = null) {
  const ws = (state.workspaces || []).find((w) => w.id === wsId);
  if (!ws || !workspaceToken(ws)) return;
  const key = workspaceIdentityKey(ws, workspaceToken(ws));
  const showState = () => {
    container.innerHTML = "";
    if (workspaceDetailErrors.has(key)) {
      const retry = el("button", "tree-empty", "加载失败，点击重试");
      retry.type = "button";
      retry.addEventListener("click", () => {
        workspaceDetailErrors.delete(key);
        workspaceDetailsStale.delete(key);
        workspaceDetailsLoaded.delete(key);
        requestFullSessionsForSidebar(wsId, container, loadingText, onSuccess);
      });
      container.appendChild(retry);
    } else if (workspaceDetailsStale.has(key)) {
      // 概要是轮询发现的过期：自动渲染绝不请求，只提供显式刷新控件。
      const refresh = el("button", "tree-empty", "数据已变化，点击刷新");
      refresh.type = "button";
      refresh.addEventListener("click", () => {
        workspaceDetailsStale.delete(key);
        workspaceDetailsLoaded.delete(key);
        requestFullSessionsForSidebar(wsId, container, loadingText, onSuccess);
      });
      container.appendChild(refresh);
    } else container.appendChild(el("div", "tree-empty", loadingText));
  };
  if (container.hidden) return; // collapsed history/archive groups do not fetch
  if (workspaceDetailsLoaded.has(key) && !workspaceDetailsStale.has(key)) {
    container.innerHTML = "";
    container.appendChild(el("div", "tree-empty", "已加载；当前摘要中的会话行不可用。"));
    return;
  }
  showState();
  // 自动渲染路径到此为止：失败粘性 + 过期（且无在途请求）都不得自动请求。
  if (workspaceDetailRequestsPending.has(key) || workspaceDetailErrors.has(key)) return;
  if (workspaceDetailsStale.has(key)) return;
  workspaceDetailRequestsPending.add(key);
  ensureFullSessions(wsId).then((rows) => {
    if (rows) {
      workspaceDetailErrors.delete(key);
      if (onSuccess) onSuccess();
      renderSidebarTree(true);
    } else {
      workspaceDetailErrors.add(key);
      showState();
    }
  }).finally(() => {
    workspaceDetailRequestsPending.delete(key);
  });
}

function fetchAllSessions(ws) {
  const token = workspaceToken(ws);
  const identity = { url: ws.url, token };
  const key = workspaceIdentityKey(ws, token);
  const active = workspaceFullRequests.get(key);
  if (active) return active;
  let request;
  request = fetchAllSessionsNow(ws, identity).then(
    (value) => {
      if (workspaceFullRequests.get(key) === request) workspaceFullRequests.delete(key);
      return value;
    },
    () => {
      if (workspaceFullRequests.get(key) === request) workspaceFullRequests.delete(key);
      return null;   // 展开路径失败静默：保留旧缓存
    }
  );
  workspaceFullRequests.set(key, request);
  return request;
}

async function fetchAllSessionsNow(ws, identity) {
  const key = workspaceIdentityKey(ws, identity.token);
  const request = beginWorkspaceListRequest(ws, identity);
  try {
    const response = await fetchPollJson(ws, SESSIONS_PATH);
    const res = response.res;
    if (!res || !res.ok || response.formatError || !Array.isArray(response.json)) {
      workspaceDetailErrors.add(key);
      return null;
    }
    if (!workspaceRequestCurrent(ws, identity)) return null;
    const stale = request.obsolete;
    const full = response.json;
    applyRequestRefOverlay(request, full);
    noteEarlierRequestRefStatuses(request, full);
    // 全量行：每条的观测时刻都是新的；这次没出现的会话，其观测时刻随之清掉
    // （清理只认「会话消失了」，不按年龄）。
    noteSidebarRefObservations(ws.id, full);
    pruneSidebarRefObservations(ws.id, full);
    workspaceDetailErrors.delete(key);
    workspaceDetailsStale.delete(key);   // 刚拉到的权威全量：不再过期
    workspaceDetailLists.set(key, full);
    workspaceDetailsLoaded.add(key);
    state.workspaceLists[ws.id] = full;
    if (ws === state.workspace) state.lastList = full;
    if (!stale) maybeSyncSidebarRefStatusesFromList(ws, full);
    // 全量行是权威基线：与紧凑响应共用同一判定（完整 ID 数组/统一布尔
    // 全量；显式布尔/明确 Finished 给出逐行结论）；字段缺失时保留上一份
    // 快照值（缺字段不是清空），在途 SSE 结论只在成功应用时叠加一次。
    const previousPending = (workspaceSidebarSnapshots.get(key) || {}).pending_question_ids;
    const previousLongWait = (workspaceSidebarSnapshots.get(key) || {}).long_delegate_wait_ids;
    const pendingIds = resolveListPending(request, full, full, previousPending);
    const longWaitIds = longWaitIdsForSnapshot(full, full, previousLongWait);
    let snapshot = workspaceSidebarSnapshots.get(key);
    if (!stale) {
      if (!snapshot) {
        snapshot = {partial:false, sessions:full, totals:null, child_counts:null,
          summaries:{}, pending_question_ids:pendingIds,
          long_delegate_wait_ids:longWaitIds};
        workspaceSidebarSnapshots.set(key, snapshot);
      } else {
        snapshot.pending_question_ids = pendingIds;
        snapshot.long_delegate_wait_ids = longWaitIds;
      }
    }
    renderSidebarTree(true);
    return full;
  } finally {
    endWorkspaceListRequest(request);
  }
}

/* URL 深链：?session=<id>。token 就绪后立即尝试（init / restartTransport /
   afterPollRound 三个入口共用，状态机防重复）：
   - fresh 列表命中（成功轮询过的列表里有该 id）→ 既有分支：active 直接
     openSession；inactive（历史）走 resumeSession（resume 成功后内部会
     openSession）
   - fresh 列表成功但没有 id / 列表失败 / 超时 / 只有 stale 缓存 → 直接
     对该 workspace probe history（列表缺失不是权威不存在：历史会话可能
     还没进列表；深链只支持当前激活 workspace，不跨服务器遍历）
   - attempt 状态机（probing + attemptEpoch）防止 init、token restart、
     poll completion 重复发起；openSession/resumeSession 自身声明新 epoch，
     与跨服务器打开竞态（过期深链不打开）。 */
function maybeHandleDeepLink() {
  if (state.deepLink.handled || !state.deepLink.pending) return;
  if (!state.token) return;                    // token 为空：等用户填写后再处理
  const target = state.deepLink.pending;
  const ws = state.workspace;
  if (!ws) return;
  const listFresh = state.workspaceErrors[ws.id] === null;
  const listPending = state.workspaceListPending && state.workspaceListPending[ws.id];
  // A history 404 that raced the first list response is not proof that the
  // session is gone. Leave the URL pending until that first fresh result
  // classifies it through the normal active/resume paths.
  if (state.deepLink.waitingForList) {
    if (listPending || !listFresh) return;     // failed/stale list: retry later
    state.deepLink.waitingForList = false;
    const listed = (state.lastList || []).find((s) => s.id === target);
    if (listed) {
      state.deepLink.handled = true;
      state.deepLink.pending = null;
      if (listed.active === false) {
        const claimed = ++sessionOpenEpoch;
        state.deepLink.probing = true;
        state.deepLink.attemptEpoch = claimed;
        resumeSession(ws.id, target, claimed, DEEP_LINK_HISTORY_TIMEOUT_MS);
      } else {
        // The probe already initialized this session and its history returned
        // 404.  Fresh active evidence is authoritative: enter the existing
        // live SSE/snapshot path without issuing history a second time.
        openWith(target, false, undefined, ws.id, sessionOpenEpoch);
      }
    } else {
      state.deepLink.handled = true;
      state.deepLink.pending = null;
      setBanner("⚠ 会话不存在或已被删除。");
    }
    return;
  }
  const hit = (state.lastList || []).find((s) => s.id === target);
  // 只有成功轮询过的列表（workspaceErrors === null）才算 fresh 命中；
  // stale/失败/过期缓存里的命中不可信 → 落到 probe 路径（列表缺失不是
  // 权威不存在）。
  if (hit && listFresh) {
    state.deepLink.handled = true;
    state.deepLink.pending = null;
    if (hit.active === false) {
      // fresh inactive：resume 恢复后再拉 history——恢复也是深链 attempt 的
      // 一部分：声明代次 + 标记，让恢复后的 history 带深链有界超时（防
      // resume 后拉 history 永久 pending 卡死），SSE 404 恢复语义同
      // probe 路径（标记在恢复成功/放弃时由 openWith/sse.js 清除）。
      const claimed = ++sessionOpenEpoch;
      state.deepLink.probing = true;
      state.deepLink.attemptEpoch = claimed;
      resumeSession(ws.id, target, claimed, DEEP_LINK_HISTORY_TIMEOUT_MS);
    } else {
      openSession(target, undefined, undefined, DEEP_LINK_HISTORY_TIMEOUT_MS);
    }
    return;
  }
  if (state.deepLink.probing) return;          // 在途 attempt：不重复发起
  attemptDeepLinkProbe();
}

/* 深链直接请求主路径：不等列表，立即对激活 workspace 打开会话。
   - history 加有界超时（fetchWithTimeout），只作用于深链路径
   - "auth"/"gone" 停流（openWith 既有语义）；"fail"（网络/超时）连 SSE
     走 snapshot 兜底
   - 带 attempt 标记（probing + attemptEpoch）进入 SSE 阶段：/events 404
     且 history 已成功、分类 historical/unknown → resumeSession 恢复
     （sse.js connectSSE 404 分支处理）；history 与 SSE 都失败 → 持久
     提示 + 自动重连重试
   openSession 会消费 pending/handled——attempt 标记独立存活到 SSE 阶段，
   由 sse.js 在 404 分类/连接成功时清除。 */
function attemptDeepLinkProbe() {
  const target = state.deepLink.pending;
  const ws = state.workspace;
  const claimed = ++sessionOpenEpoch;          // 入口声明一次代次（openSession 共享）
  state.deepLink.probing = true;               // attempt 标记：防重复发起 + SSE 404 恢复判定
  state.deepLink.attemptEpoch = claimed;
  openSession(target, undefined, claimed, DEEP_LINK_HISTORY_TIMEOUT_MS);
}

/* workspace 的会话列表解析：
   - 激活 workspace → state.lastList（既有单服务器路径的唯一数据源，
     pollWorkspaceSessions 每次轮询同步它）
   - 背景 workspace → state.workspaceLists[ws.id]（各自轮询维护的缓存）
   单服务器模式（旧行为）下 state.workspaceLists 为空，激活列表 = lastList，
   所有既有测试/代码路径不变。 */
function workspaceListFor(ws) {
  if (ws === state.workspace) return state.lastList || [];
  const l = state.workspaceLists[ws.id];
  return Array.isArray(l) ? l : [];
}

/* ws-chip 按 workspace 分色：以 state.workspaces 数组下标对固定色板取模
   （色板 6 色，超 6 个 workspace 循环复用）。同一 workspace 的所有 chip
   （组头/置顶行）同色，跨 workspace 一眼可辨。色类样式见
   style.css 的 .ws-chip-0..5（Solarized 色 tint）。 */
const WS_CHIP_PALETTE = 6;
function wsChipClass(ws) {
  const i = state.workspaces.indexOf(ws);
  return i < 0 ? "" : "ws-chip-" + (i % WS_CHIP_PALETTE);
}

/* 恢复（resume）一个历史会话：POST /api/sessions {id} 建回活跃会话后打开。
   wsId 是发起恢复的服务器（调用方在发起时捕获，不能是 POST await 期间的
   实时激活服务器）；POST 成功后必须重新校验 epoch 与 wsId 才打开——否则
   POST 期间用户切到其它服务器/打开别的会话，过期恢复会在错误服务器上
   打开（旧 bug：resumeSession 无条件 openSession）。 */
async function resumeSession(wsId, id, epoch, timeoutMs) {
  const ws = state.workspaces.find((w) => w.id === wsId) || state.workspace;
  if (!workspaceToken(ws)) { setBanner("⚠ 请先输入 Token。", true); return; }
  // 恢复也是「打开」：入口（点击/深链）声明一次代次；嵌套调用（resumeSessionIn
  // → resumeSession → openSession）共享调用方传入的同一代次，绝不二次递增。
  const claimed = (epoch === undefined) ? ++sessionOpenEpoch : epoch;
  try {
    const res = await apiFor(ws, "/api/sessions", { method: "POST", body: JSON.stringify({ id }) });
    if (res.status === 401 || res.status === 403) { setBanner("⚠ 认证失败：请检查 Token。"); return; }
    if (res.status !== 201) throw new Error("HTTP " + res.status);
    const s = await res.json();
    if (claimed !== sessionOpenEpoch) return;    // 期间有更新的打开/切换：过期恢复丢弃
    if (state.workspace.id !== wsId) return;     // 发起恢复的服务器已不是激活的：不在这里打开
    // timeoutMs（深链恢复路径传入）透传给恢复后打开的 history：深链的
    // 有界超时覆盖整个恢复生命周期；普通恢复不传 → 无超时，语义不变。
    openSession(s.id, undefined, claimed, timeoutMs);
  } catch (e) {
    setBanner("⚠ 恢复会话失败：" + e.message);
  }
}

/* 跨 workspace 打开会话：目标 wsId 非激活 → 先 await switchWorkspace(wsId)
   （切换完成后 next tick 才继续），再 openSession(id)。竞态防护：
   - 入口点击声明一次 action epoch，嵌套的 switchWorkspace/openSession 共享
     同一代次（不再各自递增）；任何直接切换/新的打开都会取代代次，使旧
     的在途打开失效（最新一次操作获胜）；
   - state.workspace.id 二次校验：切换期间目标又被顶掉（用户直接切了
     workspace）也丢弃。
   同 workspace 直接 openSession（同步，无切换开销）。 */
async function openSessionIn(wsId, id, onReady, epoch) {
  // 入口点击：整个「（可能切 workspace）+ 打开」是一次动作，声明一次代次，
  // 嵌套的 switchWorkspace/openSession 共享它——不再各自递增。
  const claimed = (epoch === undefined) ? ++sessionOpenEpoch : epoch;
  if (wsId !== state.workspace.id) {
    await switchWorkspace(wsId, claimed);
  }
  if (state.workspace.id !== wsId) return;      // 目标已被顶掉：丢弃
  openSession(id, onReady, claimed);
}

/* 跨 workspace 恢复历史会话：先切到目标服务器，再 POST /api/sessions {id}
   （请求打到目标服务器）建回活跃会话后打开。wsId 透传给 resumeSession 做
   POST 完成后的二次校验（期间切走则不在错误服务器打开）。 */
async function resumeSessionIn(wsId, id, epoch) {
  // 入口点击：整个「（可能切 workspace）+ 恢复」是一次动作，声明一次代次，
  // 嵌套的 switchWorkspace/resumeSession/openSession 共享它。
  const claimed = (epoch === undefined) ? ++sessionOpenEpoch : epoch;
  if (wsId !== state.workspace.id) {
    await switchWorkspace(wsId, claimed);
  }
  if (state.workspace.id !== wsId) return;      // 目标已被顶掉：丢弃
  await resumeSession(wsId, id, claimed);
}

/* 在指定 workspace 新建会话（侧边栏组头「+」按钮；区别于 createSession 的
   激活 workspace + initial_prompt 路径）：无 initial_prompt，请求打到目标
   workspace（apiFor(ws) 而非 api()）；成功后把新会话 meta 塞进该 workspace
   的列表缓存（与激活列表缓存处理一致；背景 workspace 的
   缓存 = workspaceLists[ws.id]，switchWorkspace 会把它接为 lastList，composer
   meta 立即可用），再走跨 workspace 打开模式（openSessionIn：非激活先切）。 */
async function createSessionIn(ws) {
  if (!workspaceToken(ws)) { setBanner("⚠ 请先输入 Token。", true); return; }
  // POST 前只捕获当前代次、绝不递增（review：旧实现 ++sessionOpenEpoch 声明
  // action 代次，会让当前正在进行的 history/SSE 的 epoch 校验失败 → 创建挂起/
  // 失败时当前流被误杀）。成功后才由打开动作 openSessionIn 声明新代次（它入口
  // 自行 ++/claim，与 resumeSessionIn/openSessionIn「成功才声明」语义一致）；
  // 迟到响应仍由 captured !== sessionOpenEpoch 丢弃，绝不把用户强切回发起创建
  // 时的 workspace（review：迟到响应覆盖用户导航）。
  const captured = sessionOpenEpoch;
  try {
    const res = await apiFor(ws, "/api/sessions", { method: "POST", body: JSON.stringify({}) });
    // 响应到达先校验发起上下文（review：迟到失败污染新视图——POST 挂起期间
    // 用户已导航（打开/切换）或 workspace 被删，迟到的 401/500/格式
    // 错误必须整体丢弃，不刷 banner、不改新视图的任何状态）。
    if (captured !== sessionOpenEpoch) return;    // 期间有更新导航：过期创建不打开
    if (!state.workspaces.includes(ws)) return;  // 目标 workspace 已被删除
    if (res.status === 401 || res.status === 403) { setBanner("⚠ 认证失败：请检查 Token。"); return; }
    if (res.status !== 201) throw new Error("HTTP " + res.status);
    const s = await res.json();
    if (captured !== sessionOpenEpoch) return;    // 解析期间又有更新导航：过期创建不打开
    if (!state.workspaces.includes(ws)) return;  // 目标 workspace 已被删除
    const wl = workspaceListFor(ws);
    if (Array.isArray(wl)) {
      const i = wl.findIndex((x) => x.id === s.id);
      if (i >= 0) wl.splice(i, 1);
      wl.push(s);
    }
    await openSessionIn(ws.id, s.id);   // 成功路径：入口声明新 epoch（++/claim）
  } catch (e) {
    // catch 刷 banner 前同样守卫发起上下文：导航发生在请求/解析期间的迟到
    // 失败不覆盖新视图的提示（review：迟到失败污染新视图）。
    if (captured !== sessionOpenEpoch) return;
    if (!state.workspaces.includes(ws)) return;
    setBanner("⚠ 创建会话失败：" + e.message);
  }
}

/* =====================================================================
 * 对话视图流程
 * ===================================================================*/
/* 深链 attempt 标记匹配当前打开代次 → 返回深链 history 有界超时；否则
   undefined（普通打开/重连不得获得超时，网络语义不变）。标记在深链
   attempt 全生命周期存活（probe / fresh-hit resume / SSE 404 恢复 /
   scheduleReconnect 重试），直到成功（SSE 200）或放弃（auth/gone/
   switchWorkspace/404 恢复完成）。 */
function deepLinkTimeoutFor(epoch) {
  return (state.deepLink.probing && state.deepLink.attemptEpoch === epoch)
    ? DEEP_LINK_HISTORY_TIMEOUT_MS : undefined;
}

async function loadHistory(id, wsId, epoch, timeoutMs) {
  const ws = state.workspaces.find((w) => w.id === wsId) || state.workspace;
  try {
    // 只取尾部 HISTORY_PAGE 条：长会话不一次全量渲染（Firefox 等浏览器
    // 对超大 DOM 滚动卡死）；滚动触顶时 loadOlder 增量加载更早。
    // 深链超时：显式 timeoutMs 优先（probe / resumeSession 恢复路径传入），
    // 否则按深链 attempt 标记兜底（scheduleReconnect 重试路径：标记与
    // 代次仍匹配 → 重试的 history 同样有界，不会永久 pending 卡死）；
    // 普通打开/重连无标记 → 无超时，网络语义不变。
    const effTimeout = (timeoutMs !== undefined) ? timeoutMs : deepLinkTimeoutFor(epoch);
    const url = "/api/sessions/" + encodeURIComponent(id) + "/history?limit=" + HISTORY_PAGE;
    const res = effTimeout ? await fetchWithTimeout(ws, url) : await apiFor(ws, url);
    // 竞态防护：响应回来时打开/切换 workspace 已发生 → 丢弃，不碰 DOM/state
    // （陈旧响应绝不渲染到新激活的服务器/会话，也不起 SSE）。
    if (epoch !== sessionOpenEpoch || state.workspace.id !== wsId || state.sessionId !== id) return "stale";
    if (res.status === 401 || res.status === 403) { setBanner("⚠ 认证失败：请检查 Token。"); return "auth"; }
    if (res.status === 404) {
      // During the initial deep-link race, history can answer before the
      // current workspace's first session list. A 404 is not authoritative
      // until that list has classified the session.
      if (state.deepLink.waitingForList && state.deepLink.pending === id) {
        return "pending";
      }
      if (state.deepLink.probing && state.deepLink.attemptEpoch === epoch
          && state.workspaceListPending && state.workspaceListPending[wsId]) {
        state.deepLink.probing = false;
        state.deepLink.attemptEpoch = -1;
        state.deepLink.pending = id;
        state.deepLink.handled = false;
        state.deepLink.waitingForList = true;
        return "pending";
      }
      setBanner("⚠ 会话不存在或已被删除。"); return "gone";
    }
    if (!res.ok) throw new Error("HTTP " + res.status);
    const data = await res.json();
    if (epoch !== sessionOpenEpoch || state.workspace.id !== wsId || state.sessionId !== id) return "stale";
    const entries = Array.isArray(data) ? data : (data.entries || []);
    state.webOlderPages = [];
    state.webHeadLocations = data.locations || [];
    // head 的 entries 与 locations 必须成对记录：之后的重连用这一对做保留页
    // 去重/裁剪，只用旧 entries 配新 locations 会错删或重复。
    state.webHeadEntries = entries;
    state.webGapCursor = null;
    state.webGapAnchor = null;
    state.nextBeforeSeq = (data.next_before_seq !== undefined ? data.next_before_seq : null);
    state.nextOlderSession = (data.next_older_session !== undefined ? data.next_older_session : null);
    state.olderDone = (state.nextBeforeSeq === null);
    if (state.initSource !== "snapshot") {
      if (state.initSource === "restored") {
        // 缓存的视图可能过期（切走期间会话有新消息）：用最新尾部替换，
        // 而不是追加（追加会与缓存内容重复）。缓存里的进行中增量块
        // （thinking/assistant/tool 卡片——未落盘只活在内存/SSE 增量里，
        // history 里没有它们）也一律不重挂：fresh 尾部已渲染已落盘的版本，
        // live 续写靠重新连接的 SSE。重挂只会把切走瞬间还在执行的旧卡片
        // 无条件 append 到消息区最底部——很久以前的 bash 命令突然出现在
        // 最新位置，甚至与尾部历史重复；且该卡永不折叠（pruneMessages
        // 跳过 in-flight）而永久残留。保留滚动位置（距底部偏移）。
        const offset = els.messages.scrollHeight - els.messages.scrollTop - els.messages.clientHeight;
        state.acc.toolStack = [];   // 防重：替换后 reattachInFlight 重新收集
        renderHistory(entries, data.locations || []);     // 清空 + 渲染最新尾部
        reattachInFlight(state.acc, state.acc && state.acc.assistantText);   // 按渲染后的 DOM 现状重绑进行中块（若
                                       // 尾部自身含未完成条目），增量续写不中断
        if (offset > 4) {
          els.messages.scrollTop = els.messages.scrollHeight - offset - els.messages.clientHeight;
          userScrolled = true;
          els.jumpBottomBtn.hidden = false;
        }
      } else {
        renderHistory(entries, data.locations || []);
      }
      state.initSource = "history";
    }
    return "ok";
  } catch (e) {
    if (epoch !== sessionOpenEpoch || state.workspace.id !== wsId || state.sessionId !== id) return "stale";
    // 网络问题：交给 SSE snapshot 兜底；两者都失败则提示
    if (!state.acc || !els.messages.children.length) {
      setBanner("⚠ 加载历史失败：" + e.message + "（等待 SSE 快照…）", true);
    }
    return "fail";
  }
}

/* 续补入口：单批上限到时仍有待补区间，就在消息顶端放一个原生「加载更早历史」按钮
   （复用 .older-load 事件委托）。没有占位折叠块时它是唯一可见入口；补完或再次开补
   就移除，避免缓存/重连残留（整表渲染本身会重建消息区）。 */
function syncOlderContinueEntry(pending) {
  const entry = [...els.messages.children]
    .find((node) => node.classList && node.classList.contains("older-load-entry"));
  if (!pending) { if (entry) entry.remove(); return; }
  if (entry) return;
  const btn = el("button", "older-load older-load-entry", "加载更早历史");
  btn.type = "button";
  els.messages.insertBefore(btn, els.messages.firstChild);
}

/* 滚动到顶部时加载更早历史（分页：一次一个 compaction 段） */
async function loadOlder() {
  // A reconnect can advance the bounded head past already-loaded oldest
  // pages. Drain that disjoint physical interval before following the normal
  // oldest cursor; the cursors must not overwrite each other.
  const gap = state.webGapCursor !== null;
  const cursor = gap ? state.webGapCursor : state.nextBeforeSeq;
  // Only the oldest-cursor chain can point into a fork ancestor; a web gap
  // cursor is always this session's own physical interval.
  const olderSession = gap ? null : state.nextOlderSession;
  if (state.loadingOlder || (!gap && state.olderDone) || !state.sessionId || cursor === null) return;
  const wsId = state.workspace.id;   // 发起时的 workspace：响应回来校验用
  const epoch = sessionOpenEpoch;
  const sid = state.sessionId;
  state.loadingOlder = true;
  const prevHeight = els.messages.scrollHeight;   // 插入前高度
  // 换代令牌：bootstrap / loadHistory 都把 head entries 换成新数组。响应回来时若
  // 已经换代（重连重建过 DOM / 游标链被重开），整个响应作废——不插行、不动游标和
  // 页表；同 cursor 但重建过也一样作废。
  const genRef = state.webHeadEntries;
  const MAX_HOPS = 32;          // 单批上限（游标严格下降，正常链远小于这个数）
  let cappedOut = false;        // 单批上限到：finally 里给可见续补入口
  syncOlderContinueEntry(false);   // 开始补页：收起上一次留下的入口
  try {
    let cursorNow = cursor;
    let gapNow = gap;
    let olderSessionNow = olderSession;
    // 每批最多 MAX_HOPS 次请求：在循环首部计数，天然不会多要一次。
    for (let hops = 0; hops < MAX_HOPS; hops++) {
      const res = await api("/api/sessions/" + encodeURIComponent(sid)
        + "/history?before_seq=" + cursorNow + "&limit=" + HISTORY_PAGE
        + (olderSessionNow ? "&before_session=" + encodeURIComponent(olderSessionNow) : ""));
      if (epoch !== sessionOpenEpoch || state.workspace.id !== wsId || state.sessionId !== sid) return;
      if (res.status === 401 || res.status === 403) { setBanner("⚠ 认证失败：请检查 Token。"); return; }
      if (!res.ok) return;                          // 静默失败，下次滚动重试
      const data = await res.json();
      if (epoch !== sessionOpenEpoch || state.workspace.id !== wsId || state.sessionId !== sid) return;
      if (state.webHeadEntries !== genRef) return;   // 期间重建过：整个响应作废
      const entries = Array.isArray(data) ? data : (data.entries || []);
      const locations = data.locations || [];
      // 已知键只认作品自己的账（head + 已读页位置表），不靠 DOM 重扫：配对条目
      // （例如工具结果）没有独立节点，DOM 里找不到不等于没读过。
      const knownKeys = new Set();
      for (const loc of (state.webHeadLocations || [])) if (loc) knownKeys.add(JSON.stringify(loc));
      for (const page of (state.webOlderPages || [])) {
        for (const loc of (page.locations || [])) if (loc) knownKeys.add(JSON.stringify(loc));
      }
      const knownAt = (i) => !!locations[i] && knownKeys.has(JSON.stringify(locations[i]));
      // 已知行可能落在页首、页尾甚至中间：按「新行连续段」切开，逐段定位插入。
      const runs = [];
      for (let i = 0; i < entries.length; i++) {
        if (knownAt(i)) continue;
        const last = runs[runs.length - 1];
        if (last && last.end === i - 1) last.end = i;
        else runs.push({ start: i, end: i });
      }
      const next = (data.next_before_seq !== undefined ? data.next_before_seq : null);
      // 服务端显式回本会话 id 等价于 null（本会话自己那条链）；别的 owner 是祖先链。
      const ownerRaw = (data.next_older_session !== undefined ? data.next_older_session : null);
      const owner = ownerRaw && ownerRaw !== sid ? ownerRaw : null;
      if (!gapNow) {
        state.nextBeforeSeq = next;
        state.nextOlderSession = next === null ? null : owner;
        if (state.nextBeforeSeq === null) state.olderDone = true;
      }
      if (runs.length) {
        const anchor = captureReadingAnchor();
        const headKeys = new Set((state.webHeadLocations || []).filter(Boolean).map(JSON.stringify));
        for (const run of runs) {
          const runEntries = entries.slice(run.start, run.end + 1);
          const runLocations = locations.slice(run.start, run.end + 1);
          if (!gapNow) {
            // 常规补页：更早的页落在占位折叠块之前（占位里的行比新页更晚），页表
            // 与 DOM 同序，所以记在最前。
            renderEntries(runEntries, true, runLocations);
            state.webOlderPages.unshift({ entries: runEntries, locations: runLocations });
            continue;
          }
          // 参照行：段后最近的、真能定位的已知行 → 否则段前最近的（插在它之后）→
          // 否则 gap 锚点行 / 新 head 首行。配对条目没有独立节点时按本页向外找到
          // 最近的可用参照，DOM 只用来定位。
          const rows = messageRows();
          const rowOf = (i) => {
            const loc = locations[i];
            if (!loc) return null;
            const key = JSON.stringify(loc);
            return rows.find((node) => node.dataset.entryLocation === key) || null;
          };
          let before = null, sentinel = null, refLoc = null, afterKnown = false;
          for (let i = run.end + 1; i < entries.length && !before; i++) {
            const row = rowOf(i);
            if (row) { before = row; refLoc = locations[i]; }
          }
          if (!before) {
            for (let i = run.start - 1; i >= 0 && !sentinel; i--) {
              const row = rowOf(i);
              if (!row) continue;
              refLoc = locations[i];
              // 已知行之后：用稳定哨兵占住「紧随其后」的位置（不能直接追加到容器
              // 末尾——那可能落在整份历史的最后）。
              const key = JSON.stringify(locations[i]);
              const same = rows.filter((node) => node.dataset.entryLocation === key);
              const lastRow = same.length ? same[same.length - 1] : row;
              sentinel = document.createComment("older-after");
              lastRow.parentNode.insertBefore(sentinel, lastRow.nextSibling);
              afterKnown = true;
            }
          }
          if (!before && !sentinel) {
            // 参照 = gap 锚点（上一页首行）→ 否则新 head 首行。锚点行也要记进
            // refLoc，页表才知道该插在哪一页前面（否则只能追加到末尾=顺序反了）。
            const gapKey = state.webGapAnchor ? JSON.stringify(state.webGapAnchor) : null;
            const gapRow = gapKey ? rows.find((node) => node.dataset.entryLocation === gapKey) : null;
            if (gapRow) { before = gapRow; refLoc = state.webGapAnchor; }
            else before = rows.find((node) => headKeys.has(node.dataset.entryLocation)) || null;
          }
          renderEntries(runEntries, true, runLocations, sentinel || before);
          if (sentinel) sentinel.remove();
          // 已知页表与 DOM 同序：新段落在参照行所属页之前（或之后）。
          const refKey = refLoc ? JSON.stringify(refLoc) : null;
          const refIdx = refKey ? state.webOlderPages.findIndex((old) => (old.locations || [])
            .some((l) => l && JSON.stringify(l) === refKey)) : -1;
          state.webOlderPages.splice(refIdx < 0 ? state.webOlderPages.length
            : (afterKnown ? refIdx + 1 : refIdx), 0,
            { entries: runEntries, locations: runLocations });
        }
        // 占位折叠块留在原位：搬回最顶部会让折叠段越过更早的页（物理倒序）。锚点
        // 按绝对位置还原，幂等：浏览器 scroll anchoring 补偿过也只落到同一处。
        if (!restoreReadingAnchor(anchor)) {
          els.messages.scrollTop += els.messages.scrollHeight - prevHeight;   // 无布局兜底
        }
      }
      if (gapNow) {
        // 整页已知（重复页）只说明这段区间已经在别处加载过，不代表它下面没有未请求
        // 的区间：沿服务端游标继续下降（800→600→400→200）。收尾只认四种情况：
        // next 为 null、游标没下降（没进展，防回环）、gap 页给出别的 owner（祖先边界）、
        // 或撞上本会话自己那条常规最老游标（crossOldest）。绝不拿祖先的数字当 child
        // 游标，也不跨 owner 比大小。
        const descends = (typeof next === "number" && typeof cursorNow === "number")
          ? next < cursorNow : next !== cursorNow;
        // 缓存/loadHistory 可能把本会话 id 存成 owner：那等价于 null（自己那条链）。
        const regularOwner = state.nextOlderSession === sid ? null : state.nextOlderSession;
        const crossOldest = !owner && regularOwner === null
          && typeof next === "number" && typeof state.nextBeforeSeq === "number"
          && next <= state.nextBeforeSeq;
        // gap 页给出别的 owner = 本会话 child 侧就到这里（正常耗尽），不再沿 gap 链要；
        // 绝不把那个祖先数字当 child 游标用。
        state.webGapCursor = (next !== null && descends && !owner && !crossOldest) ? next : null;
        // 下一段更早的区间紧贴这一页的最早一行（整页已知时它就是下一段的边界）。
        state.webGapAnchor = locations.find(Boolean) || state.webGapAnchor;
      }
      // 「加载更早历史」入口跟着游标刷新：本页把游标走到头、gap 也补完时才隐藏。
      {
        const holder = els.messages.querySelector(".older-collapse");
        if (holder) refreshOlderHolder(holder);
      }
      // 读者还在顶部时继续补：往阅读位置下方插入的页不会让浏览器产生新的 scroll
      // 事件（scrollTop 仍是 0），靠重复滚轮会停住。插入若已把视图滚出顶部，就停下
      // 交还真实输入驱动。
      if (els.messages.scrollTop >= 30) return;
      if (state.webGapCursor !== null) {
        gapNow = true;
        olderSessionNow = null;             // gap 请求永远是本会话自己的物理区间
        cursorNow = state.webGapCursor;
        continue;
      }
      // gap 补完（含「gap 页给出外来 owner = child 正常耗尽」）：用常规链自己的
      // 游标与它自己的 owner 再取一页，然后结束这一批；常规页自己开批时也是一页即止。
      if (!gapNow || state.olderDone || state.nextBeforeSeq === null) return;
      gapNow = false;
      olderSessionNow = state.nextOlderSession;
      cursorNow = state.nextBeforeSeq;
    }
    cappedOut = true;     // 32 次都没走完：本批到上限，需要给可见续补入口
  } catch (e) {
    // 静默失败，下次滚动重试
  } finally {
    // 无条件复位 loadingOlder：陈旧响应（epoch 不匹配，如 restartTransport
    // 递增代次后）也必须复位，否则「加载更早历史」永久失效（loadingOlder
    // 卡 true，后续滚动直接 return）。新会话接管时 openSession/clearCurrent
    // Session 本就会复位，无条件复位不会影响新会话的 loadOlder。
    state.loadingOlder = false;
    // 过期批次（期间切了会话 / 换代）不能碰新会话的入口，否则会把它的可见续补入口
    // 清掉。只有本批上下文仍然有效时才维护。
    if (epoch === sessionOpenEpoch && state.workspace.id === wsId && state.sessionId === sid) {
      // 单批上限到、却还有待补（gap 区间或常规最老游标）时，在消息顶端留一个可见的
      // 原生入口：顶部没有 scroll 事件可触发，没有占位折叠块时它是唯一的继续方式。
      syncOlderContinueEntry(cappedOut && (state.webGapCursor !== null
        || (!state.olderDone && state.nextBeforeSeq !== null)));
    }
  }
}

/* history 加载（可选）+ 连接 SSE；auth/gone 时不再重试连接。
   onReady：视图就绪后的回调（历史渲染完 / 缓存恢复完，消息区可操作时
   触发一次）。
   wsId/epoch：打开时捕获的发起上下文——响应回来时任何一项不匹配
   （新的打开/切换 workspace）→ 丢弃过期回调，不起 SSE。 */
/* 打开会话时拉一次持久化累计用量（usage_entries 表：重启不清零，含子会话
   合计），填进 state.sessionUsage 供 applyUsage 与 live Usage 事件合并。
   火忘 + 完整守卫：任何失败/竞态（切会话/切 workspace）都静默——用量行
   回退 live 进程计数（applyUsage 的 null 分支），绝不因该请求失败影响打开。 */
function fetchSessionUsage(id, wsId, epoch) {
  const ws = state.workspaces.find((w) => w.id === wsId) || state.workspace;
  apiFor(ws, "/api/sessions/" + encodeURIComponent(id) + "/usage")
    .then((res) => (res.ok ? res.json() : null))
    .then((data) => {
      if (epoch !== sessionOpenEpoch) return;      // 更新的打开/切换已发生：丢弃过期响应
      if (state.workspace.id !== wsId) return;
      if (state.sessionId !== id) return;
      if (!data || typeof data !== "object") return;
      state.sessionUsage = {
        input_tokens: data.input_tokens || 0,
        output_tokens: data.output_tokens || 0,
      };
      refreshUsageLine();
    })
    .catch(() => {});   // 静默：旧后端无此端点 / 网络失败 → 回退 live 显示
}

function openWith(id, withHistory, onReady, wsId, epoch, timeoutMs, fetchGoalOnOpen) {
  // 排队条是会话级 UI：任何打开/重连路径（openSession 两分支、
  // restartTransport、scheduleReconnect）都经 openWith，一律从空队列开始，
  // 防止 A 的排队项显示在 B（state.queue 是全局单数组，切会话不重置就串）。
  // 先清后恢复（方案 A + B）：openSession 切走时把当前 queue 快照进
  // state.queues（wsId:sid 键），这里清空后再从快照恢复——切走再切回
  // 能看到之前的排队项。快照可能过期（切走后该会话 SSE 停、PromptConsumed
  // 收不到，残留已消费项），但后端队列本身是准的，显示层稍不准可接受；
  // restartTransport/scheduleReconnect 无快照可恢复，队列显示从下一个
  // PromptQueued 事件重建。
  state.queue.length = 0;
  state.queueExpanded = false;
  const qkey = wsId + ":" + id;
  const snap = state.queues[qkey];
  if (snap && snap.length) {
    state.queue.push(...snap);
  }
  renderQueueBar();
  // Live sessions receive one atomic runner-owned bootstrap over the SSE
  // transport. Historical sessions retain the existing store history + 404
  // events path; connectSSE classifies their 404 without losing transcript.
  const known = sessionKnownState(id, wsId);
  const step = withHistory
    ? (known === "historical" ? loadHistory(id, wsId, epoch, timeoutMs) : Promise.resolve("web"))
    : Promise.resolve("ok");
  step.then((r) => {
    if (epoch !== sessionOpenEpoch) return;       // 更新的打开/切换 workspace 已发生
    if (state.workspace.id !== wsId) return;      // 已被切到其它服务器
    if (state.sessionId !== id) return;           // 已切换会话：丢弃过期回调
    fetchSessionUsage(id, wsId, epoch);           // 拉持久化累计用量（重启后仍有数）
    if (r === "auth" || r === "gone") {
      state.deepLink.probing = false;
      state.deepLink.attemptEpoch = -1;
      return;
    }
    if (r === "pending") {
      // History 404 raced the first list; the list completion will choose
      // the active live path or the inactive resume path.
      state.deepLink.probing = false;
      state.deepLink.attemptEpoch = -1;
      return;
    }
    connectSSE(id, wsId, epoch, r === "web");
    // 会话首次打开：连接代次已递增后再发起初始化 GET /goal，使请求身份
    // 属于本次连接（不会被新连接换代误作废，也不会把旧请求标成新代次）。
    if (fetchGoalOnOpen) fetchGoal(id, wsId, epoch);
    if (onReady) onReady();
  });
}

/* 输入框左下角元信息：当前会话的 model · role（对齐 TUI 输入框左下角）。
   数据来自 state.lastList（/api/sessions 已含 model/role 字段）；幂等：
   内容没变就不动 DOM。两者都空 → hidden。 */
/* 顶部会话标识：有标题 → 标题（可点击重命名）+ id 小字；无标题 → 完整 id。
   数据来自 state.lastList；标题点击复用 enterRename（同侧边栏编辑）。 */
function updateCurrentSessionBusy() {
  if (!els.chatBusy) return;
  const list = state.lastList || [];
  const current = state.sessionId && list.find((s) => s.id === state.sessionId);
  if (!current) {
    els.chatBusy.hidden = true;
    els.chatBusy.innerHTML = "";
    els.chatBusy.setAttribute("aria-label", "当前会话状态");
    return;
  }
  // 仅使用激活 workspace 的当前会话、其直属子会话及该 workspace 中明确
  // 归属于当前会话的任务。其它 workspace / 父会话即使 busy 也不能渗入标题。
  const kids = list.filter((s) => s.parent_session_id === current.id);
  const runningKidCount = renderSessionBusyDot(els.chatBusy, current, kids, state.workspace.id);
  // 标题状态标记在主会话与子任务都空闲时保持安静；WaitingInput / Failed
  // 是服务器明确报告的状态，仍须显示其各自的状态点，不能把它们藏成 idle。
  const mainRunning = current.busy === true
    || (current.busy === undefined && isRunningStatus(current.status));
  const waiting = current.status === "WaitingInput";
  const errored = !!current.status && current.status.startsWith("Failed");
  els.chatBusy.hidden = !mainRunning && !waiting && !errored && runningKidCount === 0;
}

/* 标签页标题跟随当前会话名：无会话/会话未命名时回退 id；仪表盘打开时
   由仪表盘自管标题，轮询刷新不能覆盖它。 */
function syncDocumentTitle() {
  if (els.usageDashboard && !els.usageDashboard.hidden) return;
  if (!state.sessionId) {
    document.title = "e-agent · Web UI";
    return;
  }
  const s = (state.lastList || []).find((x) => x.id === state.sessionId);
  document.title = (s && s.title ? String(s.title) : state.sessionId) + " · e-agent";
}

/* =====================================================================
 * 会话 PR/issue/普通链接（顶部 chip + 内联编辑器）
 * ===================================================================*/

/* 圆点的「上一次观测」记忆：服务端的 60 秒缓存省掉的是 GitHub 调用，不是
   这一次往返，所以切换会话时先用上一次看到的状态把圆点画上，后台请求到达后
   照旧整体替换（晚到的真相校正先画上的记忆）。请求本身失败时保留先画上的值
   —— 它是上一次的真观测，不是猜。「从没见过的 URL」保持没有圆点，绝不凭空
   造一个。
   键 = workspace + URL：同一个 URL 由两个 workspace 各自的 server（各自的
   gh 凭据）观测时，答案可以合法地不同（看得见 / 只能 unknown），所以绝不能拿
   A 的观测去给 B 播种，也不能让 B 读失败时把 A 的状态留在屏幕上。种子只查
   当前 workspace 的条目。 */
const CHAT_REF_STATUS_MEMO_CAP = 256;

/* workspace id 与 URL 都不可能含换行，拼起来是单射的复合键。 */
function chatRefStatusMemoKey(wsId, url) {
  return String(wsId || "") + "\n" + url;
}

function memoChatRefStatus(wsId, url) {
  const memo = state.chatRefStatusByUrl;
  const key = chatRefStatusMemoKey(wsId, url);
  return memo && Object.prototype.hasOwnProperty.call(memo, key) ? memo[key] : undefined;
}

/* 记一条：先删再写使插入顺序 = 最近写入顺序，超过上限时从头丢最旧的（上限
   覆盖复合键整体，不按 workspace 分账）。没有定时器，只在写入时整理，所以
   记忆是有界且随使用自然过期的。 */
function rememberChatRefStatus(wsId, url, status) {
  const memo = state.chatRefStatusByUrl;
  if (!memo || typeof url !== "string" || !url) return;
  const key = chatRefStatusMemoKey(wsId, url);
  delete memo[key];
  memo[key] = status;
  const keys = Object.keys(memo);
  for (let i = 0; i < keys.length - CHAT_REF_STATUS_MEMO_CAP; i++) delete memo[keys[i]];
}

function rememberChatRefStatuses(wsId, statuses) {
  if (!statuses || typeof statuses !== "object") return;
  for (const url of Object.keys(statuses)) rememberChatRefStatus(wsId, url, statuses[url]);
}

/* 只用记忆填这些链接的初始状态，且只查 wsId 这个 workspace 的条目：没有记忆
   的 URL 不出现在结果里（= 没有圆点）。 */
function seedChatRefStatuses(refs, wsId) {
  const statuses = {};
  for (const ref of refs || []) {
    if (!ref || typeof ref.url !== "string") continue;
    const known = memoChatRefStatus(wsId, ref.url);
    if (known !== undefined) statuses[ref.url] = known;
  }
  return statuses;
}

/* 完整状态 → 侧栏那一行能承载的简略形状：两条轴、原因词、年龄。详情
   （detail/title/failing/unresolved/...）只属于胶囊的 statuses，绝不写进
   侧栏行——那是拿摘要冒充详情。手动刷新是新鲜观测，服务端没给年龄就是 0；
   cache_only 的年龄原样带过来。 */
function chatRefSidebarBrief(status) {
  if (!status || typeof status.state !== "string" || !status.state) return null;
  const stopped = status.watching === "stopped";
  const age = Number(status.state_age_secs);
  return {
    state: status.state,
    blocked: !stopped && !!status.blocked,
    blockers: !stopped && status.blocked ? chatRefStatusBlockers(status) : [],
    state_age_secs: Number.isFinite(age) ? Math.max(0, age) : 0,
  };
}

function applySidebarRefBrief(ref, brief) {
  if (!ref || !brief) return;
  ref.state = brief.state;
  // 与服务端 SessionRefRow 的省略规则一致：false/空数组不落字段。
  if (brief.blocked) ref.blocked = true;
  else delete ref.blocked;
  if (brief.blockers.length) ref.blockers = brief.blockers.slice();
  else delete ref.blockers;
  ref.state_age_secs = brief.state_age_secs;
}

/* 在一个列表缓存里按 URL 改写那些行（同一 workspace 的同 URL 可能被多个
   会话链接）。返回真正被改到的行，用来补观测时刻；不新增/删除链接。 */
function patchSidebarRefBrief(list, url, brief) {
  const patched = [];
  for (const row of Array.isArray(list) ? list : []) {
    if (!row || !Array.isArray(row.refs)) continue;
    let hit = false;
    for (const ref of row.refs) {
      if (!ref || ref.url !== url) continue;
      applySidebarRefBrief(ref, brief);
      hit = true;
    }
    if (hit) patched.push(row);
  }
  return patched;
}

/* 手动刷新成功：胶囊和侧栏同 workspace 同 URL 立刻共用这一份观测。只改
   列表缓存里的简略行（workspaceLists / lastList / workspaceDetailLists），
   再就地重画已存在的树节点；不重建树、不动展开/焦点/滚动。 */
function syncChatRefStatusesToSidebar(wsId, statuses) {
  const ws = (state.workspaces || []).find((w) => w.id === wsId);
  if (!ws) return;
  const detailKey = workspaceIdentityKey(ws, workspaceToken(ws));
  const patched = new Set();
  const noteRows = (rows, url, age) => {
    const observedAt = sidebarRefNow() - age;
    for (const row of rows) {
      patched.add(row);
      // 只记这一条 URL：同一行里没被刷新的链接继续按原观测时刻变老。
      if (row && row.id) sidebarRefObservedAt.set(sidebarRefObsKey(wsId, row.id, url), observedAt);
    }
  };
  for (const url of Object.keys(statuses || {})) {
    const brief = chatRefSidebarBrief(statuses[url]);
    if (!brief) continue;
    noteRequestLiveRefStatus(ws, url, brief);
    noteRows(patchSidebarRefBrief((state.workspaceLists || {})[wsId], url, brief), url, brief.state_age_secs);
    if (ws === state.workspace) {
      noteRows(patchSidebarRefBrief(state.lastList, url, brief), url, brief.state_age_secs);
    }
    noteRows(patchSidebarRefBrief(workspaceDetailLists.get(detailKey), url, brief), url, brief.state_age_secs);
  }
  if (!patched.size) return;
  refreshSidebarRefTitles();
}

/* 反向同步：侧栏列表（服务端 last-known 简略行）带回当前会话某条链接的
   状态变化（例如另一个窗口手动刷新过）。绝不能用简略行覆盖胶囊的完整详情；
   只在差异出现时合并成一次 cache_only 读取，由服务端缓存补全状态。同一份
   差异只问一次，失败也不每轮重试（等列表再次变化）；读取本身不带 GitHub
   查询，也没有每轮固定请求。停止监视的链接不参与（胶囊的 unknown 投影与
   侧栏保留的最后颜色本来就是两种语义，不追着这个差异循环）。 */
function maybeSyncSidebarRefStatusesFromList(ws, rows) {
  const st = state.sessionRefs;
  if (!st || st.supported !== true || !ws || ws !== state.workspace
      || st.id !== state.sessionId || st.wsId !== ws.id) return;
  if (st.refreshing || st.retrying || st.statusReads) return;
  const row = (Array.isArray(rows) ? rows : []).find((s) => s && s.id === st.id);
  const refs = row && Array.isArray(row.refs) ? row.refs : [];
  // 只同步胶囊自己链接的 URL：列表行可能带着本会话没有（或已删）的链接，
  // 为它们反复读缓存没有意义，也是循环的来源。
  const linked = new Set((st.refs || []).map((ref) => ref && ref.url).filter(Boolean));
  const diffs = [];
  for (const ref of refs) {
    if (!ref || typeof ref.url !== "string" || !ref.state || !linked.has(ref.url)) continue;
    const status = st.statuses && st.statuses[ref.url];
    // 停止监视时侧栏只保留 last-known 颜色，blocked/blockers 本来就被服务端
    // 清空；这里仍比较 state（别的新观测可能已经写进服务端缓存），但不拿
    // 停止态的旧 blocked/原因去制造永久差异。
    const stopped = !!(status && status.watching === "stopped");
    const rowBlockers = Array.isArray(ref.blockers) ? ref.blockers.join("\u0000") : "";
    const topBlockers = status && !stopped ? chatRefStatusBlockers(status).join("\u0000") : "";
    const rowBlocked = stopped ? false : !!ref.blocked;
    const topBlocked = stopped ? false : !!(status && status.blocked);
    if (!status || status.state !== ref.state || rowBlocked !== topBlocked || rowBlockers !== topBlockers) {
      // 键包含两侧（含原因词）：列表再次变化、原因变化或胶囊自己变了都会
      // 重新评估一次；同一份失败差异则保持不动，不每轮重问。
      diffs.push([ref.url, ref.state, rowBlocked ? 1 : 0, rowBlockers,
        status ? status.state : "", topBlocked ? 1 : 0, topBlockers].join("\u0000"));
    }
  }
  if (!diffs.length) {
    st.sidebarSyncKey = "";
    return;
  }
  const key = diffs.join("\n");
  if (st.sidebarSyncKey === key) return;
  st.sidebarSyncKey = key;
  fetchChatRefStatuses(st.id, { fromList: true });
}

/* 打开会话时拉取；supported=false（JSONL）时整个编辑区隐藏。 */
async function fetchChatRefs(id) {
  const wsId = state.workspace.id;
  const epoch = sessionOpenEpoch;
  state.sessionRefs = {
    id, wsId, supported: null, refs: [], statuses: {}, editorOpen: false, expanded: false,
    draft: "", error: "", busy: false, retrying: "", refreshing: false, checking: false,
  };
  renderChatRefs();
  try {
    const res = await api("/api/sessions/" + encodeURIComponent(id) + "/refs");
    const text = await res.text();
    if (!res.ok) throw new Error(text || ("HTTP " + res.status));
    const data = text ? JSON.parse(text) : {};
    if (state.sessionId !== id || state.workspace.id !== wsId || epoch !== sessionOpenEpoch) return;
    const refs = Array.isArray(data.refs) ? data.refs : [];
    state.sessionRefs = {
      id,
      // 这份状态属于**哪个 workspace 的哪个会话**：请求据它自己判断，不靠
      // 「现在打开的是谁」这种全局量去猜（切 workspace 后两者会不一致）。
      wsId,
      supported: data.supported !== false,
      refs,
      // 第一帧就有圆点：先用记忆里这些 URL 的上一次观测填上，不等 /refs/status。
      statuses: seedChatRefStatuses(refs, wsId),
      editorOpen: false, expanded: false, draft: "", error: "", busy: false,
      retrying: "", refreshing: false, checking: false,
    };
  } catch (_e) {
    if (state.sessionId !== id || state.workspace.id !== wsId || epoch !== sessionOpenEpoch) return;
    // 读取失败不冒充「无链接」：隐藏编辑区，会话其余功能不受影响。
    state.sessionRefs = {
      id, wsId, supported: null, refs: [], statuses: {}, editorOpen: false, expanded: false,
      draft: "", error: "", busy: false, retrying: "", refreshing: false, checking: false,
    };
  }
  renderChatRefs();
  fetchChatRefStatuses(id);
}

/* 打开、切换会话和链接变化只读一次缓存。只有手动刷新或单条重试才查询 GitHub。 */
function chatRefStatusQuery(opts) {
  if (!opts || !opts.refresh) return "?cache_only=1";
  return "?refresh=1" + (opts.url ? "&url=" + encodeURIComponent(opts.url) : "");
}

/* 请求发射顺序 ≠ 响应到达顺序：晚到的 cache_only 读取不能覆盖已落地的手动
   刷新（单条刷新只保护该 URL，整表刷新按完成序号整包挡住）。同类刷新由
   st.retrying / st.refreshing 互斥，这里只记跨类型时序。 */
function chatRefStatusRace(st) {
  if (!st.chatRefRace) {
    st.chatRefRace = {
      seq: 0,
      manualAllStart: 0,     // 最近落地的全量刷新的发射序号
      manualAllDone: 0,      // 最近落地的全量刷新的完成序号
      cacheAllStart: 0,      // 最近落地的整表缓存读取的发射序号
      manualUrls: new Map(), // url -> { start, done }：最近落地的单条刷新
    };
  }
  return st.chatRefRace;
}

async function fetchChatRefStatuses(id, opts) {
  const st = state.sessionRefs;
  if (!st || st.id !== id || st.supported !== true) return;
  const wsId = state.workspace.id;
  const cacheOnly = !opts || !opts.refresh;
  if (st.id !== state.sessionId || st.wsId !== wsId) return;
  const race = chatRefStatusRace(st);
  const started = ++race.seq;
  // 在途状态读取计数：反向同步（侧栏 → 胶囊）据此避免与打开会话/缓存读取
  // 并发时再发一次同样的 cache_only。
  st.statusReads = (st.statusReads || 0) + 1;
  try {
    const res = await api(
      "/api/sessions/" + encodeURIComponent(id) + "/refs/status" + chatRefStatusQuery(opts),
    );
    const text = await res.text();
    if (!res.ok) return;
    const data = text ? JSON.parse(text) : {};
    if (state.sessionRefs !== st || state.sessionId !== id || state.workspace.id !== wsId) return;
    if (data.supported === false) return;
    const next = data.statuses && typeof data.statuses === "object" ? data.statuses : {};
    if (opts && opts.url) {
      // A one-link retry updates the dot and the OPEN popover in place: no
      // full chip rebuild (focus stays inside the popover) and no notice.
      if (!Object.prototype.hasOwnProperty.call(next, opts.url)) return;
      if (!cacheOnly && started < race.manualAllStart) return;
      st.statuses[opts.url] = next[opts.url];
      rememberChatRefStatus(wsId, opts.url, next[opts.url]);
      applyChatRefStatus(st, opts.url);
      if (!cacheOnly) {
        race.manualUrls.set(opts.url, { start: started, done: ++race.seq });
        // 手动刷新成功 → 同 workspace 同 URL 的侧栏行立即共用这份观测。
        syncChatRefStatusesToSidebar(wsId, { [opts.url]: next[opts.url] });
      }
      return;
    }
    if (cacheOnly) {
      if (started < race.manualAllDone || started < race.cacheAllStart) return;
      const merged = Object.assign({}, next);
      for (const url of Object.keys(st.statuses || {})) {
        const prior = race.manualUrls.get(url);
        // 这次缓存读取在单条刷新完成前就已发射：它读到的可能是刷新前的旧缓存。
        if (prior && prior.done > started) merged[url] = st.statuses[url];
      }
      race.cacheAllStart = started;
      st.statuses = merged;
      rememberChatRefStatuses(wsId, merged);
      // 读到 stack 的层之后，把还没关联的层关联进 `refs`（一层一次，层集合变了
      // 才做差量；见 linkChatRefStackLayers）。列表反向触发的同步只读，绝不
      // 由它去 POST 新链接。
      if (!(opts && opts.fromList)) void linkChatRefStackLayers(st);
      // 缓存读取：同一次响应就地更新**全部**三处 —— 点颜色、hover 年龄、
      // 浮层详情（状态词 / checks / merge / 评论数）。不重建胶囊条：重建会
      // 关掉正开着的浮层、把正在打字的焦点踢出去，而这里只是同步一个答案。
      applyChatRefStatuses(st);
      return;
    }
    const merged = Object.assign({}, next);
    for (const url of Object.keys(st.statuses || {})) {
      const prior = race.manualUrls.get(url);
      // 比这次全量刷新更晚发射、已经落地的单条刷新，不能被它盖掉。
      if (prior && prior.start > started) merged[url] = st.statuses[url];
    }
    race.manualAllStart = started;
    race.manualAllDone = ++race.seq;
    st.statuses = merged;
    rememberChatRefStatuses(wsId, merged);
    // 整表手动刷新成功：侧栏缓存与胶囊在同一拍换成同一份观测（先记在
    // 在途列表请求上，旧响应晚到时不会把它盖回去）。
    syncChatRefStatusesToSidebar(wsId, merged);
    void linkChatRefStackLayers(st);
    renderChatRefs();
  } catch (_e) {
    // 状态是附加信息：读不到就没有小圆点，链接本身照常可用。
  } finally {
    st.statusReads = Math.max(0, (st.statusReads || 1) - 1);
  }
}

/* 没有状态的链接连点一起收掉。整批只折叠一次：每颗都量一遍会把长列表的
   强制排版放大成 O(n²)。 */
function applyChatRefStatuses(st) {
  for (const ref of st.refs || []) {
    if (ref && typeof ref.url === "string") applyChatRefStatus(st, ref.url, true);
  }
  fitChatRefChips();
}

/* Rebuild one chip's dot, hover title and popover content from the current
   status map. Used by the per-link retry and by cache reads so the
   open popover survives the update — and so the three surfaces always quote
   the ONE status the server just handed out (a dot repainted from a new answer
   over a popover still printing the old one would be two truths again). */
function applyChatRefStatus(st, url, deferFit) {
  const host = els.chatRefs;
  if (!host) return;
  // 同一个 URL 可能出现多颗 chip：两条 stack 共有一层时，这一层会在两条组里
  // 各画一次。缓存读取必须把**所有**同 URL chip（以及各自开着的浮层）都投影成
  // 同一份答案，不能只改第一颗。
  const chips = [...host.querySelectorAll(".chat-ref-chip")]
    .filter((candidate) => candidate.getAttribute("data-ref-url") === url);
  if (!chips.length) return;
  const ref = (st.refs || []).find((candidate) => candidate.url === url);
  if (!ref) return;
  const status = chatRefVisibleStatus(st.statuses && st.statuses[url]);
  let regroup = false;
  for (const chip of chips) {
    paintChatRefChip(chip, ref, status, st);
    // 一条 stack 链接画出来的是**一组** chip（`⧉ N` + `:` + 每层一颗 PR chip +
    // `→`）：结构真的变了（不是颜色的变化）就重画条带一次 —— 层是真链接，它们
    // 的归属决定了同一条链接画在哪儿。多个组同一拍变化也只重画一次。
    if (ref.kind === "stack" && syncChatRefStackGroup(chip.__stackGroup, ref, st, status)) {
      regroup = true;
    }
  }
  if (regroup) {
    renderChatRefs();
    return;
  }
  // 就地重投影会改变 chip 的宽度（点、未解决评论徽章出现或消失）：一行放得下
  // 几颗跟着重算。整批调用方传 deferFit，批末尾自己折叠一次。
  if (!deferFit) fitChatRefChips();
}

/* 一颗 chip 的内容完全由「一份状态」投影出来：点、未解决评论徽章、hover 文案、
   浮层里的行。**就地**改写现有节点 —— 缓存同步走的就是这里，重建 chip
   会关掉开着的浮层、把键盘用户踢回 body。 */
function paintChatRefChip(chip, ref, status, st) {
  let dot = chip.querySelector(".chat-ref-dot");
  if (status && status.state) {
    if (!dot) {
      dot = el("span", "chat-ref-dot");
      dot.setAttribute("aria-hidden", "true");
      chip.insertBefore(dot, chip.firstChild);
    }
    dot.className = chatRefDotClass(status.state, status, chatRefStatusStale(status));
  } else if (dot) {
    dot.remove();
  }
  syncChatRefBadge(chip, status);
  chip.title = chatRefChipTitle(status);
  const popover = chip.querySelector(".chat-ref-popover");
  if (popover) {
    syncChatRefPopoverContent(popover, ref, status, st);
    // 内容变了高度也会变：开着的 popover 重新按锚定位置量一次。
    if (activeChatRefPopover && activeChatRefPopover.root === popover) {
      positionChatRefFloat(chip, popover);
    }
  }
}

/* Per-link retry: one uncached status observation, in place. */
async function refreshChatRefStatus(ref) {
  const st = state.sessionRefs;
  if (!st || st.supported !== true || st.retrying) return;
  st.retrying = ref.url;
  applyChatRefStatus(st, ref.url);
  try {
    await fetchChatRefStatuses(st.id, { refresh: true, url: ref.url });
  } finally {
    if (state.sessionRefs === st) {
      st.retrying = "";
      applyChatRefStatus(st, ref.url);
    }
  }
}

/* Header refresh: all links, bypassing the cache, while the conversation
   keeps working (the button just shows a busy label). */
async function refreshAllChatRefStatuses() {
  const st = state.sessionRefs;
  if (!st || st.supported !== true || st.refreshing) return;
  st.refreshing = true;
  renderChatRefs();
  try {
    await fetchChatRefStatuses(st.id, { refresh: true });
  } finally {
    if (state.sessionRefs === st) {
      st.refreshing = false;
      renderChatRefs();
    }
  }
}

/* 👁 手动发起一次变更检查。服务端负责发送变更通知，前端不轮询结果。 */
async function wakeChatRefWatch() {
  const st = state.sessionRefs;
  if (!st || st.supported !== true || st.checking) return;
  const id = st.id;
  st.checking = true;
  renderChatRefs();
  try {
    const res = await api("/api/sessions/" + encodeURIComponent(id) + "/refs/watch", {
      method: "POST",
    });
    const text = await res.text();
    let data = {};
    try { data = text ? JSON.parse(text) : {}; } catch (_e) { data = {}; }
    if (!res.ok) throw new Error(data.error || text || ("HTTP " + res.status));
    if (data.state === "rate-limited") {
      const until = data.until ? new Date(data.until * 1000).toLocaleTimeString() : "";
      setBanner("检查已限流" + (until ? "，到 " + until + " 后请手动重试" : "，请稍后手动重试"), true);
    } else if (data.state === "nothing") {
      setBanner("这个会话没有可检查的 PR / issue");
    } else {
      setBanner("已请求检查一次 PR / issue 变更");
    }
  } catch (e) {
    // 409 这类「没有监视器可叫醒」走同一条瞬时提示，绝不弹 alert。
    setBanner("立即检查失败：" + ((e && e.message) || e), true);
  } finally {
    if (state.sessionRefs === st) {
      st.checking = false;
      renderChatRefs();
      // 只读一次当前缓存，不再发起另一次 GitHub 查询。
      fetchChatRefStatuses(id);
    }
  }
}

/* agent 侧 link_ref/unlink_ref 成功后只刷新 chips：编辑器的打开状态、草稿、
   错误与提交中的 busy 都属于用户，不能被一次后台刷新替换掉（否则一次失败的
   POST 会连原因都没地方显示）。读失败保持现状，同样不冒充「无链接」。 */
async function refreshChatRefs(id) {
  const st = state.sessionRefs;
  if (!st || st.id !== id || st.supported !== true) return fetchChatRefs(id);
  const wsId = state.workspace.id;
  try {
    const res = await api("/api/sessions/" + encodeURIComponent(id) + "/refs");
    const text = await res.text();
    if (!res.ok) return;
    const data = text ? JSON.parse(text) : {};
    if (state.sessionRefs !== st) return;
    if (state.sessionId !== id || state.workspace.id !== wsId) return;
    st.refs = Array.isArray(data.refs) ? data.refs : [];
    // 新出现的链接若在别的会话里已有答案，先用它画点（只补缺失的 URL，
    // 已经在显示的状态不被覆盖）；随后照旧问一次状态。
    st.statuses = Object.assign(seedChatRefStatuses(st.refs, wsId), st.statuses);
    renderChatRefs();
    fetchChatRefStatuses(id);
  } catch (_e) {
    // 后台刷新失败不打扰用户，也不破坏正在编辑的状态。
  }
}

function clearChatRefs() {
  state.sessionRefs = null;
  renderChatRefs();
}

/* One open popover at a time: opening another closes the previous one, and a
   full chip re-render closes it before the DOM is replaced. */
let activeChatRefPopover = null;

function closeChatRefPopover() {
  const active = activeChatRefPopover;
  if (!active) return;
  activeChatRefPopover = null;
  if (active.timer) clearTimeout(active.timer);
  active.root.hidden = true;
}

/* Anchor an open float (chip detail popover or the add-link editor) to its
   anchor in VIEWPORT coordinates. Both floats are `position:fixed` because the
   chips live in an `overflow: hidden` strip: an absolutely positioned float
   would be clipped by that strip (and by the header). Placement: preferred below
   the anchor, flipped above when there is no room below, and clamped inside the
   viewport on both axes. Called on open and again on every scroll/resize while
   the float stays open (the page can scroll under it). The harness has no layout
   engine, so a rect without numbers simply leaves the float unpositioned. */
function positionChatRefFloat(anchor, float) {
  if (!anchor || !float || typeof anchor.getBoundingClientRect !== "function") return;
  const rect = anchor.getBoundingClientRect();
  if (!rect || !Number.isFinite(rect.left) || !Number.isFinite(rect.bottom)) return;
  const vw = window.innerWidth || (document.documentElement && document.documentElement.clientWidth) || 0;
  const vh = window.innerHeight || (document.documentElement && document.documentElement.clientHeight) || 0;
  const gap = 6, margin = 8;
  // Measure at the viewport origin first: a float measured with its left already
  // clamped would wrap its text against a narrower box.
  float.style.left = "0px";
  float.style.top = "0px";
  const width = float.offsetWidth || 0;
  const height = float.offsetHeight || 0;
  let left = rect.left;
  if (vw && width && left + width > vw - margin) left = vw - margin - width;
  left = Math.max(margin, left);
  let top = rect.bottom + gap;
  const below = vh ? top + height : 0;
  if (vh && height && below > vh - margin && rect.top - gap - height > margin) {
    top = rect.top - gap - height;   // 下面放不下就翻到锚点上方
  }
  if (vh && height) top = Math.max(margin, Math.min(top, vh - margin - height));
  float.style.left = left + "px";
  float.style.top = top + "px";
}

/* The add-link editor is a float anchored to `+ 链接` (same box and the same
   positionChatRefFloat() as the chip popover): the header itself only ever holds
   the title row, the chips and the button group. */
let activeChatRefEditor = null;

/* Close the editor float and give focus back to `+ 链接`.
   `clearDraft` distinguishes 取消 (throw the draft away) from Esc / clicking
   outside (keep what the owner typed, so reopening resumes the edit). */
function closeChatRefEditor(clearDraft) {
  const active = activeChatRefEditor;
  activeChatRefEditor = null;
  if (active && active.root) active.root.hidden = true;
  const st = state.sessionRefs;
  if (!st) return;
  st.editorOpen = false;
  st.error = "";
  if (clearDraft) st.draft = "";
  renderChatRefs();
  const btn = els.chatRefs && els.chatRefs.querySelector(".chat-ref-add");
  if (btn && btn.focus) btn.focus();
}

function makeChatRefEditorFloat(st) {
  const float = el("span", "chat-ref-float chat-ref-float-editor");
  float.setAttribute("role", "dialog");
  float.setAttribute("aria-modal", "false");   // 非模态：头部仍可用
  float.setAttribute("aria-label", "添加链接");
  float.append(buildChatRefEditor(st));
  // Esc：关闭并把焦点还给按钮（keydown 从输入框冒泡到这里）。
  float.addEventListener("keydown", (ev) => {
    if (!ev || ev.key !== "Escape") return;
    if (ev.preventDefault) ev.preventDefault();
    if (ev.stopPropagation) ev.stopPropagation();
    closeChatRefEditor(false);
  });
  return float;
}

/* 一个单元的右边界 x：一颗 chip，或一整组 stack（组的盒子是 `display: contents`，
   没有自己的边界，取组里最后一颗 chip）。 */
function chatRefUnitEnd(unit) {
  const node = unit.classList.contains("chat-ref-stack-group")
    ? [...unit.querySelectorAll(".chat-ref-chip")].pop() : unit;
  const rect = node && node.getBoundingClientRect ? node.getBoundingClientRect() : null;
  return rect && rect.right > 0 ? rect.right : NaN;
}

/* 默认单行：装不下的单元（chip 或整组 stack）用 `hidden` 收起来，动作行的 `+N`
   报数，点开换行显示全部（按钮变「收起」）。折叠只看真实 DOM 边界：全都放得下
   就没有 `+N`；量不到布局时一颗都不收（CSS 的 `overflow: hidden` 兜底）。 */
function fitChatRefChips() {
  const host = els.chatRefs;
  const strip = host && host.querySelector(".chat-ref-scroll");
  const more = host && host.querySelector(".chat-ref-more");
  if (!strip || !more) return;
  const units = [...strip.children];
  const expanded = !!(state.sessionRefs && state.sessionRefs.expanded);
  strip.classList.toggle("expanded", expanded);
  for (const unit of units) unit.hidden = false;
  more.setAttribute("aria-expanded", expanded ? "true" : "false");
  // `more` 住在按钮行、不在 chips 行，它是显示还是隐藏都不参与宽度测量：所以只在
  // 终态真的用不上它时才隐藏，量宽这一段一个 `hidden` 都不写。隐藏一颗有焦点的
  // 按钮会把它 blur 掉，而展开后 ResizeObserver 会立刻再量一次 —— 无条件先隐藏
  // 再显示，键盘用户就在这里丢掉焦点。
  if (!units.length) {
    more.hidden = true;
    return;
  }
  if (expanded) {
    more.hidden = false;
    more.textContent = "收起";
    more.title = "收起链接列表";
    more.setAttribute("aria-label", "收起链接列表");
    return;
  }
  // 一次排版读：行的右边界 + 每个单元的末端（写在前、读在后，中间不再写）。
  // 单元的位置已经把间距、stack 的分隔符、亚像素宽度都算进去了。
  const row = strip.getBoundingClientRect();
  const ends = units.map(chatRefUnitEnd);
  if (!(row.width > 0) || ends.some((end) => !(end > 0))) return;
  const fits = (end) => end <= row.right + 0.5;   // 半像素容差：整颗可见就别收
  if (fits(ends[ends.length - 1])) {              // 全都放得下：没有 `+N`
    more.hidden = true;                           // 量完了才收：真用不上它才隐藏
    return;
  }
  const cut = ends.findIndex((end) => !fits(end));
  let hidden = 0;
  for (const unit of units.slice(cut)) {
    unit.hidden = true;
    hidden += unit.classList.contains("chat-ref-stack-group")
      ? unit.querySelectorAll(".chat-ref-chip").length : 1;
  }
  // 正开着浮层的那颗 chip 被收起来了：浮层跟着收，它已经没有尺寸可锚。
  // 普通 chip 自己带 `hidden`，stack 组里的层 chip 则由父组带 `hidden`，
  // 两处都要看（只看 parentNode 会漏掉普通 chip）。
  const popover = activeChatRefPopover;
  if (popover && popover.chip
      && (popover.chip.hidden || (popover.chip.parentNode && popover.chip.parentNode.hidden))) {
    closeChatRefPopover();
  }
  more.hidden = false;
  more.textContent = "+" + hidden;
  more.title = "展开其余 " + hidden + " 条链接";
  more.setAttribute("aria-label", "展开其余 " + hidden + " 条链接");
}

/* 浮层是 fixed 的，锚点要跟着任何滚动（capture 阶段，元素的 scroll 不冒泡）和
   尺寸变化走；宽度一变，一行放得下几颗 chip 也跟着变。只绑一次。 */
let chatRefWindowBound = false;
let chatRefResizeObserver = null;
function bindChatRefWindowListeners() {
  if (chatRefWindowBound) return;
  if (typeof window === "undefined" || typeof window.addEventListener !== "function") return;
  chatRefWindowBound = true;
  const followFloats = () => {
    const popover = activeChatRefPopover;
    if (popover && popover.chip && !popover.root.hidden) {
      positionChatRefFloat(popover.chip, popover.root);
    }
    const editor = activeChatRefEditor;
    if (editor && editor.anchor && !editor.root.hidden) {
      positionChatRefFloat(editor.anchor, editor.root);
    }
  };
  window.addEventListener("scroll", () => {
    followFloats();
  }, true);
  window.addEventListener("resize", () => {
    followFloats();
    fitChatRefChips();
  });
  // window 不是唯一的宽度来源（侧栏、布局变化也算）：观察宿主块本身。
  if (typeof ResizeObserver === "function") {
    chatRefResizeObserver = new ResizeObserver(() => fitChatRefChips());
    chatRefResizeObserver.observe(els.chatRefs);
  }
  // 点击浮层/按钮组之外关闭编辑器。用 pointerdown 而不是 click：滚轮、
  // 键盘、触控板滚动根本不产生 pointerdown，所以「滚着看 chips」不会顺手把
  // 浮层关掉；滚动期间浮层跟着锚点走（上面的 scroll 监听）。而 chips 那一行
  // 和按钮组内部的按下不算「外面」，这样点 chip / 点按钮不会误关。
  if (typeof document !== "undefined" && typeof document.addEventListener === "function") {
    document.addEventListener("pointerdown", (ev) => {
      // 触屏没有 hover/focusout：点到浮层和它那颗 chip 之外就收起详情浮层。
      const openPop = activeChatRefPopover;
      const popTarget = ev && ev.target;
      if (openPop && popTarget && typeof popTarget.closest === "function"
        && !openPop.root.contains(popTarget)
        && !(openPop.chip && openPop.chip.contains(popTarget))) {
        closeChatRefPopover();
      }
      if (!activeChatRefEditor) return;
      const target = ev && ev.target;
      if (!target || typeof target.closest !== "function") return;
      if (activeChatRefEditor.root.contains(target)) return;
      if (target.closest(".chat-ref-actions")) return;
      if (target.closest(".chat-ref-scroll-wrap")) return;
      closeChatRefEditor(false);
    }, true);
  }
}

/* `gh pr view` 的计数：千位分隔（`1,234`）。不缩写、不带单位，数字说什么就是
   什么 —— `1.2k` 让「多少个文件」变成猜。 */
function chatRefCount(n) {
  return String(n).replace(/\B(?=(\d{3})+(?!\d))/g, ",");
}

/* PR 的 diff 统计行：`+1,234 / −567 · 12 个文件`。新增绿、删除红（都是已有的
   状态文字色），文件数跟着这一行的 muted 色。三段各自独立：服务端没读到就没有
   这个字段，缺的那段不画（绝不印 `+0 / −0`，那会把「没读到」说成「没改动」）；
   三段都缺就整行不出现（调用方只在真的有数字时才建这一行）。
   这一行里没有可聚焦的东西，所以整行重填文字是安全的；可聚焦的行（链接、重试
   按钮）走下面的就地同步，节点本身不动。 */
function fillChatRefDiffRow(row, status) {
  const count = (name) => (status && typeof status[name] === "number" ? status[name] : null);
  const additions = count("additions");
  const deletions = count("deletions");
  const files = count("changed_files");
  row.textContent = "";
  if (additions !== null && deletions !== null) {
    row.append(el("span", "chat-ref-popover-add", "+" + chatRefCount(additions)));
    row.append(" / ");
    row.append(el("span", "chat-ref-popover-del", "−" + chatRefCount(deletions)));
  }
  if (files !== null) {
    if (row.textContent) row.append(" · ");
    row.append(chatRefCount(files) + " 个文件");
  }
}

/* 浮层的一行：身份写在节点上（`__refRow`）。已有的行**原样复用**，只改文本与
   属性；只有这一行第一次出现时才建节点。 */
function chatRefPopoverRow(popover, kind) {
  for (const node of popover.children) if (node.__refRow === kind) return node;
  const classes = {
    label: "chat-ref-popover-label",
    title: "chat-ref-popover-title",
    diff: "chat-ref-popover-state chat-ref-popover-diff",
    action: "chat-ref-popover-links",
  };
  const tag = (kind === "label" || kind === "title") ? "a" : "span";
  const node = el(tag, classes[kind] || "chat-ref-popover-state");
  node.__refRow = kind;
  return node;
}

/* 一行按规范顺序就位：位置本来就对就不动它（移动 DOM 节点会让里面的焦点元素
   失焦）。 */
function placeChatRefPopoverRow(popover, node, prev) {
  const next = prev ? prev.nextSibling : popover.firstChild;
  if (node !== next) popover.insertBefore(node, next);
  return node;
}

/* 浮层里的链接行：标题和标签**本身就是**链接（同一个 href，新标签页打开）。
   属性集中在 chatRefAnchorTo 一处，免得浮层里每个 `<a>` 各自记得 target/rel；
   文本与 href 就地改写，`<a>` 节点本身保留（键盘焦点、选中都不丢）。 */
function chatRefAnchorTo(anchor, text, href) {
  anchor.textContent = text;
  anchor.setAttribute("href", href);
  anchor.setAttribute("target", "_blank");
  anchor.setAttribute("rel", "noopener noreferrer");
  return anchor;
}

/* 手动查询的一行：一个按钮，点它走原查询路径（`refresh=1`）。按钮只建一次，
   之后只改文字/禁用态——每拍重建会把它从键盘焦点里踢出去。 */
function fillChatRefActionRow(row, url, label, retrying) {
  let action = row.__refAction;
  if (!action) {
    action = el("button", "chat-ref-popover-action");
    action.type = "button";
    action.addEventListener("click", (ev) => {
      ev.preventDefault();
      ev.stopPropagation();
      refreshChatRefStatus({ url: row.__refUrl });
    });
    row.__refAction = action;
    row.append(action);
  }
  row.__refUrl = url;
  action.textContent = retrying ? "查询中…" : label;
  action.disabled = retrying;
}

/* 浮层内容就地同步（缓存读取的落点）。每一行有稳定的身份：
   label / title / state / stopped / diff / failing / unresolved / action。
   行还在就只改文字与属性，行集合真变了才增删节点——整块 `textContent = ""`
   重建会连正在聚焦的链接与按钮一起换掉，键盘用户每拍被踢回 body 一次。 */
function syncChatRefPopoverContent(popover, ref, status, st) {
  const known = !!(status && status.state && status.state !== "unknown");
  const stopped = !!(status && status.watching === "stopped");
  const wanted = [];
  const row = (kind, update) => {
    const node = chatRefPopoverRow(popover, kind);
    update(node);
    wanted.push(node);
  };
  // 身份行永远在，而且它就是链接：普通链接（没有状态、没有标题）的浮层只有这
  // 一行，点它就走 —— 不再另起一行 `打开链接`。
  row("label", (node) => chatRefAnchorTo(node, ref.label || ref.url, ref.url));
  // A stack has no title of its own, so its title row is synthesized from its
  // own URL: `owner/repo stack #10811`, linked to the stack.
  const title = status && status.title
    ? status.title
    : (ref.kind === "stack" ? chatRefStackTitle(ref) : "");
  if (title) {
    row("title", (node) => chatRefAnchorTo(node, title, ref.url));
  }
  // 监视已停止：停止原因优先于缓存里的旧 state（它可能还是一个 READY）。
  // 默认（gh）路径对同一链接给的就是 unreadable：原因就是唯一那一行。
  if (stopped) {
    const reason = status.reason || status.state_line || "无法完整读取";
    row("stopped", (node) => { node.textContent = "已停止监视：" + reason; });
  } else if (known) {
    const line = status.state_line || status.detail || "";
    if (line) row("state", (node) => { node.textContent = line; });
    // 一次看到的 PR 多大：状态行只说「怎么样了」，这一行说「改了多少」。
    // Only rows that can actually print something: a file count, or a
    // additions/deletions pair. One half alone has no text to fill.
    const hasDiffPair = typeof status.additions === "number"
      && typeof status.deletions === "number";
    if (hasDiffPair || typeof status.changed_files === "number") {
      row("diff", (node) => fillChatRefDiffRow(node, status));
    }
    // 状态行只印计数；popover 这一行给出失败检查的名字（服务端没读到就没有
    // 这个字段，这里也就没有这一行）。
    // 终态不列原因：已合并/已关闭的链接不再需要谁去处理，失败检查的名字也在
    // 此列（它和状态行里的原因词是同一件事的两个粒度）。
    const failing = CHAT_REF_TERMINAL_STATES[status.state]
      ? [] : (Array.isArray(status.failing) ? status.failing : []);
    if (failing.length) {
      row("failing", (node) => { node.textContent = "检查失败 " + failing.join(", "); });
    }
    // 未解决评论：读到且 > 0 才印；读不到就不出现，不写 `0`。
    const unresolved = chatRefUnresolvedText(status);
    if (unresolved) {
      row("unresolved", (node) => { node.textContent = "未解决评论 " + unresolved; });
    }
  }
  // Manual observation is offered only for a PR/issue/stack link: a plain link
  // has no status to query. "重试" means a failed lookup; "查询状态" means this
  // process never looked at it. A stack layer is one of these links exactly like
  // any other PR (it IS an ordinary PR link in `refs`), so it gets the same row.
  if (ref.kind === "pr" || ref.kind === "issue" || ref.kind === "stack") {
    const label = known ? "" : (status && status.state === "unknown" ? "重试" : "查询状态");
    if (label) {
      row("action", (node) => fillChatRefActionRow(
        node, ref.url, label, !!(st && st.retrying === ref.url)));
    }
  }
  // 不再需要的行删掉（只有这一种情况会动到 DOM 结构）。
  const keep = new Set(wanted);
  for (const node of [...popover.children]) if (!keep.has(node)) node.remove();
  // 保留的行按规范顺序就位。
  let prev = null;
  for (const node of wanted) prev = placeChatRefPopoverRow(popover, node, prev);
}

/* 触屏没有 hover：手机上点 chip 的**任何位置**（数字徽章、标签、边框内空白）
   都只打开详情浮层，不导航 —— 打开 PR 只能走浮层里的标题/标签链接，或者长按/
   右键菜单。桌面保持原样：点标签直接打开，hover 出浮层。
   opener 按 chip 元素记在 WeakMap 里（随元素回收，不额外持有 DOM）。 */
const chatRefPopoverOpeners = new WeakMap();

function chatRefIsTouch(ev) {
  if (ev && typeof ev.pointerType === "string" && ev.pointerType === "touch") return true;
  if (ev && typeof ev.pointerType === "string" && ev.pointerType !== "") return false;
  return typeof window !== "undefined" && typeof window.matchMedia === "function"
    && window.matchMedia("(pointer: coarse)").matches;
}

function makeChatRefPopover(chip, ref) {
  const popover = el("span", "chat-ref-popover");
  popover.hidden = true;
  popover.setAttribute("role", "dialog");
  popover.setAttribute("aria-modal", "false");
  popover.setAttribute("aria-label", "链接详情 " + (ref.label || ref.url));
  let timer = null;
  const hide = () => {
    if (timer) { clearTimeout(timer); timer = null; }
    popover.hidden = true;
    if (activeChatRefPopover && activeChatRefPopover.root === popover) activeChatRefPopover = null;
  };
  const show = () => {
    if (activeChatRefPopover && activeChatRefPopover.root !== popover) closeChatRefPopover();
    if (timer) { clearTimeout(timer); timer = null; }
    popover.hidden = false;
    activeChatRefPopover = { root: popover, timer: null, chip };
    // 每次打开（含从另一颗 chip 移过来）都重新按当前视口位置锚定。
    positionChatRefFloat(chip, popover);
  };
  chatRefPopoverOpeners.set(chip, show);
  const defer = () => {
    if (timer) clearTimeout(timer);
    timer = setTimeout(() => {
      timer = null;
      if (activeChatRefPopover && activeChatRefPopover.root === popover) activeChatRefPopover.timer = null;
      popover.hidden = true;
      if (activeChatRefPopover && activeChatRefPopover.root === popover) activeChatRefPopover = null;
    }, 200);
    if (activeChatRefPopover && activeChatRefPopover.root === popover) {
      activeChatRefPopover.timer = timer;
    }
  };
  chip.addEventListener("mouseenter", show);
  // 触屏上 Chromium 会在 tap 结束后补发合成的 mouseleave —— 那会把刚打开的
  // 浮层在 200ms 后关掉。粗指针设备上浮层只由「点到别处」或 Esc 关闭。
  chip.addEventListener("mouseleave", (ev) => {
    if (chatRefIsTouch(ev)) return;
    defer();
  });
  // The popover is a descendant, so the chip's own mouseleave does not fire
  // when the pointer travels into it; this cancels the grace if it does.
  popover.addEventListener("mouseenter", show);
  chip.addEventListener("focusin", show);
  chip.addEventListener("focusout", (ev) => {
    if (ev && ev.relatedTarget && chip.contains(ev.relatedTarget)) return;
    hide();
  });
  chip.addEventListener("keydown", (ev) => {
    if (!ev || ev.key !== "Escape") return;
    if (ev.preventDefault) ev.preventDefault();
    if (ev.stopPropagation) ev.stopPropagation();
    hide();
    const link = chip.querySelector(".chat-ref-link");
    if (link && link.focus) link.focus();
  });
  return popover;
}

/* 未解决评论的数量文案：服务端没读到（字段缺失）就什么都不画——绝不冒充 0；
   已知为 0 也不画（安静）。命中页数上限时是下限，印 `3+`；精确值很大时压成
   `99+`，chip 上不铺开。 */
function chatRefUnresolvedText(status) {
  const count = status && typeof status.unresolved === "number" ? status.unresolved : null;
  if (count === null || count <= 0) return "";
  if (status.unresolved_capped) return count + "+";
  return count > 99 ? "99+" : String(count);
}

/* 状态词（`草稿` / `进行中` / `可合` / `已批准` / `已合并` / `已关闭` / `未知`）：
   状态行的第一段。后端的行永远以状态词开头，原因排在它后面。 */
/* 状态 token 的中文词，和 Rust 的 `word()` 同一份措辞。侧边栏只拿得到 token，
   所以它必须能自己说出状态词，不能等 memo。 */
const CHAT_REF_STATE_WORDS = {
  open: "进行中",
  draft: "草稿",
  ready: "可合",
  approved: "已批准",
  merged: "已合并",
  closed: "已关闭",
  unknown: "未知",
  // stack 的标题文案（浮层标题行 `owner/repo stack #N`）。它不是状态 token：
  // 某个链接是 stack 由 `kind` 说，不由 `state` 说。
  stack: "stack",
};

function chatRefStatusWord(status) {
  const line = String((status && (status.state_line || status.detail)) || "");
  return line.split(" · ")[0].trim();
}

/* 胶囊状态行里出现的原因词：冲突 / 失败检查 / 要求修改。
   **只给胶囊用**（hover 文案、浮层）：胶囊拿到的 status 就是那一次观测本身，
   所以从它自己的行里读原因是安全的。侧边栏不能用这个——那里只有一份 refs[]
   行，原因跟着那一行走（`ref.blockers`），绝不从 memo 的旧行里猜。 */
const CHAT_REF_BLOCKER_WORDS = ["合并冲突", "检查失败", "评审要求修改", "层已关闭"];
function chatRefStatusBlockers(status) {
  const line = String((status && (status.state_line || status.detail)) || "");
  return CHAT_REF_BLOCKER_WORDS.filter((word) => line.includes(word));
}

/* 终态：已经结束的链接不再需要谁去处理，所以不画 blocked 外环。 */
const CHAT_REF_TERMINAL_STATES = { merged: true, closed: true };

/* 状态点的类名，**两个视图共用这一个函数**（胶囊与侧边栏因此不可能漂移）：
     chat-ref-dot <state> [blocked] [stale]
   `state` 是「这是什么」，`blocked` 是「有什么挡着」——两根正交的轴，可以同时
   出现（草稿+冲突 = `draft blocked`）。终态不画环。 */
function chatRefDotClass(state, status, stale) {
  let cls = "chat-ref-dot " + state;
  if (status && status.blocked && !CHAT_REF_TERMINAL_STATES[state]) cls += " blocked";
  if (stale) cls += " stale";
  return cls;
}

/* 胶囊的点也有年龄：超过 5 分钟就加 `stale`（与侧边栏同一个阈值、同一种做法）。
*/
function chatRefStatusStale(status) {
  return !!status && Number(status.state_age_secs) > 300;
}

/* 观测年龄的文案 —— 两个视图共用同一句话：一分钟内不写；超过五分钟写「上次观测」。颜色不因过期降级，年龄才是
   那句说明：侧边栏行与胶囊的 hover 都从这里读，措辞不会各自漂移。 */
function refAgeText(age) {
  if (!Number.isFinite(age) || age <= 60) return "";
  return (age > 300 ? "上次观测 · " : "") + Math.floor(age / 60) + " 分钟前";
}

/* 渲染用的状态：**监视已停止**优先于缓存里的旧 state。
   服务端把两者一起送来（缓存答案 `state` + `watching: "stopped"` + `reason`），
   因为缓存里那个 state 可能是停止之前最后一次读到的 READY —— 一次整表替换就
   会把「已停止监视」冲掉，胶囊回去画一个谁也不再刷新的绿色。默认（gh）路径对
   同一链接给的是 unreadable：`unknown` + 原因那一行。这里把缓存答案投影成同一
   个形状，两条路径画同一件事。
   只投影给胶囊：`st.statuses` 保持服务端的原样，侧边栏那一行仍按它的 `state`
   画最后一次观测的颜色与年龄（它本来就只是「最后一次看到」）。 */
function chatRefVisibleStatus(status) {
  if (!status || status.watching !== "stopped") return status;
  const reason = String(status.reason || status.state_line || status.detail || "无法完整读取");
  return Object.assign({}, status, {
    state: "unknown",
    // 停止监视之后，那次观测的「有什么挡着」也不再代表现在：留着一个橙色旧环
    // 等于说「还有一个待处理的原因」，而没人再去看它了。和 failing/unresolved
    // 一起清掉，两条路径（默认 gh、缓存答案）画同一件事。
    blocked: false,
    detail: reason,
    state_line: reason,
    // 停止之后那次观测的数字不再代表「现在」：默认路径对停止的链接也不给这些
    // 字段，于是两条路径连徽章和 diff 行都画得一样。
    failing: [],
    unresolved: undefined,
    unresolved_capped: false,
    additions: undefined,
    deletions: undefined,
    changed_files: undefined,
  });
}

/* 胶囊的 hover 文案：状态词 + 原因（`草稿 · 合并冲突`）+ 未解决评论 + 观测年龄
   （`state_age_secs` 由服务端的同一次缓存答案给出，和侧边栏那一行是同一个数字）。
   只说状态词等于把「有冲突」藏起来；终态的行里没有原因词，所以终态自然只报状态。
   没有状态就没有文案：「从未观测过」不是一种可以说出口的状态。监视已停止的链接
   只说原因：点已经灰了、环也撤了，再叠一个状态词只会说两件事。 */
function chatRefChipTitle(status) {
  if (!status || !status.state) return "";
  if (status.watching === "stopped") {
    return "已停止监视：" + String(status.reason || status.state_line || "无法完整读取");
  }
  const parts = [];
  // 状态词 + 原因：`草稿 · 合并冲突`。只说「草稿」等于把「有冲突」藏起来。
  const word = chatRefStatusWord(status);
  if (word) parts.push(word);
  for (const blocker of chatRefStatusBlockers(status)) parts.push(blocker);
  const unresolved = chatRefUnresolvedText(status);
  if (unresolved) parts.push("未解决评论 " + unresolved);
  const age = refAgeText(Number(status.state_age_secs));
  if (age) parts.push(age);
  return parts.join(" · ");
}

/* Chip 上的未解决评论徽章：只在真的读到且 > 0 时存在（retry 后原地重建）。 */
function syncChatRefBadge(chip, status) {
  const text = chatRefUnresolvedText(status);
  let badge = chip.querySelector(".chat-ref-badge");
  if (!text) {
    if (badge) badge.remove();
    return;
  }
  if (!badge) {
    badge = el("span", "chat-ref-badge");
    // 计数和圆点都在回答「这个 PR 怎么样了」，标签才是身份：徽章紧跟在圆点
    // 后面、排在标签之前（`●③ #27 ×`），不挤在标签和 `×` 之间。
    const dot = chip.querySelector(".chat-ref-dot");
    chip.insertBefore(badge, dot ? dot.nextSibling : chip.firstChild);
  }
  badge.textContent = text;
  badge.setAttribute("aria-label", "未解决评论 " + text);
}

/* 一个 stack 链接的 `owner/repo`：存储的 URL 已由服务端规范化成
   `https://github.com/owner/repo/stack/N`（`/stacks/N` → `/stack/N`，owner/repo
   小写），所以路径段就是答案。形状不对就返回空串 —— 拿不到仓库就不画层号，
   绝不拼一个 `github.com//pull/…` 出来。 */
function chatRefStackRepo(ref) {
  const parts = String((ref && ref.url) || "").split("/").filter(Boolean);
  return parts.length === 6 && parts[4] === "stack" ? parts[2] + "/" + parts[3] : "";
}

/* stack 浮层的标题行：`owner/repo stack #10811`。stack 自己没有标题（标题在每一层
   的 PR 上），服务端对它的 `title` 因此是空的，这一行在这里合成。 */
function chatRefStackTitle(ref) {
  const parts = String((ref && ref.url) || "").split("/").filter(Boolean);
  if (parts.length === 6 && parts[4] === "stack") {
    return parts[2] + "/" + parts[3] + " stack #" + parts[5];
  }
  return String((ref && (ref.label || ref.url)) || "");
}

/* ---- 一条 stack 链接画成一组 chip --------------------------------------
     (⧉ 10811): (● 10803) -> (● 10804) -> (● 10691) -> (● 10810)

   stack 自己一颗 chip（`.chat-ref-chip.stack`、自己的点、链到 /stack/N），紧跟
   一个纯文本 `:`，然后是**每一层各自那条真实的 PR 链接**，层与层之间是纯文本
   `→`。每一层都不是替身：读到 stack 文档的 `layers` 之后，前端把每一层的 PR 关
   联进会话的 `refs`（`POST /api/sessions/{id}/refs`，和 `+ 链接` 手动加一条走的
   是同一个端点、同一份存储），于是层就是**普通的 PR 链接** —— 自己的
   `data-ref-url`、自己的 `×`、自己的状态点（`/refs/status` 里那一条）、自己的
   缓存读取就地更新、自己的手动变更检查，也自然出现在侧栏的链接行里。层序就是
   `/refs/status` 里 `layers` 的顺序（REST `/stacks/N` 的 `pull_requests` 顺序，
   底 → 顶），这里不重排、不排序。只有已经进了 `refs` 的层才有 chip：刚发出的关
   联请求还在路上时先不画，关联完成后就画出来了。 */

/* 一份 stack 状态里的层：没有 `layers`（冷缓存、普通 PR、从没观测过）就是空。 */
function chatRefStackLayers(ref, status) {
  if (!chatRefStackRepo(ref)) return [];
  const layers = status && Array.isArray(status.layers) ? status.layers : [];
  return layers.filter((layer) => layer && typeof layer.number === "number");
}

/* 一层的 canonical URL：`https://github.com/<owner>/<repo>/pull/<n>`（服务端存的
   就是这个形状，前端关联时发的也是它）。拿不到仓库就返回空串 —— 绝不拼一个
   `github.com//pull/…` 出来。 */
function chatRefLayerUrl(ref, number) {
  const repo = chatRefStackRepo(ref);
  return repo ? "https://github.com/" + repo + "/pull/" + number : "";
}

/* stack 的层里，哪些已经是 `refs` 里的一条真链接：按层序返回 `[{layer, ref}]`，
   只有真链接才有 chip。 */
function chatRefStackLinkedLayers(ref, st, status) {
  const refs = (st && st.refs) || [];
  const linked = [];
  for (const layer of chatRefStackLayers(ref, status)) {
    const url = chatRefLayerUrl(ref, layer.number);
    if (!url) continue;
    const hit = refs.find((candidate) => candidate && candidate.kind === "pr"
      && candidate.url === url);
    if (hit) linked.push({ layer, ref: hit });
  }
  return linked;
}

/* 已经画在某个 stack 组里的层链接（URL 集合）。同一条链接只画一次：层在组里画
   了，条带的外层循环据此跳过它（否则同一颗 PR 会出现在屏幕上两次）。两条 stack
   共有一层时，它在两条组里各画一次 —— 那是两条 stack 的层，各有各的位置。 */
function chatRefGroupedLayerUrls(st) {
  const grouped = new Set();
  for (const ref of (st && st.refs) || []) {
    if (!ref || ref.kind !== "stack") continue;
    const status = chatRefVisibleStatus(st.statuses && st.statuses[ref.url]);
    for (const layer of chatRefStackLayers(ref, status)) {
      const url = chatRefLayerUrl(ref, layer.number);
      if (url) grouped.add(url);
    }
  }
  return grouped;
}

/* 已经为哪条会话把哪些层关联进 `refs`（canonical PR URL）。用户手动
   `×` 掉的层不会在下一次读取时默默加回来。键 =
   workspace + 会话（和 `state.sessionRefs` 的 wsId 同一条约定）：跨 workspace
   同名会话互不串用。 */
const chatRefAutoLinkedLayers = new Map();
/* 记忆是有界的（一份 stack 只有几层，但会话可以很多）：超过上限时从最早的键
   开始丢 —— 丢掉的会话再打开时会重新做一次差量关联，代价只是几条幂等的 POST。 */
const CHAT_REF_AUTO_LINKED_CAP = 64;

function chatRefAutoLinkedSet(wsId, id) {
  const key = String(wsId || "") + "\n" + String(id || "");
  let set = chatRefAutoLinkedLayers.get(key);
  if (!set) {
    set = new Set();
    chatRefAutoLinkedLayers.set(key, set);
    for (const oldest of chatRefAutoLinkedLayers.keys()) {
      if (chatRefAutoLinkedLayers.size <= CHAT_REF_AUTO_LINKED_CAP) break;
      chatRefAutoLinkedLayers.delete(oldest);
    }
  }
  return set;
}

/* 读到 stack 的层之后，把还没关联的层关联进这个会话的 `refs`：一层一次
   `POST /api/sessions/{id}/refs`（和 `+ 链接` 同一个端点；服务端自己规范化
   URL，并在返回的 `refs` 里给出新的链接表）。层集合变了才做差量：新增的加，
   消失的不动 —— 绝不自动取消关联，用户可能自己单独链过它。失败不重试：下一次
   缓存读取不该为一层反复发同一个请求，用户仍然可以手动加。 */
async function linkChatRefStackLayers(st) {
  if (!st || st.supported !== true || !Array.isArray(st.refs)) return;
  const id = st.id;
  const already = chatRefAutoLinkedSet(st.wsId, id);
  const present = new Set(st.refs.map((ref) => ref && ref.url));
  const wanted = [];
  for (const ref of st.refs) {
    if (!ref || ref.kind !== "stack") continue;
    const status = chatRefVisibleStatus(st.statuses && st.statuses[ref.url]);
    for (const layer of chatRefStackLayers(ref, status)) {
      const url = chatRefLayerUrl(ref, layer.number);
      if (!url || present.has(url) || already.has(url)) continue;
      already.add(url);   // 先记后发：一拍里只发一次，也不因响应重入再发一次
      wanted.push(url);
    }
  }
  if (!wanted.length) return;
  let changed = false;
  for (const url of wanted) {
    // 一层失败不影响别的层：`already` 里留着它，下一拍不再重发。
    try {
      const res = await api("/api/sessions/" + encodeURIComponent(id) + "/refs", {
        method: "POST",
        body: JSON.stringify({ url }),
      });
      const text = await res.text();
      if (!res.ok) continue;
      const data = text ? JSON.parse(text) : {};
      // 期间会话可能已经切走或被替换：只写回仍然活着的这一份。
      if (state.sessionRefs !== st) return;
      st.refs = Array.isArray(data.refs) ? data.refs : st.refs;
      changed = true;
    } catch (_e) {
      // 见上：不重试，不打扰用户（链接本身仍然可以做别的跳转）。
    }
  }
  if (changed && state.sessionRefs === st) renderChatRefs();
}

/* stack 那一组 chip 的节点：stack chip + `:` + 每层那颗真 PR chip（层间 `→`）。 */
function chatRefStackNodes(ref, st, status) {
  const stackChip = buildChatRefChip(ref, st);
  const nodes = [stackChip];
  const linked = chatRefStackLinkedLayers(ref, st, status);
  if (linked.length) {
    nodes.push(":");
    linked.forEach((entry, i) => {
      if (i) nodes.push("→");
      nodes.push(buildChatRefChip(entry.ref, st));
    });
  }
  return { nodes, stackChip, sig: linked.map((entry) => entry.ref.url).join("|") };
}

/* 组就是这几个节点的一个容器（`display: contents`，自己不生成盒子），存在的
   唯一理由是「缓存读取要能一次换掉整条链」。 */
function buildChatRefStackGroup(ref, st) {
  const group = el("span", "chat-ref-stack-group");
  group.__stackSig = null;   // 还没填过：和任何签名都不同
  syncChatRefStackGroup(group, ref, st,
    chatRefVisibleStatus(st.statuses && st.statuses[ref.url]));
  return group;
}

/* 一组 stack chip 的就地同步（缓存读取的落点）。**已经进了 `refs` 的那些层**（URL +
   顺序）没变时一颗 chip 都不换 —— 每颗层 chip 是普通的 PR chip，它自己的点、
   tooltip、徽章和浮层由它自己那条状态就地重投影（`applyChatRefStatus`），开着的
   浮层和焦点都留着。层链真的变了（刚认领上一层、用户 `×` 掉一层、stack 上加了
   一层）就重建这一组并返回 true：一条链接只许画一次、失去的层要回到顶层，那是
   整条带子的事，调用方据此整条重画（见 `applyChatRefStatus`）。 */
function syncChatRefStackGroup(group, ref, st, status) {
  if (!group) return false;
  const linked = chatRefStackLinkedLayers(ref, st, status);
  const sig = linked.map((entry) => entry.ref.url).join("|");
  if (group.__stackSig === sig) return false;
  // 这一组马上被换掉：开在里面的浮层不能留一个悬空引用。
  if (activeChatRefPopover && group.contains(activeChatRefPopover.root)) closeChatRefPopover();
  const built = chatRefStackNodes(ref, st, status);
  group.replaceChildren(...built.nodes);
  group.__stackSig = built.sig;
  built.stackChip.__stackGroup = group;
  return true;
}

/* chip 上印的标签。后端给的 stack 缩写是 `⧉10811`（记号 + 号）：chip 上印
   `⧉ 10811` —— `⧉` 是「这是一个 stack」的记号，不是号的一部分，贴在一起会被
   读成一串数字。只改显示：`label` / `aria-label` / 存储的 URL 一个字都不动。 */
function chatRefChipLabel(ref) {
  return String(ref.short || ref.label || ref.url).replace(/⧉\s*(\d)/g, "⧉ $1");
}

/* 一颗 chip —— 一条 `refs` 里的链接就是一颗，`data-ref-url` 指向那条链接（缓存读取
   靠它找节点），`×` 移除的就是它。stack 的层也是这里画出来的：层是一条普通的
   PR 链接，没有「替身」这种第二形状。 */
function buildChatRefChip(ref, st) {
  const status = chatRefVisibleStatus(st.statuses && st.statuses[ref.url]);
  const kindClass = ref.kind === "issue" ? "issue"
    : (ref.kind === "link" ? "link" : (ref.kind === "stack" ? "stack" : "pr"));
  const chip = el("span", "chat-ref-chip " + kindClass);
  chip.setAttribute("data-ref-url", ref.url);
  // 本仓库的链接只印 `#27`（会话的 origin 已经说明是哪个仓库）；
  // 别的仓库/主机仍用合格标签。完整身份在 popover 里，信息不丢。
  const link = el("a", "chat-ref-link", chatRefChipLabel(ref));
  link.setAttribute("href", ref.url);
  link.setAttribute("target", "_blank");
  link.setAttribute("rel", "noopener noreferrer");
  link.setAttribute("aria-label", "打开 " + (ref.label || ref.url));
  chip.append(link);
  const popover = makeChatRefPopover(chip, ref);
  chip.append(popover);
  // 触屏：点 chip 的任何位置都只开详情浮层（不再直接导航）。`×` 自己
  // stopPropagation，仍是显式的「移除」。
  chip.addEventListener("click", (ev) => {
    if (!chatRefIsTouch(ev)) return;
    // 浮层里的链接（标题行 / 标签行）是显式导航：不拦，也不能重新打开浮层。
    const target = ev && ev.target;
    if (target && typeof target.closest === "function" && target.closest(".chat-ref-popover")) return;
    if (ev.preventDefault) ev.preventDefault();
    if (ev.stopPropagation) ev.stopPropagation();
    const open = chatRefPopoverOpeners.get(chip);
    if (open) open();
  });
  const remove = el("button", "chat-ref-remove", "×");
  remove.type = "button";
  remove.title = "移除链接 " + (ref.label || ref.url);
  remove.addEventListener("click", (ev) => {
    ev.preventDefault();
    ev.stopPropagation();
    removeChatRef(ref);
  });
  chip.append(remove);
  // 点 / 徽章 / hover 文案 / 浮层内容都从这一份状态投影出来（缓存读取就地重投影的
  // 是同一个函数，所以建出来和更新后不可能长得不一样）。
  paintChatRefChip(chip, ref, status, st);
  return chip;
}

function renderChatRefs() {
  const host = els.chatRefs;
  if (!host) return;
  closeChatRefPopover();
  const st = state.sessionRefs;
  // 浮层会被重建：如果焦点本来在编辑器里（后台状态刷新触发的重建），重建后
  // 把焦点和光标还给输入框，别把正在打字的人踢出去。
  const prevInput = host.querySelector(".chat-ref-input");
  const focusedEl = document.activeElement;
  const editorHadFocus = !!(prevInput && focusedEl && prevInput === focusedEl);
  // 展开/收起那颗按钮同样是「用户的位置」：重建后焦点还给它，别把键盘用户踢回页首。
  const moreHadFocus = !!(focusedEl && focusedEl.classList
    && focusedEl.classList.contains("chat-ref-more"));
  host.innerHTML = "";
  if (!st || !state.sessionId || st.id !== state.sessionId || st.supported !== true) {
    host.hidden = true;
    return;
  }
  host.hidden = false;
  // 固定两行，宽度再窄也不会把按钮塞到 chips 那一行：
  //   行 1 = `.chat-ref-scroll-wrap > .chat-ref-scroll`（只装 chips，满宽；折叠态
  //          单行，装不下的收进行尾的 `+N`，点开就换行显示全部）
  //   行 2 = `.chat-ref-actions`（`+ 链接` / `↻`，左对齐，不随 chips 换行）
  // wrap 同时是浮层的定位锚点。编辑器和详情浮层都不在这两行里（`position:
  // fixed`），否则会被 chips 行的 `overflow: hidden` 裁切。
  const wrap = el("span", "chat-ref-scroll-wrap");
  const strip = el("span", "chat-ref-scroll");
  strip.setAttribute("role", "group");
  strip.setAttribute("aria-label", "会话链接");
  const groupedLayers = chatRefGroupedLayerUrls(st);
  for (const ref of st.refs) {
    // 一条 stack 链接画的是**一组** chip（`(⧉ N): (● #63) → (● #64) → …`）：
    // stack 自己一颗，之后每层一颗普通的 PR chip。层 PR 已经在它所属的那一组
    // 里画过了，这里跳过 —— 同一条链接在屏幕上只出现一次。
    if (!ref) continue;
    if (ref.kind === "stack") strip.append(buildChatRefStackGroup(ref, st));
    else if (!groupedLayers.has(ref.url)) strip.append(buildChatRefChip(ref, st));
  }
  wrap.append(strip);
  host.append(wrap);
  // 溢出时的 `+N` / 展开后的 `收起`：真按钮，住在按钮行（chips 行外面的纵向
  // 溢出区里它会被推出视野）。显示与否和数字由 fitChatRefChips 定。
  const more = el("button", "chat-ref-more");
  more.type = "button";
  more.hidden = true;
  more.addEventListener("click", () => {
    const cur = state.sessionRefs;
    if (!cur) return;
    cur.expanded = !cur.expanded;
    renderChatRefs();
  });
  // `+ 链接` 是开关：打开时文字变「关闭」，编辑器本身是一个锚在这个按钮上的
  // 浮层（头部里不再插入任何内联元素）。
  const add = el("button", "chat-ref-add", st.editorOpen ? "关闭" : "+ 链接");
  add.type = "button";
  add.title = "添加 PR / issue / 普通链接";
  add.setAttribute("aria-haspopup", "dialog");
  add.setAttribute("aria-expanded", st.editorOpen ? "true" : "false");
  add.setAttribute("aria-label", st.editorOpen ? "关闭添加链接" : "添加 PR / issue / 普通链接");
  add.addEventListener("click", () => {
    st.editorOpen = !st.editorOpen;
    st.error = "";
    renderChatRefs();
    if (st.editorOpen) {
      const input = host.querySelector(".chat-ref-input");
      if (input) input.focus();
    }
  });
  const actions = el("span", "chat-ref-actions");
  actions.append(more, add);
  host.append(actions);
  const refresh = el("button", "chat-ref-refresh", st.refreshing ? "刷新中…" : "↻");
  refresh.type = "button";
  refresh.title = "手动刷新全部链接状态（查询 GitHub）";
  refresh.setAttribute("aria-label", "刷新全部链接状态");
  refresh.disabled = !!st.refreshing;
  refresh.addEventListener("click", () => refreshAllChatRefStatuses());
  actions.append(refresh);
  // 👁 检查变更，↻ 刷新状态。
  const watch = el("button", "chat-ref-watch", st.checking ? "…" : "👁");
  watch.type = "button";
  watch.title = "立即检查一次 PR / issue 变更（不会自动轮询）";
  watch.setAttribute("aria-label", "立即检查");
  watch.disabled = !!st.checking;
  watch.addEventListener("click", () => wakeChatRefWatch());
  actions.append(watch);
  if (st.editorOpen) {
    // 浮层挂在按钮组里（DOM 位置不影响布局：它是 fixed），Tab 顺序在组内按钮
    // 之后接上它，Esc/点击外部关闭后焦点也回到 `+ 链接`。
    const float = makeChatRefEditorFloat(st);
    actions.append(float);
    activeChatRefEditor = { root: float, anchor: add };
    positionChatRefFloat(add, float);
    if (editorHadFocus) {
      const input = float.querySelector(".chat-ref-input");
      if (input && input.focus) {
        input.focus();
        if (input.setSelectionRange) {
          const end = String(input.value || "").length;
          input.setSelectionRange(end, end);
        }
      }
    }
  } else {
    activeChatRefEditor = null;
  }
  bindChatRefWindowListeners();
  // 一行放得下几颗 chip 是布局说了算：每次重建后重新量（刷新重绘不会把展开态
  // 折回去 —— `st.expanded` 没变）。
  fitChatRefChips();
  if (moreHadFocus && !more.hidden) more.focus();
}

function buildChatRefEditor(st) {
  const form = el("span", "chat-ref-editor");
  const input = document.createElement("input");
  input.className = "chat-ref-input";
  input.type = "text";
  input.placeholder = "27、#27 或完整 URL";
  input.value = st.draft || "";
  input.addEventListener("input", () => { st.draft = input.value; });
  const submit = el("button", "chat-ref-submit", st.busy ? "添加中…" : "添加");
  submit.type = "button";
  submit.disabled = !!st.busy;
  const run = () => submitChatRef(input.value);
  submit.addEventListener("click", run);
  input.addEventListener("keydown", (ev) => {
    if (ev.key === "Enter") { ev.preventDefault(); run(); }
  });
  const cancel = el("button", "chat-ref-cancel", "取消");
  cancel.type = "button";
  cancel.addEventListener("click", () => closeChatRefEditor(true));
  form.append(input, submit, cancel);
  if (st.error) form.append(el("span", "chat-ref-error", st.error));
  return form;
}

/* 一个输入框解决：编号（`27` 或 `#27`，没有别的前缀写法）或完整 URL。数字的类型
   由服务端问 GitHub 判定，问不到就报错、不落库；URL 的类型看它自己的路径（GitHub
   的 pull/issue 就是那个对象，其余都是普通链接）。被拒绝的输入保留在输入框并就地
   显示原因。 */
async function submitChatRef(raw) {
  const st = state.sessionRefs;
  if (!st || st.busy) return;
  const id = state.sessionId;
  const wsId = state.workspace.id;
  const text = String(raw == null ? "" : raw).trim();
  st.draft = raw == null ? "" : String(raw);
  if (!text) {
    st.error = "请输入编号（27、#27）或完整 URL";
    st.editorOpen = true;
    renderChatRefs();
    return;
  }
  // 数字只有一种写法，与工具逐字节相同：`^#?[0-9]+$` 作用于外层 trim 过的输入
  // （` #27 ` 是数字，`# 27` 不是）。`0` 与超出 Number.MAX_SAFE_INTEGER 的值都
  // 不是数字——浏览器发不出一个它无法精确表示的数字，四舍五入等于去查别的对象。
  let body = { url: text };
  if (/^#?[0-9]+$/.test(text)) {
    const number = Number(text.replace(/^#/, ""));
    if (number === 0 || number > Number.MAX_SAFE_INTEGER) {
      st.error = "编号需为 1 以上的整数（27 或 #27）或完整 URL；过大的数字请直接用 URL";
      st.editorOpen = true;
      renderChatRefs();
      return;
    }
    body = { number };
  }
  // 编号/纯链接的合法性只有服务端一处权威校验（POST 会把原因原样回显到编辑器）：
  // 前端不再重复一份可能漂移的规则。
  st.busy = true;
  st.error = "";
  renderChatRefs();
  // POST 期间 agent 侧可能新增/移除链接（refreshChatRefs 只换 chips，不换编辑
  // 器状态），所以回来的结果写回当前的 state.sessionRefs，而不是闭包里可能
  // 已经过期的对象。
  const current = () => (state.sessionRefs && state.sessionRefs.id === id ? state.sessionRefs : null);
  try {
    const res = await api("/api/sessions/" + encodeURIComponent(id) + "/refs", {
      method: "POST",
      body: JSON.stringify(body),
    });
    const responseText = await res.text();
    if (!res.ok) throw new Error(responseText || ("HTTP " + res.status));
    const data = responseText ? JSON.parse(responseText) : {};
    if (state.sessionId !== id || state.workspace.id !== wsId) return;
    const live = current();
    if (!live) return;
    live.refs = Array.isArray(data.refs) ? data.refs : [];
    live.busy = false;
    live.editorOpen = false;
    live.draft = "";
    live.error = "";
    renderChatRefs();
    // 浮层关掉后焦点回到开关按钮，键盘用户不会掉到 body 上。
    const btn = els.chatRefs && els.chatRefs.querySelector(".chat-ref-add");
    if (btn && btn.focus) btn.focus();
    fetchChatRefStatuses(id);
  } catch (e) {
    if (state.sessionId !== id || state.workspace.id !== wsId) return;
    const live = current();
    if (!live) return;
    live.busy = false;
    live.editorOpen = true;
    live.error = String((e && e.message) || e);
    renderChatRefs();
    const input = els.chatRefs && els.chatRefs.querySelector(".chat-ref-input");
    if (input) {
      input.focus();
      input.setSelectionRange(input.value.length, input.value.length);
    }
  }
}

/* 一次 `×` 移除哪些链接：普通链接（含单独一层）的 `×` 只移除它自己。一条
   **stack** 的 `×` 取消整组 ——
   stack 自己那颗 + 它的每一层（层都是真链接，各是数据库里单独一行）。层的「已关
   联」记忆一起忘掉：用户明确不要这一组，之后再把这条 stack 链回来时，层才会重
   新关联上（但那时已经不是同一次取消）。 */
function chatRefRemoveTargets(st, ref) {
  if (!ref || ref.kind !== "stack") return [ref.url];
  const status = chatRefVisibleStatus(st.statuses && st.statuses[ref.url]);
  const linked = new Set((st.refs || []).map((row) => row && row.url));
  const urls = [ref.url];
  const forget = chatRefAutoLinkedSet(st.wsId, st.id);
  for (const layer of chatRefStackLayers(ref, status)) {
    const url = chatRefLayerUrl(ref, layer.number);
    if (!url || !linked.has(url) || urls.includes(url)) continue;
    forget.delete(url);
    urls.push(url);
  }
  return urls;
}

async function removeChatRef(ref) {
  const st = state.sessionRefs;
  if (!st || st.busy || !ref) return;
  const id = state.sessionId;
  const wsId = state.workspace.id;
  const urls = chatRefRemoveTargets(st, ref);
  st.busy = true;
  try {
    for (const url of urls) {
      const query = "?url=" + encodeURIComponent(url);
      const res = await api("/api/sessions/" + encodeURIComponent(id) + "/refs" + query,
        { method: "DELETE" });
      const text = await res.text();
      if (!res.ok) throw new Error(text || ("HTTP " + res.status));
      const data = text ? JSON.parse(text) : {};
      if (state.sessionId !== id || state.workspace.id !== wsId) return;
      st.refs = Array.isArray(data.refs) ? data.refs : [];
    }
    st.busy = false;
    renderChatRefs();
    fetchChatRefStatuses(id);
  } catch (e) {
    if (state.sessionId !== id || state.workspace.id !== wsId) return;
    st.busy = false;
    setBanner("移除链接失败：" + ((e && e.message) || e), true);
    renderChatRefs();
  }
}

function renderChatSessionId(id) {
  const el0 = els.chatSessionId;
  if (!el0) return;
  const s = (state.lastList || []).find((x) => x.id === id);
  updateCurrentSessionBusy();
  syncDocumentTitle();
  const title = s && s.title ? String(s.title) : "";
  el0.innerHTML = "";
  const t = el("span", "chat-sid-title", title || id);
  t.title = "点击重命名";
  t.addEventListener("click", (ev) => {
    ev.stopPropagation();
    enterRename(t, s || { id, title: null }, () => { renderChatSessionId(id); });
  });
  el0.append(t);
  if (title) {
    const idline = el("span", "chat-sid-id", id);
    el0.append(idline);
  }
}

function updateComposerMeta() {
  const meta = els.composerMeta;
  if (!meta) return;
  const s = (state.lastList || []).find((x) => x.id === state.sessionId);
  const model = s && s.model ? String(s.model) : "";
  let role = s && s.role ? String(s.role) : "";
  // 前缀保险：无 parent 的 sub-/btw- 前缀会话不是主会话，脏数据里
  // 可能带着 role="main"（孤儿 subagent）——不显示误导性的 "· main"。
  if (role === "main" && s && !s.parent_session_id && /^(sub|btw)-/i.test(String(s.id || ""))) {
    role = "";
  }
  if (!model && !role) {
    if (!meta.hidden || meta.textContent !== "") {   // 幂等：仅在变化时触碰 DOM
      meta.hidden = true;
      meta.textContent = "";
      meta.title = "";
    }
    return;
  }
  const text = role ? model + " · " + role : model;
  // 会话状态：非 Idle 时在 model·role 尾部追加状态（Busy→处理中、
  // Compacting→压缩中、Failed→失败、Finished→已完成）；Idle 静默。
  // 状态是独立 span（带色 class），不动 meta 自身 class。
  const st = s && s.status ? String(s.status) : "";
  const showSt = st !== "" && st !== "Idle";
  const stCls = !showSt ? "" : (st.startsWith("Failed") ? "error"
    : st === "WaitingInput" ? "waiting" : st === "Compacting" ? "compacting"
    : st.startsWith("Finished") ? "finished" : "busy");
  const full = showSt ? text + " · " + statusLabel(st) : text;
  const curSt = meta.querySelector(".composer-status");
  const curCls = curSt ? curSt.className : "";
  const wantCls = "composer-status" + (stCls ? " " + stCls : "");
  if (meta.hidden || meta.textContent !== full || curCls !== wantCls) {
    meta.hidden = false;
    meta.title = s.model || "";   // 完整 model 名（可能被省略号截断）
    meta.textContent = "";        // 清空后重建（文本节点 + 可选状态 span）
    meta.append(showSt ? text + " · " : text);   // DOM append 接受字符串（自动转文本节点）
    if (showSt) meta.append(el("span", wantCls, statusLabel(st)));
  }
}

/* 切走前保存当前会话视图状态（消息 DOM、滚动位置、分页游标、输入草稿），
   切回时原样恢复、不重新加载历史。键为 wsId:sessionId（与 sidebar.expanded
   同款约定）：跨 workspace 同名 sessionId 互不串用各自的缓存槽。 */
function saveSessionState() {
  if (!state.sessionId) return;
  syncOlderContinueEntry(false);   // 续补入口是临时 UI，不进缓存快照
  if (state.waitingInput && !state.waitingInput.multi) {
    state.waitingDrafts[waitingDraftKey(state.waitingInput.callId)] = els.promptInput.value;
  }
  state.sessionStates[state.workspace.id + ":" + state.sessionId] = {
    html: els.messages.innerHTML,
    scrollTop: els.messages.scrollTop,
    // 缓存自己的「当时是否贴着底部」：恢复时据此决定要不要折叠/自动跟随，
    // 不能沿用上一个会话的 userScrolled。
    wasAtBottom: els.messages.scrollHeight - els.messages.scrollTop - els.messages.clientHeight <= 4,
    // 在途助手正文的原文：流式中 DOM 是 markdown 投影 + 尾巴，textContent 取不
    // 回 ** / 竖线 / 围栏等标记；切回续写要靠它把同一气泡写回原文。
    streamText: inFlightAssistantText(state.acc),
    nextBeforeSeq: state.nextBeforeSeq,
    // The owner of that cursor (a fork ancestor's session) travels with it:
    // restoring a cached cursor with a foreign owner would page the wrong
    // store.
    nextOlderSession: state.nextOlderSession,
    olderDone: state.olderDone,
    webOlderPages: state.webOlderPages,
    webHeadLocations: state.webHeadLocations,
    webHeadEntries: state.webHeadEntries,
    webGapCursor: state.webGapCursor,
    webGapAnchor: state.webGapAnchor,
    // The answer draft is call-bound above; the ordinary composer draft stays separate.
    draft: state.waitingInput ? state.waitingInput.priorDraft : els.promptInput.value,
    images: state.composerImages ? state.composerImages.slice() : [],
  };
}

/* 「← 主会话」的临时重试：详情加载失败时安装（内联 onclick，与 sse.js 的
   常驻监听并存）。失败态下常驻监听找不到当前行 → 不导航，所以一次点击只
   触发一次重试；重试成功/再次失败时内联处理器立即自清，恢复后剩余的点击
   只走常驻监听（一次导航、零额外请求）。 */
function installBackParentRetry(wsId, id) {
  const detailKey = workspaceIdentityKey(state.workspace, workspaceToken(state.workspace));
  els.backParentBtn.hidden = false;
  els.backParentBtn.title = "加载父会话信息失败，点击重试";
  els.backParentBtn.onclick = () => {
    els.backParentBtn.onclick = null;      // 一次性：先清，避免重入/残留
    els.backParentBtn.title = "返回主会话";
    workspaceDetailErrors.delete(detailKey);
    if (workspaceDetailRequestsPending.has(detailKey)) {
      installBackParentRetry(wsId, id);    // 在途：保留可用重试，不重复请求
      return;
    }
    els.backParentBtn.hidden = true;
    workspaceDetailRequestsPending.add(detailKey);
    ensureFullSessions(wsId).then((rows) => {
      if (state.workspace.id !== wsId || state.sessionId !== id) return;
      if (!rows) {
        workspaceDetailErrors.add(detailKey);
        installBackParentRetry(wsId, id);  // 仍失败：保留可用重试
        return;
      }
      const row = (state.lastList || []).find((s) => s.id === id);
      els.backParentBtn.hidden = !row || !row.parent_session_id;
      els.backParentBtn.title = "返回主会话";
    }).finally(() => workspaceDetailRequestsPending.delete(detailKey));
  };
}

function openSession(id, onReady, epoch, timeoutMs) {
  // 打开即声明新代次（入口调用）；嵌套调用（openSessionIn/resumeSession 等
  // 已声明过）传入共享的代次，不再递增——一次用户动作只有一个 action epoch。
  const claimed = (epoch === undefined) ? ++sessionOpenEpoch : epoch;
  const wsId = state.workspace.id;    // 发起时的工作区（history/SSE 校验用）
  stopTaskRows();              // 会话行级 output interval / delegate SSE 不跨导航存活
  closeForkMenu();
  saveSessionState();          // 切走：保存当前会话（消息/滚动/分页/草稿）
  // 方案 B：切走时把当前排队条快照存进 state.queues（wsId:sid 键，拷贝），
  // 供切回时由 openWith 恢复；队列为空则删掉旧快照（不留空/过期残留）。
  // 随后 openWith 会清空全局 queue（方案 A），再按需从快照恢复——先清后恢复。
  if (state.sessionId) {
    const qkey = state.workspace.id + ":" + state.sessionId;
    if (state.queue.length) state.queues[qkey] = state.queue.slice();
    else delete state.queues[qkey];
  }
  state.renameActive = false;  // 切换会话会销毁编辑框：清标志，恢复轮询重绘
  stopSSE();
  clearWaitingInput(false);
  state.sessionId = id;
  renderGoalBar(null);       // 会话切换开始：立即清空旧会话的 GoalBar（防陈旧残留）
  state.sessionUsage = null;   // 旧会话的累计用量不串到新会话（openWith 会重拉）
  state.lastUsage = null;      // 旧会话的 live Usage 同样不串（防旧 context 配新累计）
  // 侧边栏是唯一导航，轮询常驻以保持会话树/busy 状态新鲜。
  // 任何手动打开都会取代/完成 URL 深链，避免后续导航再次触发
  state.deepLink.handled = true;
  state.deepLink.pending = null;
  els.chatView.classList.remove("hidden", "no-session");
  els.topActions.hidden = false;
  // subagent 会话：显示「← 主会话」快速返回父会话（主会话/无父则隐藏）。
  // 任务面板直连跳转时 lastList 可能还没包含该 subagent（轮询未刷新）：
  // cur 不存在则不动按钮（保持现状），等 refreshSessionsForSidebar 拉到
  // 列表后由它判定，避免把返回按钮误藏。
  const cur = (state.lastList || []).find((s) => s.id === id);
  els.backParentBtn.onclick = null;          // 每次打开都从无临时处理器开始
  els.backParentBtn.title = "返回主会话";
  if (cur) {
    els.backParentBtn.hidden = !cur.parent_session_id;
  } else {
    // 列表尚未包含该会话（窗口/任务面板直连）：保持现状，别把返回按钮误藏；
    // 等 refreshSessionsForSidebar 拉到行后再判定。
    const detailKey = workspaceIdentityKey(state.workspace, workspaceToken(state.workspace));
    if (!workspaceDetailsLoaded.has(detailKey) && !workspaceDetailErrors.has(detailKey)) {
      workspaceDetailRequestsPending.add(detailKey);
      ensureFullSessions(state.workspace.id).then((rows) => {
        if (!rows) {
          workspaceDetailErrors.add(detailKey);
          if (state.workspace.id === wsId && state.sessionId === id) installBackParentRetry(wsId, id);
          return;
        }
        workspaceDetailErrors.delete(detailKey);
        if (state.workspace.id !== wsId || state.sessionId !== id) return;
        const loaded = (state.lastList || []).find((s) => s.id === id);
        els.backParentBtn.hidden = !loaded || !loaded.parent_session_id;
        els.backParentBtn.title = "返回主会话";
        els.backParentBtn.onclick = null;    // 恢复成功：清除临时处理器
      }).finally(() => workspaceDetailRequestsPending.delete(detailKey));
    } else if (workspaceDetailErrors.has(detailKey)) {
      installBackParentRetry(wsId, id);
    }
  }
  renderChatSessionId(id);
  void fetchChatRefs(id);
  // Show this session's tasks immediately instead of waiting for the next tick.
  void pollTasks({ liveOnly: true });
  updateComposerMeta();          // 显示当前会话 model · role（缓存/首开/恢复共用）
  els.usageInfo.textContent = "";
  applyStatus("Idle");
  refreshBanner();
  history.replaceState(null, "", "/?session=" + encodeURIComponent(id));
  const cached = state.sessionStates[state.workspace.id + ":" + id];
  if (cached) {
    // 切回缓存过的会话：先恢复视图（立即响应），再拉最新尾部补全——
    // 切走期间会话可能继续产生消息（缓存已过期），必须用最新 history
    // 替换渲染，否则那些消息（snapshot 也被跳过）永远不会显示。
    state.initSource = "restored";
    state.nextBeforeSeq = cached.nextBeforeSeq;
    state.nextOlderSession = cached.nextOlderSession !== undefined ? cached.nextOlderSession : null;
    state.loadingOlder = false;
    state.olderDone = cached.olderDone;
    state.webOlderPages = cached.webOlderPages || [];
    state.webHeadLocations = cached.webHeadLocations || [];
    state.webHeadEntries = cached.webHeadEntries || [];
    state.webGapCursor = cached.webGapCursor !== undefined ? cached.webGapCursor : null;
    state.webGapAnchor = cached.webGapAnchor || null;
    state.acc = newAccumulator();
    els.messages.innerHTML = cached.html;
    syncOlderContinueEntry(false);   // 旧快照里可能残留临时入口
    reattachInFlight(state.acc, cached.streamText);   // 重新绑定缓存里「进行中」的思考/助手/工具卡片，
                                   // 使增量续写而不是新建（防止重复出现多个块）
    // 缓存快照也可能超上限（功能上线前的旧快照）：按这份缓存自己的滚动位置判定
    // 能不能折叠——读者停在历史里时不折，别把正在读的锚点藏走。
    userScrolled = cached.wasAtBottom === false;
    pruneMessages();
    els.messages.scrollTop = cached.scrollTop;
    els.promptInput.value = cached.draft || "";
    state.composerImages = Array.isArray(cached.images) ? cached.images.slice() : [];
    renderComposerImages();
    autosizeInput();
    const cachedStatus = state.lastStatusPayload[wsId + ":" + id];
    if (cachedStatus && cachedStatus.status === "WaitingInput") applyStatus(cachedStatus);
    const m = els.messages;
    const atBottom = m.scrollHeight - m.scrollTop - m.clientHeight <= 4;
    userScrolled = !atBottom;      // 恢复到非底部位置：不自动跟随滚动
    els.jumpBottomBtn.hidden = atBottom;
    openWith(id, true, onReady, wsId, claimed, timeoutMs, true);   // 拉最新尾部替换过期缓存；onReady 在替换渲染完成后触发
  } else {
    // 首次打开：走既有流程（加载历史 + SSE）
    state.initSource = null;
    state.webOlderPages = [];
    state.webHeadLocations = [];
    state.webHeadEntries = [];
    state.webGapCursor = null;
    state.webGapAnchor = null;
    state.nextBeforeSeq = null;
    state.nextOlderSession = null;   // a fresh session starts with no owner
    state.loadingOlder = false;
    state.olderDone = false;
    state.acc = newAccumulator();
    // 清空消息区（jumpBottomBtn 在 messages 外，不受影响）
    els.messages.innerHTML = "";
    els.jumpBottomBtn.hidden = true;
    els.promptInput.value = "";    // 输入框草稿跟随会话：新会话从空开始
    state.composerImages = [];     // 待发送图片同样 per-session，不串到新会话
    renderComposerImages();
    autosizeInput();
    userScrolled = false;          // 打开新会话：恢复自动跟随
    openWith(id, true, onReady, wsId, claimed, timeoutMs, true);   // onReady 在 loadHistory 渲染完成后触发
  }
  syncComposerDraftLock();   // 切回仍在提交图片的会话时恢复原稿锁/提示
  if (!els.sidebar.hidden) renderSidebarTree();   // 更新 .current 高亮（侧边栏可见时）
}

/* 发送 / 取消 / 压缩 */

/* =====================================================================
 * 斜杠命令自动补全菜单（Slack/Discord 风格）
 * 输入框内输入 / 且是命令起始（开头或前面是空白）→ 弹出候选列表；
 * 继续输入按前缀过滤；↑↓ 移动选中、Enter/Tab 填入、Esc/失焦/发送关闭。
 * 填入后走现有 sendPrompt 的斜杠命令处理逻辑（用户补参数回车执行）。
 * ===================================================================*/
const SLASH_COMMANDS = [
  { name: "/compact", desc: "压缩上下文（释放 token）", args: "" },
  { name: "/model", desc: "切换当前会话模型", args: "<profile>" },
  { name: "/rename", desc: "重命名当前会话", args: "<标题>" },
  { name: "/btw", desc: "fork 旁路 subagent 继续探讨", args: "<问题>" },
  { name: "/goal", desc: "查看/设置当前 goal（continue：r/R=回合，t/T 或数字=token（净新增 Token 预算（估算）），k/m/b=千/百万/十亿 token，空=不限）", args: "[set <目标>|pause|resume|clear|continue [10R|10r|100T|100000t|100000|10k|500m|2b]]" },
  { name: "/fork", desc: "从历史消息 fork 出新会话", args: "" },
  { name: "/undo", desc: "撤销最近的文件操作", args: "" },
  { name: "/help", desc: "显示所有命令及用法", args: "[命令]" },
];

const slashMenu = {
  open: false,     // 菜单是否显示
  items: [],       // 当前过滤后的候选（与渲染行一一对应）
  selected: 0,     // 当前选中索引
  mode: "command", // "command" = 命令候选；"profile" = /model 参数补全（profile 候选）
};

/* /model profile 候选缓存：GET /api/models 懒加载一次（Web 端 /model 自动补全）。
   null = 未加载；[] = 已加载（含加载失败退化为空）。 */
let modelProfileCache = null;
let modelProfilePromise = null;

function loadModelProfiles() {
  if (modelProfilePromise) return modelProfilePromise;
  modelProfilePromise = (async () => {
    try {
      const res = await api("/api/models");
      if (!res.ok) throw new Error("HTTP " + res.status);
      const data = await res.json();
      modelProfileCache = Array.isArray(data) ? data : [];
    } catch (e) {
      modelProfileCache = [];   // 加载失败：退化为空列表（菜单不弹，不影响输入）
    }
    return modelProfileCache;
  })();
  return modelProfilePromise;
}

/* 光标前是 /model 参数时返回补全槽位；否则返回 null（命令菜单逻辑）。 */
function slashModelArg() {
  const v = els.promptInput.value;
  const caret = (els.promptInput.selectionStart == null)
    ? v.length : els.promptInput.selectionStart;
  const before = v.slice(0, caret);
  const m = /^\/model[ \t]+(\S*)(?:[ \t]+(\S*))?$/.exec(before);
  if (!m) return null;
  const profile = m[1];
  // 第二槽仅在首 token 是已知完整 profile 时启用，避免把尚未完成的 profile
  // 当作 effort；尾随空格时第二捕获组为空串。
  if (m[2] !== undefined && modelProfileCache && modelProfileCache.includes(profile)) {
    return { slot: "effort", profile, filter: m[2] };
  }
  return { slot: "profile", filter: profile };
}

/* /model 参数补全；候选未加载时先关菜单，加载后按当前输入重开。 */
function updateModelMenu(arg) {
  if (modelProfileCache === null) {
    closeSlashMenu();
    loadModelProfiles().then(() => {
      if (slashModelArg() !== null) updateSlashMenu();
    });
    return;
  }
  const effortItems = ["default", "omit", "none", "low", "medium", "high", "xhigh", "max"];
  const items = arg.slot === "effort"
    ? effortItems.filter((x) => x.startsWith(arg.filter))
    : modelProfileCache.filter((p) => p.startsWith(arg.filter));
  if (!items.length) { closeSlashMenu(); return; }
  slashMenu.mode = arg.slot;
  slashMenu.items = items;
  if (slashMenu.selected >= items.length) slashMenu.selected = 0;
  slashMenu.open = true;
  renderSlashMenu();
}

/* 光标前的「当前词」：以 / 开头且前面是输入框开头或空白 → 返回该词（如 "/com"）；
   否则返回 null（不是命令起始，菜单不应出现）。 */
function currentSlashWord() {
  const v = els.promptInput.value;
  const caret = (els.promptInput.selectionStart == null)
    ? v.length : els.promptInput.selectionStart;
  const before = v.slice(0, caret);
  const m = /(^|\s)(\/[^\s]*)$/.exec(before);
  return m ? m[2] : null;
}

/* input 事件驱动：更新菜单（显示/过滤/关闭）。输入、删除都走这里。
   "/model <参数>"（含 "/model " 尾随空格——currentSlashWord 匹配不到）优先
   走 profile / effort 补全；其余 / 命令走命令候选。 */
function updateSlashMenu() {
  const modelArg = slashModelArg();
  if (modelArg !== null) { updateModelMenu(modelArg); return; }
  const word = currentSlashWord();
  if (word === null) { closeSlashMenu(); return; }
  const items = SLASH_COMMANDS.filter((c) => c.name.startsWith(word));
  if (!items.length) { closeSlashMenu(); return; }   // 无匹配：关闭
  slashMenu.mode = "command";
  slashMenu.items = items;
  if (slashMenu.selected >= items.length) slashMenu.selected = 0;
  slashMenu.open = true;
  renderSlashMenu();
}

function renderSlashMenu() {
  const menu = els.slashMenu;
  if (!menu) return;
  menu.innerHTML = "";
  slashMenu.items.forEach((c, i) => {
    const row = el("div", "slash-item" + (i === slashMenu.selected ? " selected" : ""));
    if (slashMenu.mode === "profile" || slashMenu.mode === "effort") {
      row.append(el("span", "slash-name", c));   // profile / effort 候选
    } else {
      row.append(el("span", "slash-name", c.name), el("span", "slash-desc", c.desc));
      if (c.args) row.append(el("span", "slash-args", c.args));
    }
    // mousedown 阻止默认：菜单项点击不抢走输入框焦点（否则 blur 先关菜单，click 落空）
    row.addEventListener("mousedown", (e) => { if (e.preventDefault) e.preventDefault(); });
    row.addEventListener("click", () => selectSlashItem(i));
    menu.appendChild(row);
  });
  menu.hidden = false;
}

function closeSlashMenu() {
  if (!slashMenu.open) return;
  slashMenu.open = false;
  slashMenu.items = [];
  slashMenu.selected = 0;
  slashMenu.mode = "command";
  if (els.slashMenu) els.slashMenu.hidden = true;
}

/* ↑↓ 移动选中（循环） */
function moveSlashMenu(delta) {
  if (!slashMenu.open || !slashMenu.items.length) return;
  const n = slashMenu.items.length;
  slashMenu.selected = (slashMenu.selected + delta + n) % n;
  renderSlashMenu();
}

/* 选中当前项（Enter/Tab/点击）→ 填入输入框。
   带参数命令填入 "/cmd <占位>" 并选中占位符（输入即覆盖）；无参数命令
   只填 "/cmd"，光标在末尾，用户回车执行（与现有 sendPrompt 衔接）。 */
function acceptSlashMenu() {
  selectSlashItem(slashMenu.selected);
}

function selectSlashItem(i) {
  const c = slashMenu.items[i];
  if (!c) return;
  const inp = els.promptInput;
  if (slashMenu.mode === "profile" || slashMenu.mode === "effort") {
    // 选择任一 /model 补全项后填完整命令并直接发送。
    const arg = slashModelArg();
    inp.value = slashMenu.mode === "effort"
      ? "/model " + arg.profile + " " + c
      : "/model " + c;
    inp.selectionStart = inp.selectionEnd = inp.value.length;
    closeSlashMenu();
    autosizeInput();
    sendPrompt();
    return;
  }
  inp.value = c.args ? c.name + " " + c.args : c.name;
  if (c.args) {
    const at = (c.name + " ").length;   // 光标落在参数占位起始处
    inp.selectionStart = at;
    inp.selectionEnd = inp.value.length;   // 选中占位符：直接输入即覆盖
  } else {
    inp.selectionStart = inp.selectionEnd = inp.value.length;
  }
  closeSlashMenu();
  autosizeInput();
  inp.focus();
}

/* =====================================================================
 * fork 面板：/fork 命令弹出，列出当前会话的历史 turn 边界
 * （GET /api/sessions/{id}/fork-candidates，只列边界消息），↑↓ 选择、
 * Enter/Tab 选中、Esc/失焦关闭；选中 → POST /api/sessions/{id}/fork
 * body {"at": N} 建新会话并打开。面板与 slash 菜单同风格（absolute
 * 定位在 composer 内、选中高亮、mousedown preventDefault 保焦点）。
 * ===================================================================*/
const forkMenu = {
  open: false,     // 面板是否显示
  items: [],       // 候选 [{at, seq, preview}, ...]（与渲染行一一对应）
  selected: 0,     // 当前选中索引
  loading: false,  // 是否正在拉取候选（渲染「加载中…」）
  requestSeq: 0,    // 打开/关闭代次：同一会话重复打开时也丢弃更早候选响应
};

function forkContextCurrent(sid, wsId, epoch) {
  return epoch === sessionOpenEpoch && state.workspace.id === wsId && state.sessionId === sid;
}

async function openForkMenu() {
  if (!state.sessionId) return;
  const sid = state.sessionId;
  const wsId = state.workspace.id;
  const captured = sessionOpenEpoch;
  const requestSeq = ++forkMenu.requestSeq;
  forkMenu.open = true;
  forkMenu.loading = true;
  forkMenu.items = [];
  forkMenu.selected = 0;
  renderForkMenu();
  try {
    const res = await api("/api/sessions/" + encodeURIComponent(sid) + "/fork-candidates");
    if (!forkContextCurrent(sid, wsId, captured) || requestSeq !== forkMenu.requestSeq || !forkMenu.open) return;
    if (res.status === 401 || res.status === 403) { setBanner("⚠ 认证失败：请检查 Token。", true); closeForkMenu(); return; }
    if (res.status === 404 || res.status === 405) { setBanner("⚠ 服务器不支持 fork（需新版后端）", true); closeForkMenu(); return; }
    if (!res.ok) throw new Error("HTTP " + res.status);
    const data = await res.json();
    if (!forkContextCurrent(sid, wsId, captured) || requestSeq !== forkMenu.requestSeq || !forkMenu.open) return;
    forkMenu.items = Array.isArray(data) ? data : [];
    forkMenu.loading = false;
    renderForkMenu();
  } catch (e) {
    if (!forkContextCurrent(sid, wsId, captured) || requestSeq !== forkMenu.requestSeq || !forkMenu.open) return;
    forkMenu.loading = false;
    setBanner("⚠ 加载 fork 候选失败：" + e.message, true);
    closeForkMenu();
  }
}

function closeForkMenu() {
  ++forkMenu.requestSeq;   // 让已发出的 candidates 响应失效（含 blur/Esc/导航关闭）
  if (!forkMenu.open) return;
  forkMenu.open = false;
  forkMenu.items = [];
  forkMenu.selected = 0;
  forkMenu.loading = false;
  if (els.forkMenu) els.forkMenu.hidden = true;
}

function renderForkMenu() {
  const menu = els.forkMenu;
  if (!menu) return;
  menu.innerHTML = "";
  if (forkMenu.loading) {
    menu.appendChild(el("div", "fork-loading", "加载中…"));
    menu.hidden = false;
    return;
  }
  if (!forkMenu.items.length) {
    menu.appendChild(el("div", "fork-empty", "没有可 fork 的边界消息"));
    menu.hidden = false;
    return;
  }
  forkMenu.items.forEach((c, i) => {
    const row = el("div", "fork-item" + (i === forkMenu.selected ? " selected" : ""));
    row.append(
      el("span", "fork-at", c.at != null ? String(c.at) : ""),
      el("span", "fork-preview", truncate(c.preview || "", 60)),
    );
    // mousedown 阻止默认：行点击不抢走输入框焦点（否则 blur 先关面板，click 落空）
    row.addEventListener("mousedown", (e) => { if (e.preventDefault) e.preventDefault(); });
    row.addEventListener("click", () => selectForkItem(i));
    menu.appendChild(row);
  });
  menu.hidden = false;
}

/* ↑↓ 移动选中（循环） */
function moveForkMenu(delta) {
  if (!forkMenu.open || !forkMenu.items.length) return;
  const n = forkMenu.items.length;
  forkMenu.selected = (forkMenu.selected + delta + n) % n;
  renderForkMenu();
}

/* 选中当前项（Enter/Tab/点击）→ POST /fork 建新会话 */
async function selectForkItem(i) {
  const item = forkMenu.items[i];
  if (!item) return;
  const sid = state.sessionId;
  const wsId = state.workspace.id;
  const captured = sessionOpenEpoch;
  const savedItems = forkMenu.items;       // 409 冲突时重开面板保留候选
  const savedSelected = forkMenu.selected;
  closeForkMenu();
  const requestSeq = forkMenu.requestSeq;   // 同一会话重新打开/重选也会取代旧 POST
  try {
    const res = await api("/api/sessions/" + encodeURIComponent(sid) + "/fork",
      { method: "POST", body: JSON.stringify({ at: item.at }) });
    if (!forkContextCurrent(sid, wsId, captured) || requestSeq !== forkMenu.requestSeq) return;
    if (res.status === 401 || res.status === 403) { setBanner("⚠ 认证失败：请检查 Token。", true); return; }
    if (res.status === 409) {
      // 后端拒绝（非边界/越界）：提示原因并重开面板，保留候选供重选
      let msg = "HTTP 409";
      try {
        const d = await res.json();
        if (!forkContextCurrent(sid, wsId, captured) || requestSeq !== forkMenu.requestSeq) return;
        if (d && typeof d.error === "string") msg = d.error;
        else if (d && typeof d.message === "string") msg = d.message;
      } catch (e) { /* 非 JSON 响应：用通用文本 */ }
      setBanner("⚠ " + msg, true);
      forkMenu.items = savedItems;
      forkMenu.selected = savedSelected;
      forkMenu.open = true;
      renderForkMenu();
      return;
    }
    if (!res.ok) throw new Error("HTTP " + res.status);
    const data = await res.json();
    if (!forkContextCurrent(sid, wsId, captured) || requestSeq !== forkMenu.requestSeq) return;
    const id = data && data.id;
    if (!id) throw new Error("响应缺少 id");
    // 成功：清空输入框，打开新会话并刷新侧边栏列表；banner 放最后——
    // openSession 内部会 refreshBanner()（token 就绪时清空横幅），先设会被抹掉
    els.promptInput.value = "";
    autosizeInput();
    openSession(id);
    refreshSessionsForSidebar();
    setBanner("已从历史 fork 出新会话：" + id);
  } catch (e) {
    if (!forkContextCurrent(sid, wsId, captured) || requestSeq !== forkMenu.requestSeq) return;
    setBanner("⚠ fork 失败：" + e.message, true);
  }
}

/* 这次提交要发的 body。1 问：{text, call_id}（点选的是选项 id 原文，否则是
   composer 原文）。多问：{answers:[{id,text}], call_id}——每张卡一个答案，缺
   任何一张都不提交（服务端要求恰好覆盖全部问题 id）。null = 还不该提交。
   只 trim 用来判断是否空白，提交的是原文：输入 " x " 必须命中 " x " 这个
   选项，不能被改写成 "x"（服务端先按原样精确匹配选项 id，再在自由文本回退
   里 trim，所以这里不需要、也不能替它规范化）。 */
function waitingAnswerBody(waiting, optionId) {
  if (waiting.multi) {
    const answers = [];
    for (const question of waiting.questions) {
      const text = waitingCardAnswer(waiting, question);
      if (!text.trim()) return null;
      answers.push({ id: question.id, text });
    }
    return { answers, call_id: waiting.callId };
  }
  const options = questionOptions(waiting.questions[0]);
  // 严格问题（free_text 为假，例如 ACP 权限请求）只能由选项按钮提交；可自由
  // 作答的问题两条路都行：点选提交原样的 id，文本框提交输入的原文。
  const strict = options.length > 0 && !waiting.questions[0].free_text;
  if (strict && typeof optionId !== "string") return null;
  const clicked = typeof optionId === "string";
  // 点选必须是本次提供的 id 之一：绝不 trim、也绝不把问题文本当选项 id
  //（" x " 与 "x" 可能是两个不同的选项）。
  if (clicked && !options.some((option) => option.id === optionId)) return null;
  const raw = clicked ? optionId : els.promptInput.value;
  if (!raw.trim()) return null;
  return { text: raw, call_id: waiting.callId };
}

async function submitWaitingAnswer(optionId) {
  const waiting = state.waitingInput;
  if (!waiting || !waiting.valid || !state.sessionId || state.waitingSubmit) return;
  const body = waitingAnswerBody(waiting, optionId);
  if (!body) return;
  const options = waiting.multi ? [] : questionOptions(waiting.questions[0]);
  const strict = !waiting.multi && options.length > 0 && !waiting.questions[0].free_text;
  const clicked = !waiting.multi && typeof optionId === "string";
  const captured = {
    callId: waiting.callId, body, multi: !!waiting.multi,
    optionId: clicked ? optionId : null, sid: state.sessionId,
    wid: state.workspace.id, epoch: sessionOpenEpoch,
  };
  state.waitingSubmit = captured;
  renderWaitingInput({ status: "WaitingInput", call_id: waiting.callId, questions: waiting.questions });
  els.waitingInputStatus.textContent = "正在提交回答…";
  const stillDisplayed = () => state.sessionId === captured.sid
    && state.workspace.id === captured.wid && sessionOpenEpoch === captured.epoch
    && state.waitingInput && state.waitingInput.callId === captured.callId;
  try {
    const ws = state.workspaces.find((w) => w.id === captured.wid) || state.workspace;
    const res = await apiFor(ws, "/api/sessions/" + encodeURIComponent(captured.sid) + "/prompt",
      { method: "POST", body: JSON.stringify(captured.body) });
    if (!stillDisplayed()) return; // call A 的迟到结果绝不改写或回答 call B
    if (res.status !== 202) {
      const detail = await res.text().catch(() => "");
      if (!stillDisplayed()) return;
      throw new Error("HTTP " + res.status + (detail ? "：" + detail : ""));
    }
    // 保留文本到服务器通过 status 帧确认 Busy/下一次 WaitingInput；不臆造新状态。
    captured.accepted = true;
    els.waitingInputStatus.textContent = "回答已接收，正在继续处理…";
  } catch (e) {
    if (!stillDisplayed()) return;
    els.waitingInputError.textContent = "回答未发送：" + e.message + "。请确认当前问题后重试。";
    els.waitingInputError.hidden = false;
    els.waitingInputStatus.textContent = "仍在等待你的回答。";
  } finally {
    if (!captured.accepted && state.waitingSubmit === captured) state.waitingSubmit = null;
    if (stillDisplayed()) {
      if (!captured.accepted) {
        // 提交失败后问题仍然有效：选项按钮与每张卡的输入框都恢复可编辑——纯
        // 文本卡必须能改写重发，否则「保留答案」只是能原样重发同一条错误答案。
        // （严格问题的 composer 继续不可回答：选项只能走按钮且 id 必须原样。）
        for (const button of els.waitingInputQuestions.querySelectorAll("button")) {
          button.disabled = false;
          if (!captured.multi) button.classList.remove("chosen");
        }
        const waiting = state.waitingInput;
        if (waiting && waiting.cards) {
          for (const question of waiting.questions) {
            const entry = waiting.cards[question.id];
            if (entry && entry.input) entry.input.disabled = false;
          }
        }
      }
      if (captured.multi) {
        // 多问：答案都还在 state 里（卡片内容不被重绘清掉），只重算底部按钮。
        syncWaitingSubmitButton();
      } else {
        els.promptInput.disabled = strict || !!captured.accepted;
        els.sendBtn.disabled = strict || !!captured.accepted;
        els.sendBtn.textContent = captured.accepted
          ? "已回答" : strict ? "请选择选项" : "回答";
      }
    }
  }
}

async function sendPrompt() {
  closeSlashMenu();                    // 发送（按钮/回车）时关闭菜单
  const raw = els.promptInput.value;   // 命令解析用原始输入（/rename 空标题=清除需区分尾部空格）
  const text = raw.trim();
  const pendingImages = (state.composerImages || []).slice();
  if (!state.sessionId) return;
  // 多问的阻塞等待：composer 不作答（它是空的），底部按钮一次提交全部回答。
  if (state.status === "WaitingInput" && state.waitingInput && state.waitingInput.multi) {
    await submitWaitingAnswer();
    return;
  }
  if (!text && !pendingImages.length) return;
  if (state.status === "WaitingInput") {
    // 回答走 call_id，不混入图片；附件留在 composer 不吞掉，待下一轮普通发送。
    if (text) await submitWaitingAnswer();
    return; // 回答必须携带 call_id，失败时也绝不降级成普通 prompt
  }
  if (composerImageReadPending()) { setBanner(IMAGE_READ_HINT); return; }
  if (currentImageLock()) { setBanner(IMAGE_SEND_LOCK_HINT); return; }
  // 斜杠命令：只拦截已知命令（与 TUI 语义一致），未知 /xxx 当普通消息发给模型。
  // 命中命令一律不 POST /prompt。
  if (text === "/compact") {
    // fire-and-forget：compactSession 自带 confirm、提交提示与失败 banner，无需 await
    compactSession();
    els.promptInput.value = "";
    autosizeInput();
    return;
  }
  if (raw === "/help" || raw.startsWith("/help ")) {
    const cmd = raw === "/help" ? "" : raw.slice("/help ".length).trim();
    // 命令详情与 TUI 的 HELP_DETAILS（src/tui.rs）保持同步
    const HELP_DETAILS = {
      compact: "/compact - 压缩上下文（触发上下文压缩），释放 token 继续长对话。\n用法：/compact（无参数）。",
      rename: "/rename <标题> - 重命名当前会话。\n用法：/rename 新标题；/rename（无参数）显示用法；/rename 后只跟空白则清除标题。",
      btw: "/btw <问题> - fork 旁路 subagent 继续探讨。\n用法：/btw 为什么……？\n注意：主会话不受影响，新 subagent 可在侧边栏切换。",
      goal: "/goal [set <目标>|pause|resume|clear|continue [10R|10r|100T|100000t|100000|10k|500m|2b]] - 查看/设置当前 goal。\n用法：/goal（查看）；/goal set <目标>（创建，需无当前 goal 或旧 goal 已完成）；/goal pause|resume|clear（状态操作）；/goal continue [10R|10r|100T|100000t|100000|10k|500m|2b]（arm live continuation: r=自动回合上限（R 同义）；t=token 上限（T 同义，裸数字同义）；k/m/b=十进制千/百万/十亿 token，大小写兼容，无需 t；留空=不限；数量须为正安全整数）。\n预算口径：token 上限是净新增 Token 预算（估算），不重复扣历史上下文，不是 API 账单；余额由后端维护，前端不自行计算。\n注意：goal 每次变化以完整快照追加进会话历史；continue 仅为 live runner 操作，只保存启停记录、重启不恢复授权；模型只能通过 get_goal/update_goal 更新，只有人能创建。",
      fork: "/fork [N] - 从历史消息 fork 出新会话。\n用法：/fork（默认最近完成的回合边界）或 /fork N（从最新往上第 N 个完成的回合边界）。\n注意：网页端 /fork 会弹出面板选择 fork 边界。",
      undo: "/undo - 撤销最近一次文件操作（edit_file / write_file）。\n用法：/undo（无参数）。\n注意：撤销后该操作不可重做；连续 /undo 可逐条向前撤销。",
      help: "/help [命令] - 显示帮助。\n用法：/help（命令列表）或 /help <命令>（如 /help fork）。",
    };
    if (!cmd) {
      // 命令列表较长，走 scrollback Notice（pre-wrap 多行）而非顶部 banner
      appendNotice([
        "/compact - 压缩上下文",
        "/rename <标题> - 重命名会话",
        "/btw <问题> - fork 旁路 subagent",
        "/goal [set <目标>|pause|resume|clear|continue [10R|10r|100T|100000t|100000|10k|500m|2b]] - 当前 goal（r=回合，t/裸数字=token 净新增 Token 预算（估算），大小写兼容，不重复扣历史上下文、不是 API 账单；k/m/b=千/百万/十亿 token；空=不限）",
        "/fork - 从历史消息 fork",
        "/undo - 撤销文件操作",
      ].join("\n"));
    } else if (HELP_DETAILS[cmd]) {
      appendNotice(HELP_DETAILS[cmd]);
    } else {
      setBanner("未知命令：" + cmd + "，可用 /help 查看命令列表", true);
    }
    els.promptInput.value = "";
    autosizeInput();
    return;
  }
  if (raw === "/rename") {
    setBanner("用法：/rename <标题>（留空可清除）");
    return;   // 保留输入框，方便直接补参数
  }
  if (raw === "/model") {
    setBanner("用法：/model <profile> [effort|default|omit]（如 /model chatgpt/sol）");
    return;   // 保留输入框，方便直接补参数
  }
  if (raw.startsWith("/model ")) {
    const args = raw.slice("/model ".length).trim().split(/\s+/).filter(Boolean);
    if (args.length < 1 || args.length > 2) {
      setBanner("用法：/model <profile> [effort|default|omit]（如 /model chatgpt/sol）");
      return;
    }
    const profile = args[0];
    const effort = args.length === 2 ? args[1] : undefined;
    try {
      const body = effort ? { profile, effort } : { profile };
      const res = await api("/api/sessions/" + encodeURIComponent(state.sessionId) + "/model",
        { method: "POST", body: JSON.stringify(body) });
      if (res.status === 401 || res.status === 403) { setBanner("⚠ 认证失败：请检查 Token。", true); return; }
      if (res.status === 404 || res.status === 405) { setBanner("⚠ 服务器不支持 /model", true); return; }
      if (!res.ok) {
        // 400：profile 不存在/解析失败（server 返回纯文本错误）
        const text = await res.text().catch(() => "");
        setBanner("⚠ " + (text || ("HTTP " + res.status)), true);
        return;   // 保留输入框，方便改 profile
      }
      const data = await res.json();
      const model = data && data.model ? data.model : profile;
      // 成功：清空输入框，刷新列表让侧边栏/输入框元信息显示新模型
      els.promptInput.value = "";
      autosizeInput();
      setBanner("已切换到 " + model + (effort ? "（effort: " + effort + "）" : ""));
      refreshSessionsForSidebar();
    } catch (e) {
      setBanner("⚠ 切换模型失败：" + e.message, true);
    }
    return;
  }
  if (raw.startsWith("/rename ")) {
    const title = raw.slice("/rename ".length).trim();
    const cur = (state.lastList || []).find((x) => x.id === state.sessionId);
    if (!cur) {
      setBanner("⚠ 未找到当前会话，无法重命名。", true);
      return;   // 保留输入框
    }
    if (await saveTitle(cur, title)) {
      // 成功：清空输入框；空 title 即清除标题（saveTitle 内部落 null）
      els.promptInput.value = "";
      autosizeInput();
      // 侧边栏靠轮询刷新；聊天标题只在这里重绘，否则 /rename 后一直显示旧名
      renderChatSessionId(state.sessionId);
    }
    // 失败：saveTitle 内部已提示，保留输入框可重试
    return;
  }
  if (raw === "/btw") {
    setBanner("用法：/btw <问题>：从当前会话 fork 一个旁路 subagent 继续探讨");
    return;   // 保留输入框，方便直接补参数
  }
  if (raw.startsWith("/btw ")) {
    const question = raw.slice("/btw ".length).trim();
    if (!question) {
      setBanner("用法：/btw <问题>：从当前会话 fork 一个旁路 subagent 继续探讨");
      return;   // 保留输入框
    }
    try {
      const res = await api("/api/sessions/" + encodeURIComponent(state.sessionId) + "/btw",
        { method: "POST", body: JSON.stringify({ prompt: question }) });
      if (res.status === 401 || res.status === 403) { setBanner("⚠ 认证失败：请检查 Token。", true); return; }
      // 旧 server 无 /btw 端点：404/405 → 明确提示，其余按通用错误处理
      if (res.status === 404 || res.status === 405) { setBanner("⚠ 服务器不支持 /btw", true); return; }
      if (!res.ok) throw new Error("HTTP " + res.status);
      const data = await res.json();
      const id = data && data.id;
      if (!id) throw new Error("响应缺少 id");
      // 成功：清空输入框，拉最新列表让新 subagent 出现在侧边栏树里
      els.promptInput.value = "";
      autosizeInput();
      setBanner("已创建 btw subagent：" + id + "（侧边栏可切换）");
      refreshSessionsForSidebar();
    } catch (e) {
      setBanner("⚠ 创建 btw subagent 失败：" + e.message, true);
    }
    return;
  }
  if (raw === "/goal") {
    // 查看：GET 只读拉取并显示（不 POST /prompt、不本地猜状态）。带 stale
    // guard：期间切换会话/workspace 或被新连接/较新 GET 淘汰的旧请求回调
    // 完全 no-op（不改 banner、不误报无 goal）。当前请求真实失败只提示查询
    // 失败；成功后只读此刻已校验的 state.goalSnapshot（慢 GET 被同连接更新
    // SSE 超越时不能使用过期响应体，必须显示最新状态）。
    const sid = state.sessionId, wid = state.workspace.id, ep = sessionOpenEpoch;
    fetchGoal(sid, wid, ep).then((r) => {
      if (state.sessionId !== sid || state.workspace.id !== wid || sessionOpenEpoch !== ep) return;
      if (!r || r.status === "stale" || r.reqSeq !== state.goalGetSeq) return;
      if (r.status !== "ok") {
        setBanner("⚠ 查询 goal 失败：" + (r.error || "请求失败"), true);
        return;
      }
      const goal = state.goalSnapshot;
      const cont = state.goalContinuation;
      const contText = cont ? goalContinuationSummary(cont) : "";
      if (goal && typeof goal === "object") {
        // /goal 查看的一行契约（objective/status/revision + 续跑全文含预算与
        // 停止原因）不依赖折叠 bar 的可见文案（bar 只显示 objective + 续跑状态）。
        let text = "当前 goal：[" + (goal.status || "?") + "] " + (goal.objective || "")
          + " (rev " + (goal.revision == null ? "?" : goal.revision) + ")";
        if (contText) text += " · " + contText;
        setBanner(text);
      } else if (cont && cont.state !== "off") {
        // 当前无 goal（goal:null 已被本次响应或更新 SSE 确认）；续跑仍非
        // off 时把它的当前状态（预算/停止原因）一并显示。
        setBanner("当前无 goal；" + contText);
      } else {
        setBanner("当前无 goal（创建：/goal set <目标>）");
      }
    });
    return;
  }
  if (raw.startsWith("/goal ")) {
    const rest = raw.slice("/goal ".length).trim();
    const continueMatch = /^continue(?:\s+(.+))?$/.exec(rest);
    const isAction = rest === "pause" || rest === "resume" || rest === "clear" || !!continueMatch;
    const goalUsage = "用法：/goal set <目标>（创建）；/goal pause|resume|clear|continue [10R|10r|100T|100000t|100000|10k|500m|2b]（状态操作；r=自动回合，t/裸数字=token，k/m/b=千/百万/十亿 token（大小写兼容），token 为净新增 Token 预算（估算），不重复扣历史上下文、不是 API 账单，留空=不限）；/goal（查看）";
    if (rest === "set" || (!isAction && !rest.startsWith("set "))) {
      setBanner(goalUsage);
      return;   // 保留输入框
    }
    const action = continueMatch ? "continue" : (isAction ? rest : "set");
    const objective = action === "set" ? rest.slice(4).trim() : "";
    let postBody = null;
    let continueLimitText = "";
    let continueExpect = null;   // 本次命令请求的预算形状（仅用于真实 live 归因）
    if (action === "continue") {
      const arg = continueMatch[1] === undefined ? "" : continueMatch[1].trim();
      if (!arg) {
        postBody = { action: "continue" };               // 留空 = 不限
        continueLimitText = "不限";
        continueExpect = { unit: null, total: null };
      } else {
        // 与后端 GoalContinuationBudget::parse 同口径：后缀大小写兼容
        //（r=回合；t/裸数字=token；k/m/b=十进制千/百万/十亿 token）。
        // JS 数值精度边界仍拒绝不安全整数（> Number.MAX_SAFE_INTEGER）。
        const m = /^([0-9]+)([rRtTkKmMbB]?)$/.exec(arg);
        const suffix = m ? m[2].toLowerCase() : "";
        const multiplier = suffix === "k" ? 1000
          : suffix === "m" ? 1000000
          : suffix === "b" ? 1000000000 : 1;
        const base = m ? Number(m[1]) : NaN;
        const n = base * multiplier;
        if (!m || !Number.isSafeInteger(n) || n <= 0) {
          setBanner("用法：/goal continue [10R|10r|100T|100000t|100000|10k|500m|2b]（r=自动回合，t/裸数字=token，k/m/b=十进制千/百万/十亿 token（大小写兼容），token 预算为净新增 Token 预算（估算），不重复扣历史上下文、不是 API 账单，留空=不限）：参数 `"
            + arg + "` 无效，数量须为正安全整数（后缀不可混用）");
          return;   // 保留输入框，方便直接改参数
        }
        if (suffix === "r") {
          postBody = { action: "continue", turns: n };   // 新字段：自动回合上限
          continueLimitText = "回合上限 " + n;
          continueExpect = { unit: "turns", total: n };
        } else {
          postBody = { action: "continue", budget: n };  // 旧字段：token 上限（t/裸数字/k/m/b 同义）
          continueLimitText = "token 上限 " + n;
          continueExpect = { unit: "tokens", total: n };
        }
      }
    }
    if (action === "set" && !objective) {
      setBanner(goalUsage);
      return;   // 保留输入框
    }
    // POST 前同步捕获三元组与命令身份；URL 只用捕获的 sid。
    // 迟到响应（跨会话/workspace，或同会话已被更新命令取代）必须完全 no-op：
    // 不清输入、不 banner、不刷新 GoalBar、不额外 GET。输入若已被用户改成
    // 新草稿，成功 202 也不得清空它。
    const sid = state.sessionId, wid = state.workspace.id, ep = sessionOpenEpoch;
    const submittedInput = raw;
    const stillCurrent = () =>
      state.sessionId === sid && state.workspace.id === wid && sessionOpenEpoch === ep;
    const cmdSeq = ++state.goalCommandSeq;
    const receipt = action === "continue"
      ? { sid, wid, ep, expect: continueExpect, accepted: false, applied: false }
      : null;
    // 命令开始即挂回执：POST 在途期间真实 live（预算匹配）可先记为 applied，
    // 202 到达后再报告「已接受+已开启」。旧回执/旧命令身份随之作废。
    state.goalContinueReceipt = receipt;
    const isCurrent = () => stillCurrent() && state.goalCommandSeq === cmdSeq;
    try {
      const body = action === "set" ? { action: "set", objective } :
        (action === "continue" ? postBody : { action });
      const res = await api("/api/sessions/" + encodeURIComponent(sid) + "/goal",
        { method: "POST", body: JSON.stringify(body) });
      if (res.status === 401 || res.status === 403) {
        if (!isCurrent()) return;   // 迟到认证错误：完全 no-op
        if (state.goalContinueReceipt === receipt) state.goalContinueReceipt = null;
        setBanner("⚠ 认证失败：请检查 Token。");
        return;
      }
      if (!res.ok) {
        let text = await res.text().catch(() => "");
        if (text) {
          try {
            const parsed = JSON.parse(text);
            if (parsed && typeof parsed === "object") text = parsed.error || parsed.message || text;
          } catch (e) { /* plain text */ }
        }
        if (!isCurrent()) return;   // 迟到 409：完全 no-op（保留当前会话输入/banner/bar）
        if (state.goalContinueReceipt === receipt) state.goalContinueReceipt = null;
        setBanner("⚠ " + (text || ("HTTP " + res.status)), true);
        return;   // 保留输入框
      }
      if (!isCurrent()) return;     // 迟到 202：完全 no-op（不覆盖较新输入/回执/banner）
      if (els.promptInput.value === submittedInput) {
        els.promptInput.value = "";
        autosizeInput();
      }
      // 202 = 已接受（异步应用）；GET/快照/replay 不是命令应用凭证，只有
      // 预算匹配的真实 live 事件才把回执升级为「已开启」；无法归因时只报
      // 请求已接受，GoalBar 独立展示当前状态。
      if (action === "continue") {
        receipt.accepted = true;
        if (receipt.applied && goalContinueReceiptMatches(receipt, state.goalContinuation)) {
          state.goalContinueReceipt = null;
          setBanner("goal continue 已开启：" + goalContinuationSummary(state.goalContinuation));
        } else {
          setBanner("goal continue 请求已接受（已排队，等待会话应用；" + continueLimitText + "）");
        }
      } else {
        state.goalContinueReceipt = null;
        setBanner("goal 请求已接受（" + action + "）");
      }
      fetchGoal(sid, wid, ep);   // 捕获三元组刷新 GoalBar（内部 stale guard；绝不刷新当前会话）
    } catch (e) {
      if (!isCurrent()) return;     // 迟到异常：完全 no-op
      if (state.goalContinueReceipt === receipt) state.goalContinueReceipt = null;
      setBanner("⚠ goal 操作失败：" + e.message, true);
    }
    return;
  }
  if (raw === "/fork") {
    openForkMenu();
    return;   // 保留输入框；面板选中成功后才清空（selectForkItem）
  }
  if (!state.token) { setBanner("⚠ 请先输入 Token。", true); return; }
  // 防御：Finished 会话的按钮/输入框已被 applyStatus 禁用，这里再挡一道，
  // 避免陈旧状态或直接调用时对 finished 会话发出 409
  if (state.status && state.status.startsWith("Finished")) {
    setBanner("⚠ 会话已结束，无法发送消息。", true);
    return;
  }
  const sid = state.sessionId, wid = state.workspace.id, ep = sessionOpenEpoch;
  const stillCurrent = () => state.sessionId === sid
    && state.workspace.id === wid && sessionOpenEpoch === ep;
  // 纯文字路径保持原行为（立即清输入，失败只提示，不引入图片锁）。
  if (!pendingImages.length) {
    // Record the local submission before clearing or awaiting HTTP. This is a
    // composer-only recall source and does not claim server acceptance.
    state.latestLocalPrompts.set(pendingPromptKey(wid, sid), text);
    const record = addPendingPrompt(wid, sid, ep, text);
    els.promptInput.value = "";
    autosizeInput();
    try {
      const res = await apiFor(state.workspaces.find((w) => w.id === wid) || state.workspace,
        "/api/sessions/" + encodeURIComponent(sid) + "/prompt",
        { method: "POST", body: JSON.stringify({ text }) });
      if (res.status === 401 || res.status === 403) {
        discardPendingPrompt(record);
        if (stillCurrent()) setBanner("⚠ 认证失败：请检查 Token。");
        return;
      }
      if (res.status !== 202) throw new Error("HTTP " + res.status);
      if (!stillCurrent()) {
        discardPendingPrompt(record);
        return;
      }
      const records = state.pendingPrompts.get(pendingPromptKey(wid, sid));
      if (records && records.indexOf(record) >= 0) record.accepted = true;
    } catch (e) {
      discardPendingPrompt(record);
      if (stillCurrent()) setBanner("⚠ 发送失败：" + e.message);
    }
    return;
  }
  // 带图提交：原稿保留在 composer，等待 202 期间只锁本会话原稿；失败原封不动。
  const lockKey = imageDraftKey(wid, sid);
  if (imageSendLocks.has(lockKey)) { setBanner(IMAGE_SEND_LOCK_HINT); return; }
  const sendRecord = { wsId: wid, sid, draftText: raw, images: pendingImages };
  imageSendLocks.set(lockKey, sendRecord);
  state.latestLocalPrompts.set(pendingPromptKey(wid, sid), text);
  const record = addPendingPrompt(wid, sid, ep, text);
  renderComposerImages();
  syncComposerDraftLock();
  setBanner(IMAGE_SEND_LOCK_HINT);
  const body = JSON.stringify({
    text,
    images: pendingImages.map((img) => ({ mime: img.mime, data: img.data })),
  });
  try {
    const res = await apiFor(state.workspaces.find((w) => w.id === wid) || state.workspace,
      "/api/sessions/" + encodeURIComponent(sid) + "/prompt",
      { method: "POST", body });
    if (res.status === 401 || res.status === 403) {
      discardPendingPrompt(record);
      finishImageSendFailure(sendRecord, "⚠ 认证失败：请检查 Token。");
      return;
    }
    if (res.status !== 202) {
      const detail = await res.text().catch(() => "");
      const trimmed = String(detail || "").trim().slice(0, 300);
      throw new Error("HTTP " + res.status + (trimmed ? "：" + trimmed : ""));
    }
    if (stillCurrent()) {
      const records = state.pendingPrompts.get(pendingPromptKey(wid, sid));
      if (records && records.indexOf(record) >= 0) record.accepted = true;
    } else {
      discardPendingPrompt(record);
    }
    finishImageSendSuccess(sendRecord);
  } catch (e) {
    discardPendingPrompt(record);
    finishImageSendFailure(sendRecord, "⚠ 发送失败：" + e.message);
  }
}

async function cancelTurn() {
  if (!state.sessionId) return;
  try {
    const res = await api("/api/sessions/" + encodeURIComponent(state.sessionId) + "/cancel",
      { method: "POST" });
    if (!res.ok && res.status !== 202) throw new Error("HTTP " + res.status);
  } catch (e) {
    setBanner("⚠ 取消失败：" + e.message);
  }
}

async function compactSession() {
  if (!state.sessionId) return;
  if (!confirm("确认压缩该会话的上下文？")) return;
  try {
    const res = await api("/api/sessions/" + encodeURIComponent(state.sessionId) + "/compact",
      { method: "POST" });
    if (!res.ok && res.status !== 202) throw new Error("HTTP " + res.status);
    appendNotice("⏳ 压缩请求已提交…");
  } catch (e) {
    setBanner("⚠ 压缩失败：" + e.message);
  }
}

/* =====================================================================
 * GoalBar（紧凑固定一行）：当前会话 goal 的只读投影。更新来源有二，
 * 幂等：SSE GoalUpdated live 事件（runner 持久化后的唯一扇出）与
 * GET /api/sessions/{id}/goal（会话切换/恢复初始化、/goal 操作后刷新）。
 * 人类变更只有一条持久化路径：/goal 命令 → POST /goal → SessionHandle
 * 命令 → runner 持久化 → SSE；本函数从不本地臆造状态。
 *
 * bar 固定单行（任何宽度都不换行）：goal 状态图标 + objective（可省略号）
 * + 续跑状态图标 + 紧凑预算标签（不限 ∞ / 剩余 tokens 或轮），status /
 * criteria / revision / 续跑全文 / 停止原因都不上 bar。点击 bar 展开
 * 它的下一个兄弟节点 #goalPanel，同一份快照的完整详情都在那里。展开状态
 * 只存在于 DOM（panel.hidden + bar 的 aria-expanded）上，所以 SSE/GET 的
 * 每次重绘只换内容、不关面板；换会话或 goal 被清空（renderGoalBar(null)）
 * 才收起。所有文本都走 textContent：goal 内容是 agent 写的，不当 HTML。
 * ===================================================================*/
function normalizeGoalContinuation(raw) {
  if (!raw || typeof raw !== "object") return null;
  const st = raw.state;
  if (st !== "off" && st !== "armed" && st !== "waiting" && st !== "stopped") return null;
  const unit = (raw.unit === "tokens" || raw.unit === "turns") ? raw.unit : null;
  const num = (v) => (typeof v === "number" && Number.isFinite(v) && v >= 0) ? v : null;
  const reason = (typeof raw.reason === "string" && raw.reason.trim()) ? raw.reason.trim() : null;
  return { state: st, unit, total: num(raw.total), remaining: num(raw.remaining), reason };
}

function goalContinuationStateLabel(st) {
  if (st === "off") return "关（off）";
  if (st === "armed") return "已开启（armed）";
  if (st === "waiting") return "等待后台（waiting）";
  if (st === "stopped") return "已停止（stopped）";
  return st || "?";
}

function goalContinuationBudgetText(c) {
  const unitLabel = c.unit === "turns" ? "回合"
    : (c.unit === "tokens" ? "tokens（净新增 Token 预算（估算））" : "");
  const suffix = unitLabel ? " " + unitLabel : "";
  const total = c.total, remaining = c.remaining;
  if (total == null && remaining == null) return "不限";
  if (remaining != null && total != null) return "余额 " + remaining + " / 总量 " + total + suffix;
  if (total != null) return "总量 " + total + suffix;
  return "余额 " + remaining + suffix;
}

/* 与后端 GoalContinuation::describe() 同口径的一行英文描述（历史
   goal_continuation 条目按审计行显示，绝不回退成未知 JSON）。 */
function goalContinuationDescribe(c) {
  if (!c) return "unknown";
  const budget = (c.unit != null && c.total != null && c.remaining != null)
    ? c.unit + " " + c.remaining + "/" + c.total
    : (c.unit != null && c.total != null) ? c.unit + " " + c.total : "unlimited";
  if (c.state === "off") return "off";
  if (c.state === "armed") return "armed (" + budget + ")";
  if (c.state === "waiting") return "waiting for background work (" + budget + ")";
  if (c.state === "stopped") {
    return "stopped: " + (c.reason || "stopped") + " (" + budget + ")";
  }
  return c.state;
}

/* 展开面板与 /goal 回执共用同一份续跑全文：关 / 已开启 / 等待后台 / 已停止
   + 预算余额/总量及单位或不限 + 停止原因。 */
function goalContinuationSummary(c) {
  if (!c) return "";
  let s = "续跑：" + goalContinuationStateLabel(c.state);
  if (c.state !== "off") {
    s += " · 预算 " + goalContinuationBudgetText(c);
    if (c.state === "stopped" && c.reason) s += " · 原因：" + c.reason;
  }
  return s;
}

/* 折叠的 GoalBar 固定单行：行首图标表达 goal 状态
   （▶ active / ⏸ paused / ⛔ blocked / ✓ completed / ○ 无目标），中间是
   objective（可省略号截断），末尾是续跑状态图标
   （● armed / ⏳ waiting / ⏹ stopped / ◦ off）+ 紧凑预算标签
   （不限 ∞；有限预算只显示剩余：tokens 如 12k、turns 如 3轮）。off 没有
   预算标签。图标与预算标签的可读语义走 aria-label/title（预算标签含完整
   continuation 状态/余额/总量/单位/停止原因），完整详情也在展开面板里。 */
function goalStatusIcon(st) {
  if (st === "active") return "▶";
  if (st === "paused") return "⏸";
  if (st === "blocked") return "⛔";
  if (st === "completed") return "✓";
  return "○";                       // 无 goal
}

function goalStatusBarText(st) {
  if (st == null) return "无目标";
  if (st === "active") return "目标状态：进行中（active）";
  if (st === "paused") return "目标状态：已暂停（paused）";
  if (st === "blocked") return "目标状态：受阻（blocked）";
  if (st === "completed") return "目标状态：已完成（completed）";
  return "目标状态：" + st;
}

/* 续跑状态图标（状态可识别性保留；预算标签紧跟其后）。 */
function goalContinuationIcon(c) {
  if (!c) return "";
  if (c.state === "armed") return "●";
  if (c.state === "waiting") return "⏳";
  if (c.state === "stopped") return "⏹";
  return "◦";                       // off（未开启）
}

function goalContinuationBarText(c) {
  if (!c) return "";
  return "续跑：" + goalContinuationStateLabel(c.state);
}

/* 紧凑数字：tokens 上 12k / 1.5m / 2b 的十进制缩写；轮次/小数字保持原值。 */
function goalContinuationCompactCount(n) {
  if (!(typeof n === "number" && Number.isFinite(n) && n >= 0)) return "?";
  if (n < 1000) return String(n);
  const scales = [[1e9, "b"], [1e6, "m"], [1e3, "k"]];
  for (const [factor, suffix] of scales) {
    if (n >= factor) {
      const value = Math.round((n / factor) * 10) / 10;
      return value + suffix;
    }
  }
  return String(n);
}

/* 折叠栏末尾的紧凑预算标签：不限 → ∞；有限预算只显示「剩余」（remaining，
   缺失时才退回 total）。可见短标签按后端 unit 区分：tokens → "12k"/"0"/
   "1.5k"（不带后缀），turns → "3轮"（中文轮单位）。完整单位、余额/总量、
   状态与停止原因在 budget 的 aria-label/title（goalContinuationSummary）
   与展开面板里。off 没有预算，返回空串。 */
function goalContinuationBudgetBadge(c) {
  if (!c || c.state === "off") return "";
  const total = c.total, remaining = c.remaining;
  if (total == null && remaining == null) return "∞";
  const value = remaining != null ? remaining : total;
  const suffix = c.unit === "turns" ? "轮" : "";
  return goalContinuationCompactCount(value) + suffix;
}

/* 预算标签的 title/aria-label：悬浮剩余预算标签本身即可看到完整续跑详情
   （状态 + 余额/总量/单位或不限 + 停止原因），与展开面板和 /goal 回执共用
   同一份 goalContinuationSummary 文案；可见短标签不变，长文案只放 aria/title。 */
function goalContinuationBudgetLabel(c) {
  return goalContinuationSummary(c);
}

/* 只有真实 live GoalContinuation 才可能作为本次 /goal continue 的
   「已应用」凭证，且预算形状必须与命令请求一致（无法归因就不宣称）。
   有限额度还必须是完整新额度（remaining === total）：旧授权扣减后的
   live（如 3/10→2/10）与命令形状相同，无协议 nonce 无法逐事件区分，
   不完整时只报已接受，绝不误报新授权已开启；GoalBar 仍独立刷新。
   无限额行为不变。GET / 快照 / replay 只能独立刷新 GoalBar 的当前状态，
   绝不当凭证。 */
function goalContinueReceiptMatches(r, c) {
  if (!r || !r.expect) return false;
  if (c.state !== "armed" && c.state !== "waiting") return false;
  if (r.expect.unit === null) return c.unit === null && c.total === null;
  return c.unit === r.expect.unit && c.total === r.expect.total
    && c.remaining === c.total;
}

function noteGoalContinuationReceipt(c, source) {
  const r = state.goalContinueReceipt;
  if (!r) return;
  if (r.sid !== state.sessionId || r.wid !== state.workspace.id || r.ep !== sessionOpenEpoch) {
    state.goalContinueReceipt = null;
    return;
  }
  if (source !== "live") return;   // 仅真实 live 事件可归因；get/快照/replay 不宣称
  if (!goalContinueReceiptMatches(r, c)) return;
  r.applied = true;
  if (!r.accepted) return;         // 等 202 回执再报告已接受+已开启
  state.goalContinueReceipt = null;
  setBanner("goal continue 已开启：" + goalContinuationSummary(c));
}

/* 应用一份续跑状态（GET /goal.continuation 或 SSE GoalContinuation 直传对象）。
   invalid 对象直接丢弃：旧服务/坏数据绝不误报成 off/stopped。

   时序只认连接/请求代次，不比较状态内容猜新旧：
   - live/resync 写入记在当前连接代次（goalContLiveConn）；
   - 同一连接上的「早期快照」/ replay 基线，若 live 已在本连接写过，
     直接丢弃（不能覆盖更新的 live）；
   - 新连接代次（state.sse.gen 递增）上的 snapshot/replay 可以覆盖旧连接
     缓存（例如旧 armed → 新 stopped）；
   - get 由 fetchGoal 的最新请求身份 + 字段版本守卫单独裁决。 */
function applyGoalContinuation(raw, source) {
  const c = normalizeGoalContinuation(raw);
  if (!c) return false;
  const src = source || "live";
  const baseline = src === "snapshot" || src === "replay";
  const gen = state.sse.gen;
  if (baseline && state.goalContLiveConn === gen) return false;
  if (!baseline && src !== "get") state.goalContLiveConn = gen;
  state.goalContinuation = c;
  state.goalContVersion++;
  renderGoalBarView();
  noteGoalContinuationReceipt(c, src);
  return true;
}

/* 新连接基线（bootstrap / 早期 snapshot）缺少可用 continuation 基线时：
   该连接必须有自己的当前 GET /goal——不因缓存为 null 或旧 GET 在途而跳过。
   goalConn 只在 fetchGoal 发起时写入（连接代次归属），旧请求的响应由
   goalGetSeq（最新请求身份）+ 字段版本守卫丢弃，绝不被标成新代次。 */
function ensureGoalGet(id, wsId, epoch) {
  if (state.goalConn === state.sse.gen) return;
  void fetchGoal(id, wsId, epoch);
}

function goalPanelRow(label, text) {
  const row = document.createElement("div");
  row.className = "goal-panel-row";
  const head = document.createElement("div");
  head.className = "goal-panel-label";
  head.textContent = label;
  const body = document.createElement("div");
  body.textContent = text;
  row.append(head, body);
  return row;
}

/* 列表项（success_criteria / evidence）：label 一次，条目各占一行。 */
function goalPanelList(label, items) {
  const row = document.createElement("div");
  row.className = "goal-panel-row";
  const head = document.createElement("div");
  head.className = "goal-panel-label";
  head.textContent = label;
  row.append(head);
  for (const item of items) {
    const line = document.createElement("div");
    line.className = "goal-panel-item";
    line.textContent = "· " + item;
    row.append(line);
  }
  return row;
}

function setGoalPanelOpen(open) {
  const bar = els.goalBar, panel = els.goalPanel;
  if (!bar || !panel) return;
  const next = !!open && !bar.hidden;
  panel.hidden = !next;
  bar.classList.toggle("open", next);
  bar.setAttribute("aria-expanded", next ? "true" : "false");
}

function toggleGoalPanel() {
  setGoalPanelOpen(!!(els.goalPanel && els.goalPanel.hidden));
}

function renderGoalPanel(goal) {
  const panel = els.goalPanel;
  if (!panel) return;
  const g = (goal && typeof goal === "object") ? goal : null;
  const text = (v) => (typeof v === "string" ? v.trim() : "");
  const items = (a) => (Array.isArray(a) ? a.map((x) => text(x)).filter(Boolean) : []);
  const rows = [];
  if (g) {
    const objective = text(g.objective);
    if (objective) rows.push(goalPanelRow("目标", objective));
    const progress = text(g.progress);
    if (progress) rows.push(goalPanelRow("进度", progress));   // agent 最近一次 progress 全文
    const blocked = text(g.blocked_reason);
    if (blocked) {
      const row = goalPanelRow("受阻", blocked);
      row.classList.add("goal-panel-blocked");   // 复用 --status-red，不新增颜色
      rows.push(row);
    }
  }
  const cont = state.goalContinuation;
  if (cont) {
    const row = goalPanelRow("续跑", goalContinuationSummary(cont));
    row.classList.add("goal-panel-cont");
    row.setAttribute("data-cont-state", cont.state);
    rows.push(row);
  }
  if (g) {
    const criteria = items(g.success_criteria);
    if (criteria.length) rows.push(goalPanelList("验收标准", criteria));
    const evidence = items(g.evidence);      // 完成时才有
    if (evidence.length) rows.push(goalPanelList("证据", evidence));
  }
  const nodes = rows.slice();
  if (g) {
    const foot = document.createElement("div");
    foot.className = "goal-panel-foot";
    foot.textContent = (g.id || "?") + " · rev " + (g.revision == null ? "?" : g.revision)
      + " · " + (g.status || "?");
    nodes.push(foot);
  }
  panel.replaceChildren(...nodes);
}

function renderGoalBarView() {
  const bar = els.goalBar;
  if (!bar) return;
  const goal = (state.goalSnapshot && typeof state.goalSnapshot === "object")
    ? state.goalSnapshot : null;
  const cont = state.goalContinuation;
  // 无 goal 但续跑仍是 armed/waiting/stopped 时必须可见（面板里的状态/停止
  // 原因不能无处可达）；off/未知且无 goal 才隐藏。目标被清空（goal:null）
  // 不再吞掉续跑状态。
  if (!goal && !(cont && cont.state !== "off")) {
    bar.hidden = true;
    bar.textContent = "";
    bar.title = "";
    setGoalPanelOpen(false);
    if (els.goalPanel) els.goalPanel.textContent = "";
    return;
  }
  bar.replaceChildren();
  // 折叠栏固定单行：goal 状态图标在行首；objective 占中间并可省略号截断
  // （绝不撑高）；末尾是续跑状态图标 + 紧凑预算标签（只显示剩余预算或 ∞，
  // 不换行也不被 objective 挤掉）。续跑全文/停止原因仍只在展开面板/tooltip。
  const stateSt = goal ? goal.status : null;
  const stateText = goalStatusBarText(stateSt);
  const main = document.createElement("span");
  main.className = "goal-bar-main";
  const stateEl = document.createElement("span");
  stateEl.className = "goal-bar-state";
  stateEl.setAttribute("role", "img");
  stateEl.setAttribute("aria-label", stateText);
  stateEl.title = stateText;
  stateEl.textContent = goalStatusIcon(stateSt);
  main.appendChild(stateEl);
  if (goal) {
    main.appendChild(document.createTextNode(" "));
    const objectiveEl = document.createElement("span");
    objectiveEl.className = "goal-bar-objective";
    objectiveEl.textContent = goal.objective || "";
    main.appendChild(objectiveEl);
  }
  if (cont) {
    main.appendChild(document.createTextNode(" "));
    const tail = document.createElement("span");
    tail.className = "goal-bar-tail";
    const contLabel = goalContinuationBarText(cont);
    const contEl = document.createElement("span");
    contEl.className = "goal-bar-cont";
    contEl.setAttribute("role", "img");
    contEl.setAttribute("aria-label", contLabel);
    contEl.title = contLabel;
    contEl.textContent = goalContinuationIcon(cont);
    tail.appendChild(contEl);
    const budgetText = goalContinuationBudgetBadge(cont);
    if (budgetText) {
      tail.appendChild(document.createTextNode(" "));
      const budgetEl = document.createElement("span");
      budgetEl.className = "goal-bar-budget";
      const budgetLabel = goalContinuationBudgetLabel(cont);
      budgetEl.setAttribute("role", "img");
      budgetEl.setAttribute("aria-label", budgetLabel);
      budgetEl.title = budgetLabel;
      budgetEl.textContent = budgetText;
      tail.appendChild(budgetEl);
    }
    main.appendChild(tail);
  }
  bar.appendChild(main);
  // tooltip 仍可看完整 objective + 状态 + 续跑全文（预算/停止原因）。
  const contText = cont ? goalContinuationSummary(cont) : "";
  const titleParts = [];
  if (goal) {
    titleParts.push(stateText);
    if (goal.objective) titleParts.push(goal.objective);
  } else {
    titleParts.push("无目标");
  }
  if (contText) titleParts.push(contText);
  bar.title = titleParts.join(" · ");
  bar.hidden = false;
  renderGoalPanel(goal);                      // 面板内容跟着重绘；开/关状态不在这里改
}

function renderGoalBar(goal, preserveContinuation) {
  const bar = els.goalBar;
  if (!bar) return;
  if (!goal || typeof goal !== "object") {
    state.goalSnapshot = null;
    if (!preserveContinuation) {
      state.goalContinuation = null;
      state.goalContVersion++;
      state.goalContinueReceipt = null;
      state.goalConn = -1;
      state.goalLiveConn = -1;
      state.goalContLiveConn = -1;
    }
    state.goalVersion++;
    renderGoalBarView();                      // 续跑仍非 off 时显示续跑条；否则隐藏并收起面板
    return;
  }
  state.goalSnapshot = goal;
  state.goalVersion++;
  renderGoalBarView();
}

/* bar 的交互（点击 / Enter / Space 切换面板；keydown 只认这两个键，
   Space 要 preventDefault，否则页面跟着滚动）。 */
if (els.goalBar) {
  els.goalBar.addEventListener("click", () => toggleGoalPanel());
  els.goalBar.addEventListener("keydown", (ev) => {
    if (ev.key !== "Enter" && ev.key !== " " && ev.key !== "Spacebar") return;
    ev.preventDefault();
    toggleGoalPanel();
  });
}

async function fetchGoal(id, wsId, epoch) {
  // Stale guard: capture the (session, workspace, epoch) triple and verify
  // it AFTER every await — a delayed response from an old session must
  // never paint over the new session's GoalBar.
  // 时序：最新 GET 请求身份（goalGetSeq）+ 字段版本守卫。请求身份在发起
  // 时写下（旧响应即使迟到也绝不能顶替更新请求或把自己标成新连接代次）；
  // goalConn 也在发起时记录，仅用于判断当前连接是否已有自己的 GET。
  // 返回值：{status:"ok"|"error"|"stale", reqSeq, goal?, hasGoal?, error?}；
  // 后台刷新忽略返回值（失败不刷 banner），显式 /goal 查询据此区分旧请求
  // 淘汰（no-op）、当前请求失败（提示查询失败）与成功确认 goal:null。
  const sid = (id !== undefined) ? id : state.sessionId;
  if (!sid) return { status: "stale", reqSeq: state.goalGetSeq };
  const wid = (wsId !== undefined) ? wsId : state.workspace.id;
  const ep = (epoch !== undefined) ? epoch : sessionOpenEpoch;
  if (state.sessionId !== sid || state.workspace.id !== wid || ep !== sessionOpenEpoch) {
    return { status: "stale", reqSeq: state.goalGetSeq };   // 只属于其捕获的上下文
  }
  const reqSeq = ++state.goalGetSeq;
  state.goalConn = state.sse.gen;
  const startGoalVer = state.goalVersion;
  const startContVer = state.goalContVersion;
  const stale = () => state.sessionId !== sid || state.workspace.id !== wid
    || ep !== sessionOpenEpoch || reqSeq !== state.goalGetSeq;
  const outcome = (status, extra) => Object.assign({ status, reqSeq }, extra || {});
  try {
    const res = await api("/api/sessions/" + encodeURIComponent(sid) + "/goal");
    if (stale()) return outcome("stale");
    if (!res.ok) return outcome("error", { error: "HTTP " + res.status });
    let data;
    try {
      data = await res.json();
    } catch (e) {
      return stale() ? outcome("stale") : outcome("error", { error: "响应解析失败" });
    }
    if (stale()) return outcome("stale");
    if (!data || typeof data !== "object" || Array.isArray(data)) {
      return outcome("error", { error: "响应无效" });
    }
    const hasGoal = Object.prototype.hasOwnProperty.call(data, "goal");
    if (!hasGoal) return outcome("error", { error: "响应缺少 goal" });
    const hasCont = Object.prototype.hasOwnProperty.call(data, "continuation");
    // 两个字段的守卫在应用任何内容前一次性判定：应用 goal（即使 goal:null）
    // 会推进 goalVersion，但绝不能因此吞掉同一响应里合法的 continuation
    // （例如 goal:null + continuation.stopped 必须能显示停止原因）。
    const goalFresh = state.goalVersion === startGoalVer;
    const contFresh = state.goalContVersion === startContVer;
    if (hasGoal && goalFresh) renderGoalBar(data.goal, true);
    // continuation 只在字段存在时应用：旧服务没有该字段 → 保持未知（不误报 off）。
    // 慢 GET 期间若有任何较新的 continuation 变更（SSE/快照），丢弃 get 值。
    if (hasCont && contFresh) applyGoalContinuation(data.continuation, "get");
    return outcome("ok");
  } catch (e) {
    // 后台刷新失败静默；显式查询由调用方按 error 提示。
    return stale() ? outcome("stale") : outcome("error", {
      error: (e && e.message) ? e.message : "网络错误",
    });
  }
}

/* 输入框自动增高 */
function autosizeInput() {
  const t = els.promptInput;
  t.style.height = "auto";
  t.style.height = Math.min(t.scrollHeight, 160) + "px";
}

/* =====================================================================
 * Composer 图片附件（本地选择 / 截图粘贴 / 预览移除 / 校验）
 * 仅保存在内存 state.composerImages（随会话视图缓存切换），绝不写
 * localStorage；预览只用 data URL，提交时发送纯 base64。
 * ===================================================================*/
const COMPOSER_IMAGE_MAX = 4;
const COMPOSER_IMAGE_MAX_BYTES = 10 * 1024 * 1024;
const COMPOSER_IMAGE_MAX_SIDE = 12000;
const COMPOSER_IMAGE_MAX_PIXELS = 16000000;
const COMPOSER_IMAGE_MIMES = ["image/png", "image/jpeg", "image/webp", "image/gif"];
const IMAGE_SEND_LOCK_HINT = "图片发送中，请稍候…";
const IMAGE_READ_HINT = "图片读取中，请稍候…";
const imageSendLocks = new Map();    // wsId:sid -> 提交中的原稿记录（仅锁该会话）
const composerReadQueues = new Map(); // wsId:sid:epoch -> {count, tail} 读取串行化
let imagePickerTarget = null;        // 打开文件选择器时绑定的 ws/session/epoch

function composerOwner() {
  return { wsId: state.workspace.id, sid: state.sessionId, epoch: sessionOpenEpoch };
}
function composerOwnerCurrent(o) {
  return !!o && !!state.workspace && state.sessionId === o.sid
    && state.workspace.id === o.wsId && sessionOpenEpoch === o.epoch;
}
function imageDraftKey(wsId, sid) { return wsId + ":" + sid; }
function currentImageLock() {
  if (!state.workspace || !state.sessionId) return null;
  return imageSendLocks.get(imageDraftKey(state.workspace.id, state.sessionId)) || null;
}
function readQueueKey(o) { return o.wsId + ":" + o.sid + ":" + o.epoch; }
function composerImageReadPending() {
  if (!state.workspace || !state.sessionId) return false;
  const q = composerReadQueues.get(readQueueKey(composerOwner()));
  return !!q && q.count > 0;
}

function syncComposerDraftLock() {
  const locked = !!currentImageLock();
  const reading = composerImageReadPending();
  const waiting = state.status === "WaitingInput";
  const finished = !!state.status && state.status.startsWith("Finished");
  if (els.imageBtn) els.imageBtn.disabled = finished || locked || reading;
  if (locked && els.banner && els.banner.hidden) setBanner(IMAGE_SEND_LOCK_HINT);
  if (waiting) return;   // 等待回答的输入/按钮由 waiting 面板管理，不受图片锁影响
  if (els.promptInput) els.promptInput.disabled = finished || locked || !!state.waitingSubmit;
  if (els.sendBtn) {
    els.sendBtn.disabled = finished || locked || reading || !!state.waitingSubmit;
  }
}

function updateComposerReadUi() {
  syncComposerDraftLock();
  if (els.composerAttachments && !els.composerAttachments.hidden) renderComposerImages();
  const reading = composerImageReadPending();
  if (reading) {
    if (els.bannerText && els.bannerText.textContent !== IMAGE_READ_HINT) setBanner(IMAGE_READ_HINT);
  } else if (els.bannerText && els.bannerText.textContent === IMAGE_READ_HINT) {
    setBanner("");
  }
}
function clearImageLockHint() {
  if (els.bannerText && els.bannerText.textContent === IMAGE_SEND_LOCK_HINT) setBanner("");
}

function readU16BE(b, o) { return (b[o] << 8) | b[o + 1]; }
function readU16LE(b, o) { return b[o] | (b[o + 1] << 8); }
function readU24LE(b, o) { return b[o] | (b[o + 1] << 8) | (b[o + 2] << 16); }
function readU32BE(b, o) { return ((b[o] << 24) | (b[o + 1] << 16) | (b[o + 2] << 8) | b[o + 3]) >>> 0; }

/* 从文件头取 {mime,width,height}：尺寸上限在 decode 之前就拦下，避免为
   超大图分配解码内存；decoded 之后还会实际 decode 验证破图。 */
function inspectImageBytes(b) {
  if (!b || b.length < 10) return null;
  if (b.length >= 24 && b[0] === 0x89 && b[1] === 0x50 && b[2] === 0x4e && b[3] === 0x47
      && b[4] === 0x0d && b[5] === 0x0a && b[6] === 0x1a && b[7] === 0x0a
      && b[12] === 0x49 && b[13] === 0x48 && b[14] === 0x44 && b[15] === 0x52) {
    return { mime: "image/png", width: readU32BE(b, 16), height: readU32BE(b, 20) };
  }
  if (b[0] === 0x47 && b[1] === 0x49 && b[2] === 0x46 && b[3] === 0x38
      && (b[4] === 0x37 || b[4] === 0x39) && b[5] === 0x61) {
    return { mime: "image/gif", width: readU16LE(b, 6), height: readU16LE(b, 8) };
  }
  if (b.length >= 30 && b[0] === 0x52 && b[1] === 0x49 && b[2] === 0x46 && b[3] === 0x46
      && b[8] === 0x57 && b[9] === 0x45 && b[10] === 0x42 && b[11] === 0x50) {
    const tag = String.fromCharCode(b[12], b[13], b[14], b[15]);
    if (tag === "VP8X") return { mime: "image/webp", width: 1 + readU24LE(b, 24), height: 1 + readU24LE(b, 27) };
    if (tag === "VP8L" && b[20] === 0x2f) {
      const bits = (b[21] | (b[22] << 8) | (b[23] << 16) | (b[24] << 24)) >>> 0;
      return { mime: "image/webp", width: (bits & 0x3fff) + 1, height: ((bits >>> 14) & 0x3fff) + 1 };
    }
    if (tag === "VP8 " && b[23] === 0x9d && b[24] === 0x01 && b[25] === 0x2a) {
      return { mime: "image/webp", width: readU16LE(b, 26) & 0x3fff, height: readU16LE(b, 28) & 0x3fff };
    }
    return null;
  }
  if (b[0] === 0xff && b[1] === 0xd8) {
    let off = 2;
    while (off + 4 <= b.length) {
      if (b[off] !== 0xff) { off++; continue; }
      while (off < b.length && b[off] === 0xff) off++;
      if (off >= b.length) break;
      const marker = b[off++];
      if (marker === 0xd8 || marker === 0x01 || (marker >= 0xd0 && marker <= 0xd7)) continue;
      if (marker === 0xd9 || marker === 0xda) break;
      if (off + 2 > b.length) break;
      const segLen = readU16BE(b, off);
      if (segLen < 2) break;
      if ((marker >= 0xc0 && marker <= 0xc3) || (marker >= 0xc5 && marker <= 0xc7)
          || (marker >= 0xc9 && marker <= 0xcb) || (marker >= 0xcd && marker <= 0xcf)) {
        if (segLen < 7 || off + 7 > b.length) break;
        return { mime: "image/jpeg", height: readU16BE(b, off + 3), width: readU16BE(b, off + 5) };
      }
      off += segLen;
    }
    return null;
  }
  return null;
}

function readImageFileBytes(file) {
  if (file && typeof file.arrayBuffer === "function") {
    return file.arrayBuffer().then((buf) => new Uint8Array(buf));
  }
  return new Promise((resolve, reject) => {
    if (typeof FileReader !== "function") { reject(new Error("no reader")); return; }
    const reader = new FileReader();
    reader.onload = () => resolve(new Uint8Array(reader.result));
    reader.onerror = () => reject(reader.error || new Error("read failed"));
    reader.readAsArrayBuffer(file);
  });
}

function bytesToBase64(bytes) {
  let binary = "";
  const chunk = 0x8000;
  for (let i = 0; i < bytes.length; i += chunk) {
    binary += String.fromCharCode.apply(null, bytes.subarray(i, i + chunk));
  }
  return btoa(binary);
}

async function imageDecodes(bytes, mime, data) {
  if (typeof createImageBitmap === "function") {
    try {
      const bmp = await createImageBitmap(new Blob([bytes], { type: mime }));
      const ok = !!bmp && bmp.width > 0 && bmp.height > 0
        && bmp.width <= COMPOSER_IMAGE_MAX_SIDE && bmp.height <= COMPOSER_IMAGE_MAX_SIDE
        && bmp.width * bmp.height <= COMPOSER_IMAGE_MAX_PIXELS;
      if (bmp && typeof bmp.close === "function") bmp.close();
      return ok;
    } catch (_e) {
      return false;
    }
  }
  return new Promise((resolve) => {
    if (typeof Image !== "function") { resolve(false); return; }
    const img = new Image();
    img.onload = () => resolve(img.naturalWidth > 0 && img.naturalHeight > 0
      && img.naturalWidth <= COMPOSER_IMAGE_MAX_SIDE && img.naturalHeight <= COMPOSER_IMAGE_MAX_SIDE
      && img.naturalWidth * img.naturalHeight <= COMPOSER_IMAGE_MAX_PIXELS);
    img.onerror = () => resolve(false);
    img.src = "data:" + mime + ";base64," + data;
  });
}

async function processComposerImageFiles(files, owner) {
  for (const file of files) {
    if (!composerOwnerCurrent(owner)) return;
    if (imageSendLocks.has(imageDraftKey(owner.wsId, owner.sid))) {
      setBanner(IMAGE_SEND_LOCK_HINT);
      return;
    }
    if (state.composerImages.length >= COMPOSER_IMAGE_MAX) {
      setBanner("⚠ 最多添加 4 张图片", true);
      break;
    }
    if (typeof file.size === "number" && file.size > COMPOSER_IMAGE_MAX_BYTES) {
      setBanner("⚠ 单张图片不能超过 10 MiB", true);
      continue;
    }
    try {
      const bytes = await readImageFileBytes(file);
      if (!composerOwnerCurrent(owner)) return;
      const info = inspectImageBytes(bytes);
      if (!info || !COMPOSER_IMAGE_MIMES.includes(info.mime)) {
        setBanner("⚠ 仅支持 PNG/JPEG/WebP/GIF 图片", true);
        continue;
      }
      if (!info.width || !info.height || info.width > COMPOSER_IMAGE_MAX_SIDE
          || info.height > COMPOSER_IMAGE_MAX_SIDE
          || info.width * info.height > COMPOSER_IMAGE_MAX_PIXELS) {
        setBanner("⚠ 图片尺寸超过限制（边长 ≤12000，总像素 ≤16000000）", true);
        continue;
      }
      if (bytes.length > COMPOSER_IMAGE_MAX_BYTES) {
        setBanner("⚠ 单张图片不能超过 10 MiB", true);
        continue;
      }
      const used = state.composerImages.reduce((n, img) => n + (img.bytes || 0), 0);
      if (used + bytes.length > COMPOSER_IMAGE_MAX_BYTES) {
        setBanner("⚠ 图片总大小不能超过 10 MiB", true);
        continue;
      }
      const data = bytesToBase64(bytes);
      if (!(await imageDecodes(bytes, info.mime, data))) {
        if (!composerOwnerCurrent(owner)) return;
        setBanner("⚠ 图片无法解码或已损坏", true);
        continue;
      }
      if (!composerOwnerCurrent(owner)) return;
      if (state.composerImages.length >= COMPOSER_IMAGE_MAX) {
        setBanner("⚠ 最多添加 4 张图片", true);
        break;
      }
      const usedNow = state.composerImages.reduce((n, img) => n + (img.bytes || 0), 0);
      if (usedNow + bytes.length > COMPOSER_IMAGE_MAX_BYTES) {
        setBanner("⚠ 图片总大小不能超过 10 MiB", true);
        continue;
      }
      const att = {
        name: typeof file.name === "string" && file.name ? file.name : "image-" + info.mime.split("/")[1],
        mime: info.mime,
        data,
        bytes: bytes.length,
      };
      state.composerImages.push(att);
      renderComposerImages();
    } catch (_e) {
      if (composerOwnerCurrent(owner)) setBanner("⚠ 无法读取图片", true);
    }
  }
}

/* 同一会话的读取批次串行执行：并发选择/粘贴不会把数量或总字节冲过上限；
   切走会话后，旧 owner 的后续步骤在 owner 校验处停止，不写入新会话。 */
async function addComposerImageFiles(fileList, ownerOverride) {
  const files = Array.from(fileList || []).filter(Boolean);
  if (!files.length || !state.workspace || !state.sessionId) return;
  const owner = ownerOverride || composerOwner();
  if (!composerOwnerCurrent(owner)) return;
  if (imageSendLocks.has(imageDraftKey(owner.wsId, owner.sid))) {
    setBanner(IMAGE_SEND_LOCK_HINT);
    return;
  }
  const key = readQueueKey(owner);
  let q = composerReadQueues.get(key);
  if (!q) {
    q = { count: 0, tail: Promise.resolve() };
    composerReadQueues.set(key, q);
  }
  q.count += 1;
  updateComposerReadUi();
  const run = q.tail.then(() => processComposerImageFiles(files, owner));
  q.tail = run.catch(() => {});
  try {
    await run;
  } finally {
    q.count -= 1;
    if (q.count <= 0) composerReadQueues.delete(key);
    updateComposerReadUi();
  }
}

function renderComposerImages() {
  const box = els.composerAttachments;
  if (!box) return;
  const items = state.composerImages || [];
  if (!items.length) {
    box.hidden = true;
    box.textContent = "";
    return;
  }
  box.hidden = false;
  box.textContent = "";
  box.setAttribute("aria-label", "待发送图片（" + items.length + "）");
  const locked = !!currentImageLock();
  const reading = composerImageReadPending();
  for (const att of items) {
    const item = el("div", "composer-attachment");
    item.setAttribute("data-mime", att.mime);
    const img = el("img", "composer-attachment-thumb");
    img.setAttribute("src", "data:" + att.mime + ";base64," + att.data);
    img.setAttribute("alt", att.name || "待发送图片");
    img.setAttribute("title", att.name || "");
    const rm = el("button", "composer-attachment-remove", "×");
    rm.type = "button";
    rm.disabled = locked || reading;
    rm.setAttribute("aria-label", "移除图片");
    rm.setAttribute("title", locked ? IMAGE_SEND_LOCK_HINT : reading ? IMAGE_READ_HINT : "移除图片");
    rm.addEventListener("click", () => {
      if (currentImageLock()) { setBanner(IMAGE_SEND_LOCK_HINT); return; }
      if (composerImageReadPending()) { setBanner(IMAGE_READ_HINT); return; }
      const i = state.composerImages.indexOf(att);
      if (i < 0) return;
      state.composerImages.splice(i, 1);
      renderComposerImages();
    });
    item.append(img, rm);
    box.appendChild(item);
  }
}

/* 切换会话/工作区时只清 active 列表（旧会话缓存仍持有自己的附件，切回可
   原样恢复），绝不把旧附件带进新上下文。 */
function resetComposerImagesForSwitch() {
  state.composerImages = [];
  renderComposerImages();
}

function bindComposerImagePicker() {
  if (state.workspace && state.sessionId) imagePickerTarget = composerOwner();
}

function openComposerImagePicker() {
  if (!state.sessionId) { setBanner("⚠ 请先打开会话。", true); return; }
  if (currentImageLock()) { setBanner(IMAGE_SEND_LOCK_HINT); return; }
  if (composerImageReadPending()) { setBanner(IMAGE_READ_HINT); return; }
  bindComposerImagePicker();
  if (els.imageInput) els.imageInput.click();
}

function handleComposerImageInput() {
  const input = els.imageInput;
  if (!input) return;
  const files = input.files ? Array.from(input.files) : [];
  input.value = "";   // 允许再次选择同一个文件
  const target = imagePickerTarget;
  imagePickerTarget = null;
  if (!files.length) return;
  if (target && !composerOwnerCurrent(target)) {
    setBanner("⚠ 会话已切换，已忽略迟到的图片选择。", true);
    return;
  }
  void addComposerImageFiles(files, target || composerOwner());
}

function cancelComposerImagePicker() {
  imagePickerTarget = null;
}

function handleComposerPaste(ev) {
  const dt = ev && ev.clipboardData;
  if (!dt) return;
  let text = "";
  try {
    if (typeof dt.getData === "function") text = dt.getData("text/plain") || "";
  } catch (_e) { text = ""; }
  const files = [];
  if (dt.items && dt.items.length) {
    for (const item of dt.items) {
      if (!item || item.kind !== "file" || !item.type || !item.type.startsWith("image/")) continue;
      const file = typeof item.getAsFile === "function" ? item.getAsFile() : null;
      if (file) files.push(file);
    }
  }
  if (!files.length && dt.files && dt.files.length) {
    for (const file of dt.files) {
      if (file && file.type && file.type.startsWith("image/")) files.push(file);
    }
  }
  if (!files.length) return;
  if (currentImageLock()) {
    if (!text) ev.preventDefault();
    setBanner(IMAGE_SEND_LOCK_HINT);
    return;
  }
  // 剪贴板同时有文字时不 preventDefault，文字仍正常粘贴；图片另行入列。
  if (!text) ev.preventDefault();
  void addComposerImageFiles(files, composerOwner());
}

/* composer 内容变化后的统一刷新。键盘恢复与真实 input 事件共用它，确保
   自动增高、per-session 草稿和斜杠菜单状态不会因程序赋值而不同步。 */
function refreshComposerInput() {
  autosizeInput();
  if (state.waitingInput && !state.waitingInput.multi) {
    state.waitingDrafts[waitingDraftKey(state.waitingInput.callId)] = els.promptInput.value;
  }
  if (state.sessionId) {
    const st = state.sessionStates[state.workspace.id + ":" + state.sessionId];
    if (st && !state.waitingInput) st.draft = els.promptInput.value;
  }
  if (forkMenu.open) return;
  updateSlashMenu();
}

/* Prompts accepted by the HTTP endpoint may not have rendered yet: keep this
   separate from the queue-bar snapshot, which is only a display projection. */
function pendingPromptKey(wsId, sid) { return wsId + ":" + sid; }

function addPendingPrompt(wsId, sid, epoch, text) {
  const key = pendingPromptKey(wsId, sid);
  const record = { wsId, sid, epoch, text, accepted: false };
  const records = state.pendingPrompts.get(key) || [];
  records.push(record);
  state.pendingPrompts.set(key, records);
  return record;
}

function discardPendingPrompt(record) {
  const key = pendingPromptKey(record.wsId, record.sid);
  const records = state.pendingPrompts.get(key);
  if (!records) return;
  const i = records.indexOf(record);
  if (i < 0) return;
  records.splice(i, 1);
  if (!records.length) state.pendingPrompts.delete(key);
}

function removeMatchingPendingPrompt(wsId, sid, text) {
  const records = state.pendingPrompts.get(pendingPromptKey(wsId, sid));
  if (!records) return;
  // FIFO is important when two accepted prompts have identical text.
  const record = records.find((item) => item.text === text);
  if (record) discardPendingPrompt(record);
}

function acceptedPendingPromptText() {
  if (!state.sessionId || !state.workspace) return null;
  const records = state.pendingPrompts.get(pendingPromptKey(state.workspace.id, state.sessionId));
  if (!records) return null;
  for (let i = records.length - 1; i >= 0; i--) {
    if (records[i].accepted) return records[i].text;
  }
  return null;
}

function latestLocalPromptText() {
  if (!state.sessionId || !state.workspace) return null;
  return state.latestLocalPrompts.get(pendingPromptKey(state.workspace.id, state.sessionId)) || null;
}

/* 当前消息视图就是现有的 session-local 用户消息投影：history、live
   UserPrompt（即使该回合随后失败）以及会话视图缓存恢复都走 appendUserMsg。
   从后往前找有文本的用户消息；不访问其它 session 缓存，也不发请求。 */
function latestCurrentSessionUserText() {
  if (!state.sessionId) return null;
  const messages = els.messages.querySelectorAll(".msg-user");
  for (let i = messages.length - 1; i >= 0; i--) {
    const text = messages[i].getAttribute("data-user-text");
    if (typeof text === "string" && text.trim()) return text;
  }
  return null;
}

/* 202 成功：只清这次提交的原稿及其会话缓存；失败则原稿原封不动。 */
function clearSubmittedImageDraft(record) {
  const remove = new Set(record.images);
  const waiting = state.status === "WaitingInput" && !!state.waitingInput;
  state.composerImages = (state.composerImages || []).filter((img) => !remove.has(img));
  renderComposerImages();
  if (waiting) {
    if (state.waitingInput.priorDraft === record.draftText) state.waitingInput.priorDraft = "";
  } else if (els.promptInput.value === record.draftText) {
    els.promptInput.value = "";
    autosizeInput();
  }
  const st = state.sessionStates[imageDraftKey(record.wsId, record.sid)];
  if (st) {
    if (st.draft === record.draftText) st.draft = "";
    st.images = (st.images || []).filter((img) => !remove.has(img));
  }
}

function finishImageSendSuccess(record) {
  const key = imageDraftKey(record.wsId, record.sid);
  if (imageSendLocks.get(key) === record) imageSendLocks.delete(key);
  const current = !!state.workspace && state.workspace.id === record.wsId
    && state.sessionId === record.sid;
  if (current) {
    clearImageLockHint();
    clearSubmittedImageDraft(record);
    syncComposerDraftLock();
    return;
  }
  const st = state.sessionStates[key];
  if (!st) return;
  if (st.draft === record.draftText) st.draft = "";
  const remove = new Set(record.images);
  st.images = (st.images || []).filter((img) => !remove.has(img));
}

function finishImageSendFailure(record, bannerMessage) {
  const key = imageDraftKey(record.wsId, record.sid);
  if (imageSendLocks.get(key) === record) imageSendLocks.delete(key);
  const current = !!state.workspace && state.workspace.id === record.wsId
    && state.sessionId === record.sid;
  if (!current) return;   // 其它会话的迟到失败：不动当前 UI，原会话草稿原封不动
  clearImageLockHint();
  renderComposerImages();
  syncComposerDraftLock();
  if (bannerMessage) setBanner(bannerMessage);
}

function restoreLatestUserMessage() {
  const text = latestLocalPromptText() || acceptedPendingPromptText() || latestCurrentSessionUserText();
  if (text === null) return false;
  els.promptInput.value = text;
  refreshComposerInput();
  const end = text.length;
  if (typeof els.promptInput.setSelectionRange === "function") {
    els.promptInput.setSelectionRange(end, end);
  } else {
    els.promptInput.selectionStart = els.promptInput.selectionEnd = end;
  }
  return true;
}

/* token 变化后重启传输（轮询 / SSE） */
function restartTransport() {
  // 每次 token 重连声明独立代次：即使 workspace/session 未变，上一 token 的
  // history/SSE 迟到响应也会因 captured !== sessionOpenEpoch 被丢弃。
  const claimed = ++sessionOpenEpoch;
  closeForkMenu();
  stopPolling();
  startPolling();
  pollSessions();
  if (state.sessionId) {
    // 重新走一遍打开流程（重新认证）
    const id = state.sessionId;
    stopSSE();
    state.initSource = null;
    openWith(id, true, undefined, state.workspace.id, claimed);
  }
  maybeHandleDeepLink();   // token 从空变有效：立即重试 pending 深链（不再等 poll round）
}

/* 运行中任务（环绕点 / 任务面板 / 侧边栏任务分组）与侧边栏是否打开无关：
   自己的 2s setTimeout 链，只受页面可见性约束（sidebar 关闭不能停任务刷新；
   否则别的会话新起的任务可能永久不显示）。与会话列表轮询共用 pollTasks 的
   每 workspace 单飞，两条节奏互不重复触发。 */
let taskPollTimer = null;
let taskPollGeneration = 0;

function shouldPollTasks() {
  return !document.hidden;
}

function startTaskPolling() {
  stopTaskPolling();
  if (shouldPollTasks()) taskPollTimer = setTimeout(taskPollRound, POLL_INTERVAL_MS);
}

function stopTaskPolling() {
  taskPollGeneration++;   // 使在途一轮的续调度失效
  if (taskPollTimer) { clearTimeout(taskPollTimer); taskPollTimer = null; }
}

function taskPollRound() {
  const gen = taskPollGeneration;
  taskPollTimer = null;
  void pollTasks({ liveOnly: true });
  if (gen === taskPollGeneration && shouldPollTasks()) {
    taskPollTimer = setTimeout(taskPollRound, POLL_INTERVAL_MS);
  }
}

/* 聚合轮询：setTimeout 链（2s）驱动所有 workspace——一轮（并行拉取全部 +
   Promise.allSettled）完成才调度下一轮，天然防重入：慢响应不叠加、不并发
   轰炸。stopPolling 或条件不满足（聊天视图 + 侧边栏关闭）时不再续调度。
   立即轮询（pollSessions：restartTransport/switchWorkspace/
   refreshSessionsForSidebar/init 的即时刷新）与定时轮询共用同一个 in-flight
   调度；每个 workspace 复用自己的在途请求，健康 workspace 不等待慢 peer。 */
const POLL_INTERVAL_MS = 2000;

/* 会话列表只为可见的侧边栏服务；document.hidden 也纳入条件，作为
   visibilitychange 停止轮询的真实状态反映。 */
function shouldPollSessions() {
  return state.sidebar.open && !els.sidebar.hidden && !document.hidden;
}

/* Requests are single-flight per workspace in pollWorkspaceSessions, not per
   aggregate round: one closed/slow server must never starve healthy servers. */
function runPollRound() {
  return pollAllWorkspaces();
}

function startPolling() {
  stopPolling();
  if (shouldPollSessions()) {
    state.pollTimer = setTimeout(pollRound, POLL_INTERVAL_MS);
  }
}
function stopPolling() {
  state.pollGen++;   // 使在途轮询的 finally 续调度失效（stop 后不再续）
  if (state.pollTimer) { clearTimeout(state.pollTimer); state.pollTimer = null; }
}
function pollRound() {
  const gen = state.pollGen;
  state.pollTimer = null;
  // The aggregate promise may include a hung peer. Schedule the next periodic
  // tick independently: per-workspace gates share that peer's request while
  // healthy workspaces make their next refresh on time.
  void runPollRound();
  if (gen === state.pollGen && state.pollTimer === null && shouldPollSessions()) {
    state.pollTimer = setTimeout(pollRound, POLL_INTERVAL_MS);
  }
}
/* delegate 任务 → 对应 subagent 会话 id。
   /api/tasks 的 delegate 条目 session_id 是父会话（任务注册在父的
   registry）；新版后端直接在条目上带 subagent_session_id，优先用它跳转，
   不再依赖 label 匹配（任务完成时 Greptime running_tasks 行被清除，
   /api/sessions 的 label 变 null，label 匹配永远失效）。
   旧后端回退：subagent 自己的会话出现在 /api/sessions，以
   parent_session_id === 父 id 且 label === 任务 label 关联。列表未加载
   或该 delegate 已结束（label 行被消费）→ null。 */
function resolveSubagentSessionId(t) {
  // 新版后端：任务条目直接带 subagent 会话 id，无需 label 匹配
  if (t && t.subagent_session_id) return t.subagent_session_id;
  // 旧后端回退：label 匹配（保留现状逻辑）
  if (!t || !t.session_id || !t.label) return null;
  const list = state.lastList || [];
  const hit = list.find((s) => s.parent_session_id === t.session_id && s.label === t.label);
  return hit ? hit.id : null;
}

/* 侧边栏开关状态跨刷新持久化（localStorage；隐私模式禁用时静默失败，不影响功能） */
function persistSidebarOpen() {
  try { localStorage.setItem("e-agent.sidebar.open", state.sidebar.open ? "1" : "0"); }
  catch (e) { /* 静默 */ }
}

function openSidebar() {
  if (state.sidebar.open) return;
  state.sidebar.open = true;
  persistSidebarOpen();                // 跨刷新保持打开状态
  renderSidebarTree(true);             // force：hidden 期间可能错过了轮询更新
  els.sidebarOverlay.hidden = false;
  els.sidebar.hidden = false;
  // 双 rAF：先让浏览器以收起位姿渲染一帧，再加 .open 触发过渡
  // （桌面：width 0→280px；手机：translateX(-100%)→0）
  requestAnimationFrame(() => requestAnimationFrame(() => els.sidebar.classList.add("open")));
  pollTasks();   // 打开时立即刷新树内任务分组（统一轮询常驻，这里只求即时性）
  startPolling();
  refreshSessionsForSidebar();
}

function closeSidebar() {
  if (!state.sidebar.open) return;
  state.sidebar.open = false;
  stopPolling();                        // 抽屉关闭后不再周期拉取会话列表
  persistSidebarOpen();                // 跨刷新保持关闭状态
  els.sidebarOverlay.hidden = true;
  els.sidebar.classList.remove("open");
  window.setTimeout(() => {
    if (!state.sidebar.open) els.sidebar.hidden = true;
  }, 220);
}

/* 聊天视图下补拉会话列表（聚合：一次拉全所有 workspace，侧边栏分组刷新；
   背景服务器失败只标记、不打断激活服务器）。失败静默保留旧数据。整轮
   完成后 afterPollRound 统一做聊天视图的同步（composer meta / 返回按钮）。
   经 runPollRound 与定时轮询共用 in-flight 守卫：在途轮询未完成时共享
   同一轮，不并发叠加。 */
async function refreshSessionsForSidebar() {
  if (!state.token) return;
  await runPollRound();
}
/* =====================================================================
 * 会话侧边栏：会话树
 * 主会话（parent_session_id 空）为根，默认折叠；subagent 挂父节点下
 * （缩进 + 「子」徽章），展开才渲染子节点；孤儿 subagent 归入「未关联」。
 * 每个父节点（及「未关联」组）展开时直显 live subagent（active !== false，
 * 含 Idle 存活；旧 server 无 active 字段 → 视为 live）；inactive（active ===
 * false）subagent 收进折叠的「历史子会话 (N)」分组（点击展开，不持久化
 * 展开状态）。subagent 的环绕红点/忙点只表达 running（busy===true 或
 * status Busy/Compacting 回退），live 但不 running 的子行不点亮。
 * subagent 标题优先用 label（running_tasks 任务面板标题），回退 title/id。
 * 默认只渲染最近 15 个主会话（列表按 last_active_at 降序），超出显示
 * 「+N 个更早的会话」按钮点击显示全部；子会话/孤儿组不计数。
 * 筛选时（state.sidebar.filter 非空）：主会话按 title/id 匹配才显示，
 * 匹配的显示其所有子会话；孤儿按自身 title/id 匹配。
 * 数据来自各 workspace 的列表（激活 = state.lastList，背景 =
 * workspaceLists[ws.id]，由 pollWorkspaceSessions 聚合轮询维护）。
 * 列表未变化时跳过重绘，保留展开状态与滚动位置。
 * ===================================================================*/
const MAX_TREE_ROOTS = 8;   // 每个 workspace 分组内默认只显示最近 8 个主会话（少滑即见）
function resolveSessionParentFromKnownRow(sessionId, parentId, wsId) {
  const currentWsId = state.workspace.id;
  const known = (state.lastList || []).find((s) => s.id === sessionId);
  const parent = parentId || (known && known.parent_session_id);
  if (!parent) return;
  const parentRow = (state.lastList || []).find((s) => s.id === parent);
  if (parentRow && !isSessionLive(parentRow)) resumeSessionIn(wsId, parentRow.id);
  else if (parentRow) openSessionIn(wsId, parent);
  else {
    const key = workspaceIdentityKey(state.workspace, workspaceToken(state.workspace));
    if (workspaceDetailsLoaded.has(key) || workspaceDetailErrors.has(key)) {
      openSessionIn(wsId, parent);
      return;
    }
    if (workspaceDetailRequestsPending.has(key)) return;
    workspaceDetailRequestsPending.add(key);
    ensureFullSessions(wsId).then((rows) => {
      if (!rows) { workspaceDetailErrors.add(key); return; }
      if (state.workspace.id !== currentWsId) return;
      const row = (state.lastList || []).find((s) => s.id === parent);
      if (row && !isSessionLive(row)) resumeSessionIn(wsId, parent);
      else openSessionIn(wsId, parent);
    }).finally(() => workspaceDetailRequestsPending.delete(key));
  }
}

const PIN_ORDER_KEY = "eagent.pinOrder";
let lastTreeSig = "";

/* 置顶分组是跨 workspace 聚合的，sid 不能单独作键。存储只保留最小的
   {wsId, sid} 有序对；localStorage 损坏/被禁用时静默回退到服务器列表顺序。 */
function readPinOrder() {
  try {
    const raw = JSON.parse(localStorage.getItem(PIN_ORDER_KEY) || "[]");
    if (!Array.isArray(raw)) return [];
    const seen = new Set();
    return raw.filter((x) => {
      if (!x || typeof x.wsId !== "string" || typeof x.sid !== "string") return false;
      const key = x.wsId + "\n" + x.sid;
      if (seen.has(key)) return false;
      seen.add(key);
      return true;
    }).map((x) => ({ wsId: x.wsId, sid: x.sid }));
  } catch (e) { return []; }
}

function writePinOrder(order) {
  try { localStorage.setItem(PIN_ORDER_KEY, JSON.stringify(order)); }
  catch (e) { /* 隐私模式/存储已满：本次拖拽仍可正常重绘 */ }
}

function pinOrderKey(wsId, sid) { return wsId + "\n" + sid; }

/* 新置顶（存储中没有）排在最前：刚置顶的会话立刻出现在置顶列表顶部，而不是
   被已有拖拽顺序挤到底部。已记录项按存储顺序跟随其后；都未记录时保持现有
   聚合顺序。 */
function sortPinnedSessions(items) {
  const rank = new Map(readPinOrder().map((x, i) => [pinOrderKey(x.wsId, x.sid), i]));
  return items.map((x, i) => ({ x, i, rank: rank.get(pinOrderKey(x.ws.id, x.s.id)) }))
    .sort((a, b) => {
      const ar = a.rank, br = b.rank;
      if (ar === undefined && br === undefined) return a.i - b.i;
      if (ar === undefined) return -1;
      if (br === undefined) return 1;
      return ar - br;
    }).map((x) => x.x);
}

function removePinOrder(wsId, sid) {
  const old = readPinOrder();
  const next = old.filter((x) => !(x.wsId === wsId && (sid === undefined || x.sid === sid)));
  if (next.length !== old.length) writePinOrder(next);
}

function allPinnedSessions() {
  const out = [];
  for (const ws of state.workspaces) {
    // 网络/超时失败只表示暂时无法刷新：保留 stale 缓存中的 pin，避免一次
    // 瞬态故障让服务器的整个置顶列表消失。认证、格式和其它 HTTP 错误仍
    // 排除 stale pin，防止把失效服务器的内容误标到当前聚合视图；成功轮询
    // （包括成功返回 []）会替换缓存并清除错误标记。
    const err = state.workspaceErrors[ws.id];
    if (err && err !== "network" && err !== "timeout") continue;
    for (const s of workspaceListFor(ws)) {
      // 归档 = 从活跃入口隐藏：pinned+archived 只出现在「归档」分组。
      if (s.pinned === true && s.archived !== true && isMainSession(s)) out.push({ ws, s });
    }
  }
  return sortPinnedSessions(out);
}

/* from 移到 target 的上/下方，并把当前全部置顶项写成完整顺序。作为纯排序
   入口也供 harness 直接调用，DOM 事件只负责算出 from/target。 */
function movePinnedSession(fromWsId, fromSid, targetWsId, targetSid, before) {
  const items = allPinnedSessions();
  const fromKey = pinOrderKey(fromWsId, fromSid);
  const targetKey = pinOrderKey(targetWsId, targetSid);
  const from = items.find((x) => pinOrderKey(x.ws.id, x.s.id) === fromKey);
  if (!from || fromKey === targetKey) return false;
  const rest = items.filter((x) => pinOrderKey(x.ws.id, x.s.id) !== fromKey);
  const targetAt = rest.findIndex((x) => pinOrderKey(x.ws.id, x.s.id) === targetKey);
  if (targetAt < 0) return false;
  rest.splice(targetAt + (before ? 0 : 1), 0, from);
  writePinOrder(rest.map((x) => ({ wsId: x.ws.id, sid: x.s.id })));
  renderSidebarTree(true);       // renderSidebarTree 自己保留 scrollTop / 展开状态
  return true;
}

/* Pointer Events 同时覆盖鼠标、触控和笔。触屏先长按 280ms；长按前移动
   超过阈值就按原方向滚动树。相比 HTML5 DnD，这条路径可在移动端工作，
   并且不会把行内 toggle/pin/archive 按钮的普通点击误判为拖拽。 */
function enablePinnedPointerDrag(row, node, wsId, sid) {
  let press = null;
  let dragging = false;
  let timer = null;
  let drop = null;
  let suppressClick = false;
  const clearDrop = () => {
    if (drop) drop.node.classList.remove("pin-drop-before", "pin-drop-after");
    drop = null;
  };
  const begin = (ev) => {
    dragging = true;
    state.sidebar.draggingPin = true;   // 拖拽期间轮询树重绘暂停（renderSidebarTree 非 force 直接返回）
    node.classList.add("pin-dragging");
    row.setAttribute("aria-grabbed", "true");
    if (row.setPointerCapture) {
      try { row.setPointerCapture(ev.pointerId); } catch (e) { /* pointer may already be gone */ }
    }
  };
  row.classList.add("pin-draggable");
  row.tabIndex = 0;
  row.setAttribute("aria-grabbed", "false");
  row.setAttribute("aria-roledescription", "可排序的置顶会话");
  row.setAttribute("aria-keyshortcuts", "Alt+ArrowUp Alt+ArrowDown");
  row.title += " · 拖拽调整置顶顺序 · Alt+↑/↓ 键盘排序";
  // 键盘等价路径：焦点在行上时 Alt+↑/↓ 与前/后一项互换。
  row.addEventListener("keydown", (ev) => {
    if (!ev.altKey || (ev.key !== "ArrowUp" && ev.key !== "ArrowDown")) return;
    const body = node.parentNode;
    if (!body) return;
    const nodes = [...body.children];
    const at = nodes.indexOf(node);
    const nextAt = at + (ev.key === "ArrowUp" ? -1 : 1);
    if (nextAt < 0 || nextAt >= nodes.length) return;
    const target = nodes[nextAt];
    ev.preventDefault();
    ev.stopPropagation();
    movePinnedSession(wsId, sid, target.getAttribute("data-pin-ws"),
      target.getAttribute("data-pin-sid"), ev.key === "ArrowUp");
  });
  // capture 阶段挡掉拖拽/手动滚动后的合成 click，尤其避免从行内按钮起滑
  // 后误触取消置顶或归档。正常短按不受影响。
  row.addEventListener("click", (ev) => {
    if (!suppressClick) return;
    suppressClick = false;
    ev.preventDefault();
    ev.stopPropagation();
    if (ev.stopImmediatePropagation) ev.stopImmediatePropagation();
  }, true);
  row.addEventListener("pointerdown", (ev) => {
    if (ev.button !== undefined && ev.button !== 0) return;
    const onButton = !!(ev.target && ev.target.closest && ev.target.closest("button"));
    // 鼠标点按钮保持原交互；触屏按钮仍记录 pointer，以便手指从按钮起滑时
    // 手动滚动（row 的 touch-action:none 是可靠接管纵向拖拽所必需）。
    if (onButton && ev.pointerType !== "touch") return;
    press = { x: ev.clientX, y: ev.clientY, lastY: ev.clientY, id: ev.pointerId,
      touch: ev.pointerType === "touch", onButton, scrolling: false };
    if (press.touch && row.setPointerCapture) {
      try { row.setPointerCapture(ev.pointerId); } catch (e) { /* ignore */ }
    }
    if (press.touch && !onButton) timer = window.setTimeout(() => { if (press && !press.scrolling) begin(ev); }, 280);
  });
  row.addEventListener("pointermove", (ev) => {
    if (!press || ev.pointerId !== press.id) return;
    const distance = Math.hypot(ev.clientX - press.x, ev.clientY - press.y);
    if (!dragging) {
      if (press.touch) {
        if (distance > 8 || press.scrolling) {
          window.clearTimeout(timer); timer = null;
          press.scrolling = true;
          const tree = els.sidebarTree;
          if (tree) tree.scrollTop += press.lastY - ev.clientY;
          press.lastY = ev.clientY;
          ev.preventDefault();
        }
        return;
      }
      if (distance < 5) return;
      begin(ev);
    }
    ev.preventDefault();
    // 指针被 capture 后可继续拖到滚动容器边缘；轻量逐事件滚动，便于置顶项
    // 多于一屏时跨越可视区，不启用持续动画循环。
    const tree = els.sidebarTree;
    if (tree && tree.getBoundingClientRect) {
      const treeRect = tree.getBoundingClientRect();
      if (ev.clientY < treeRect.top + 28) tree.scrollTop -= 14;
      else if (ev.clientY > treeRect.bottom - 28) tree.scrollTop += 14;
    }
    clearDrop();
    const body = node.parentNode;
    for (const candidate of body.children) {
      if (candidate === node) continue;
      const targetRow = candidate.querySelector(".tree-row");
      if (!targetRow || !targetRow.getBoundingClientRect) continue;
      const rect = targetRow.getBoundingClientRect();
      if (ev.clientY < rect.top || ev.clientY > rect.bottom) continue;
      const before = ev.clientY < rect.top + rect.height / 2;
      candidate.classList.add(before ? "pin-drop-before" : "pin-drop-after");
      drop = { node: candidate, before,
        wsId: candidate.getAttribute("data-pin-ws"), sid: candidate.getAttribute("data-pin-sid") };
      break;
    }
  });
  const finish = (ev) => {
    if (!press || (ev.pointerId !== undefined && ev.pointerId !== press.id)) return;
    window.clearTimeout(timer); timer = null;
    const chosen = ev.type === "pointercancel" ? null : drop;
    const wasScrolling = press.scrolling;
    clearDrop();
    node.classList.remove("pin-dragging");
    row.setAttribute("aria-grabbed", "false");
    state.sidebar.draggingPin = false;   // 先清标志再早退：pointercancel 路径也不能冻结轮询重绘
    press = null;
    if (!dragging && !wasScrolling) return;
    suppressClick = true;
    window.setTimeout(() => { suppressClick = false; }, 0);
    if (!dragging) return;
    dragging = false;
    // pointerup 后浏览器还会合成 click；行 click 自身也有样式标记兜底。
    row.classList.add("pin-drag-click-block");
    window.setTimeout(() => row.classList.remove("pin-drag-click-block"), 0);
    if (chosen) movePinnedSession(wsId, sid, chosen.wsId, chosen.sid, chosen.before);
    else renderSidebarTree(true);   // 落位已由 movePinnedSession 强制重绘；否则此处补齐拖拽期间跳过的最新画面
  };
  row.addEventListener("pointerup", finish);
  row.addEventListener("pointercancel", finish);
}

/* 侧边栏筛选匹配：置顶分组与 workspace 内普通根共用同一规则——title
   与完整 id 都参与匹配；子串匹配、大小写不敏感。filter 为空 → 全部匹配。
   筛选词是纯数字时是并集而非替换：title/id 命中的照旧显示，另外加上
   链接了该 PR/issue 的会话。
   并集必须带 workspace：侧边栏同屏渲染多个 workspace（还有跨 workspace 的
   置顶分组），同一个会话 id 在两个服务器上是两个不同会话，裸 id 会让一边
   的命中点亮另一边。 */
function filterRefHit(wsId, sessionId) {
  const refs = state.sidebar.filterRefs.get(wsId);
  return !!refs && refs.has(sessionId);
}

function treeSessionMatches(s, filter, wsId) {
  if (!filter) return true;
  if (filterRefHit(wsId, s.id)) return true;
  const q = String(filter).toLowerCase();
  return [s.title, s.id].some((value) => String(value || "").toLowerCase().includes(q));
}

/* 筛选词 → 链接号：只有裸数字和 `#29` 两种写法（去掉空白和一个可选的
   `#`，剩下的必须全是数字）。不带 pr/issue 这类类型词：查询同时找
   `/pull/N` 和 `/issues/N`，一个 `pr29` 会让用户以为它只筛 PR。别的词返回
   "" ——那正是「保持今天行为」的那条路径。 */
const SIDEBAR_REF_DEBOUNCE_MS = 250;
function filterRefNumber(filter) {
  const rest = String(filter || "").trim().replace(/^#/, "");
  return /^\d+$/.test(rest) ? rest : "";
}

/* 链接号查询失败时的行内状态（筛选框下面一行）：侧边栏筛选是便利功能，
   失败不弹错、也不打断 title/id 匹配，但绝不能把「查不到」画成「没有
   命中」。supported:false（JSONL 没有链接表）不是失败，不显示。 */
function renderSidebarFilterHint() {
  const hint = els.sidebarFilterHint;
  if (!hint) return;
  const failed = !!state.sidebar.filterRefFailed;
  hint.textContent = failed ? "链接查询失败" : "";
  hint.hidden = !failed;
}

/* 筛选词变化时（已小写化）重算链接号并集。不是纯数字 → 立刻清空、不查
   后端（今天的过滤行为完全不变）；是纯数字 → 约 250ms 后才发一次请求
   （不为每个按键查一次），并且每个 workspace 各查自己的 API。
   每次输入都让代次 +1：请求带的是发起时的代次 + 筛选词，回来时代次或词
   已经变了就丢弃——清空后再打同一个 `29`、或切了 workspace 再打同一个
   `29`，旧响应都不能覆盖新结果（两边的筛选词文本是一样的）。
   只由 input handler 调用，重绘由它紧跟着的那次 renderSidebarTree 负责。 */
let filterRefsText = "";   // state.sidebar.filterRefs 是为哪个筛选词取的
function refreshSidebarFilterRefs() {
  const filter = state.sidebar.filter;
  if (state.sidebar.filterRefTimer) {
    clearTimeout(state.sidebar.filterRefTimer);
    state.sidebar.filterRefTimer = null;
  }
  state.sidebar.filterRefGen += 1;   // 任何输入变化都作废在途请求
  if (filterRefsText !== filter) {   // 换了筛选词：旧并集不属于这个词
    filterRefsText = filter;
    state.sidebar.filterRefs = new Map();
    state.sidebar.filterRefFailed = false;   // 上一轮失败的行内状态跟着作废
    renderSidebarFilterHint();
  }
  const number = filterRefNumber(filter);
  if (!number) return;               // 不是纯数字：保持今天的过滤行为
  const gen = state.sidebar.filterRefGen;
  state.sidebar.filterRefTimer = setTimeout(() => {
    state.sidebar.filterRefTimer = null;
    loadSidebarFilterRefs(number, filter, gen);
  }, SIDEBAR_REF_DEBOUNCE_MS);
}

async function loadSidebarFilterRefs(number, filter, gen) {
  // 侧边栏显示的每个 workspace 各问自己的服务器：命中按 workspace 归属，
  // 而且只查激活 workspace 会漏掉别的服务器上的同一 PR 链接。
  const hits = new Map();
  let failed = false;
  await Promise.all(state.workspaces.map(async (ws) => {
    let ids = [];
    try {
      const res = await apiFor(ws, "/api/refs/search?number=" + encodeURIComponent(number));
      if (!res.ok) throw new Error("HTTP " + res.status);
      const data = await res.json();
      // supported:false（JSONL 后端，没有链接表）不是失败：这个 workspace
      // 只是没有并集项。HTTP/网络/解析失败则要留痕（见下）。
      if (data && data.supported === true && Array.isArray(data.sessions)) {
        ids = data.sessions.map((id) => String(id));
      }
    } catch (e) {
      failed = true;   // 查不到 ≠ 没有命中：筛选框下挂一行状态
      ids = [];
    }
    hits.set(ws.id, new Set(ids));
  }));
  // 迟到的旧响应：筛选词变了，或者已经发起过更新的一轮（清空/重打同一个
  // 号/切 workspace 都会 +1）→ 整批丢弃。
  if (gen !== state.sidebar.filterRefGen || state.sidebar.filter !== filter) return;
  filterRefsText = filter;
  // 请求期间被移除的服务器不再提交（workspace 身份在提交时再校验一次）。
  const live = new Set(state.workspaces.map((ws) => ws.id));
  for (const key of [...hits.keys()]) if (!live.has(key)) hits.delete(key);
  const same = hits.size === state.sidebar.filterRefs.size
    && [...hits].every(([wsId, ids]) => {
      const current = state.sidebar.filterRefs.get(wsId);
      return !!current && current.size === ids.size && [...ids].every((id) => current.has(id));
    });
  state.sidebar.filterRefFailed = failed;
  renderSidebarFilterHint();
  if (same) return;                              // 结果没变：不重绘、不打断滚动
  state.sidebar.filterRefs = hits;
  renderSidebarTree(true);
}

/* 聚合树签名：所有 workspace 的列表（激活 = lastList，背景 = 各自缓存）+
   激活标记 + 错误标记 + 当前会话 id + 树行渲染字段（含 model——树行
   tooltip 渲染 model，缺了它 model 变化不会触发重绘）。待答状态由每行的
   sidebarPending 布尔进入签名（快照/status 结论的变化会改变它），不再重复
   序列化完整的 pending_question_ids 数组。任一变化 → 重绘（保留展开/滚动
   状态）。 */
function sidebarTreeSig() {
  const parts = [];
  for (const ws of state.workspaces) {
    const list = workspaceListFor(ws);
    const snapshot = workspaceSnapshotFor(ws) || {};
    parts.push(ws.id + ":" + (ws === state.workspace ? 1 : 0) + ":"
      + (state.workspaceErrors[ws.id] || "") + ":"
      + (state.sidebar.showAllWs.has(ws.id) ? 1 : 0) + ":"
      + JSON.stringify(snapshot.totals || {}) + ":"
      + JSON.stringify(snapshot.child_counts || {}) + ":"
      + JSON.stringify(snapshot.summaries || {}) + ":"
      + JSON.stringify([...(state.sidebar.filterRefs.get(ws.id) || [])].sort()) + ":"
      + JSON.stringify(list.map((s) => [
        s.id, s.title || "", s.label || "", s.status, s.busy ? 1 : 0, s.active === false ? 0 : 1,
        sidebarLongDelegateWait(snapshot, s) ? 1 : 0,
        sidebarPending(snapshot, s) ? 1 : 0, s.entry_count ?? null, s.parent_session_id || "", s.pinned === true ? 1 : 0,
        s.archived === true ? 1 : 0, s.model || "",
        // PR/issue 行：url 是链接的身份（仓库 A 的 #47 换成仓库 B 的 #47 必须
        // 重绘，编号相同不等于同一条），kind 决定画不画。
        // 年龄和 tooltip **不进签名**：年龄是每一轮都在变的（观测时刻 + 现算），
        // 放进签名就会每分钟整棵树重建一次（滚动位置、展开状态、拖拽都会被无谓
        // 打断）。它们由 refreshSidebarRefTitles 就地改写 title/class（见
        // afterPollRound）——59→60 秒只改一行 title。
        Array.isArray(s.refs) ? s.refs.map((r) => [
          r && (r.url || ""), r && (r.kind || ""), r && (r.short || r.label || ""),
          r && (r.state || ""),
        ]) : [],
      ])));
  }
  return state.sessionId + "|" + JSON.stringify(readPinOrder()) + "|" + parts.join("|")
    + "|" + tasksListSig(state.tasks.list);   // tasks.list 纳入签名：任务数据变化（dot 数据源）才能触发侧边栏重绘
}

/* 快照是否承载过真正的列表响应，而不是仅由 status 帧建立的待答 ID 快照。
   只有前者才能参与“空列表”渲染；首轮失败时即使已有 SSE ID 快照，也必须
   继续显示网络/认证错误提示。成功空列表保持原有“暂无会话”。 */
function snapshotHasListData(ws, snapshot) {
  if (!snapshot) return false;
  if (snapshot.partial || snapshot.totals) return true;
  if (Array.isArray(snapshot.sessions) && snapshot.sessions.length > 0) return true;
  return workspaceDetailsLoaded.has(workspaceIdentityKey(ws, workspaceToken(ws)));
}

/* force=true 时无视签名强制重绘（筛选输入、展开全部按钮、切换 workspace）
   聚合结构：每个 workspace 一个分组（.tree-ws-section），组头 = 服务器名 +
   徽章（点击切到该服务器；错误时附加对应的状态标记）；
   组内复用既有树逻辑（renderTreeForList：roots/orphans/MAX_TREE_ROOTS/
   「未关联」组/历史子会话组）。孤儿按各自 workspace 的列表判定，绝不跨
   服务器匹配 parent。 */
function renderSidebarTree(force) {
  const tree = els.sidebarTree;
  if (!tree) return;
  // pollTasks 也经此入口；在侧栏签名去重之前刷新标题，确保子任务生命周期
  // 无论侧栏开关状态都立即反映到当前会话的共享状态 SVG。
  updateCurrentSessionBusy();
  const sig = sidebarTreeSig();
  if (state.renameActive && !force) return;  // 保留正在编辑的标题输入框
  if (state.sidebar.draggingPin && !force) return;   // 拖拽中暂停轮询重建：被 capture 的行节点被替换会打断拖拽（同 renameActive 保护；不更新 lastTreeSig，finish 里 force 补齐）
  if (!force && sig === lastTreeSig) return;   // 数据未变：保留展开/滚动状态
  lastTreeSig = sig;
  const prevScroll = tree.scrollTop;
  tree.innerHTML = "";
  // ---- 置顶分组：所有 workspace 的 pinned 会话集中到最顶上 ----
  // （跨 workspace 聚合；点击自动切到所属 server 并打开。workspace 内
  //  不再重复渲染 pinned——buildTreeRoot 的 .pinned 样式标记仍保留。）
  //  筛选非空时与普通根同一 title/id 匹配规则：仅匹配的置顶根显示、随父
  //  展示子会话；不匹配的隐藏（workspace 内剔除逻辑不变——剔除后置顶分组
  //  是它们唯一出现位，不匹配则整体不显示）。
  const filter = state.sidebar.filter;
  // 先按完整置顶集合排序再筛选；这样筛选不会改变隐藏项的相对位置。
  // （allPinnedSessions 已排除 archived：归档会话只出现在「归档」分组。）
  const pinned = allPinnedSessions().filter(({ ws, s }) => {
    if (treeSessionMatches(s, filter, ws.id)) return true;
    // 子会话命中 → 置顶根保留：子会话随父进入置顶分组（与 workspace 内的
    // 规则一致），否则只链接了该 PR/issue 的子会话会连父节点一起消失。
    return workspaceListFor(ws).some((kid) => kid.parent_session_id === s.id
      && kid.archived !== true && treeSessionMatches(kid, filter, ws.id));
  });
  if (pinned.length) {
    const pinnedSec = el("div", "tree-ws-section pinned");
    const pinnedBody = el("div", "tree-ws-body");
    for (const { ws, s } of pinned) {
      // 按所属 workspace 构建子会话映射（pinned 根的子会话跟随置顶分组）
      const wsList = workspaceListFor(ws);
      const kidsByParent = new Map();
      for (const x of wsList) {
        // 已归档子会话只出现在 workspace 的「归档」分组，不能同时跟随
        // pinned 根进入置顶聚合分组。
        if (!x.parent_session_id || x.archived === true) continue;
        if (!kidsByParent.has(x.parent_session_id)) kidsByParent.set(x.parent_session_id, []);
        kidsByParent.get(x.parent_session_id).push(x);
      }
      const node = buildTreeRoot(s, kidsByParent.get(s.id) || [], ws.id);
      // 置顶聚合行：workspace 小字跟在标题文字后面（标题行内，下一行是
      // 完整 session id）——有标题跟标题，无标题跟 id；复用 ws-chip-N 分色。
      const marker = el("span", "ws-pin-label " + wsChipClass(ws), ws.name || ws.url);
      node.setAttribute("data-pin-ws", ws.id);
      node.setAttribute("data-pin-sid", s.id);
      const row = node.querySelector(".tree-row");
      // 筛选态不开放拖拽：只看见子集时重排会让插入位置含糊。
      if (row && !filter) enablePinnedPointerDrag(row, node, ws.id, s.id);
      const titleEl = row && row.querySelector(".tree-id");
      if (titleEl) {
        const titleLine = titleEl.querySelector(".tree-title") || titleEl;
        titleLine.appendChild(marker);
      }
      pinnedBody.appendChild(node);
    }
    pinnedSec.appendChild(pinnedBody);
    tree.appendChild(pinnedSec);
  }
  for (const ws of state.workspaces) {
    const list = workspaceListFor(ws);
    const err = state.workspaceErrors[ws.id] || null;
    const sec = el("div", "tree-ws-section" + (ws === state.workspace ? " active" : ""));
    // ---- 组头：服务器名 + 徽章；点击切换 workspace（switchWorkspace 切换服务器） ----
    const header = el("div", "tree-ws-header");
    header.title = ws.url || ws.name;          // hover 显示服务器地址
    const chip = el("span", "ws-chip " + wsChipClass(ws), ws.name);
    header.appendChild(chip);
    if (err === "network" || err === "timeout") {
      header.appendChild(el("span", "ws-degraded", "列表暂时不可刷新，重试中…"));
      header.title += "（" + err + "）";
    } else if (err === "auth") {
      header.appendChild(el("span", "ws-err", "认证失败"));
      header.title += "（" + err + "）";
    } else if (err) {
      header.appendChild(el("span", "ws-err", "无法连接"));
      header.title += "（" + err + "）";
    }
    if (ws === state.workspace) {
      header.appendChild(el("span", "ws-cur", "当前"));
      sec.classList.add("active");
    }
    // 组头「+」：在该 workspace 新建会话（无 initial_prompt；请求打到该
    // workspace 而非激活的——聚合模式下「在某台服务器上新建」必须打给那台）。
    // 在途防重：请求期间按钮禁用 + 忽略重复点击（pending 标志挂在 state，
    // 不挂按钮元素——树随轮询重绘，元素会被替换）。
    const addBtn = el("button", "ws-add", "+");
    addBtn.title = "在 " + (ws.name || ws.url) + " 新建会话";
    addBtn.disabled = state.wsCreatePending.has(ws.id);
    addBtn.addEventListener("click", (ev) => {
      ev.stopPropagation();                 // 不触发组头切换
      if (state.wsCreatePending.has(ws.id)) return;   // 在途：忽略重复点击
      state.wsCreatePending.add(ws.id);
      addBtn.disabled = true;
      createSessionIn(ws).finally(() => {
        state.wsCreatePending.delete(ws.id);
        addBtn.disabled = false;   // 期间未重绘时恢复按钮（重绘后由 disabled 属性重新绑定）
      });
    });
    header.appendChild(addBtn);
    if (state.workspaces.length > 1) {
      // 组头删除按钮：出错/无法连接的服务器也能在侧边栏直接移除
      //（顶部 × 只删当前激活的，切不过去就删不掉——这是它的逃生口）。
      const delBtn = el("button", "ws-del", "×");
      delBtn.title = "删除服务器 " + (ws.name || ws.url);
      delBtn.addEventListener("click", (ev) => {
        ev.stopPropagation();                 // 不触发组头切换
        if (!confirm("确认删除服务器 " + (ws.name || ws.url) + " ？")) return;
        removeWorkspace(ws);
      });
      header.appendChild(delBtn);
    }
    header.addEventListener("click", () => {
      if (ws !== state.workspace) switchWorkspace(ws.id);   // 已激活则无操作
    });
    sec.appendChild(header);
    // ---- 组体：既有树逻辑（per-workspace） ----
    const body = el("div", "tree-ws-body");
    const snapshot = workspaceSnapshotFor(ws);
    const detailsKey = workspaceIdentityKey(ws, workspaceToken(ws));
    if (state.sidebar.filter && (!workspaceDetailsLoaded.has(detailsKey) || workspaceDetailsStale.has(detailsKey))) {
      requestFullSessionsForSidebar(ws.id, body, "正在加载完整会话以搜索…");
    } else if (!list.length && !snapshotHasListData(ws, snapshot)) {
      const emptyText = (err === "network" || err === "timeout")
        ? "正在连接，重试中…"
        : err === "auth" ? "认证失败，请检查 Token。"
        : err ? "无法连接，等待重试…" : "暂无会话";
      body.appendChild(el("div", "tree-empty", emptyText));
    } else {
      renderTreeForList(body, list, ws.id);
    }
    sec.appendChild(body);
    tree.appendChild(sec);
  }
  tree.scrollTop = prevScroll;
}

/* 主会话判定：无 parent 且 id 不以 sub-/btw- 开头。历史脏数据里存在
   parent 丢失的孤儿 subagent（sub-20260729-* 等），无 parent 会被误判
   为主会话 → 前缀保险：这类会话归入「未关联」组，不占主会话位。
   置顶分组与 workspace 内剔除共用同一判定：pinned 子会话留在其父节点
   下，不会既进置顶分组（当根渲染）又留在 workspace 内（重复）。 */
function isMainSession(s) {
  return !s.parent_session_id && !/^(sub|btw)-/i.test(String(s.id || ""));
}

/* 主会话等待 delegate 子任务 ≥10 分钟的侧栏徽章。数据源是紧凑快照的完整
   long_delegate_wait_ids（服务端读 SessionHandle::long_delegate_wait() 的
   进程内 latch；窗口外已加载行也按这份集合覆盖）；旧 server 没有该数组时
   sidebarLongDelegateWait 回退行布尔。它只是「已等 ≥10 分钟」的上下文，
   不是状态：busy 点、pending「等待回答」徽章和 status 语义全部保持原样，
   文案不得说成卡死/无响应/失败。 */
const LONG_DELEGATE_WAIT_TEXT = "等待子任务 ≥10 分钟";

/* subagent 是否正在运行（环绕红点 / 子行 busy 点）：busy===true 权威；
   旧 server 无 busy 字段时由 status 回退（Busy/Compacting）。busy:false
   是权威否定，不回退 active/label（oracle#95）。 */
function isSubagentRunning(s) {
  return !!s && s.parent_session_id != null
    && (s.busy === true || (s.busy === undefined && isRunningStatus(s.status)));
}

/* delegate 任务的环绕点只依据其已知 subagent 会话状态分类：
   WaitingInput → cyan，Failed → yellow，明确 busy:false 的 Idle → green。
   bash、busy delegate 和找不到会话的 delegate 仍保留 red；缺失状态绝不猜成
   waiting/error。kids 优先，miss 时回退 state.lastList（旧后端 label 匹配
   解析出的 id 可能在列表缓存里）。 */
function taskSubagentSession(t, kids) {
  if (!t || t.kind !== "delegate") return null;
  const subId = resolveSubagentSessionId(t);
  if (!subId) return null;
  return (kids || []).find((k) => k.id === subId)
    || (state.lastList || []).find((k) => k.id === subId)
    || null;
}
function taskIsInactive(t, kids) {
  const sub = taskSubagentSession(t, kids);
  return !!sub && (sub.active === false
    || (sub.status && sub.status.startsWith("Finished")));
}
function taskIsWaitingGreen(t, kids) {
  const sub = taskSubagentSession(t, kids);
  return !!sub && !taskIsInactive(t, kids) && sub.status !== "WaitingInput"
    && !(sub.status && sub.status.startsWith("Failed")) && sub.busy === false;
}
function taskIsWaitingInput(t, kids) {
  const sub = taskSubagentSession(t, kids);
  return !!sub && sub.status === "WaitingInput";
}
function taskHasError(t, kids) {
  const sub = taskSubagentSession(t, kids);
  return !!sub && !!sub.status && sub.status.startsWith("Failed");
}

/* 某 workspace 的任务数组：优先用该 ws 的 byWorkspace 缓存（pollTasks 每轮
   写入的 per-ws 权威快照）；缺失时从聚合 list 按 _ws 过滤回退；两者都无 →
   null（未加载 → 调用方回退 kids 计数）。解决「切换 workspace 瞬间聚合
   list 尚未包含目标 ws 时 dot 闪烁消失」（目标 ws 有缓存应立即显示）。 */
function tasksForWorkspace(wsId) {
  const cached = state.tasks.byWorkspace && state.tasks.byWorkspace[wsId];
  if (cached !== undefined) return cached;
  if (state.tasks && Array.isArray(state.tasks.list)) {
    const fromAgg = state.tasks.list.filter((t) => !t._ws || t._ws === wsId);
    if (fromAgg.length > 0) return fromAgg;
  }
  return null;
}

/* subagent 是否还有对应的 delegate 后台任务（任务面板条目仍在：delegate
   在等后台任务 / 会话存活时条目未清）。按本 workspace 数据源判定
   （byWorkspace 缓存优先），切换 workspace 瞬间聚合 list 缺目标 ws 时
   不误判为无任务。 */
function hasDelegateTask(k, wsId) {
  const list = tasksForWorkspace(wsId);
  return !!list && list.some((t) => t.kind === "delegate"
    && resolveSubagentSessionId(t) === k.id);
}

/* 环绕点 hover 标题：任务 N/M（bash: label / subagent: label）；超长
   命令截断保持简洁。 */
function taskDotTitle(t, n, total) {
  const kind = t.kind === "delegate"
    ? "subagent: " + (t.label || t.subagent_session_id || "子代理")
    : "bash: " + (t.full_command || t.label || "后台命令");
  const text = "任务 " + n + "/" + total + "（" + kind + "）";
  return text.length > 60 ? text.slice(0, 60) + "…" : text;
}

/* 单个 workspace 的树渲染（原 renderSidebarTree 主体，抽出来按 ws 复用）：
   roots/orphans/MAX_TREE_ROOTS/hist-groups 全部按本列表判定；wsId 用于
   expanded 键限定（wsId:sid）与 .current 高亮（只高亮激活 workspace 内
   当前会话）。 */
function renderTreeForList(container, list, wsId) {
  const wsForSummary = (state.workspaces || []).find((w) => w.id === wsId) || state.workspace;
  const summary = workspaceSnapshotFor(wsForSummary);
  if (!list.length && !(summary && summary.totals)) {
    container.appendChild(el("div", "tree-empty", "暂无会话"));
    return;
  }
  // 服务端把 archived 沉底排序（server.rs 排序：pinned → unarchived →
  // archived），若直接按数组顺序取窗口，归档腾出的位会被更早的会话顶上
  // （「归档后侧边栏不变短反而冒出别的会话」）。这里按最近活跃重排（含
  // 归档），让归档会话保留在原时间槽位；窗口取槽位时归档的不顶替。
  const sorted = [...list].sort((a, b) =>
    String(b.last_active_at || b.created_at || "").localeCompare(String(a.last_active_at || a.created_at || "")));
  const childrenByParent = new Map();
  for (const s of sorted) {
    if (!s.parent_session_id) continue;
    if (!childrenByParent.has(s.parent_session_id)) childrenByParent.set(s.parent_session_id, []);
    childrenByParent.get(s.parent_session_id).push(s);
  }
  // 归档分组：归档会话（archived === true）连同其子会话一起收进折叠的
  // 「归档」分组，不参与主会话/未关联/MAX_TREE_ROOTS 的常规渲染。
  const archivedIds = new Set(sorted.filter((s) => s.archived === true).map((s) => s.id));
  const inArchive = (s) => s.archived === true
    || (s.parent_session_id && archivedIds.has(s.parent_session_id));
  const archivedSessions = sorted.filter(inArchive);
  const rest = sorted.filter((s) => !inArchive(s));
  // pinned 根节点已在置顶分组渲染，这里从 workspace 内剔除（其子会话
  // 跟随剔除——置顶分组里 buildTreeRoot 会带出它们的子会话）。
  const pinnedRootIds = new Set(rest.filter((s) => s.pinned === true && isMainSession(s)).map((s) => s.id));
  const inPinnedSubtree = (s) => pinnedRootIds.has(s.id)
    || (s.parent_session_id && pinnedRootIds.has(s.parent_session_id));
  const listForWorkspace = rest.filter((s) => !inPinnedSubtree(s));
  const rootIds = new Set(listForWorkspace.filter(isMainSession).map((s) => s.id));
  const orphans = listForWorkspace.filter((s) => s.parent_session_id
    ? !rootIds.has(s.parent_session_id)
    : !isMainSession(s));
  const filter = state.sidebar.filter;
  const roots = listForWorkspace.filter(isMainSession);
  // 普通主根的子会话排除已归档的（它们收进「归档」分组；否则会同时出现在
  // 父节点子树和归档分组里，重复渲染）。
  const kidsFor = (s) => (childrenByParent.get(s.id) || []).filter((k) => !inArchive(k));
  if (filter) {
    // 筛选：主会话匹配 title（无 title 回退 id），大小写不敏感；子会话随父显示。
    // 根节点也因「挂着的子会话命中」保留：子会话不是孤儿（父在列表里），
    // 只链接了该 PR/issue 的子会话若让父节点被筛掉，就再没有地方渲染它。
    const match = (s) => treeSessionMatches(s, filter, wsId);
    const rootShown = (s) => match(s) || kidsFor(s).some(match);
    const matchedRoots = roots.filter(rootShown);
    const matchedOrphans = orphans.filter(match);
    const matchedArchived = archivedSessions.filter(rootShown);
    if (!matchedRoots.length && !matchedOrphans.length && !matchedArchived.length) {
      container.appendChild(el("div", "tree-empty", "无匹配会话"));
    } else {
      for (const s of matchedRoots) container.appendChild(buildTreeRoot(s, kidsFor(s), wsId));
      if (matchedOrphans.length) container.appendChild(buildTreeGroup("未关联", matchedOrphans, wsId));
      const archiveCount = summary && summary.totals && Number.isFinite(summary.totals.archived)
        ? summary.totals.archived : archivedSessions.length;
      if (matchedArchived.length || archiveCount > 0) {
        container.appendChild(buildArchiveGroup(matchedArchived, wsId, childrenByParent, archiveCount));
      }
    }
  } else {
    let shown = roots;
    let moreBtn = null;
    const ws = (state.workspaces || []).find((w) => w.id === wsId) || state.workspace;
    const summary = workspaceSnapshotFor(ws);
    const totalRootSlots = summary && summary.totals && Number.isFinite(summary.totals.roots)
      ? summary.totals.roots : sorted.filter((s) => isMainSession(s) && !inPinnedSubtree(s)).length;
    if (!state.sidebar.showAllWs.has(wsId) && totalRootSlots > MAX_TREE_ROOTS) {
      // 槽位法窗口：取最近 MAX_TREE_ROOTS 个主会话槽位（含归档，sorted
      // 已按时间重排），归档会话的槽位空着、不顶替——归档后侧边栏真实
      // 变短，不会冒出更早的会话。
      const slots = sorted.filter((s) => isMainSession(s) && !inPinnedSubtree(s))
        .slice(0, MAX_TREE_ROOTS);
      shown = slots.filter((s) => !inArchive(s));
      const pinnedRoots = allPinnedSessions().filter(({ ws: pinnedWs }) => pinnedWs.id === wsId).length;
      const more = Math.max(0, totalRootSlots - pinnedRoots - shown.length);
      moreBtn = el("button", "tree-more", "+" + more + " 个更早的会话");
      moreBtn.type = "button";
      moreBtn.title = "显示全部主会话";
      moreBtn.addEventListener("click", () => {
        const ws = (state.workspaces || []).find((w) => w.id === wsId) || state.workspace;
        const key = workspaceIdentityKey(ws, workspaceToken(ws));
        // 「显示全部」是显式用户动作：过期身份先失效再重拉一次。
        if (workspaceDetailsStale.has(key)) {
          workspaceDetailsStale.delete(key);
          workspaceDetailsLoaded.delete(key);
        }
        const full = workspaceDetailsLoaded.has(key);
        if (full) {
          state.sidebar.showAllWs.add(wsId);
          renderSidebarTree(true);
          return;
        }
        const status = el("div", "tree-empty", "");
        moreBtn.after(status);
        moreBtn.textContent = "加载全部会话中…";
        moreBtn.disabled = true;
        requestFullSessionsForSidebar(wsId, status, "正在加载完整会话…", () => {
          state.sidebar.showAllWs.add(wsId);
          renderSidebarTree(true);
        });
      });
    }
    for (const s of shown) container.appendChild(buildTreeRoot(s, kidsFor(s), wsId));
    if (moreBtn) container.appendChild(moreBtn);
    if (orphans.length) container.appendChild(buildTreeGroup("未关联", orphans, wsId));
    const archiveCount = summary && summary.totals && Number.isFinite(summary.totals.archived)
      ? summary.totals.archived : archivedSessions.length;
    if (archiveCount > 0) container.appendChild(buildArchiveGroup(archivedSessions, wsId, childrenByParent, archiveCount));
  }
}

function clearCurrentSession() {
  ++sessionOpenEpoch;
  saveSessionState();
  // 排队条是会话级 UI：清空当前会话 → 同步清空全局 queue（与 openWith
  // 同款语义，防跨会话串）。这里只清显示、不保存快照：若在别的场景重开
  // 该会话，残留快照是「可能过期」的可接受小代价（见 openWith 注释）。
  state.queue.length = 0;
  state.queueExpanded = false;
  renderQueueBar();
  stopTaskRows();
  closeForkMenu();
  stopSSE();
  state.sessionId = null;
  renderGoalBar(null);             // 关闭会话：goal/续跑状态立即清空
  state.sessionUsage = null;   // 关闭会话：清累计用量，防下次打开前残留
  state.lastUsage = null;      // 同步清 live Usage 缓存
  state.acc = null;
  state.nextBeforeSeq = null;
  state.loadingOlder = false;
  state.olderDone = false;
  els.chatView.classList.add("no-session");
  els.messages.innerHTML = "";
  els.promptInput.value = "";
  resetComposerImagesForSwitch();
  els.backParentBtn.hidden = true;
  els.chatSessionId.textContent = "";
  clearChatRefs();
  updateCurrentSessionBusy();
  els.usageInfo.textContent = "";
  syncDocumentTitle();
  history.replaceState(null, "", "/");
  applyStatus("Idle");
  if (!state.sidebar.open) openSidebar();
}

/* 侧栏与当前会话标题共用的完整状态 SVG：中心点只表达主 agent，环绕点
   表达该 workspace、该父会话的活动任务。调用方负责自身可见性；SVG 的尺寸、
   class、几何、徽章和 aria 语义只有这一处来源，避免标题退化成简化静态点。 */
function renderSessionBusyDot(target, s, kids, wsId) {
  const waiting = s.status === "WaitingInput";
  const errored = !!s.status && s.status.startsWith("Failed");
  const running = s.busy === true || (s.busy === undefined && isRunningStatus(s.status));
  const inactive = !waiting && !errored && !running
    && (s.active === false || (s.status && s.status.startsWith("Finished")));
  // 环绕点数量 = 该父会话的全部后台任务数（/api/tasks：bash 后台任务 +
  // delegate subagent 任务）；任务快照未加载时回退 running 子会话计数。
  const wsTasks = tasksForWorkspace(wsId);
  const parentTasks = wsTasks
    ? wsTasks.filter((t) => t.session_id === s.id)
    : null;
  const runningKidCount = parentTasks === null
    ? (kids || []).filter(isSubagentRunning).length
    : parentTasks.length;
  const hasRunningKids = runningKidCount > 0;
  target.setAttribute("role", "img");
  target.setAttribute("aria-label", (waiting ? "会话等待回答" : errored ? "会话失败" : running ? "会话处理中" : inactive ? "会话已结束" : "会话空闲")
    + (hasRunningKids ? "，" + runningKidCount + " 个任务处理中" : ""));

  // 24px SVG 中心点与轨道点共享坐标系，在任意 DPR 下保持严格同心。
  // 最多显示 6 个轨道槽；超过 6 个时显示 5 点并把右上槽让给 +N 徽章。
  const hasOverflow = runningKidCount > 6;
  const visibleKidDots = hasOverflow ? 5 : Math.min(runningKidCount, 6);
  const R = 8;
  let circles = "";
  for (let i = 0; i < visibleKidDots; i++) {
    const t = parentTasks ? parentTasks[i] : null;
    const green = t !== null && taskIsWaitingGreen(t, kids);
    const taskWaiting = t !== null && taskIsWaitingInput(t, kids);
    const taskError = t !== null && taskHasError(t, kids);
    const taskInactive = t !== null && taskIsInactive(t, kids);
    const slotDeg = hasOverflow ? [0, 120, 180, 240, 300][i] : (360 * i) / visibleKidDots;
    const title = parentTasks
      ? taskDotTitle(t, i + 1, runningKidCount)
      : "子任务 " + (i + 1) + "/" + runningKidCount;
    circles += `<circle class="orbit-dot${taskWaiting ? " waiting" : taskError ? " error" : taskInactive ? " inactive" : green ? " green" : t !== null && t.kind === "bash" ? " bash" : ""}" cx="12" cy="12" r="2"` +
      ` transform="rotate(${slotDeg} 12 12) translate(0 ${-R})"` +
      ` aria-hidden="true"><title>${escapeHtml(title)}</title></circle>`;
  }
  if (hasOverflow) {
    const extra = runningKidCount - 5;
    const a = Math.PI / 3;
    const bx = 12 + R * Math.sin(a), by = 12 - R * Math.cos(a);
    const badgeTitle = parentTasks
      ? "共 " + runningKidCount + " 个任务处理中"
      : "共 " + runningKidCount + " 个子任务处理中";
    circles += `<g class="orbit-badge" aria-hidden="true">` +
      `<circle cx="${bx.toFixed(1)}" cy="${by.toFixed(1)}" r="4"></circle>` +
      `<text x="${bx.toFixed(1)}" y="${by.toFixed(1)}">${extra}</text>` +
      `<title>${escapeHtml(badgeTitle)}</title></g>`;
  }
  target.innerHTML = `<svg viewBox="0 0 24 24" width="24" height="24" aria-hidden="true">` +
    circles +
    `<circle class="main-dot${waiting ? " waiting" : errored ? " error" : running ? " busy" : inactive ? " inactive" : ""}" cx="12" cy="12" r="3" aria-hidden="true"></circle>` +
    `</svg>`;
  return runningKidCount;
}

/* 相邻两个编号的共同前缀长度（逐字符）。只有 ≥2 位才值得压缩：`4` 与 `47`
   共享 1 位，压成 `…7` 只会让人误读，所以不压。 */
function sidebarRefPrefixLen(prev, next) {
  let i = 0;
  while (i < prev.length && i < next.length && prev[i] === next[i]) i += 1;
  return i;
}

/* `short` 只有在整串就是编号时才是编号：`#47` / `47` → `47`。没有 GitHub
   target 的 PR（GitLab 等）投影不出数字，服务端给的 `short` 是完整 label
   （`gitlab.example.com/acme/widget#14`）——把尾巴上的 `14` 当编号画成 `●14`
   就是在说一个不存在的对象，所以这一条跳过，不是「退化成数字」。 */
const SIDEBAR_REF_NUMBER = /^#?(\d+)$/;
/* `[ref_abbr]` 形式：短名 + `#` + 号（`EE#123`）。服务端在链接的仓库配了简称
   时给的就是这一种 `short`；正文照印整串，只有纯编号才做前缀压缩。 */
const SIDEBAR_REF_ABBR = /^[A-Za-z0-9_-]{1,16}#(\d+)$/;

/* 一条链接的编号：`#21` 和 `EE#123` 都给出号；不是编号就返回空串。 */
function sidebarRefNumber(ref) {
  const short = String((ref && ref.short) || "").trim();
  const match = SIDEBAR_REF_NUMBER.exec(short) || SIDEBAR_REF_ABBR.exec(short);
  return match ? match[1] : "";
}

/* 侧边栏行里要不要画的编号：只收 GitHub PR/issue（普通 URL 链接不进这一行），
   且 `short` 必须整串是编号；完全相同的编号只出现一次。`qualified` 是配了
   `[ref_abbr]` 时的整串短名（`EE#123`），纯编号条目为 null。 */
function sidebarRefEntries(refs) {
  const out = [];
  for (const ref of Array.isArray(refs) ? refs : []) {
    if (!ref || typeof ref !== "object") continue;
    if (ref.kind !== "pr" && ref.kind !== "issue") continue;
    const short = String((ref && ref.short) || "").trim();
    const number = sidebarRefNumber(ref);
    // URL 才是链接的身份：不同仓库的 #47 是两条链接，不能按编号去重（那会藏掉一条）。
    if (!number || out.some((entry) => entry.ref.url === ref.url)) continue;
    out.push({ ref, number, qualified: SIDEBAR_REF_ABBR.test(short) ? short : null });
  }
  return out;
}

/* 每条**行**的观测时刻（本地时钟，秒），key = workspaceId \u0000 sessionId \u0000 url。
   `state_age_secs` 只是响应那一刻的相对秒数：把它一直显示下去会冻结在收到响应
   的那一刻（一个 5 秒前查过的链接，一分钟后仍然写「5 秒前」）。所以收到响应时
   把它换算成本地时刻存这里，渲染时用 `now - observed_at` 现算年龄。

   身份是**这一行的这次观测**，不是裸 URL：同一个 URL 出现在别的会话或别的
   workspace 是另一条行，各有自己的观测时刻；只有这一行自己被重新返回时才刷新
   它（紧凑轮询漏掉的行因此继续变老，而不是被同 URL 的另一行重置）。 */
const sidebarRefObservedAt = new Map();

/* 观测时刻的键：一行 = (workspace, session, url)。\u0000 不会出现在 id/URL 里，
   所以拼起来是唯一且不用嵌套 Map。 */
function sidebarRefObsKey(wsId, sessionId, url) {
  return String(wsId || "") + "\u0000" + String(sessionId || "") + "\u0000" + String(url || "");
}

/* 本地时钟（秒）的测试缝：`window.__eagentRefClock` 优先（用例注入可控时钟），
   否则 performance.now()（单调，浏览器里最合适），再否则 Date.now()/1000——
   gjs（src/ui/test_harness.py）里没有 performance，缺了这层兜底整个侧边栏树都
   画不出来。 */
function sidebarRefNow() {
  const seam = typeof window !== "undefined" ? window.__eagentRefClock : undefined;
  if (typeof seam === "function") return Number(seam());
  if (typeof performance !== "undefined" && performance
      && typeof performance.now === "function") {
    return performance.now() / 1000;
  }
  return Date.now() / 1000;
}

/* 一条链接**此刻**的观测年龄（秒）：有这一行的观测时刻就现算；没有（本页第一次
   渲染这一行、旧 server 没有 `state_age_secs`）才退回响应里的相对秒数。 */
function sidebarRefAge(wsId, sessionId, ref) {
  if (!ref) return NaN;
  const observed = sidebarRefObservedAt.get(sidebarRefObsKey(wsId, sessionId, ref.url));
  if (Number.isFinite(observed)) return Math.max(0, sidebarRefNow() - observed);
  const age = Number(ref.state_age_secs);
  return Number.isFinite(age) ? age : NaN;
}

/* 年龄 > 5 分钟：点加 `stale`（只降低一点不透明度，颜色保留）。颜色仍然是
   「最后一次看到的结论」，`stale` 只说明它有年头了——绝不退回 unknown 的空心
   灰环，那是在说另一件事。 */
function sidebarRefStale(wsId, sessionId, ref) {
  if (!ref || !ref.state) return false;
  return sidebarRefAge(wsId, sessionId, ref) > 300;
}

/* 记录一份响应里每条链接的观测时刻——**只记录响应真正返回的行**。紧凑轮询只带
   窗口内的行，没被返回的行不在这里，于是保留原来的观测时刻继续变老，既不会被
   重置成刚查过，也不会被同 URL 的另一行顶掉。没有 `state`/`state_age_secs` 的
   行不记（旧 server、从未观测的链接）。 */
function noteSidebarRefObservations(wsId, sessions) {
  const now = sidebarRefNow();
  for (const s of Array.isArray(sessions) ? sessions : []) {
    if (!s || !s.id || !Array.isArray(s.refs)) continue;
    const live = new Set();
    for (const ref of s.refs) {
      if (!ref || !ref.url) continue;
      live.add(String(ref.url));
      if (!ref.state) continue;
      const age = Number(ref.state_age_secs);
      if (!Number.isFinite(age)) continue;
      sidebarRefObservedAt.set(sidebarRefObsKey(wsId, s.id, ref.url), now - Math.max(0, age));
    }
    // 这一行被**明确返回**了：它当前 refs 里没有的 URL 就是被删掉的链接，键跟着
    // 走（否则每换一次链接就多一个永远不用的键）。只清这一行——紧凑响应没返回
    // 的行不在这里，绝不会因为「这次没带回来」被当成「链接被删了」。
    const prefix = sidebarRefObsKey(wsId, s.id, "");
    for (const key of [...sidebarRefObservedAt.keys()]) {
      if (!key.startsWith(prefix)) continue;
      if (!live.has(key.slice(prefix.length))) sidebarRefObservedAt.delete(key);
    }
  }
}

/* 全量列表是**这一个 workspace 的权威答案**：会话已经不在里面，它的链接行也
   不在了，观测时刻跟着丢掉。清理只认「会话消失了」，绝不按年龄——一条还在列表
   里的行必须一直记得它最后一次观测的时刻，否则它又会退回响应里的静态秒数。 */
function pruneSidebarRefObservations(wsId, sessions) {
  const live = new Set();
  for (const s of Array.isArray(sessions) ? sessions : []) if (s && s.id) live.add(String(s.id));
  const prefix = String(wsId || "") + "\u0000";
  for (const key of [...sidebarRefObservedAt.keys()]) {
    if (!key.startsWith(prefix)) continue;
    const sessionId = key.slice(prefix.length).split("\u0000")[0];
    if (!live.has(sessionId)) sidebarRefObservedAt.delete(key);
  }
}

/* 一条链接的 tooltip：完整编号 + 这一行自己的状态词 + 这一行自己的
   `blockers`。memo 只在它的 `state` 与这一行一致时补充「未解决评论 N」——
   没有 TTL 的旧 READY 配着空心灰环是两处互相矛盾的真相；对不上就不补。
   `state` 是「最后一次观测」，年龄按**现在**算（见 sidebarRefAge）：超过一分钟
   写「· N 分钟前」，超过五分钟写成「· 上次观测 · N 分钟前」（配合点的 stale
   类）。60 秒以内不写——列表每 2 秒轮询一次，每次多一个字只是噪音。 */
function sidebarRefTip(wsId, sessionId, ref) {
  const number = sidebarRefNumber(ref);
  if (!number) return "";
  const memo = ref.state ? memoChatRefStatus(wsId, ref.url) : undefined;
  const known = memo && memo.state === ref.state ? memo : undefined;
  // 状态词来自这一行自己的 `state`，不依赖 memo：否则列表有状态、memo 没命中时
  // tooltip 会只剩一个编号。
  const word = CHAT_REF_STATE_WORDS[ref.state] || "";
  // `[ref_abbr]` 只改行内正文：tooltip 用完整 label（`owner/repo#123`），
  // 短名不冒充完整仓库名。
  const qualified = SIDEBAR_REF_ABBR.test(String((ref && ref.short) || "").trim());
  const full = String((ref && ref.label) || "");
  let tip = (qualified && full ? full : "#" + number) + (word ? " " + word : "");
  // 原因只来自**这一行自己的那次观测**：服务端把同一条 last-known 的
  // `blockers` 放在 refs[] 里（和 `state`、`blocked` 同一份），这里只读它。
  // memo 只补充未解决评论数；从别处的 state_line 里猜原因会把另一次观测的
  // 原因配到这一行的环上，那是两处互相矛盾的真相。
  for (const blocker of Array.isArray(ref.blockers) ? ref.blockers : []) {
    tip += " · " + blocker;
  }
  const unresolved = chatRefUnresolvedText(known);
  if (unresolved) tip += " · 未解决评论 " + unresolved;
  // 颜色不因过期而降级，年龄只写进 tooltip（措辞与胶囊的 hover 同一份，
  // 见 refAgeText）。
  const age = ref.state ? refAgeText(sidebarRefAge(wsId, sessionId, ref)) : "";
  if (age) tip += " · " + age;
  return tip;
}

/* 每轮轮询后就地刷新链接行的 title 和 stale 类（无论这一轮是否重建了树）。
   年龄只是标题和小 class，所以在签名里看不见它：跨过一分钟、跨过五分钟都只
   改写现有节点，树不重建（滚动/展开/拖拽都不被打断）。 */
function refreshSidebarRefTitles() {
  const tree = els.sidebarTree;
  if (!tree || typeof tree.querySelectorAll !== "function") return;
  for (const item of tree.querySelectorAll(".tree-ref")) {
    if (!item.__refUrl) continue;
    // 按 (workspace, session, url) 从**当前** state 找回这一行：状态可能已经
    // 变了，建树时抓到的那份 ref 不是答案。
    const ref = currentSidebarRef(item.__refWs, item.__refSid, item.__refUrl);
    if (!ref) continue;   // 这一行已经不在了：等下一次重建收尾
    item.title = sidebarRefTip(item.__refWs, item.__refSid, ref);
    if (item.__dot) {
      // 整串重写而不是 toggle 单个类：这一拍 `blocked` 也可能变了（冲突被
      // 解决、检查转绿），只改 `stale` 会留下一个过时的橙环。
      item.__dot.className = "tree-ref-dot " + chatRefDotClass(
        ref.state || "unknown", ref, sidebarRefStale(item.__refWs, item.__refSid, ref));
    }
  }
  for (const line of tree.querySelectorAll(".tree-refs")) {
    const tips = [];
    for (const item of line.querySelectorAll(".tree-ref")) if (item.title) tips.push(item.title);
    line.title = tips.join(" · ");
  }
}

/* 一行链接的当前数据：按 (workspace, session, url) 从 state 里取。找不到就是
   「这行已经不在了」（会话被删、链接被删、workspace 被移走）。 */
function currentSidebarRef(wsId, sessionId, url) {
  const ws = (state.workspaces || []).find((w) => w.id === wsId);
  const list = ws ? workspaceListFor(ws) : (state.lastList || []);
  const row = (list || []).find((s) => s && s.id === sessionId);
  const refs = row && Array.isArray(row.refs) ? row.refs : [];
  return refs.find((ref) => ref && ref.url === url) || null;
}

/* 侧边栏行的 PR/issue 行：每个链接 = 状态点 + 编号，点紧贴编号，条目之间没有
   分隔符（`●47●23`）。编号按顺序压缩共同前缀：第一个永远写全，之后每个和紧邻
   的上一个比较，共同前缀 ≥2 位才写成 `…<剩余数字>`（`●10723●…4`；单个 U+2026），
   否则照写全（`●47●23`）。点永远在：有缓存状态就用胶囊那颗点（实心/状态色），
   没有缓存状态就用空心灰环（与胶囊 `unknown` 同义）。没有可见上限、不截断：
   装不下就换行（见 style.css 的 .tree-refs）。 */
function buildSidebarRefs(s, wsId) {
  const entries = sidebarRefEntries(s.refs);
  if (!entries.length) return null;
  const line = el("div", "tree-refs");
  const tips = [];
  let prev = "";
  for (const { ref, number, qualified } of entries) {
    // 配了 `[ref_abbr]` 的链接印整串 `EE#123`：短名是仓库的身份，压掉前缀就
    // 没人知道那是什么号了（压缩只做在纯编号上）。
    // 第一个写全；之后的共同前缀够长才省略（对比紧邻的上一个「编号」本身）。
    const shared = qualified || !prev ? 0 : sidebarRefPrefixLen(prev, number);
    // 共同前缀吃掉整个编号（跨仓库同号）时不省：`●…` 会读不出数字。
    const drawn = qualified
      ? qualified
      : (shared >= 2 && number.length > shared ? "\u2026" + number.slice(shared) : number);
    prev = qualified ? "" : number;
    const item = el("span", "tree-ref");
    // 没观测过也有一颗空心灰环：编号从不单独出现，也不冒充某种状态。类名和
    // 胶囊走同一个 chatRefDotClass（state + blocked + stale），两处不会漂移。
    const dot = el("span", "tree-ref-dot " + chatRefDotClass(
      ref.state || "unknown", ref, sidebarRefStale(wsId, s.id, ref)));
    dot.setAttribute("aria-hidden", "true");
    item.append(dot, el("span", "tree-ref-n", drawn));
    // tooltip：完整编号 + 与本次 `state` 一致的那次观测的状态文案（见
    // sidebarRefTip —— 陈旧记忆不会配着灰环冒充 READY）。
    const tip = sidebarRefTip(wsId, s.id, ref);
    item.title = tip;
    // 就地刷新的抓手：只记**这一行的身份**（workspace/session/url），
    // refreshSidebarRefTitles 靠它回当前 state 找最新数据——绝不缓存建树时的
    // ref 对象（状态会变，缓存它就是在讲旧结论）。
    item.__refWs = wsId;
    item.__refSid = s.id;
    item.__refUrl = ref.url;
    item.__dot = dot;
    tips.push(tip);
    line.append(item);
  }
  line.title = tips.join(" · ");
  return line;
}

function buildTreeRoot(s, kids, wsId) {
  const node = el("div", "tree-node");
  const row = el("div", "tree-row"
    + (state.workspace.id === wsId && state.sessionId === s.id ? " current" : "")
    + (s.pinned === true ? " pinned" : "")
    + (s.archived === true ? " archived" : ""));
  const snapshot = workspaceSnapshotFor((state.workspaces || []).find((w) => w.id === wsId) || state.workspace);
  const childCount = snapshot && snapshot.child_counts ? Number(snapshot.child_counts[s.id] || 0) : 0;
  const hasKids = kids.length > 0 || childCount > 0;
  const toggle = el("button", "tree-toggle");
  toggle.type = "button";
  toggle.disabled = !hasKids;
  if (hasKids) {
    toggle.title = "展开 / 收起子会话";
    toggle.addEventListener("click", (ev) => {
      ev.stopPropagation();
      toggleSidebarNode(wsId + ":" + s.id, toggle, kids, wsId, s.id);
    });
  }
  const dot = el("span", "busy-dot-wrap");
  const runningKidCount = renderSessionBusyDot(dot, s, kids, wsId);
  const hasRunningKids = runningKidCount > 0;
  // 有标题：两行（title 行 + 完整 id 行）；无标题：只有完整 id——title 是可空的
  // 手工字段，不是「有/没有链接行」的标志（链接行见下，与 title 无关）。
  // 单行 ellipsis 截断的长 id 无法区分会话，双行让 title/id 都可见。
  const hasTitle = !!s.title;
  const titleEl = el("span", "tree-id" + (hasTitle ? " has-title" : ""),
    hasTitle ? "" : s.id);
  const countHint = (s.entry_count ?? 0) + " 条";
  titleEl.title = (s.title || s.id) + " · " + countHint; // titleEl 自有 title，需保留计数
  if (hasTitle) {
    titleEl.append(
      el("span", "tree-title", s.title),
      el("span", "tree-idline", s.id),
    );
  }
  const waitingForAsync = sidebarPending(snapshot, s);
  const statusBadge = s.status === "WaitingInput" || waitingForAsync
    ? el("span", "tree-status waiting", "等待回答") : null;
  if (statusBadge) statusBadge.setAttribute("aria-label", "会话状态：等待回答");
  // 长等待是「主会话已等待子任务 ≥10 分钟」的上下文，不是卡死：保留上方的
  // 等待回答徽章和行首 busy/idle 点。徽章放进标题列（不占行级 flex），
  // 窄侧栏里双徽章也不会挤掉标题和 pin/archive。
  const longWait = isMainSession(s) && sidebarLongDelegateWait(snapshot, s);
  // 📌 置顶按钮（仅主会话根节点）：放行尾。subagent 子节点不加——
  // pin 是会话级操作，subagent 的置顶语义后续需要时再单独支持。
  const pin = el("button", "pin-btn" + (s.pinned === true ? " on" : ""));
  pin.innerHTML = pinSvg();   // SVG 图钉：状态色跟随 currentColor
  pin.type = "button";
  pin.title = s.pinned === true ? "取消置顶" : "置顶";
  pin.setAttribute("aria-label", pin.title);
  pin.setAttribute("aria-pressed", String(s.pinned === true));
  pin.addEventListener("click", (ev) => {
    ev.stopPropagation();                  // 不触发切换会话
    const ws = state.workspaces.find((w) => w.id === wsId);
    togglePin(s, () => renderSidebarTree(true), ws);
  });
  // 🗄 归档按钮（仅主会话根节点，与 pin 同规则）：归档会话收进「归档」
  // 分组；在分组里点按钮 = 恢复。
  const archive = el("button", "archive-btn" + (s.archived === true ? " on" : ""));
  archive.innerHTML = archiveSvg();   // SVG 归档盒：状态色跟随 currentColor
  archive.type = "button";
  archive.title = s.archived === true ? "恢复（取消归档）" : "归档";
  archive.setAttribute("aria-label", archive.title);
  archive.setAttribute("aria-pressed", String(s.archived === true));
  archive.addEventListener("click", (ev) => {
    ev.stopPropagation();                  // 不触发切换会话
    const ws = state.workspaces.find((w) => w.id === wsId);
    toggleArchived(s, () => renderSidebarTree(true), ws);
  });
  // 主会话摘要行：桌宠总结器同一次调用产出的两行摘要——short（≤16 字）是侧边栏
  // 的一句「正在做什么」，full（≤30 字）留给 title。不再截断字符：窄视口只靠
  // CSS 单行省略。无缓存 → 不占行高；subagent 行本 pass 不加。摘要在 .tree-main
  // 标题列内（不再是行外兄弟节点），点击/hover 与标题同属一行。
  const summary = isMainSession(s) && snapshot && snapshot.summaries
    ? snapshot.summaries[s.id] : null;
  const activityShort = summary && typeof summary === "object"
    ? String(summary.short || "").trim() : "";
  const main = el("div", "tree-main");
  main.append(titleEl);
  if (longWait) {
    const badge = el("span", "tree-status delegate-wait", LONG_DELEGATE_WAIT_TEXT);
    badge.title = "主会话已等待子任务 ≥10 分钟；子任务可能仍在工作";
    badge.setAttribute("aria-label", "会话已等待子任务 ≥10 分钟，子任务可能仍在工作");
    main.append(badge);
  }
  if (activityShort) {
    const activity = el("div", "tree-activity", activityShort);
    activity.title = String(summary.full || activityShort);   // 完整 30 字摘要留给 hover
    main.append(activity);
  }
  // PR/issue 行：主行无条件带上，有链接才 append。title 是可为空的手工字段，
  // 不是「这是主会话」的标志——无标题行的 id 行照旧，链接行接在它下面
  // （有链接就多一行，这是数据，不是排版）。subagent 子行由
  // renderSubagentRows 渲染，保持既有紧凑外观，不加。
  const refsLine = buildSidebarRefs(s, wsId);
  if (refsLine) main.append(refsLine);
  row.append(toggle, dot, main);
  if (statusBadge) row.append(statusBadge);
  row.append(pin, archive);
  row.title = (s.title || s.id) + " · " + countHint + (s.model ? " · " + s.model : "")
    + (s.status === "WaitingInput" ? "（等待回答）" : s.busy ? "（处理中）" : "")
    + (longWait ? "（已等待子任务 ≥10 分钟）" : "")
    + (hasRunningKids ? "（任务处理中）" : "");
  row.addEventListener("click", (ev) => {
    if (row.classList.contains("pin-drag-click-block")) {
      if (ev) { ev.preventDefault(); ev.stopPropagation(); }
      return;
    }
    if (!isSessionLive(s)) { resumeSessionIn(wsId, s.id); return; }   // 历史会话先恢复
    openSessionIn(wsId, s.id);
  });
  node.appendChild(row);
  if (hasKids) {
    const children = el("div", "tree-children");
    children.hidden = true;
    // 筛选时匹配的父节点直接展开显示全部子会话；否则按展开状态
    // （expanded 键 workspace 限定：wsId:sid，跨服务器不撞名）
    const showKids = !!state.sidebar.filter || state.sidebar.expanded.has(wsId + ":" + s.id);
    if (showKids) {
      children.hidden = false;
      toggle.classList.add("open");
      if (!kids.length && childCount > 0) {
        if (showKids) requestFullSessionsForSidebar(wsId, children, "正在加载历史子会话…");
      } else renderTreeChildren(children, kids, wsId, s.id);
    }
    node.appendChild(children);
  }
  return node;
}

function toggleSidebarNode(key, toggle, kids, wsId, parentSid) {
  const children = toggle.closest(".tree-node").querySelector(".tree-children");
  if (!children) return;
  if (children.hidden) {
    children.hidden = false;
    toggle.classList.add("open");
    if (!kids.length) {
      // 展开点击 = 显式动作：过期身份在这里失效，允许本次重拉一次。
      const wsExp = (state.workspaces || []).find((w) => w.id === wsId);
      const keyExp = wsExp && workspaceToken(wsExp) ? workspaceIdentityKey(wsExp, workspaceToken(wsExp)) : null;
      if (keyExp && workspaceDetailsStale.has(keyExp)) {
        workspaceDetailsStale.delete(keyExp);
        workspaceDetailsLoaded.delete(keyExp);
      }
      requestFullSessionsForSidebar(wsId, children, "正在加载子会话…");
    } else renderTreeChildren(children, kids, wsId, parentSid);
    state.sidebar.expanded.add(key);
  } else {
    children.hidden = true;
    toggle.classList.remove("open");
    state.sidebar.expanded.delete(key);
  }
}

/* 父节点 / 「未关联」组的子节点渲染：live subagent（active !== false，
   含 Idle 存活与旧 server 无 active 字段）直显；inactive（active ===
   false）收进折叠的「历史子会话 (N)」分组（buildHistGroup，默认收起、
   点击展开）。parentSid = 宿主父会话 id（主树内）；未关联组内无父会话，
   调用方传 null → 历史组键用 __orphans__。 */
function renderTreeChildren(container, kids, wsId, parentSid) {
  container.innerHTML = "";
  const live = [], hist = [];
  for (const k of kids) (isSessionLive(k) ? live : hist).push(k);
  renderSubagentRows(container, live, false, wsId);
  const ws = (state.workspaces || []).find((w) => w.id === wsId) || state.workspace;
  const snapshot = workspaceSnapshotFor(ws);
  const totalHist = Math.max(
    hist.length,
    Number((parentSid && snapshot && snapshot.child_counts && snapshot.child_counts[parentSid]) || 0),
  );
  if (hist.length || totalHist > 0) container.appendChild(buildHistGroup(hist, wsId, parentSid, totalHist));
}

/* 渲染 subagent 行（不做活跃/历史分组）；hist=true 时行灰显小字 */
function renderSubagentRows(container, kids, hist, wsId) {
  const snapshot = workspaceSnapshotFor((state.workspaces || []).find((w) => w.id === wsId) || state.workspace);
  for (const k of kids) {
    const running = isSubagentRunning(k);
    const waiting = k.status === "WaitingInput";
    const errored = !!k.status && k.status.startsWith("Failed");
    const row = el("div", "tree-row tree-row-child" + (hist ? " tree-hist" : "") +
      (state.workspace.id === wsId && state.sessionId === k.id ? " current" : ""));
    // 子行状态点：Busy/Compacting → red，WaitingInput → cyan，Failed → yellow；
    // 明确 busy:false 且 live 的 idle 保持 green，inactive 历史保持 gray。
    const inactive = !waiting && !errored && !running
      && (k.active === false || (k.status && k.status.startsWith("Finished")));
    const idleAlive = !inactive && !running && !waiting && !errored && k.busy === false
      && (isSessionLive(k) || hasDelegateTask(k, wsId));
    const dot = el("span", "busy-dot" + (waiting ? " waiting" : errored ? " error" : running ? " busy" : idleAlive ? " busy-dot-green" : inactive ? " inactive" : ""));
    dot.setAttribute("role", "img");
    dot.setAttribute("aria-label", waiting ? "会话等待回答" : errored ? "会话失败" : running ? "会话处理中" : inactive ? "会话已结束" : "会话空闲");
    // label 优先：subagent 的任务面板标题最友好；旧 server 无 label → 回退 title/id
    // 有 label/title：两行（label/title 行 + 完整 id 行）；无则一行完整 id。
    const hasTitle = !!(k.label || k.title);
    const titleEl = el("span", "tree-id" + (hasTitle ? " has-title" : ""),
      hasTitle ? "" : k.id);
    titleEl.title = k.label || k.title || k.id;
    if (hasTitle) {
      titleEl.append(
        el("span", "tree-title", k.label || k.title),
        el("span", "tree-idline", k.id),
      );
    }
    const badge = el("span", "child-badge", "子");
    const waitBadge = waiting || sidebarPending(snapshot, k)
      ? el("span", "tree-status waiting", "等待回答") : null;
    row.append(dot, titleEl);
    if (waitBadge) row.append(waitBadge);
    row.append(badge);
    // running 的 subagent：title 提示可发送消息（点击行 openSession 是现有行为，
    // 保持不变）。Idle 但存活的 live 子行显示「空闲 · 可发送消息」（oracle Low#8）；
    // inactive 历史子行不带状态后缀。
    row.title = (k.label || k.title || k.id) + (waiting ? "（等待回答）· 可回答"
      : running ? "（处理中）· 可发送消息"
      : isSessionLive(k) ? "（空闲）· 可发送消息" : "");
    row.addEventListener("click", () => {
      if (!isSessionLive(k)) { resumeSessionIn(wsId, k.id); return; }
      openSessionIn(wsId, k.id);
    });
    container.appendChild(row);
  }
}

/* 折叠分组懒渲染阈值：组内行数 ≤ 该值时折叠态仍直接建 DOM（小组建行开销
   可忽略，且保持「折叠组内行可被查询」的既有行为）；超过该值才等首次
   展开——5000 条归档/孤儿会话每次整树重建会创建 ~73K DOM 元素，卡住数秒。 */
const EAGER_GROUP_MAX = 50;

/* 「历史子会话 (N)」折叠分组：只收 active === false 的 inactive subagent
   （live 直显组之外），默认收起，点击展开；展开状态与主会话 expanded 同
   Set 持久（内存态，不落盘）——键按宿主区分：主树内 = wsId:hist:parentSid，
   未关联组内（parentSid 为 null）= wsId:hist:__orphans__。 */
function buildHistGroup(kids, wsId, parentSid, totalCount = kids.length) {
  const key = wsId + ":hist:" + (parentSid || "__orphans__");
  const node = el("div", "tree-node");
  const row = el("div", "tree-row tree-hist-row");
  const toggle = el("button", "tree-toggle");
  toggle.type = "button";
  toggle.title = "展开 / 收起";
  toggle.addEventListener("click", (ev) => toggleTreeGroup(ev, toggle, key, wsId));
  const idEl = el("span", "tree-id tree-group tree-hist-label", "历史子会话 (" + totalCount + ")");
  row.append(toggle, idEl);
  node.appendChild(row);
  const children = el("div", "tree-children");
  const expanded = state.sidebar.expanded.has(key);
  children.hidden = !expanded;
  if (expanded) toggle.classList.add("open");
  children._lazyRender = () => {
    if (!kids.length && totalCount > 0) {
      if (!children.hidden) requestFullSessionsForSidebar(wsId, children, "正在加载历史子会话…");
    } else renderSubagentRows(children, kids, true, wsId);
  };
  if (expanded || kids.length <= EAGER_GROUP_MAX) children._lazyRender();
  node.appendChild(children);
  return node;
}

/* 「未关联」分组：孤儿 subagent 的根节点，默认折叠；展开状态持久（键
   wsId:group:orphans，与主会话 expanded 同 Set，内存态）。 */
function buildTreeGroup(label, kids, wsId) {
  const key = wsId + ":group:orphans";
  const node = el("div", "tree-node");
  const row = el("div", "tree-row");
  const toggle = el("button", "tree-toggle");
  toggle.type = "button";
  toggle.title = "展开 / 收起";
  toggle.addEventListener("click", (ev) => toggleTreeGroup(ev, toggle, key, wsId));
  const idEl = el("span", "tree-id tree-group", label);
  row.append(toggle, idEl);
  node.appendChild(row);
  const children = el("div", "tree-children");
  const expanded = state.sidebar.expanded.has(key);
  children.hidden = !expanded;   // 「未关联」分组默认折叠，点击展开
  if (expanded) toggle.classList.add("open");
  children._lazyRender = () => renderTreeChildren(children, kids, wsId, null);   // 组内历史组键 = wsId:hist:__orphans__
  if (expanded || kids.length <= EAGER_GROUP_MAX) children._lazyRender();
  node.appendChild(children);
  return node;
}

/* 「归档 (N)」折叠分组：归档会话（主会话 + 其子会话 + 归档孤儿）默认
   收起，点击展开；分组内主会话行保留 buildTreeRoot（含 pin/归档按钮，
   可直接恢复），孤儿子会话用 renderSubagentRows 渲染。点击分组内会话
   行可正常打开（与普通树行一致）。展开状态持久（键 wsId:group:archive，
   与主会话 expanded 同 Set，内存态）。 */
function buildArchiveGroup(archivedSessions, wsId, childrenByParent, totalCount = archivedSessions.length) {
  const archivedIds = new Set(archivedSessions.map((s) => s.id));
  const isMain = (s) => !s.parent_session_id && !/^(sub|btw)-/i.test(String(s.id || ""));
  // 根：无 parent 或 parent 不在归档集合内（归档孤儿）。主会话根用
  // buildTreeRoot 渲染（子会话随父显示在根的子树里）；非主根用 subagent 行。
  const roots = archivedSessions.filter((s) => !s.parent_session_id || !archivedIds.has(s.parent_session_id));
  const mainRootIds = new Set(roots.filter(isMain).map((s) => s.id));
  // 其余：parent 在归档集合内且父不是 buildTreeRoot 渲染的主根——否则会
  // 与根节点子树里的子会话重复渲染。
  const subRows = archivedSessions.filter((s) => s.parent_session_id
    && archivedIds.has(s.parent_session_id)
    && !mainRootIds.has(s.parent_session_id));
  const key = wsId + ":group:archive";
  const node = el("div", "tree-node");
  const row = el("div", "tree-row tree-archive-row");
  const toggle = el("button", "tree-toggle");
  toggle.type = "button";
  toggle.title = "展开 / 收起";
  toggle.addEventListener("click", (ev) => toggleTreeGroup(ev, toggle, key, wsId));
  const idEl = el("span", "tree-id tree-group tree-archive-label",
    "归档 (" + totalCount + ")");
  row.append(toggle, idEl);
  node.appendChild(row);
  const children = el("div", "tree-children");
  const expanded = state.sidebar.expanded.has(key);
  children.hidden = !expanded;
  if (expanded) toggle.classList.add("open");
  children._lazyRender = () => {
    if (!archivedSessions.length && totalCount > 0) {
      if (expanded) requestFullSessionsForSidebar(wsId, children, "正在加载归档会话…");
      return;
    }
    for (const s of roots) {
      if (!isMain(s)) { renderSubagentRows(children, [s], true, wsId); continue; }
      children.appendChild(buildTreeRoot(s, childrenByParent.get(s.id) || [], wsId));
    }
    if (subRows.length) renderSubagentRows(children, subRows, true, wsId);
  };
  if (expanded || archivedSessions.length <= EAGER_GROUP_MAX) children._lazyRender();
  node.appendChild(children);
  return node;
}

/* 分组折叠切换（未关联 / 历史子会话 / 归档）：默认收起，点击展开；展开
   状态写入 state.sidebar.expanded（key 由各构建函数按 wsId 前缀生成，
   与 toggleSidebarNode 同 Set，重绘后保留——内存态，不落盘）。
   展开时按需补拉完整列表（归档 / inactive 子会话被小轮询过滤掉）。 */
function toggleTreeGroup(ev, toggle, key, wsId) {
  ev.stopPropagation();
  const children = toggle.closest(".tree-node").querySelector(".tree-children");
  if (children.hidden) {
    children.hidden = false;
    toggle.classList.add("open");
    const ws = (state.workspaces || []).find((w) => w.id === wsId);
    const detailKey = ws && workspaceToken(ws) ? workspaceIdentityKey(ws, workspaceToken(ws)) : null;
    const retrying = detailKey && workspaceDetailErrors.has(detailKey);
    if (retrying) workspaceDetailErrors.delete(detailKey);
    // 懒渲染：折叠期间不建子行 DOM，首次展开时才渲染（小分组已在构建时
    // 渲染过，firstChild 非空即跳过）；收起保留 DOM，再展开不重建。
    if (children._lazyRender && (!children.firstChild || retrying)) {
      if (retrying) children.innerHTML = "";
      children._lazyRender();
    }
    state.sidebar.expanded.add(key);
    if (retrying && detailKey && !workspaceDetailRequestsPending.has(detailKey)) {
      requestFullSessionsForSidebar(wsId, children, "正在加载完整会话…");
    } else ensureFullSessions(wsId);   // 展开 = 用户要完整视图：按需补拉全量
  } else {
    children.hidden = true;
    toggle.classList.remove("open");
    state.sidebar.expanded.delete(key);
  }
}
/* =====================================================================
 * 会话重命名（✎ → PUT /api/sessions/{id}/title）
 * 侧边栏树节点与聊天标题共用 enterRename：点击标题后文本原位换成
 * <input> + ✓/×，box 上的点击 stopPropagation 屏蔽行点击（打开会话）。
 * Enter 保存、Esc 取消；空输入保存 = 清除标题（树/聊天标题回退显示 id）。
 * 旧服务器没有该端点：404/405/409 统一提示「服务器不支持重命名」。
 * 失败提示走顶部 banner（setBanner，与应用其余错误一致）而非行内红字：
 * 实现简单、不打断编辑流程——编辑框保留，可改完重试。
 * ===================================================================*/
function enterRename(titleEl, s, afterSave) {
  const box = el("span", "rename-box");
  const input = document.createElement("input");
  input.type = "text";
  input.className = "rename-input";
  input.value = s.title || "";
  input.spellcheck = false;
  input.title = "Enter 保存，Esc 取消；留空保存 = 清除标题";
  const save = el("button", "rename-save", "✓");
  save.type = "button";
  save.title = "保存";
  const cancel = el("button", "rename-cancel", "×");
  cancel.type = "button";
  cancel.title = "取消";
  box.append(input, save, cancel);
  titleEl.replaceWith(box);

  // 编辑态内的任何点击都不冒泡到行（行点击 = 打开会话）
  box.addEventListener("click", (ev) => ev.stopPropagation());

  const leave = () => {
    state.renameActive = false;
    box.replaceWith(titleEl);   // 取消：恢复原标题元素（若已随重绘 detached，安全无操作）
  };

  const doSave = async () => {
    const val = input.value.trim();
    input.disabled = true;      // 防重复提交
    // 树 DOM 可能持有轮询前旧数组里的对象引用（会话数据未变时 renderSidebarTree
    // 被签名跳过、不重绘，但 state.lastList 每次轮询都是新数组）：保存时按 id
    // 从 state.lastList 重新解析，确保写回的是当前渲染所用的对象
    const cur = (state.lastList || []).find((x) => x.id === s.id) || s;
    const ok = await saveTitle(cur, val);
    if (!ok) { input.disabled = false; input.focus(); return; }   // 失败：保留编辑框可重试
    state.renameActive = false;
    afterSave();                // 成功：调用方重绘树或聊天标题
  };

  save.addEventListener("click", () => doSave());
  cancel.addEventListener("click", () => leave());
  input.addEventListener("keydown", (ev) => {
    ev.stopPropagation();       // 不冒泡：Esc 不触发关侧边栏等全局处理
    if (ev.key === "Enter") { ev.preventDefault(); doSave(); }
    else if (ev.key === "Escape") { ev.preventDefault(); leave(); }
  });
  input.focus();
  input.select();
  state.renameActive = true;    // 编辑期间轮询树重绘跳过，避免编辑框被冲掉
}

/* PUT 保存标题；成功写回传入的会话对象（即 state.lastList 里的对象，
   空=清除 → null，树/聊天标题回退显示 id）。返回是否成功（false 时调用方
   保留编辑框）。 */
async function saveTitle(s, newTitle) {
  try {
    const res = await api("/api/sessions/" + encodeURIComponent(s.id) + "/title",
      { method: "PUT", body: JSON.stringify({ title: newTitle }) });
    if (res.status === 401 || res.status === 403) {
      setBanner("⚠ 认证失败：请检查 Token。");
      return false;
    }
    if (!res.ok) {
      // 旧服务器没有 title 端点：axum 对未知路径回 404、对已知路径错方法回 405；
      // 409 归入同一类，统一提示不支持重命名
      if (res.status === 404 || res.status === 405 || res.status === 409) {
        setBanner("⚠ 服务器不支持重命名。", true);
      } else {
        setBanner("⚠ 重命名失败：HTTP " + res.status, true);
      }
      return false;
    }
    s.title = newTitle || null;
    syncDocumentTitle();   // /rename 或行内重命名成功后同步标签页标题
    return true;
  } catch (e) {
    setBanner("⚠ 重命名失败：" + e.message, true);
    return false;
  }
}

/* PUT 切换置顶（📌 → PUT /api/sessions/{id}/pin {"pinned": bool}）；成功写回
   目标 workspace 会话对象（workspaceListFor）并回调重绘树。旧服务器没有 pin 端点：404/405 统一提示「服务器不支持置顶」
   （与重命名一致）；pinned 字段缺失（undefined）视为未置顶。
   会话顺序信任后端（pinned 置顶在前、组内 last_active_at 降序），前端不重排。
   ws 可选（跨服务器树节点传所属 workspace；缺省 = 激活 workspace，
   既有调用不变）：请求打到目标服务器，避免背景服务器的置顶打到激活服务器。 */
async function togglePin(s, afterToggle, ws) {
  const targetWs = ws || state.workspace;
  if (!workspaceToken(targetWs)) { setBanner("⚠ 请先输入 Token。", true); return; }
  const target = s.pinned !== true;   // 兼容旧 server 无 pinned 字段：undefined → 置顶
  try {
    const res = await apiFor(targetWs, "/api/sessions/" + encodeURIComponent(s.id) + "/pin",
      { method: "PUT", body: JSON.stringify({ pinned: target }) });
    if (res.status === 401 || res.status === 403) {
      setBanner("⚠ 认证失败：请检查 Token。");
      return;
    }
    if (!res.ok) {
      if (res.status === 404 || res.status === 405) {
        setBanner("⚠ 服务器不支持置顶。", true);
      } else {
        setBanner("⚠ 置顶失败：HTTP " + res.status, true);
      }
      return;
    }
    // 轮询可能已换掉缓存里的对象引用（会话数据未变时树不重绘，
    // 但数组每轮都是新的）：按 id 重新解析当前对象再写回，确保重绘反映新状态
    const cur = workspaceListFor(targetWs).find((x) => x.id === s.id) || s;
    cur.pinned = target;
    // 取消后移除；重新置顶也先当作新项，排序时插到已记录项之前（最近置顶在最上）。
    removePinOrder(targetWs.id, s.id);
    afterToggle();
  } catch (e) {
    setBanner("⚠ 置顶失败：" + e.message, true);
  }
}

/* PUT 切换归档（🗄 → PUT /api/sessions/{id}/archive {"archived": bool}）；
   成功写回目标 workspace 会话对象（workspaceListFor）并回调调用方重绘
   （树主节点使用）。旧服务器没有 archive 端点：404/405 统一提示
   「服务器不支持归档」（与置顶/重命名一致）；archived 字段缺失
   （undefined）视为未归档。会话顺序信任后端（未归档在前、归档最后），
   前端不重排。
   ws 可选（跨服务器树节点传所属 workspace；缺省 = 激活 workspace，
   既有调用不变）：请求打到目标服务器。 */
async function toggleArchived(s, afterToggle, ws) {
  const targetWs = ws || state.workspace;
  if (!workspaceToken(targetWs)) { setBanner("⚠ 请先输入 Token。", true); return; }
  const target = s.archived !== true;   // 兼容旧 server 无 archived 字段：undefined → 归档
  try {
    const res = await apiFor(targetWs, "/api/sessions/" + encodeURIComponent(s.id) + "/archive",
      { method: "PUT", body: JSON.stringify({ archived: target }) });
    if (res.status === 401 || res.status === 403) {
      setBanner("⚠ 认证失败：请检查 Token。");
      return;
    }
    if (!res.ok) {
      if (res.status === 404 || res.status === 405) {
        setBanner("⚠ 服务器不支持归档。", true);
      } else {
        setBanner("⚠ 归档失败：HTTP " + res.status, true);
      }
      return;
    }
    // 轮询可能已换掉缓存里的对象引用（会话数据未变时树不重绘，
    // 但数组每轮都是新的）：按 id 重新解析当前对象再写回，确保重绘反映新状态
    const cur = workspaceListFor(targetWs).find((x) => x.id === s.id) || s;
    cur.archived = target;
    if (target) removePinOrder(targetWs.id, s.id);
    afterToggle();
  } catch (e) {
    setBanner("⚠ 归档失败：" + e.message, true);
  }
}
