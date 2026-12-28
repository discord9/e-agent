/* =============================================================================
 * models.js — 当前会话模型选择器（composer 左下角「模型 · …」入口）
 *
 * 加载顺序：server.rs 把本文件拼进同一个 app <script>，位置在 sessions.js
 * 之后、sse.js 之前（sse.js 尾部的 init() 会经 updateComposerMeta 调
 * syncModelPicker，所以定义必须早于 init 执行）。
 *
 * 后端约定：
 *   GET  /api/models                                   -> ["<profile>", ...]
 *   GET  /api/providers                                -> [{name, discoverable}]
 *   GET  /api/providers/{encodeURIComponent(name)}/models
 *                                                      -> {provider, ids:[...], note?}
 *        （发现失败不靠状态码区分：失败/空列表的固定短句都在 note 里；不回显
 *         上游 body/URL/key，渲染时一律当纯文本。）
 *   POST /api/sessions/{id}/model
 *        {profile} | {provider, model, effort?, context_window?}
 *                                                      -> {ok, model, kind:"temporary"|"profile"}
 *   会话列表行额外带 model_kind（"temporary" | "profile"，旧服务没有该字段）。
 *
 * 为什么要确认「历史传输」：切换供应商会改变本会话完整历史被发送给谁；
 * 目标供应商未知（配置项）或无法确认当前供应商时，同样先让用户明确确认，
 * 取消/关闭面板都不发请求。
 *
 * 本步非目标（故意不做）：保存/管理模型配置、写项目或全局默认、角色/项目
 * 覆盖、后台自动发现或定时刷新（供应商模型列表只在用户点「加载列表/刷新
 * 列表」时请求）、按模型字符串推断供应商。斜杠命令 /model 的语义与补全
 * 保持原样（见 sessions.js），本文件只加一个 composer 入口。
 * ===========================================================================*/
"use strict";

const MODEL_PICK_VIEW_HOME = "home";
const MODEL_PICK_VIEW_BROWSE = "browse";
const MODEL_PICK_VIEW_DETAIL = "detail";
const MODEL_PICK_PAGE = 50;   // 过滤后列表的首屏行数；“显示更多”分批追加，全部可达

/* 选择器状态：全部为内存态（临时选择只活到进程结束，重启后回到配置模型）。
   target = 打开面板时捕获的 {ws, wsId, sid}：所有请求/提交都以它为准，
   切会话或切 workspace 后既不会把请求打到别的会话，也不会把迟到的响应
   画到新会话上。 */
const modelPicker = {
  open: false,
  view: MODEL_PICK_VIEW_HOME,
  target: null,
  profiles: { status: "idle", items: [], error: "", seq: 0, ctrl: null },
  providers: { status: "idle", items: [], error: "", seq: 0, ctrl: null },
  provider: "",           // 浏览视图当前选中的供应商（未加载模型列表）
  models: { status: "idle", provider: "", ids: [], note: "", error: "", seq: 0, ctrl: null },
  query: "",              // 首页搜索
  browseQuery: "",        // 供应商视图：搜索 + 手填模型 ID（可含斜杠）
  profileLimit: MODEL_PICK_PAGE,   // 首页过滤结果的已展开行数（全量可搜，分批展示）
  modelLimit: MODEL_PICK_PAGE,     // 供应商模型过滤结果的已展开行数
  candidate: null,        // {kind:"profile", profile} | {kind:"model", provider, model}
  returnView: MODEL_PICK_VIEW_HOME,
  effort: "",
  contextWindow: "",
  ack: false,             // 历史传输变更确认（每次选模型都要重新确认）
  submitting: false,
  submitSeq: 0,
  status: "",
  statusError: false,
};

/* 刻意不记忆「当前供应商」：本页看到的 session 列表可能已过期（/model 在
   TUI 或另一标签切到了别家、外部改动后列表还没刷新），据此免确认会把历史
   发给用户没预期的供应商。因此面板只陈述“目标是谁”，每次都要求确认。 */

const modelPickEls = {
  pick: null, label: null, badge: null, backdrop: null, panel: null,
  title: null, back: null, close: null, status: null, body: null,
  // 视图内节点（每次重建视图时重置）
  rows: null, manual: null, note: null, providerSelect: null, loadBtn: null,
  search: null, ack: null, submit: null,
};

function modelPickResetViewRefs() {
  modelPickEls.rows = null;
  modelPickEls.manual = null;
  modelPickEls.note = null;
  modelPickEls.providerSelect = null;
  modelPickEls.loadBtn = null;
  modelPickEls.search = null;
  modelPickEls.ack = null;
  modelPickEls.submit = null;
}

/* ===== 基础工具 ========================================================== */

function modelPickButton(cls, text, onClick) {
  const b = el("button", cls, text);
  b.type = "button";
  b.addEventListener("click", onClick);
  return b;
}

function modelPickHint(text, cls) {
  return el("p", "model-hint" + (cls ? " " + cls : ""), text);
}

/* 供应商模型列表的 idle 状态（打开面板/切供应商都要重置，合并同一份字面量）。 */
function modelPickIdleModels() {
  return { status: "idle", provider: "", ids: [], note: "", error: "", seq: modelPicker.models.seq, ctrl: null };
}

/* 过滤结果分批展示：按钮只追加下一批，保证超长列表也能全部点到。 */
function modelPickMoreButton(remaining, onClick) {
  return modelPickButton("model-btn model-more", "显示更多（还有 " + remaining + " 项）", onClick);
}

/* 当前会话行（来自 /api/sessions 缓存）；没有会话/行时返回 null。 */
function modelPickCurrentRow() {
  if (!state.sessionId) return null;
  const list = state.lastList || [];
  for (const s of list) if (s && s.id === state.sessionId) return s;
  return null;
}

function modelPickRowKind(row) {
  return row && typeof row.model_kind === "string" ? row.model_kind : "";
}

function modelPickTargetCurrent() {
  const t = modelPicker.target;
  return !!(t && state.sessionId === t.sid
    && state.workspace && state.workspace.id === t.wsId);
}

/* ===== composer 入口（当前模型 / 已知供应商 / 临时标记） ================= */

function updateModelPickEntry() {
  const pick = modelPickEls.pick;
  if (!pick) return;
  if (!state.sessionId) {
    if (!pick.hidden) pick.hidden = true;
    pick.setAttribute("aria-expanded", "false");
    return;
  }
  const row = modelPickCurrentRow();
  const model = row && row.model ? String(row.model) : "";
  const temp = modelPickRowKind(row) === "temporary";
  const text = model ? "模型 · " + model : "模型 · 选择";
  if (modelPickEls.label && modelPickEls.label.textContent !== text) {
    modelPickEls.label.textContent = text;
  }
  if (modelPickEls.badge) {
    const wantHidden = !temp;
    if (modelPickEls.badge.hidden !== wantHidden) modelPickEls.badge.hidden = wantHidden;
  }
  const title = model
    ? "当前会话模型：" + model
      + (temp ? "（临时，仅本次运行；重启后恢复配置模型）" : "")
    : "切换当前会话的模型";
  if (pick.title !== title) pick.title = title;
  if (pick.hidden) pick.hidden = false;
  pick.setAttribute("aria-expanded", modelPicker.open ? "true" : "false");
}

/* 会话列表/轮询/打开会话都会调到这里（见 sessions.js 的 updateComposerMeta）：
   刷新入口按钮，并在当前会话或 workspace 已经变了时关掉选择器（不发请求）。 */
function syncModelPicker() {
  updateModelPickEntry();
  if (!modelPicker.open) return;
  if (!modelPickTargetCurrent()) closeModelPicker(false);
}

/* ===== 打开 / 关闭 ======================================================= */

function modelPickAbortRequests() {
  for (const key of ["profiles", "providers", "models"]) {
    const st = modelPicker[key];
    st.seq += 1;               // 让在途响应失效（乱序响应一律丢弃）
    if (st.ctrl) {
      try { st.ctrl.abort(); } catch (_e) { /* abort 失败不影响状态 */ }
      st.ctrl = null;
    }
  }
}

function modelPickResetData() {
  modelPickAbortRequests();
  modelPicker.profiles = { status: "idle", items: [], error: "", seq: modelPicker.profiles.seq, ctrl: null };
  modelPicker.providers = { status: "idle", items: [], error: "", seq: modelPicker.providers.seq, ctrl: null };
  modelPicker.models = modelPickIdleModels();
}

function modelPickSetStatus(text, isError) {
  modelPicker.status = text || "";
  modelPicker.statusError = !!isError;
  const box = modelPickEls.status;
  if (!box) return;
  box.textContent = modelPicker.status;      // 安全文本：只用 textContent
  box.className = "model-status" + (isError ? " error" : "");
  box.hidden = !modelPicker.status;
}

function openModelPicker() {
  if (!state.sessionId || !state.workspace) return;
  modelPickResetData();
  modelPicker.open = true;
  modelPicker.view = MODEL_PICK_VIEW_HOME;
  modelPicker.target = { ws: state.workspace, wsId: state.workspace.id, sid: state.sessionId };
  modelPicker.provider = "";
  modelPicker.query = "";
  modelPicker.browseQuery = "";
  modelPicker.profileLimit = MODEL_PICK_PAGE;
  modelPicker.modelLimit = MODEL_PICK_PAGE;
  modelPicker.candidate = null;
  modelPicker.returnView = MODEL_PICK_VIEW_HOME;
  modelPicker.effort = "";
  modelPicker.contextWindow = "";
  modelPicker.ack = false;
  modelPicker.submitting = false;
  modelPicker.submitSeq += 1;
  modelPickSetStatus("", false);
  if (modelPickEls.backdrop) modelPickEls.backdrop.hidden = false;
  if (modelPickEls.panel) modelPickEls.panel.hidden = false;
  updateModelPickEntry();
  modelPickRender();
  loadModelPickProfiles();
  modelPickFocus();
}

function closeModelPicker(restoreFocus) {
  modelPickAbortRequests();
  modelPicker.submitSeq += 1;          // 在途 POST 的响应不得再改 UI
  const wasOpen = modelPicker.open || (modelPickEls.panel && !modelPickEls.panel.hidden);
  modelPicker.open = false;
  modelPicker.submitting = false;
  modelPicker.target = null;
  modelPicker.candidate = null;
  modelPicker.view = MODEL_PICK_VIEW_HOME;
  modelPickResetViewRefs();
  if (modelPickEls.panel) modelPickEls.panel.hidden = true;
  if (modelPickEls.backdrop) modelPickEls.backdrop.hidden = true;
  if (modelPickEls.body) modelPickEls.body.replaceChildren();
  modelPickSetStatus("", false);
  updateModelPickEntry();
  if (restoreFocus && wasOpen && modelPickEls.pick) modelPickEls.pick.focus();
}

function modelPickFocus() {
  const wide = (typeof window !== "undefined" && window.innerWidth) ? window.innerWidth > 600 : true;
  if (wide && modelPickEls.search) { modelPickEls.search.focus(); return; }
  if (modelPickEls.panel) modelPickEls.panel.focus();
}

function modelPickBack() {
  if (!modelPicker.open) return;
  modelPickSetStatus("", false);
  modelPicker.view = modelPicker.view === MODEL_PICK_VIEW_DETAIL
    ? modelPicker.returnView : MODEL_PICK_VIEW_HOME;
  modelPickRender();
  if (modelPickEls.title) modelPickEls.title.focus();
}

/* ===== 渲染 ============================================================= */

function modelPickRender() {
  if (!modelPicker.open) return;
  const body = modelPickEls.body;
  if (!body) return;
  modelPickResetViewRefs();
  const view = modelPicker.view;
  if (modelPickEls.title) {
    modelPickEls.title.textContent = view === MODEL_PICK_VIEW_BROWSE ? "浏览供应商"
      : view === MODEL_PICK_VIEW_DETAIL ? "在本会话使用" : "选择模型";
  }
  if (modelPickEls.back) modelPickEls.back.hidden = view === MODEL_PICK_VIEW_HOME;
  const nodes = view === MODEL_PICK_VIEW_BROWSE ? modelPickBrowseNodes()
    : view === MODEL_PICK_VIEW_DETAIL ? modelPickDetailNodes() : modelPickHomeNodes();
  body.replaceChildren(...nodes);
  modelPickSetStatus(modelPicker.status, modelPicker.statusError);
}

function modelPickHomeNodes() {
  const nodes = [];
  const t = modelPicker.target;
  const row = t && state.sessionId === t.sid ? modelPickCurrentRow() : null;
  const model = row && row.model ? String(row.model) : "";
  const current = el("div", "model-current");
  current.append(el("div", "model-current-label", "当前会话"));
  const line = el("div", "model-current-line");
  line.append(el("span", "model-current-name", model || "未知模型"));
  if (modelPickRowKind(row) === "temporary") line.append(el("span", "model-badge", "临时"));
  current.append(line);
  current.append(el("p", "model-hint",
    "临时选择只影响当前运行会话；服务重启或恢复会话后回到配置模型。"));
  nodes.push(current);

  const search = el("input", "model-input");
  search.type = "search";
  search.value = modelPicker.query;
  search.placeholder = "搜索已配置模型";
  search.setAttribute("aria-label", "搜索已配置模型");
  search.addEventListener("input", () => {
    modelPicker.query = search.value;
    modelPicker.profileLimit = MODEL_PICK_PAGE;
    modelPickRenderHomeRows();
  });
  modelPickEls.search = search;
  nodes.push(search);

  nodes.push(el("h3", "model-section-title", "已配置模型"));
  const rows = el("div", "model-rows");
  modelPickEls.rows = rows;
  nodes.push(rows);
  modelPickRenderHomeRows();

  const actions = el("div", "model-actions");
  actions.append(modelPickButton("model-btn", "取消", () => closeModelPicker(true)));
  actions.append(modelPickButton("model-btn primary", "浏览供应商", () => {
    modelPicker.view = MODEL_PICK_VIEW_BROWSE;
    modelPicker.browseQuery = "";
    modelPicker.provider = "";
    modelPicker.modelLimit = MODEL_PICK_PAGE;
    modelPicker.models = modelPickIdleModels();
    modelPickSetStatus("", false);
    modelPickRender();
    if (modelPicker.providers.status !== "ready") loadModelPickProviders();
  }));
  nodes.push(actions);
  return nodes;
}

function modelPickRenderHomeRows() {
  const box = modelPickEls.rows;
  if (!box) return;
  const st = modelPicker.profiles;
  const nodes = [];
  if (st.status === "loading") {
    nodes.push(modelPickHint("读取已配置模型…"));
  } else if (st.status === "error") {
    nodes.push(modelPickHint(st.error || "读取失败", "error"));
    nodes.push(modelPickButton("model-btn", "重试", () => loadModelPickProfiles()));
  } else if (st.status === "idle") {
    nodes.push(modelPickHint("尚未读取已配置模型。"));
  } else {
    const q = modelPicker.query.trim().toLowerCase();
    const shown = st.items.filter((p) => !q || p.toLowerCase().includes(q));
    const row = modelPickCurrentRow();
    const currentModel = row && row.model ? String(row.model) : "";
    if (!st.items.length) nodes.push(modelPickHint("没有已配置的模型。"));
    else if (!shown.length) nodes.push(modelPickHint("没有匹配的配置，换个关键词。"));
    const visible = shown.slice(0, Math.max(MODEL_PICK_PAGE, modelPicker.profileLimit));
    for (const profile of visible) {
      nodes.push(modelPickProfileRow(profile, profile === currentModel));
    }
    if (visible.length < shown.length) {
      nodes.push(modelPickMoreButton(shown.length - visible.length, () => {
        modelPicker.profileLimit += MODEL_PICK_PAGE;
        modelPickRenderHomeRows();
      }));
    }
  }
  box.replaceChildren(...nodes);
}

function modelPickProfileRow(profile, isCurrent) {
  const b = el("button", "model-row" + (isCurrent ? " current" : ""));
  b.type = "button";
  const main = el("span", "model-row-main");
  main.append(el("span", "model-row-name", profile));
  main.append(el("span", "model-row-sub", "已配置" + (isCurrent ? " · 当前使用" : "")));
  b.append(main);
  if (isCurrent) b.append(el("span", "model-row-flag", "✓"));
  else b.append(el("span", "model-row-flag", "→"));
  b.addEventListener("click", () => modelPickChoose({ kind: "profile", profile: profile }));
  return b;
}

function modelPickProviderInfo(name) {
  const items = modelPicker.providers.items || [];
  for (const p of items) if (p.name === name) return p;
  return null;
}

function modelPickBrowseNodes() {
  const nodes = [];
  const pst = modelPicker.providers;
  const items = pst.items || [];
  if (items.length && (!modelPicker.provider
      || !items.some((p) => p.name === modelPicker.provider))) {
    // 默认选第一个供应商，但不自动加载它的模型列表（显式加载）。
    modelPicker.provider = items[0].name;
    modelPicker.models = modelPickIdleModels();
  }

  const select = el("select", "model-input");
  select.setAttribute("aria-label", "供应商");
  if (!items.length) {
    const opt = el("option", "", pst.status === "loading" ? "读取供应商…" : "无可用供应商");
    opt.value = "";
    select.append(opt);
    select.disabled = true;
  } else {
    for (const p of items) {
      const opt = el("option", "", p.name + (p.discoverable ? "" : "（无法列出模型）"));
      opt.value = p.name;
      select.append(opt);
    }
    select.value = modelPicker.provider;
  }
  select.addEventListener("change", () => {
    modelPicker.provider = select.value;
    modelPicker.browseQuery = "";
    modelPicker.modelLimit = MODEL_PICK_PAGE;
    modelPicker.models = modelPickIdleModels();
    modelPickSetStatus("", false);
    if (modelPickEls.search) modelPickEls.search.value = "";
    modelPickRenderBrowseRows();
    modelPickUpdateLoadButton();
  });
  modelPickEls.providerSelect = select;

  const row = el("div", "model-field-row");
  const field = el("label", "model-field");
  field.append(el("span", "model-field-label", "供应商"));
  field.append(select);
  row.append(field);
  const load = modelPickButton("model-btn", "加载列表", () => loadModelPickProviderModels());
  row.append(load);
  modelPickEls.loadBtn = load;
  nodes.push(row);

  if (pst.status === "error") {
    nodes.push(modelPickHint(pst.error || "读取供应商失败", "error"));
    nodes.push(modelPickButton("model-btn", "重试读取供应商", () => loadModelPickProviders()));
  }

  const search = el("input", "model-input");
  search.type = "search";
  search.value = modelPicker.browseQuery;
  search.placeholder = "搜索或手填模型 ID（可含斜杠）";
  search.setAttribute("aria-label", "搜索或手填模型 ID");
  search.addEventListener("input", () => {
    modelPicker.browseQuery = search.value;
    modelPicker.modelLimit = MODEL_PICK_PAGE;
    modelPickRenderBrowseRows();
  });
  modelPickEls.search = search;
  nodes.push(search);

  const manual = el("div", "model-manual");
  const note = modelPickHint("");
  const rows = el("div", "model-rows");
  modelPickEls.manual = manual;
  modelPickEls.note = note;
  modelPickEls.rows = rows;
  nodes.push(manual, note, rows);

  const actions = el("div", "model-actions");
  actions.append(modelPickButton("model-btn", "取消", () => closeModelPicker(true)));
  actions.append(modelPickButton("model-btn", "返回", () => modelPickBack()));
  nodes.push(actions);

  modelPickUpdateLoadButton();
  modelPickRenderBrowseRows();
  return nodes;
}

function modelPickUpdateLoadButton() {
  const btn = modelPickEls.loadBtn;
  if (!btn) return;
  const provider = modelPicker.provider;
  const info = modelPickProviderInfo(provider);
  const st = modelPicker.models;
  if (!provider) {
    btn.textContent = "加载列表";
    btn.disabled = true;
    return;
  }
  if (info && !info.discoverable) {
    btn.textContent = "无法列出";
    btn.disabled = true;
    return;
  }
  if (st.status === "loading") {
    btn.textContent = "加载中…";
    btn.disabled = true;
    return;
  }
  btn.textContent = st.status === "ready" && st.provider === provider ? "刷新列表" : "加载列表";
  btn.disabled = !info;   // 供应商列表还没读到：先等它
}

function modelPickRenderBrowseRows() {
  const rows = modelPickEls.rows;
  if (!rows) return;
  const manual = modelPickEls.manual;
  if (manual) manual.replaceChildren();
  const noteBox = modelPickEls.note;
  const provider = modelPicker.provider;
  const info = modelPickProviderInfo(provider);
  const st = modelPicker.models;
  const q = modelPicker.browseQuery.trim();
  const nodes = [];

  if (manual && provider && q) {
    const b = el("button", "model-row manual");
    b.type = "button";
    const main = el("span", "model-row-main");
    main.append(el("span", "model-row-name", "使用输入的 ID：" + q));
    main.append(el("span", "model-row-sub", "按原样提交，不自动拼接供应商前缀"));
    b.append(main, el("span", "model-row-flag", "→"));
    b.addEventListener("click", () => modelPickChoose({ kind: "model", provider: provider, model: q }));
    manual.append(b);
  }

  const ready = st.status === "ready" && st.provider === provider;
  const note = ready ? String(st.note || "") : "";
  if (noteBox) {
    noteBox.textContent = note;          // 服务端的固定短句（失败/空列表都在这里）
    noteBox.hidden = !note;
  }

  if (!provider) {
    nodes.push(modelPickHint("先选择供应商；也可以直接在上面输入完整模型 ID。"));
  } else if (info && !info.discoverable) {
    nodes.push(modelPickHint("该供应商不支持自动列出模型；请手填完整模型 ID 后使用。"));
  } else if (st.status === "loading") {
    nodes.push(modelPickHint("正在读取模型列表…"));
  } else if (st.status === "error") {
    nodes.push(modelPickHint(st.error || "读取模型列表失败", "error"));
    nodes.push(modelPickButton("model-btn", "重试加载", () => loadModelPickProviderModels()));
  } else if (!ready) {
    nodes.push(modelPickHint("尚未加载模型列表。点「加载列表」，或直接输入模型 ID。"));
  } else {
    const ql = q.toLowerCase();
    const ids = st.ids.filter((id) => !ql || id.toLowerCase().includes(ql));
    if (!st.ids.length) {
      // 空列表 / 发现失败的固定短句已经在上面的 note 里；这里只在 note 缺失
      // 时给出手填兜底提示（两者不重复刷一屏）。
      if (!note) nodes.push(modelPickHint("该供应商没有返回模型 ID；可手填完整 ID。"));
    } else if (!ids.length) {
      nodes.push(modelPickHint("没有匹配的模型 ID。"));
    }
    const visible = ids.slice(0, Math.max(MODEL_PICK_PAGE, modelPicker.modelLimit));
    for (const id of visible) {
      const b = el("button", "model-row");
      b.type = "button";
      const main = el("span", "model-row-main");
      main.append(el("span", "model-row-name", id));
      main.append(el("span", "model-row-sub", provider));
      b.append(main, el("span", "model-row-flag", "→"));
      b.addEventListener("click", () => modelPickChoose({ kind: "model", provider: provider, model: id }));
      nodes.push(b);
    }
    if (visible.length < ids.length) {
      nodes.push(modelPickMoreButton(ids.length - visible.length, () => {
        modelPicker.modelLimit += MODEL_PICK_PAGE;
        modelPickRenderBrowseRows();
      }));
    }
  }
  rows.replaceChildren(...nodes);
}

/* 每次在选择器里切换都要求确认「下一次调用把历史发到哪」：本页缓存的会话行
   可能已过期（/model 在 TUI/另一标签换了供应商、外部改动后列表未刷新），
   所以不按本地同名列表免确认，也不声称供应商一定改变——只陈述目标是谁。 */
function modelPickTransport() {
  const cand = modelPicker.candidate;
  let text = "";
  if (cand && cand.kind === "model") {
    text = "下一次模型调用会把本会话历史和新消息发送给供应商 " + String(cand.provider || "")
      + "（模型 " + String(cand.model || "") + "）。";
  } else if (cand && cand.kind === "profile") {
    text = "下一次模型调用会把本会话历史和新消息发送给配置项 " + String(cand.profile || "")
      + " 解析出的供应商与模型。";
  }
  return { needed: true, text: text };
}

function modelPickDetailNodes() {
  const nodes = [];
  const cand = modelPicker.candidate || { kind: "profile", profile: "" };
  const isModel = cand.kind === "model";
  const box = el("div", "model-current");
  box.append(el("div", "model-current-label", isModel ? "供应商模型" : "配置模型"));
  const line = el("div", "model-current-line");
  line.append(el("span", "model-current-name", isModel ? cand.model : cand.profile));
  if (isModel) line.append(el("span", "model-current-provider", String(cand.provider || "")));
  box.append(line);
  box.append(el("p", "model-hint",
    "只改当前运行中的会话；服务重启或恢复会话后回到配置模型。"));
  nodes.push(box);

  if (isModel) {
    const row = el("div", "model-two");
    const effortField = el("label", "model-field");
    effortField.append(el("span", "model-field-label", "推理强度（可选）"));
    const effort = el("input", "model-input");
    effort.type = "text";
    effort.value = modelPicker.effort;
    effort.placeholder = "留空＝供应商默认（如 high）";
    effort.setAttribute("aria-label", "推理强度");
    effort.addEventListener("input", () => { modelPicker.effort = effort.value; });
    effortField.append(effort);
    const cwField = el("label", "model-field");
    cwField.append(el("span", "model-field-label", "上下文上限（可选）"));
    const cw = el("input", "model-input");
    cw.type = "number";
    cw.min = "1";
    cw.value = modelPicker.contextWindow;
    cw.placeholder = "留空不设上限";
    cw.setAttribute("aria-label", "上下文上限（tokens）");
    cw.addEventListener("input", () => { modelPicker.contextWindow = cw.value; });
    cwField.append(cw);
    row.append(effortField, cwField);
    nodes.push(row);
    nodes.push(modelPickHint("推理强度留空使用供应商默认值。上下文上限留空时，不按窗口大小自动压缩。"));
  }

  const transport = modelPickTransport();
  if (transport.needed) {
    const warn = el("div", "model-warn");
    warn.append(el("p", "model-warn-text", transport.text));
    const ack = el("label", "model-ack");
    const boxEl = el("input", "");
    boxEl.type = "checkbox";
    boxEl.checked = !!modelPicker.ack;
    boxEl.addEventListener("change", () => {
      modelPicker.ack = !!boxEl.checked;
      modelPickUpdateSubmitState();
    });
    ack.append(boxEl, el("span", "", "我明白，按上面的目标继续"));
    warn.append(ack);
    modelPickEls.ack = boxEl;
    nodes.push(warn);
  }

  const actions = el("div", "model-actions");
  actions.append(modelPickButton("model-btn", "取消", () => {
    modelPicker.view = modelPicker.returnView;
    modelPickSetStatus("", false);
    modelPickRender();
    if (modelPickEls.title) modelPickEls.title.focus();
  }));
  const submit = modelPickButton("model-btn primary", "在本会话使用", () => submitModelPickerChoice());
  modelPickEls.submit = submit;
  actions.append(submit);
  nodes.push(actions);
  modelPickUpdateSubmitState();
  return nodes;
}

function modelPickUpdateSubmitState() {
  const btn = modelPickEls.submit;
  if (!btn) return;
  const transport = modelPickTransport();
  const blocked = modelPicker.submitting || (transport.needed && !modelPicker.ack);
  btn.disabled = blocked;
  btn.textContent = modelPicker.submitting ? "切换中…" : "在本会话使用";
  btn.title = !modelPicker.submitting && transport.needed && !modelPicker.ack
    ? "请先勾选确认历史传输变更" : "切换当前会话的模型";
}

function modelPickChoose(candidate) {
  if (!modelPicker.open) return;
  modelPicker.candidate = candidate;
  modelPicker.returnView = modelPicker.view === MODEL_PICK_VIEW_DETAIL
    ? modelPicker.returnView : modelPicker.view;
  modelPicker.effort = "";
  modelPicker.contextWindow = "";
  modelPicker.ack = false;
  modelPickSetStatus("", false);
  modelPicker.view = MODEL_PICK_VIEW_DETAIL;
  modelPickRender();
  if (modelPickEls.title) modelPickEls.title.focus();
}

/* ===== 数据加载（显式 / 带序校验） ======================================= */

function modelPickErrorText(e) {
  return String((e && e.message) || e || "请求失败");
}

function modelPickAuthError(status) {
  if (status === 401 || status === 403) return "认证失败：请检查 Token。";
  return "";
}

/* 发现接口的失败固定短句在 JSON 的 note 字段里（服务端刻意不回显上游
   body/URL/key）：非 2xx 时只认它，拿不到就退回状态码——绝不把任意响应
   文本直接塞进 UI。读取 body 后不再需要它。 */
async function modelPickResponseNote(res) {
  let note = "";
  try {
    const text = await res.text();
    const parsed = JSON.parse(text);
    if (parsed && typeof parsed.note === "string") note = parsed.note.trim();
  } catch (_e) { note = ""; }
  return note;
}

function modelPickSanitizeProfiles(data) {
  if (!Array.isArray(data)) throw new Error("模型配置列表格式不正确。");
  const out = [];
  const seen = new Set();
  for (const item of data) {
    if (typeof item !== "string") continue;
    const name = item.trim();
    if (!name || seen.has(name)) continue;
    seen.add(name);
    out.push(name);
  }
  return out;
}

function modelPickSanitizeProviders(data) {
  if (!Array.isArray(data)) throw new Error("供应商列表格式不正确。");
  const out = [];
  const seen = new Set();
  for (const item of data) {
    if (!item || typeof item !== "object") continue;
    const name = typeof item.name === "string" ? item.name.trim() : "";
    if (!name || seen.has(name)) continue;
    seen.add(name);
    out.push({ name: name, discoverable: item.discoverable === true });
  }
  return out;
}

function modelPickSanitizeModels(data, provider) {
  if (!data || typeof data !== "object") throw new Error("模型列表格式不正确。");
  if (typeof data.provider === "string" && data.provider && data.provider !== provider) {
    throw new Error("模型列表属于其他供应商。");
  }
  if (!Array.isArray(data.ids)) throw new Error("模型列表缺少 ids。");
  const ids = [];
  const seen = new Set();
  for (const item of data.ids) {
    if (typeof item !== "string") continue;
    const id = item.trim();
    if (!id || seen.has(id)) continue;
    seen.add(id);
    ids.push(id);
  }
  return { ids: ids, note: typeof data.note === "string" ? data.note : "" };
}

async function loadModelPickProfiles() {
  const t = modelPicker.target;
  if (!t) return;
  const st = modelPicker.profiles;
  const seq = ++st.seq;
  if (st.ctrl) { try { st.ctrl.abort(); } catch (_e) { /* 旧请求已失效 */ } }
  st.ctrl = new AbortController();
  st.status = "loading";
  st.error = "";
  st.items = [];
  modelPickRenderHomeRows();
  try {
    const res = await apiFor(t.ws, "/api/models", { signal: st.ctrl.signal });
    if (seq !== st.seq || !modelPicker.open) return;
    const auth = modelPickAuthError(res.status);
    if (auth) throw new Error(auth);
    if (res.status === 404 || res.status === 405) throw new Error("服务器不支持模型配置列表（需要新版服务）。");
    if (!res.ok) throw new Error("HTTP " + res.status);
    const data = await res.json();
    if (seq !== st.seq || !modelPicker.open) return;
    st.items = modelPickSanitizeProfiles(data);
    st.status = "ready";
  } catch (e) {
    if (seq !== st.seq || !modelPicker.open) return;
    if (e && e.name === "AbortError") return;
    st.items = [];
    st.status = "error";
    st.error = modelPickErrorText(e);
  } finally {
    if (seq === st.seq) {
      st.ctrl = null;
      modelPickRenderHomeRows();
    }
  }
}

async function loadModelPickProviders() {
  const t = modelPicker.target;
  if (!t) return;
  const st = modelPicker.providers;
  const seq = ++st.seq;
  if (st.ctrl) { try { st.ctrl.abort(); } catch (_e) { /* 旧请求已失效 */ } }
  st.ctrl = new AbortController();
  st.status = "loading";
  st.error = "";
  st.items = [];
  modelPickRender();
  try {
    const res = await apiFor(t.ws, "/api/providers", { signal: st.ctrl.signal });
    if (seq !== st.seq || !modelPicker.open) return;
    const auth = modelPickAuthError(res.status);
    if (auth) throw new Error(auth);
    if (res.status === 404 || res.status === 405) throw new Error("服务器不支持供应商浏览（需要新版服务）。");
    if (!res.ok) throw new Error("HTTP " + res.status);
    const data = await res.json();
    if (seq !== st.seq || !modelPicker.open) return;
    st.items = modelPickSanitizeProviders(data);
    st.status = "ready";
    if (!modelPicker.provider
        || !st.items.some((p) => p.name === modelPicker.provider)) {
      modelPicker.provider = st.items.length ? st.items[0].name : "";
    }
  } catch (e) {
    if (seq !== st.seq || !modelPicker.open) return;
    if (e && e.name === "AbortError") return;
    st.items = [];
    st.status = "error";
    st.error = modelPickErrorText(e);
  } finally {
    if (seq === st.seq) {
      st.ctrl = null;
      modelPickRender();
    }
  }
}

function modelPickProviderRequestCurrent(seq, provider) {
  return !!modelPicker.open
    && modelPicker.view === MODEL_PICK_VIEW_BROWSE
    && modelPicker.provider === provider
    && modelPicker.models.seq === seq;
}

async function loadModelPickProviderModels() {
  const t = modelPicker.target;
  const provider = modelPicker.provider;
  if (!t || !provider) return;
  const info = modelPickProviderInfo(provider);
  if (info && !info.discoverable) return;      // 明确不可发现的供应商不发请求
  const st = modelPicker.models;
  const seq = ++st.seq;
  if (st.ctrl) { try { st.ctrl.abort(); } catch (_e) { /* 旧请求已失效 */ } }
  st.ctrl = new AbortController();
  st.status = "loading";
  st.provider = provider;
  st.ids = [];
  st.note = "";
  st.error = "";
  modelPickUpdateLoadButton();
  modelPickRenderBrowseRows();
  try {
    const res = await apiFor(t.ws,
      "/api/providers/" + encodeURIComponent(provider) + "/models",
      { signal: st.ctrl.signal });
    if (!modelPickProviderRequestCurrent(seq, provider)) return;
    const auth = modelPickAuthError(res.status);
    if (auth) throw new Error(auth);
    if (res.status === 404 || res.status === 405) throw new Error("服务器不支持列出供应商模型（需要新版服务）。");
    if (!res.ok) {
      const note = await modelPickResponseNote(res);
      if (!modelPickProviderRequestCurrent(seq, provider)) return;
      throw new Error(note || ("HTTP " + res.status));
    }
    const data = await res.json();
    if (!modelPickProviderRequestCurrent(seq, provider)) return;
    const parsed = modelPickSanitizeModels(data, provider);
    st.ids = parsed.ids;
    st.note = parsed.note;
    st.status = "ready";
  } catch (e) {
    if (!modelPickProviderRequestCurrent(seq, provider)) return;
    if (e && e.name === "AbortError") return;
    st.ids = [];
    st.note = "";
    st.status = "error";
    st.error = modelPickErrorText(e);
  } finally {
    if (seq === st.seq) {
      st.ctrl = null;
      modelPickUpdateLoadButton();
      modelPickRenderBrowseRows();
    }
  }
}

/* ===== 提交（只改目标会话；切走后不发/不画） ============================ */

function modelPickRequestBody(candidate) {
  if (candidate.kind === "profile") {
    const profile = String(candidate.profile || "").trim();
    if (!profile) {
      modelPickSetStatus("配置名不能为空。", true);
      return null;
    }
    return { profile: profile };
  }
  const model = String(candidate.model || "").trim();
  if (!model) {
    modelPickSetStatus("模型 ID 不能为空。", true);
    return null;
  }
  const body = { provider: String(candidate.provider || ""), model: model };
  const effort = String(modelPicker.effort == null ? "" : modelPicker.effort).trim();
  if (effort && /\s/.test(effort)) {
    modelPickSetStatus("推理强度必须是不含空格的单个标记。", true);
    return null;
  }
  if (effort) body.effort = effort;
  const cwText = String(modelPicker.contextWindow == null ? "" : modelPicker.contextWindow).trim();
  if (cwText) {
    if (!/^[0-9]+$/.test(cwText) || Number(cwText) <= 0) {
      modelPickSetStatus("上下文上限必须是正整数。", true);
      return null;
    }
    body.context_window = Number(cwText);
  }
  return body;
}

/* 旧版服务不返回 kind：只有显式 {profile} 才按配置模型显示，provider+model
   一律按临时模型显示（旧接口只改运行中的 runner，不会写配置）。 */
function modelPickEffectiveKind(kind, candidate) {
  if (kind === "temporary" || kind === "profile") return kind;
  return candidate && candidate.kind === "profile" ? "profile" : "temporary";
}

async function submitModelPickerChoice() {
  const t = modelPicker.target;
  const candidate = modelPicker.candidate;
  if (!modelPicker.open || !t || !candidate || modelPicker.submitting) return;
  if (!modelPickTargetCurrent()) {
    modelPickSetStatus("会话已切换，已取消（未发送请求）。", true);
    return;
  }
  const transport = modelPickTransport();
  if (transport.needed && !modelPicker.ack) {
    modelPickSetStatus("请先确认历史传输变更。", true);
    return;
  }
  const body = modelPickRequestBody(candidate);
  if (!body) return;
  const seq = ++modelPicker.submitSeq;
  modelPicker.submitting = true;
  modelPickSetStatus("正在切换模型…", false);
  modelPickUpdateSubmitState();
  // 响应只认「同一请求 + 原 workspace」：seq 拦住关面板/重开/切会话，
  // workspace id 拦住同 ID 不同服务器（切过去后 lastList 已换成另一台）。
  const currentSeq = () => seq === modelPicker.submitSeq;
  const applies = () => currentSeq()
    && !!state.workspace && state.workspace.id === t.wsId;
  // 过期 seq（面板关过/重开过/已有新请求在飞）不得改动任何新请求的状态：
  // 否则旧响应会解开新面板的提交锁。
  const abandon = () => { if (currentSeq()) modelPicker.submitting = false; };
  // 失败只更新面板提示：当前会话的 model/model_kind/入口/banner 全部保持原样。
  const fail = (text) => {
    if (!currentSeq()) return;
    modelPickSetStatus(text || "切换模型失败。", true);
    modelPicker.submitting = false;
    modelPickUpdateSubmitState();
  };
  try {
    const res = await apiFor(t.ws,
      "/api/sessions/" + encodeURIComponent(t.sid) + "/model",
      { method: "POST", body: JSON.stringify(body) });
    if (!applies()) { abandon(); return; }
    const auth = modelPickAuthError(res.status);
    if (auth) { fail(auth); return; }
    // 404 也可能是会话已关闭/被删：不能笼统说“需要新版服务”。
    if (res.status === 404) { fail("未找到该会话（可能已关闭），模型未切换。"); return; }
    if (res.status === 405) { fail("服务器不支持切换模型。"); return; }
    if (!res.ok) {
      const text = await res.text().catch(() => "");
      if (!applies()) { abandon(); return; }
      fail(text || ("HTTP " + res.status));
      return;
    }
    const data = await res.json().catch(() => null);
    if (!applies()) { abandon(); return; }
    // 2xx 不等于成功：必须是合法回执 {ok:true, model:"<非空>"}，否则不改显示。
    // 回执无效时服务端是否已切换不得而知，所以只说“无法确认切换结果”，
    // 不替服务端断言“未切换”。
    if (!data || data.ok !== true || typeof data.model !== "string" || !data.model.trim()) {
      fail("无法确认切换结果（服务器响应无效）。");
      return;
    }
    const model = data.model.trim();
    const kind = modelPickEffectiveKind(data.kind, candidate);
    // 只写原 workspace 里目标会话那一行（applies() 已确认 workspace 未变）。
    for (const row of (state.lastList || [])) {
      if (row && row.id === t.sid) {
        row.model = model;
        row.model_kind = kind;
      }
    }
    modelPicker.submitting = false;
    if (modelPickTargetCurrent()) {
      setBanner("已切换模型：" + model
        + (kind === "temporary" ? "（临时：仅当前运行会话，重启后恢复配置模型）" : "（配置模型）"));
      closeModelPicker(true);
    } else {
      closeModelPicker(false);
    }
    updateModelPickEntry();
    void refreshSessionsForSidebar();
  } catch (e) {
    if (!applies()) { abandon(); return; }
    fail("切换模型失败：" + modelPickErrorText(e));
  }
}

/* ===== 绑定（app <script> 拼在页面尾部：DOM 已就绪） ==================== */

function initModelPicker() {
  modelPickEls.pick = document.getElementById("modelPickBtn");
  modelPickEls.label = document.getElementById("modelPickLabel");
  modelPickEls.badge = document.getElementById("modelPickBadge");
  modelPickEls.backdrop = document.getElementById("modelBackdrop");
  modelPickEls.panel = document.getElementById("modelPanel");
  modelPickEls.title = document.getElementById("modelPanelTitle");
  modelPickEls.back = document.getElementById("modelBackBtn");
  modelPickEls.close = document.getElementById("modelCloseBtn");
  modelPickEls.status = document.getElementById("modelStatus");
  modelPickEls.body = document.getElementById("modelPanelBody");
  if (!modelPickEls.pick || !modelPickEls.panel) return;
  modelPickEls.pick.addEventListener("click", () => {
    if (modelPicker.open) closeModelPicker(true);
    else openModelPicker();
  });
  if (modelPickEls.backdrop) {
    modelPickEls.backdrop.addEventListener("click", () => closeModelPicker(true));
  }
  if (modelPickEls.close) {
    modelPickEls.close.addEventListener("click", () => closeModelPicker(true));
  }
  if (modelPickEls.back) {
    modelPickEls.back.addEventListener("click", () => modelPickBack());
  }
  modelPickEls.panel.addEventListener("keydown", (ev) => {
    if (!ev || ev.key !== "Escape") return;
    if (ev.preventDefault) ev.preventDefault();
    if (ev.stopPropagation) ev.stopPropagation();
    closeModelPicker(true);
  });
  updateModelPickEntry();
}

initModelPicker();
