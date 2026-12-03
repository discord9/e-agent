/* =====================================================================
 * 模型面板（models.toml）：缺省值 + 按 provider 勾选模型
 * =====================================================================
 * 数据来源：GET /api/models/definitions（每个 profile 的胜出来源 + 原样
 * 字段，两份 [defaults]，已配置 provider 列表）。上半写 [defaults]
 * （PUT /api/model-defaults?scope=），下半按 provider 分组列出上游
 * /models 的每个 id：勾选 = PUT /api/models（只带 model），取消勾选 =
 * DELETE /api/models/<profile>?scope=。两个 legacy 来源（config.toml
 * [models]）只读，只标"在 config.toml 里，手动迁移"。
 *
 * 与 usage-dashboard.js 一样是独立的 <script>（在 app.js 之后解析），
 * 因此只用 app.js 暴露的全局 api()/$()/banner 等，不引用其它文件的顶层
 * const。
 * ===================================================================*/

const MODELS_SOURCE_LABEL = {
  "global-config": "全局 config.toml",
  "global-models": "全局 models.toml",
  "project-config": "项目 config.toml",
  "project-models": "项目 models.toml",
};

const modelsPanel = {
  open: false,
  loading: false,
  scope: "project",       // "project" | "global"：defaults 与新勾选写入的文件
  definitions: [],        // [{profile, source, fields}]
  defaults: { global: null, project: null },
  providers: [],          // [{name, base_url, chatgpt}]
  upstream: {},           // provider -> {ids:[], error:null}
};

function modelsPanelEls() {
  return {
    popover: $("modelsPopover"),
    btn: $("modelsPopoverBtn"),
    status: $("modelsStatus"),
    scope: $("modelsScope"),
    list: $("modelsDefinitionList"),
    count: $("modelsDefinitionCount"),
    providers: $("modelsProviderList"),
    vision: $("modelsDefaultVision"),
    thinking: $("modelsDefaultThinking"),
    effort: $("modelsDefaultEffort"),
    window: $("modelsDefaultWindow"),
    form: $("modelsDefaultsForm"),
    updated: $("modelsUpdatedAt"),
  };
}

function modelsSetStatus(text, warn) {
  const els = modelsPanelEls();
  els.status.textContent = text || "";
  els.status.classList.toggle("models-provider-error", !!warn);
}

/* 任一写成功后清掉 /api/models 的自动补全缓存（sessions.js），否则
   刚勾选的 profile 不会出现在 /model 补全里。 */
function modelsInvalidateProfileCache() {
  if (typeof invalidateModelProfiles === "function") invalidateModelProfiles();
}

function modelsDefinitionFor(profile) {
  return modelsPanel.definitions.find((entry) => entry.profile === profile) || null;
}

function modelsScopeFromSource(source) {
  if (source === "global-models") return "global";
  if (source === "project-models") return "project";
  return null; // legacy config.toml 来源：只读
}

function modelsEditable(entry) {
  return !!entry && modelsScopeFromSource(entry.source) !== null;
}

/* 字段摘要：只用文件里原样出现的字段，避免给不存在的字段编造默认值。 */
function modelsFieldSummary(fields) {
  if (!fields || typeof fields !== "object") return "";
  const parts = [];
  if (fields.model) parts.push(String(fields.model));
  if (fields.reasoning_effort) parts.push("effort=" + fields.reasoning_effort);
  if (fields.thinking !== undefined && fields.thinking !== null) parts.push("thinking=" + fields.thinking);
  if (fields.vision !== undefined && fields.vision !== null) parts.push("vision=" + fields.vision);
  if (fields.context_window !== undefined && fields.context_window !== null) parts.push("ctx=" + fields.context_window);
  if (fields.deepseek_compat) parts.push("deepseek_compat=true");
  return parts.join(" · ");
}

async function modelsFetchDefinitions() {
  const res = await api("/api/models/definitions");
  if (!res.ok) throw new Error("HTTP " + res.status);
  const data = await res.json();
  modelsPanel.definitions = Array.isArray(data.definitions) ? data.definitions : [];
  modelsPanel.defaults = data.defaults || { global: null, project: null };
  modelsPanel.providers = Array.isArray(data.providers) ? data.providers : [];
}

/* provider 的 /models：失败按 provider 记录错误并显示，不伪装成空列表。 */
async function modelsFetchUpstream() {
  const targets = modelsPanel.providers.filter((provider) => !provider.chatgpt);
  modelsPanel.upstream = {};
  await Promise.all(targets.map(async (provider) => {
    try {
      const res = await api("/api/providers/" + encodeURIComponent(provider.name) + "/models");
      const text = await res.text();
      if (!res.ok) {
        modelsPanel.upstream[provider.name] = { ids: [], error: "HTTP " + res.status + (text ? "：" + text.slice(0, 200) : "") };
        return;
      }
      let parsed = null;
      try { parsed = JSON.parse(text); } catch (e) { parsed = null; }
      let ids = [];
      if (Array.isArray(parsed)) ids = parsed.map((item) => (typeof item === "string" ? item : item && item.id)).filter(Boolean);
      else if (parsed && Array.isArray(parsed.data)) ids = parsed.data.map((item) => (typeof item === "string" ? item : item && item.id)).filter(Boolean);
      else if (parsed && Array.isArray(parsed.models)) ids = parsed.models.map((item) => (typeof item === "string" ? item : item && item.id)).filter(Boolean);
      else if (parsed && Array.isArray(parsed.data)) ids = parsed.data;
      modelsPanel.upstream[provider.name] = { ids: ids.map(String), error: null };
    } catch (e) {
      modelsPanel.upstream[provider.name] = { ids: [], error: String(e) };
    }
  }));
}

function modelsRenderDefaults() {
  const els = modelsPanelEls();
  els.scope.value = modelsPanel.scope;
  const raw = modelsPanel.defaults[modelsPanel.scope] || {};
  els.vision.value = raw.vision === undefined || raw.vision === null ? "" : String(raw.vision);
  els.thinking.value = raw.thinking === undefined || raw.thinking === null ? "" : String(raw.thinking);
  els.effort.value = raw.reasoning_effort === undefined || raw.reasoning_effort === null ? "" : String(raw.reasoning_effort);
  els.window.value = raw.context_window === undefined || raw.context_window === null ? "" : String(raw.context_window);
}

function modelsRenderDefinitions() {
  const els = modelsPanelEls();
  els.list.replaceChildren();
  els.count.textContent = modelsPanel.definitions.length + " 个";
  modelsPanel.definitions.forEach((entry) => {
    const row = document.createElement("li");
    row.className = "models-definition-row";
    row.dataset.profile = entry.profile;
    row.dataset.source = entry.source;

    const name = document.createElement("span");
    name.className = "models-profile";
    name.textContent = entry.profile;
    const summary = modelsFieldSummary(entry.fields);
    if (summary) name.title = summary;
    row.appendChild(name);

    const tag = document.createElement("span");
    tag.className = "models-source-tag" + (modelsEditable(entry) ? "" : " legacy");
    tag.textContent = MODELS_SOURCE_LABEL[entry.source] || entry.source;
    row.appendChild(tag);

    if (!modelsEditable(entry)) {
      const note = document.createElement("span");
      note.className = "models-field-summary";
      note.textContent = "在 config.toml 里，手动迁移";
      row.appendChild(note);
    } else {
      const del = document.createElement("button");
      del.type = "button";
      del.className = "models-delete";
      del.dataset.profile = entry.profile;
      del.dataset.scope = modelsScopeFromSource(entry.source);
      const scopeText = del.dataset.scope === "project" ? "项目" : "全局";
      const other = del.dataset.scope === "project" ? "全局" : "更低优先级";
      del.title = "删除" + scopeText + "定义；之后将使用" + other + "定义（若存在）";
      del.textContent = "删除" + scopeText + "定义";
      del.addEventListener("click", () => modelsDeleteDefinition(entry.profile, del.dataset.scope));
      row.appendChild(del);
    }
    els.list.appendChild(row);
  });
}

function modelsRenderProviders() {
  const els = modelsPanelEls();
  els.providers.replaceChildren();
  modelsPanel.providers.forEach((provider) => {
    const section = document.createElement("div");
    section.className = "models-provider";
    section.dataset.provider = provider.name;

    const head = document.createElement("div");
    head.className = "models-provider-head";
    const name = document.createElement("strong");
    name.textContent = provider.name;
    head.appendChild(name);
    if (provider.chatgpt) {
      const note = document.createElement("span");
      note.textContent = "auth = chatgpt（不列出 /models）";
      head.appendChild(note);
      section.appendChild(head);
      els.providers.appendChild(section);
      return;
    }
    const upstream = modelsPanel.upstream[provider.name];
    if (upstream && upstream.error) {
      const note = document.createElement("span");
      note.className = "models-provider-error";
      note.textContent = upstream.error;
      head.appendChild(note);
      section.appendChild(head);
      els.providers.appendChild(section);
      return;
    }
    const note = document.createElement("span");
    note.textContent = upstream ? upstream.ids.length + " 个模型" : "加载中…";
    head.appendChild(note);
    section.appendChild(head);

    const list = document.createElement("ul");
    list.className = "models-provider-models";
    (upstream ? upstream.ids : []).forEach((id) => {
      const profile = provider.name + "/" + id;
      const entry = modelsDefinitionFor(profile);
      const item = document.createElement("li");
      const label = document.createElement("label");
      const box = document.createElement("input");
      box.type = "checkbox";
      box.dataset.profile = profile;
      box.dataset.model = id;
      box.checked = !!entry;
      box.disabled = !!entry && !modelsEditable(entry);
      if (box.disabled) label.title = "该 profile 定义在 config.toml 里，手动迁移后才能在这里改";
      box.addEventListener("change", () => {
        if (box.checked) modelsUpsertProfile(profile, id, box);
        else if (entry) modelsDeleteDefinition(profile, modelsScopeFromSource(entry.source), box);
      });
      label.appendChild(box);
      const text = document.createElement("span");
      text.textContent = id;
      label.appendChild(text);
      item.appendChild(label);
      list.appendChild(item);
    });
    section.appendChild(list);
    els.providers.appendChild(section);
  });
}

function modelsRenderAll() {
  modelsRenderDefaults();
  modelsRenderDefinitions();
  modelsRenderProviders();
}

async function modelsReloadPanel() {
  if (modelsPanel.loading) return;
  modelsPanel.loading = true;
  modelsSetStatus("加载中…");
  try {
    await modelsFetchDefinitions();
    modelsRenderAll();
    await modelsFetchUpstream();
    modelsRenderProviders();
    const els = modelsPanelEls();
    els.updated.textContent = new Date().toLocaleTimeString();
    modelsSetStatus("");
  } catch (e) {
    modelsSetStatus("加载失败：" + e, true);
  } finally {
    modelsPanel.loading = false;
  }
}

/* 写操作统一入口：失败把服务端 body 原样显示（409 冲突 / 400 校验 /
   404 未定义 都是真实原因，不吞掉）。成功后重新读一遍定义，让仍然有效
   的行保留并更新来源标签。 */
async function modelsWrite(path, opts) {
  const res = await api(path, opts);
  const text = await res.text();
  if (!res.ok) {
    let detail = text;
    try { detail = JSON.parse(text).error || text; } catch (e) { /* 原样 */ }
    throw new Error("HTTP " + res.status + (detail ? "：" + detail : ""));
  }
  modelsInvalidateProfileCache();
  return text ? JSON.parse(text) : {};
}

async function modelsUpsertProfile(profile, model, box) {
  const scope = modelsPanel.scope;
  modelsSetStatus("保存 " + profile + " …");
  try {
    // 勾选只提交 model：已存在定义里的 vision / thinking / context_window
    // 逐字保留（服务端只更新提交的字段）。
    await modelsWrite("/api/models", {
      method: "PUT",
      body: JSON.stringify({ scope, profile, model }),
    });
    await modelsReloadPanel();
    modelsSetStatus("已写入" + (scope === "project" ? "项目" : "全局") + "定义：" + profile);
  } catch (e) {
    if (box) box.checked = false;
    modelsSetStatus("写入失败：" + e, true);
  }
}

async function modelsDeleteDefinition(profile, scope, box) {
  if (!scope) return;
  const scopeText = scope === "project" ? "项目" : "全局";
  const target = scope === "project" ? "全局或 config.toml 定义（若存在）" : "更低优先级定义（若存在）";
  if (!window.confirm("删除" + scopeText + "定义 " + profile + "；之后将使用" + target + "。继续？")) {
    if (box) box.checked = true;
    return;
  }
  modelsSetStatus("删除 " + profile + " …");
  try {
    await modelsWrite(
      "/api/models/" + encodeURIComponent(profile) + "?scope=" + encodeURIComponent(scope),
      { method: "DELETE" });
    await modelsReloadPanel();
    modelsSetStatus("已删除" + scopeText + "定义：" + profile);
  } catch (e) {
    if (box) box.checked = true;
    modelsSetStatus("删除失败：" + e, true);
  }
}

async function modelsSaveDefaults(event) {
  if (event) event.preventDefault();
  const els = modelsPanelEls();
  const body = {};
  if (els.vision.value !== "") body.vision = els.vision.value === "true";
  if (els.thinking.value !== "") body.thinking = els.thinking.value === "true";
  const effort = els.effort.value.trim();
  if (effort) body.reasoning_effort = effort;
  const windowValue = els.window.value.trim();
  if (windowValue) body.context_window = Number(windowValue);
  modelsSetStatus("保存缺省值…");
  try {
    await modelsWrite("/api/model-defaults?scope=" + encodeURIComponent(modelsPanel.scope), {
      method: "PUT",
      body: JSON.stringify(body),
    });
    await modelsReloadPanel();
    modelsSetStatus("缺省值已保存（" + (modelsPanel.scope === "project" ? "项目" : "全局") + "）");
  } catch (e) {
    modelsSetStatus("保存缺省值失败：" + e, true);
  }
}

function openModelsPanel() {
  const els = modelsPanelEls();
  els.popover.hidden = false;
  els.btn.setAttribute("aria-expanded", "true");
  positionModelsPopover();
  modelsReloadPanel();
  $("modelsPopoverClose").focus();
}

function closeModelsPanel(restoreFocus = true) {
  const els = modelsPanelEls();
  els.popover.hidden = true;
  els.btn.setAttribute("aria-expanded", "false");
  if (restoreFocus) els.btn.focus();
}

/* 与 positionQuotaPopover 同一套对齐逻辑：右侧对齐触发按钮，放不下就
   左对齐，再夹进视口；手机交给样式表。 */
function positionModelsPopover() {
  const btn = $("modelsPopoverBtn");
  const popover = $("modelsPopover");
  if (!btn || !popover) return;
  if (window.matchMedia("(max-width: 600px)").matches) {
    popover.style.left = "";
    popover.style.right = "";
    return;
  }
  const rect = btn.getBoundingClientRect();
  const width = popover.offsetWidth || 680;
  let left = rect.right - width;
  if (left < 8) left = rect.left;
  left = Math.max(8, Math.min(left, window.innerWidth - width - 8));
  popover.style.left = left + "px";
  popover.style.right = "auto";
}

$("modelsPopoverBtn").addEventListener("click", () => {
  modelsPanel.open = $("modelsPopover").hidden;
  if (modelsPanel.open) openModelsPanel();
  else closeModelsPanel();
});
$("modelsPopoverClose").addEventListener("click", () => {
  modelsPanel.open = false;
  closeModelsPanel();
});
$("modelsRefreshBtn").addEventListener("click", modelsReloadPanel);
$("modelsDefaultsForm").addEventListener("submit", modelsSaveDefaults);
$("modelsScope").addEventListener("change", () => {
  modelsPanel.scope = $("modelsScope").value;
  modelsRenderDefaults();
});
window.addEventListener("resize", () => { if (!$("modelsPopover").hidden) positionModelsPopover(); });
document.addEventListener("click", (event) => {
  if ($("modelsPopover").hidden) return;
  if (event.target.closest("#modelsPopover") || event.target.closest("#modelsPopoverBtn")) return;
  modelsPanel.open = false;
  closeModelsPanel(false);
});
document.addEventListener("keydown", (event) => {
  if (event.key !== "Escape") return;
  if (!$("modelsPopover").hidden) {
    modelsPanel.open = false;
    closeModelsPanel();
  }
});
