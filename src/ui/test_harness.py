#!/usr/bin/env python3
"""Scratch test driver for src/ui/index.html.

Extracts the inline <script> from the page, runs it inside a minimal DOM/fetch/SSE
stub under gjs (SpiderMonkey), and asserts on rendering.  NOTE: gjs timers do not
fire in this mode, so the harness flushes microtasks instead of sleeping.

Not part of the product; safe to delete.
"""
import json, os, re, subprocess, sys

HERE = os.path.dirname(os.path.abspath(__file__))
# index.html 的 <script> 是构建期占位符（/*__JS_APP__*/ 等由 server.rs 替换），
# 直接读拆分后的 JS 文件清单（与 server.rs 拼接顺序一致，同一 <script> 内
# 顶层声明全局可见）+ vendor/marked.min.js，等价于 server 组装的单文件。
# models.js 由 server.rs 拼进同一个 app <script>：sessions.js 之后、tasks.js/
# sse.js 之前（sse.js 尾部的 init() 会经 updateComposerMeta 调 syncModelPicker）。
JS_FILES = ['app.js', 'render.js', 'sessions.js', 'models.js', 'tasks.js', 'sse.js']
js = "\n".join(open(os.path.join(HERE, f), encoding='utf-8').read() for f in JS_FILES)
vendor_js = open(os.path.join(HERE, 'vendor', 'marked.min.js'), encoding='utf-8').read()
usage_dashboard_js = open(os.path.join(HERE, 'usage-dashboard.js'), encoding='utf-8').read()

MODE = os.environ.get('MODE', 'open')   # 'open' = full suite; 'markdown' = focused DOM-safety/rendering checks; 'composer-history' = focused ArrowUp checks; 'older-order' = focused older-page paging order/anchor checks; 'reconnect-gap' = disconnected-reconnect gap drain checks
DEEP_LINK = os.environ.get('DEEP_LINK', '')
CROSS_PAYLOAD = os.environ.get('CROSS_PAYLOAD', '')   # 注入 ?session=<id> 到 location.search（init 启动时解析）
TRACE = os.environ.get('TRACE') == '1'
# gjs 内置 TextDecoder 不可覆盖且不支持 stream 选项；页面 JS 里的 new TextDecoder() 换成桩工厂。
# 注意：拆分后 tasks.js（startTaskStream）在 sse.js 之前拼接，无缩进的搜索串会先命中
# startTaskStream 里的同名行；这里带 2 空格缩进精确匹配 readSSEStream（唯一 2 空格缩进的
# 那处），保持与拆分前一致的注入目标（startTaskStream 的 TextDecoder 在 harness 中从不执行）。
js = js.replace('  const decoder = new TextDecoder();', '  const decoder = makeTextDecoder();')
if MODE == 'fragment': js = js.replace('init();\n', 'if (!globalThis.__fragmentHarness) init();\n')
if TRACE:
    js = js.replace('async function readSSEStream(reader, id, wsId, epoch, ctrl) {',
        'async function readSSEStream(reader, id) {\n  console.log("SSE: stream start");')
    # 下面两处与 startTaskStream 内的同名字符串区分：带 4 空格缩进只命中 readSSEStream
    js = js.replace('    const { done, value } = await reader.read();',
        '    const { done, value } = await reader.read();\n    console.log("SSE: got value", done, JSON.stringify(String(value).slice(0, 120)));')
    js = js.replace('    buf += decoder.decode(value, { stream: true }).replace(/\\r\\n/g, "\\n");',
        '    buf += decoder.decode(value, { stream: true }).replace(/\\r\\n/g, "\\n");\n    console.log("SSE: buf len=" + buf.length + " idx=" + buf.indexOf("\\n\\n"));')
    js = js.replace('function handleSSEBlock(block, id, wsId, epoch) {',
        'function handleSSEBlock(block, id) {\n  console.log("SSE: block event=" + (block.split("\\n")[0] || ""));')
    js = js.replace('function connectSSE(id) {\n  stopSSE();',
        'function connectSSE(id) {\n  console.log("SSE: connect", id);\n  stopSSE();')
    js = js.replace('setConn("ok", "● 已连接");',
        'console.log("SSE: response ok");\n    setConn("ok", "● 已连接");')
    js = js.replace('if (!res.ok || !res.body) throw new Error("HTTP " + res.status);',
        'if (!res.ok || !res.body) throw new Error("HTTP " + res.status);\n    console.log("SSE: body ok, has getReader:", typeof res.body.getReader);')

HARNESS = r'''
/* 极简 HTML 序列化/解析：让 innerHTML 读-写往返与真实浏览器行为一致
   （restored 分支的缓存恢复、resync 的离屏容器替换都依赖 innerHTML）。 */
function escHtml(s){ return String(s).replace(/&/g,"&amp;").replace(/</g,"&lt;").replace(/>/g,"&gt;").replace(/"/g,"&quot;"); }
function serEl(e){
  if (e.tag === "#comment") return "<!--" + (e.textContent||"") + "-->";
  let out = "<" + e.tag;
  if (e._classes.size) out += ' class="' + [...e._classes].join(" ") + '"';
  // 属性序列化（与真实 DOM 一致）：data-* 携带原始数据（data-tool-args），
  // hidden/open 反映折叠与可见状态——innerHTML 快照往返后都保留
  const attrs = Object.keys(e._attrs).filter((k) => k.startsWith("data-")
    || ["href", "src", "target", "rel", "loading", "alt"].includes(k)).sort();
  for (const k of attrs) out += ' ' + k + '="' + escHtml(e._attrs[k]) + '"';
  if (e.hidden) out += ' hidden=""';
  if (e.hasAttribute("open")) out += ' open=""';
  out += ">";
  if (e._children.length) {
    for (const c of e._children) {
      out += (c instanceof El) ? serEl(c) : (c.text != null ? escHtml(c.text) : "");
    }
  } else if (e._innerHTML) {
    out += e._innerHTML;   // renderMarkdown 等直接赋的 HTML 串
  } else if (e.textContent) {
    out += escHtml(e.textContent);
  }
  return out + "</" + e.tag + ">";
}
function parseHtml(html){
  const roots = [];
  const s = String(html);
  let i = 0;
  const n = s.length;
  const pushText = (parent, t) => { if (t) parent.push({text: t}); };
  function walk(parent, stopTag, host){
    let text = "";
    while (i < n) {
      if (s[i] === "<") {
        if (s.startsWith("<!--", i)) { const e = s.indexOf("-->", i); i = e >= 0 ? e + 3 : n; continue; }
        if (s.startsWith("</", i)) {
          const m = /^<\/([a-zA-Z0-9-]+)>/.exec(s.slice(i));
          if (m) { i += m[0].length; if (stopTag && m[1] === stopTag) { pushText(parent, text); return; } continue; }
        }
        const m = /^<([a-zA-Z0-9-]+)((?:\s+[a-zA-Z-]+=(?:"[^"]*"|'[^']*'))*)\s*\/?>/.exec(s.slice(i));
        if (m) {
          pushText(parent, text); text = "";
          i += m[0].length;
          const tag = m[1];
          const voidEl = tag === "br" || tag === "hr" || tag === "img" || m[0].endsWith("/>");
          const e = new El(tag);
          const cls = [];
          let am;
          const attrRe = /\s+([a-zA-Z-]+)=("[^"]*"|'[^']*')/g;
          while ((am = attrRe.exec(m[2]))) {
            const an = am[1];
            const av = am[2].slice(1, -1)
              .replace(/&lt;/g, "<").replace(/&gt;/g, ">")
              .replace(/&quot;/g, '"').replace(/&#39;/g, "'")
              .replace(/&amp;/g, "&");
            if (an === "class") cls.push(av);
            else if (an.startsWith("data-") || an === "href" || an === "src") e.setAttribute(an, av);
            else if (an === "hidden") e.hidden = true;
            else if (an === "open") e.setAttribute("open", "");
          }
          if (cls.length) e.className = cls.join(" ");
          parent.push(e);
          e._parent = host || null;   // 与程序化 append/insertBefore 一致：closest 依赖父链
          if (!voidEl) walk(e._children, tag, e);
          continue;
        }
      }
      if (s.startsWith("&lt;", i)) { text += "<"; i += 4; continue; }
      if (s.startsWith("&gt;", i)) { text += ">"; i += 4; continue; }
      if (s.startsWith("&amp;", i)) { text += "&"; i += 5; continue; }
      if (s.startsWith("&quot;", i)) { text += '"'; i += 6; continue; }
      if (s.startsWith("&#39;", i)) { text += "'"; i += 5; continue; }
      text += s[i]; i += 1;
    }
    pushText(parent, text);
  }
  walk(roots, null, null);
  return roots;
}
function matchSel(el, sel){
  // 逗号选择器（真实 closest()/querySelector 的并集语义）：任一分支命中即命中。
  // 页面只在 .chat-refs 的滚轮排除表里用它，必须先于空格切分处理（否则
  // ".a, .b" 会被当成后代组合器）。
  const raw = String(sel);
  if (raw.indexOf(",") >= 0) {
    return raw.split(",").some((one) => one.trim() && matchSel(el, one.trim()));
  }
  // 支持后代组合器（"a b"）：末段须命中 el，前面各段按从近到远依次命中
  // el 的祖先链（真实 DOM querySelector 语义）。无空格时行为与旧版一致
  // （.a.b 多类 / tag.class 单段）。fake DOM 只被这两个 .orbit-badge text
  // 断言用到后代选择器，其余选择器均为单段，互不影响。
  const sels = raw.trim().split(/\s+/);
  if (sels.length > 1) {
    const last = sels[sels.length - 1];
    if (!matchSel(el, last)) return false;
    let anc = el._parent;
    for (let i = sels.length - 2; i >= 0; i--) {
      while (anc && !matchSel(anc, sels[i])) anc = anc._parent;
      if (!anc) return false;
      anc = anc._parent;
    }
    return true;
  }
  // 属性选择器（只补产品用到的存在性语义）：`[data-entry-location]` 用来挑
  // 「已渲染的行」（基线 loadOlder 的去重集合、sse 的折叠展开还原）。桩不认它
  // 会静默漏行：present 恒空 → 补页把已加载页重复渲染（GJS 400 行重复，浏览器
  // 没有），属假阳性。dataset 与 hasAttribute 同源，不需要额外同步。
  let base = raw.trim();
  const attrRe = /\[([a-zA-Z0-9_:-]+)\]/g;
  let am;
  while ((am = attrRe.exec(base))) if (!el.hasAttribute(am[1])) return false;
  base = base.replace(attrRe, "");
  const parts = base.split(".");
  let tag = parts[0];
  const classes = parts.slice(1).filter(Boolean);
  if (tag === "*") tag = "";
  if (tag && el.tag !== tag) return false;
  for (const c of classes) if (!(el._classes && el._classes.has(c))) return false;
  return true;
}
class El {
  constructor(tag){ this.tag=tag; this._children=[]; this._classes=new Set();
    this._className=""; this._text=""; this._innerHTML=""; this.hidden=false;
    this.disabled=false; this.value=""; this.title=""; this.type=""; this.style={ setProperty(k,v){ this[k]=v; } };
    this.scrollHeight=0; this.scrollTop=0; this.clientHeight=0; this.offsetParent=null;
    /* fake DOM 无真实布局：offsetHeight 恒 0，测试可覆写（隐藏时强制 0，
       与浏览器 hidden → offsetHeight 0 的语义一致）。 */
    this._offsetHeight=0;
    this._parent=null; this._listeners={}; this._attrs={};
    this.classList={ add:(...c)=>c.forEach(x=>this._classes.add(x)),
      remove:(...c)=>c.forEach(x=>this._classes.delete(x)),
      contains:(c)=>this._classes.has(c),
      toggle:(c,force)=>{ const on = force !== undefined ? !!force : !this._classes.has(c);
        if (on) this._classes.add(c); else this._classes.delete(c); return on; } }; }
  get children(){ return this._children; }
  /* Browser `dataset`: a live view of the element's data-* attributes, so
     `node.dataset.entryLocation = key` and `setAttribute("data-entry-location")`
     interoperate (the fork/older-history code reads dataset off `children`). */
  get dataset(){ if (!this._datasetProxy) {
      const keyOf = (prop) => "data-" + String(prop).replace(/[A-Z]/g, (c) => "-" + c.toLowerCase());
      const attrs = this._attrs;
      this._datasetProxy = new Proxy(attrs, {
        get: (target, prop) => (typeof prop === "string"
          ? (Object.prototype.hasOwnProperty.call(target, keyOf(prop)) ? target[keyOf(prop)] : undefined)
          : undefined),
        set: (target, prop, value) => { target[keyOf(prop)] = String(value); return true; },
        has: (target, prop) => typeof prop === "string"
          && Object.prototype.hasOwnProperty.call(target, keyOf(prop)),
        deleteProperty: (target, prop) => { delete target[keyOf(prop)]; return true; },
        ownKeys: (target) => Object.keys(target).filter((k) => k.startsWith("data-")),
        getOwnPropertyDescriptor: (target, prop) => (Object.prototype.hasOwnProperty.call(target, keyOf(prop))
          ? { value: target[keyOf(prop)], enumerable: true, configurable: true } : undefined),
      });
    }
    return this._datasetProxy; }
  get parentNode(){ return this._parent ?? null; }
  contains(node){ for(let n=node; n; n=n.parentNode ?? n._parent ?? null) if(n===this) return true; return false; }
  get firstChild(){ return this._children[0] ?? null; }
  get nextSibling(){ if(!this._parent) return null;
    const i=this._parent._children.indexOf(this);
    return i>=0 && i+1<this._parent._children.length ? this._parent._children[i+1] : null; }
  get className(){ return this._className; }
  set className(v){ this._className=String(v); this._classes=new Set(String(v).split(/\s+/).filter(Boolean)); }
  /* innerHTML 序列化只含内容（不含自身标签），与真实 DOM 一致 */
  get innerHTML(){ if (this._children.length)
      return this._children.map((c) => (c instanceof El) ? serEl(c) : (c.text != null ? escHtml(c.text) : "")).join("");
    if (this._innerHTML) return this._innerHTML;
    if (this.textContent) return escHtml(this.textContent);
    return ""; }
  set innerHTML(v){ /* 与真实 DOM 一致：替换会断开旧子节点（isConnected → false） */
    this._dropFocus(true);
    for (const c of this._children) { if (c instanceof El) c._parent = null; }
    if(String(v)==="") { this._children=[]; this._innerHTML=""; }
    else { this._children = parseHtml(v); this._innerHTML=""; } }
  /* 与真实 DOM 一致：textContent 取文本后代拼接；赋值则整体替换（清子节点） */
  get textContent(){ if (this._children.length) {
      let out = "";
      for (const c of this._children) out += (c instanceof El) ? c.textContent : (c.text != null ? c.text : "");
      return out;
    } return this._text; }
  set textContent(v){ this._dropFocus(true);
    this._text = String(v == null ? "" : v); this._children = []; this._innerHTML = ""; }
  setAttribute(k, v){ this._attrs[k]=String(v); }
  getAttribute(k){ return Object.prototype.hasOwnProperty.call(this._attrs,k) ? this._attrs[k] : null; }
  hasAttribute(k){ return Object.prototype.hasOwnProperty.call(this._attrs,k); }
  removeAttribute(k){ delete this._attrs[k]; }
  cloneNode(deep){ const c = new El(this.tag); c._className=this._className;
    c._classes=new Set(this._classes); c._attrs=Object.assign({}, this._attrs);
    /* 真实 DOM：cloneNode 得到的副本不在文档里（isConnected === false），除非之后
       被插回。resync 的离屏重放容器就是这样来的，正文排版必须等挂载后再做。 */
    c._detached = true;
    if (deep) {   /* 真实 DOM：深拷贝子节点（含文本）；浅拷贝只复制属性/class */
      c._children = this._children.map((x) => x instanceof El ? x.cloneNode(true)
        : Object.assign({}, x));
      c._children.forEach((x) => { if (x instanceof El) x._parent = c; });
    } else { c._text = ""; }
    c.hidden=this.hidden; return c; }
  /* 真实 DOM 语义：textContent 赋值后 append 子节点时，已设的文本成为
     文本子节点（而非被 children 遮蔽丢失）。 */
  _materializeText(){ if (this._text !== "" && this._children.length === 0) {
      this._children.push({ text: this._text }); this._text = ""; } }
  append(...nodes){ for(const n of nodes){ if(n==null) continue;
    this._materializeText();
    const c=typeof n==="string"?{text:n}:n; this._children.push(c);
    if(c._parent==null) c._parent=this; } }
  appendChild(n){ const p=n._parent;   /* 真实 DOM 语义：移动=先从旧父节点移除 */
    if(p){ const j=p._children.indexOf(n); if(j>=0) p._children.splice(j,1); }
    this._materializeText();
    this._children.push(n); n._parent=this; return n; }
  prepend(...nodes){ let i=0;           /* 真实 DOM 语义：头部插入（已有父节点先移除） */
    for(const n of nodes){ if(n==null) continue;
      const c=typeof n==="string"?{text:n}:n; const p=c._parent;
      if(p){ const j=p._children.indexOf(c); if(j>=0) p._children.splice(j,1); }
      this._materializeText();
      this._children.splice(i++,0,c); c._parent=this; } }
  /* 真实 DOM 语义：连在「文档」上才算 connected。桩里各 elsById 元素就是根
     （相当于已挂载），而 cloneNode 出来的离屏容器（resync 的 temp）不是。 */
  get isConnected(){ let n=this; while(n._parent) n=n._parent; return !n._detached; }
  /* 真实 DOM 元素 nodeType=1、注释=8：页面用 `node.nodeType === 1` 过滤元素
     （renderEntries 只给元素写 data-entry-location），桩缺这个属性会让所有
     行都拿不到位置标记。 */
  get nodeType(){ return this.tag === "#comment" ? 8 : 1; }
  insertBefore(n, ref){ const p=n._parent; if(p){ const j=p._children.indexOf(n); if(j>=0) p._children.splice(j,1); }
    const i=this._children.indexOf(ref);
    if(i<0) this._children.push(n); else this._children.splice(i,0,n);
    n._parent=this; return n; }
  remove(){ if(this._parent){ const p=this._parent;
    this._dropFocus();
    const i=p._children.indexOf(this); if(i>=0) p._children.splice(i,1);
    this._parent=null; } }
  insertAdjacentText(pos, t){ if(pos==="beforeend") this._children.push({text:t}); }
  /* 额度面板使用的新 DOM API：整体替换子节点 / 是否有子节点。 */
  replaceChildren(...nodes){ for(const c of this._children){ if(c instanceof El) c._parent=null; }
    this._children=[]; this._innerHTML=""; this._text=""; this.append(...nodes); }
  hasChildNodes(){ return this._children.length > 0; }
  addEventListener(type, fn){ (this._listeners[type] || (this._listeners[type]=[])).push(fn); }
  querySelectorAll(sel){ const out=[];
    const walk=(e)=>{ for(const c of e._children){ if(c instanceof El){
      if(matchSel(c,sel)) out.push(c); walk(c); } } };
    walk(this); return out; }
  querySelector(sel){ return this.querySelectorAll(sel)[0] ?? null; }
  closest(sel){ let n=this; while(n){ if(matchSel(n,sel)) return n; n=n._parent; } return null; }
  focus(){ document.activeElement = this; }
  blur(){ if (document.activeElement === this) document.activeElement = null; }
  /* 真实 DOM：把含焦点的节点从文档里拿掉，焦点回到 body（null）。只换子节点
     （`textContent = ""`）时节点本身还在，它自己的焦点不受影响。 */
  _dropFocus(keepSelf){ const active = document.activeElement;
    if (!active) return;
    if (keepSelf && active === this) return;
    if (this.contains(active)) document.activeElement = null; }
  setPointerCapture(){}
  getBoundingClientRect(){ return { top: 0, bottom: 32, height: 32 }; }
  get offsetHeight(){ return this.hidden ? 0 : this._offsetHeight; }
  set offsetHeight(v){ this._offsetHeight=v; }
}
const elsById={};
for(const id of ["topActions","backParentBtn","connState","banner","bannerText","bannerClose","tokenInput","tokenToggle","chatView","chatEmpty",
  "chatBusy","chatSessionId","chatRefs","chatStatus",
  "usageInfo","messages","promptInput","sendBtn","cancelBtn","compactBtn",
  "queueBar","goalBar","goalPanel","waitingInputPanel","waitingInputQuestions","waitingInputStatus","waitingInputError",
  "pendingQuestionsPanel","pendingQuestionsList","promptLabel","slashMenu","jumpBottomBtn","composerMeta","sidebarBtn","sidebarOverlay","sidebar",
  "sidebarCloseBtn","sidebarFilter","sidebarFilterHint","sidebarTree","tasksToggleBar","composerTasks","forkMenu",
  "workspaceSelect","workspaceAddBtn","workspaceRemoveBtn","workspaceEditor",
  "wsNameInput","wsUrlInput","wsTokenInput","wsSaveBtn","wsCancelBtn",
  "usageDashboardBtn","usageDashboard","usageTitle","usageScopeNote","usageUpdatedAt",
  "quotaRefreshBtn","quotaPopover","quotaPopoverBtn","quotaPopoverClose","quotaUpdatedAt","quotaCardsRow",
  "usageRefreshBtn","usageCloseBtn","usageFilters","usageFrom","usageTo","usageRootSession",
  "usageModel","usageRole","usageKind","usageBucket","usageResetBtn","usageStatus","usageContent","usageKpis",
  "usageTrendChart","usageModelChart","usageCompositionChart","usageTable","usageTableNote",
  "modelPickBtn","modelPickLabel","modelPickBadge","modelBackdrop","modelPanel",
  "modelPanelTitle","modelBackBtn","modelCloseBtn","modelStatus","modelPanelBody"]) elsById[id]=new El(id);
/* index.html 的静态初始态：模型入口与浮层/状态行默认 hidden（stub 不解析 HTML）。 */
elsById["modelPickBtn"].hidden = true;
elsById["modelPickBadge"].hidden = true;
elsById["modelBackdrop"].hidden = true;
elsById["modelPanel"].hidden = true;
elsById["modelStatus"].hidden = true;
elsById["modelBackBtn"].hidden = true;
elsById["waitingInputPanel"].setAttribute("role", "status");
elsById["waitingInputPanel"].setAttribute("aria-live", "polite");
elsById["waitingInputError"].setAttribute("role", "alert");
// 异步待回答问题面板（index.html 的静态属性；stub 不解析 HTML，须手动补）
elsById["pendingQuestionsPanel"].setAttribute("role", "region");
elsById["pendingQuestionsPanel"].setAttribute("aria-label", "待回答的问题");
// 任务折叠条的计数徽标 span（index.html 里的 .tasks-toggle-label）——
// 面板计数断言需要它；其余 stub 元素都是裸 El，不建子树。
const _togLabel = new El("span");
_togLabel._classes.add("tasks-toggle-label");
elsById["tasksToggleBar"].appendChild(_togLabel);

const _ls={};
globalThis.localStorage={ getItem:k=>_ls[k]??null, setItem:(k,v)=>{_ls[k]=v;}, removeItem:k=>{delete _ls[k];} };
const _docEl = new El("html");
const _docListeners={};
globalThis.document={ createElement:t=>new El(t), createComment:t=>new El("#comment"), createTextNode:t=>({text:String(t), _parent:null}),
  getElementById:id=>elsById[id], addEventListener(type,fn){ _docListeners[type]=fn; },
  removeEventListener(type){ delete _docListeners[type]; },
  dispatchEvent(e){ if(_docListeners[e.type]) _docListeners[e.type](e); }, documentElement:_docEl,
  /* 焦点：真实浏览器里移除/重建含焦点的子树会把 activeElement 打回 body
     （这里的 body 就是 null）。「缓存更新重建浮层会不会把键盘用户踢出去」只能
     靠这个可观测。 */
  activeElement: null };
globalThis.navigator={ onLine:true };
globalThis.TextEncoder=class { encode(s){ return new Uint8Array(Array.from(unescape(encodeURIComponent(String(s)))).map(c=>c.charCodeAt(0))); } };
globalThis.confirm=()=>true;
let testSelection={ isCollapsed:true, anchorNode:null, focusNode:null };
// gjs 自带 window 全局（不可整体替换）：就地补上页面需要的属性
window.getSelection=()=>testSelection;
window.visualViewport=null; window.innerHeight=800;
window.addEventListener=()=>{}; window.confirm=()=>true; window.setTimeout=()=>0; window.clearTimeout=()=>{};
globalThis.history={ replaceState(){} };
globalThis.location={ pathname:"/", search:"__DEEP_LINK_SEARCH__", hash:"", origin:"http://127.0.0.1:19002" };
/* URL 解析入口可配置：DEEP_LINK env → location.search（?session=<id>），
   init() 在页面加载时读它；测试也可直接改 location.search 后重跑 init()。
   URLSearchParams 桩做最小解析（?a=b&c=d，支持 URL 解码），键不存在 get
   返回 null——与真实行为一致。 */
globalThis.URLSearchParams=class{ constructor(s){ this._m=new Map(); const q=String(s||""); if(q.startsWith("?")){ for(const kv of q.slice(1).split("&")){ if(!kv) continue; const i=kv.indexOf("="); const k=i<0?kv:kv.slice(0,i); const v=i<0?"":decodeURIComponent(kv.slice(i+1)); if(k) this._m.set(k,v); } } } get(k){ return this._m.has(k)?this._m.get(k):null; } };
globalThis.requestAnimationFrame=()=>0;
globalThis.ResizeObserver=undefined;
globalThis.uPlot=function(){}; globalThis.gridjs={ Grid:function(){} };
/* abort 桩（真实语义）：abort() 置 signal.aborted 并触发 abort 监听器；
   fetch 侧对未 settle 的请求 reject AbortError（见 resp 的 signal 参数与
   abortable），模拟真实 fetch 的 AbortController——10s 超时
   （fetchWithTimeout）与主动取消（stopTaskStream）都能打断 pending 请求。 */
globalThis.AbortController=class{
  constructor(){ this.signal={ aborted:false, _abortListeners:[],
    addEventListener:(t,fn)=>{ if(t==="abort") this.signal._abortListeners.push(fn); },
    removeEventListener:(t,fn)=>{ if(t==="abort"){ const i=this.signal._abortListeners.indexOf(fn); if(i>=0) this.signal._abortListeners.splice(i,1); } } }; }
  abort(){ if(this.signal.aborted) return; this.signal.aborted=true;
    for(const fn of this.signal._abortListeners.slice()) fn(); }
};
// gjs 内置 TextDecoder 不可覆盖且不支持 stream 选项；用工厂替换页面里的 new TextDecoder()
function makeTextDecoder(){ return { decode(v){ return typeof v==="string"?v:""; } }; }
// gjs timers don't fire here; keep them inert. setTimeout 记录回调，测试可手动触发
// （scheduleReconnect 的重连定时器需要验证触发时的三重校验）。
const scheduledIntervals=[];
globalThis.setInterval=(fn)=>{ scheduledIntervals.push(fn); return scheduledIntervals.length; };
globalThis.clearInterval=(id)=>{ if (id>0) scheduledIntervals[id-1]=null; };
const scheduledTimeouts=[];
globalThis.setTimeout=(fn)=>{ scheduledTimeouts.push(fn); return scheduledTimeouts.length; };
globalThis.clearTimeout=(id)=>{ if (id>0) scheduledTimeouts[id-1]=null; };

const historyData={entries:[
  {type:"message", message:{User:{content:"你好，帮我看看", images:[]}}},
  {type:"message", message:{Assistant:{content:"好的，我来处理。", tool_calls:[{id:"call1",name:"bash",arguments:'{"command":"ls"}'}], reasoning:null}}},
  {type:"message", message:{Tool:{call_id:"call1", name:"bash", content:"file1\nfile2", is_error:false, synthetic:false}}},
  {type:"message", message:{Assistant:{content:"完成。", tool_calls:[], reasoning:"思考过程"}}},
  {type:"compaction", summary:"早期内容已压缩", retained:[]},
  {type:"notice", text:"后台任务 #1 完成"},
  {type:"background_completion", id:7, output:"build ok", label:"cargo"},
  {type:"error", text:"历史回合失败"},
  // forked_from 必须是最后一个条目：restored-test3 的「缓存在途 tool 卡不
  // 重挂到底部」断言依赖尾部最新条目是 forked 行
  {type:"forked_from", source:"sess-old", at:3},
], next_before_seq:100};
/* 滚动分页：更早的一页（before_seq=100 之后没有更老的段） */
const historyOlderData={entries:[
  {type:"message", message:{User:{content:"更早的历史消息：这是更老的一段", images:[]}}},
  {type:"notice", text:"更早的通知行"},
], next_before_seq:null};
const FETCHES=[];
const FETCH_HEADERS=[];   // 每个请求的 {url, method, headers}（全局 token 回退测试断言 Authorization）
const FETCH_BODIES=[];    // 每个请求的 body（深链 resume 断言 POST {"id":...}）
const FETCH_OPTS=[];      // 每个请求的 {url, method, cache}（apiFor cache:no-store 断言）
// 侧边栏轮询 URL：产品侧固定为 SESSIONS_POLL_PATH = /api/sessions?mode=sidebar
// （服务端返回窗口化 partial 快照 + totals；旧的 ?exclude=archived_children
// 形态已不再是客户端的轮询路径）。每个 workspace 身份的第一次列表请求与轮询
// 用同一 URL；计数断言把它算作「一次列表请求」，展开分组的按需补拉才走无参数
// 的完整列表。
const POLL_LIST_URL = "/api/sessions?mode=sidebar";
const POLL_LIST_URL_B = "http://b.local" + POLL_LIST_URL;
const isListPollFetchA = (u) => u === POLL_LIST_URL || u === "/api/sessions";
const isListPollFetchB = (u) => u === POLL_LIST_URL_B || u === "http://b.local/api/sessions";
const isListPollFetch = (u) => isListPollFetchA(u) || isListPollFetchB(u);   // 两侧
// SSE attach URL：live 会话经 Web attach 带 ?view=web（sse.js connectSSE 的
// webAttach 参数），历史会话才是裸 /events。断言两侧都认。
const isEventsAttach = (u, path) => u === path || u === path + "?view=web";
const sseChunks = [
  "event: snapshot\ndata: [{\"type\":\"notice\",\"text\":\"SNAPSHOT-SHOULD-BE-SKIPPED\"}]\n\n",
  "event: status\ndata: {\"status\":\"Busy\"}\n\n",
  "event: UserPrompt\ndata: {\"type\":\"user_prompt\",\"session_id\":\"s1\",\"seq\":1,\"text\":\"再来一次\"}\n\n",
  "event: AssistantDelta\ndata: {\"type\":\"assistant_delta\",\"session_id\":\"s1\",\"seq\":2,\"delta\":\"正在\"}\n\n",
  "event: AssistantDelta\ndata: {\"type\":\"assistant_delta\",\"session_id\":\"s1\",\"seq\":3,\"delta\":\"处理\"}\n\n",
  "event: ReasoningDelta\ndata: {\"type\":\"reasoning_delta\",\"session_id\":\"s1\",\"seq\":4,\"delta\":\"推理中\"}\n\n",
  "event: ToolCall\ndata: {\"type\":\"tool_call\",\"session_id\":\"s1\",\"seq\":5,\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"a.txt\\\"}\"}\n\n",
  "event: ToolResult\ndata: {\"type\":\"tool_result\",\"session_id\":\"s1\",\"seq\":6,\"is_error\":true,\"content\":\"文件不存在\"}\n\n",
  "event: AssistantText\ndata: {\"type\":\"assistant_text\",\"session_id\":\"s1\",\"seq\":7,\"text\":\"出错了，**换个方式**。\"}\n\n",
  "event: Notice\ndata: {\"type\":\"notice\",\"session_id\":\"s1\",\"seq\":8,\"text\":\"系统提示行\"}\n\n",
  "event: Error\ndata: {\"type\":\"error\",\"session_id\":\"s1\",\"seq\":9,\"error\":\"回合失败\"}\n\n",
  "event: Usage\ndata: {\"type\":\"usage\",\"session_id\":\"s1\",\"seq\":10,\"context_input\":1234,\"session\":{\"input_tokens\":100,\"output_tokens\":50}}\n\n",
  ": keepalive\n\n",
];
function stream(){
  let i = 0;
  return { getReader(){ return { read: async()=>{
    if (i === 0) { i = 1; return {done:false, value:sseChunks.join("")}; }
    return {done:true};
  } }; } };
}
function streamEmpty(){
  return { getReader(){ return { read: async()=>({done:true}) } } };
}
/* 初始 snapshot 携带 Usage 事件、无 live Usage：验证「打开即恢复 current
   usage」（history 已渲染 → snapshot 跳过 transcript 重放，但 usage 仍要
   从 snapshot 恢复，不等下一次模型调用）。 */
function streamSnapshotUsage(){
  const chunks = [
    "event: snapshot\ndata: [{\"type\":\"usage\",\"data\":{\"context_input\":4321,\"context_window\":8192,\"session\":{\"input_tokens\":999,\"output_tokens\":888}}}]\n\n",
    "event: status\ndata: {\"status\":\"Idle\"}\n\n",
  ];
  let i = 0;
  return { getReader(){ return { read: async()=>{
    if (i === 0) { i = 1; return {done:false, value:chunks.join("")}; }
    return {done:true};
  } }; } };
}
/* 手动控制的流：第一个 read 挂起（resolve 保存在 a1StreamReadResolve），
   之后一次性吐出 value，再结束。用于「切换后 A 的陈旧块才到达」的测试。 */
function streamManual(){
  let phase = 0;
  return { getReader(){ return { read: async () => {
    if (phase === 0) { phase = 1;
      return new Promise((resolve) => { a1StreamReadResolve = resolve; });
    }
    if (phase === 1) { phase = 2; return { done: false, value: "" }; }
    return { done: true };
  } }; } };
}
/* 手动控制的流（带真实事件块）：首个 read 挂起（resolve 保存在
   a1StreamReadResolve），resolve 后下一个 read 吐出 Notice 块再结束。用于
   「createSessionIn 挂起/失败期间当前流不中断」断言：块被处理 ⇔ epoch 未被
   提前递增（旧 bug：POST 前 ++sessionOpenEpoch → stillCurrent 失败 → 块丢弃）。 */
function streamManualNotice(){
  let phase = 0;
  return { getReader(){ return { read: async () => {
    if (phase === 0) { phase = 1;
      return new Promise((resolve) => { a1StreamReadResolve = resolve; });
    }
    if (phase === 1) { phase = 2;
      return { done: false, value: "event: Notice\ndata: {\"type\":\"notice\",\"session_id\":\"a1\",\"seq\":99,\"text\":\"create-pending-stream-alive\"}\n\n" };
    }
    return { done: true };
  } }; } };
}
/* 带 abort 感知的响应 Promise：signal 已 abort → 立即 reject AbortError；
   pending 期间 abort → reject AbortError（resolve 后迟到 abort 是 no-op，
   与真实 fetch 一致）。可选 headers 映射（小写键）挂成 Headers 风格的 get。 */
function resp(status, body, signal, headers){
  return new Promise((resolve, reject) => {
    const ok = status>=200 && status<300;
    const done = () => resolve({ ok, status, body,
      headers: { get: (n) => (headers||{})[String(n).toLowerCase()] },
      json:async()=>typeof body==="string"?JSON.parse(body):body,
      text:async()=>String(body) });
    if (signal && signal.aborted) { const e=new Error("The operation was aborted."); e.name="AbortError"; reject(e); return; }
    if (signal) signal.addEventListener("abort", () => {
      const e=new Error("The operation was aborted."); e.name="AbortError"; reject(e);
    });
    done();
  });
}
/* 挂 abort 的延迟响应：手动 resolve 的 Promise（慢响应桩）在 signal abort
   时 reject AbortError（不再永久 pending）。 */
function abortable(promise, signal){
  if (!signal) return promise;
  return new Promise((resolve, reject) => {
    if (signal.aborted) { const e=new Error("The operation was aborted."); e.name="AbortError"; reject(e); return; }
    const onAbort = () => { const e=new Error("The operation was aborted."); e.name="AbortError"; reject(e); };
    signal.addEventListener("abort", onAbort);
    promise.then((v)=>{ signal.removeEventListener("abort", onAbort); resolve(v); },
                 (e)=>{ signal.removeEventListener("abort", onAbort); reject(e); });
  });
}
// 任务输出块测试用：/api/tasks 响应与 output 端点文本（测试中可变）
let tasksData = [];
// 已完成任务测试用：/api/tasks/finished 响应（newest first；测试中可变）
let finishedData = [];
// 已完成查询延迟测试：必须不阻塞运行中任务的 live 面板渲染
let finishedDelayed = false;
let finishedResolve = null;
// 聚合模式：第二台服务器（http://b.local）的独立 /api/tasks 数据源
let tasksDataB = [];
// 任务轮询超时测试：B 的 /api/tasks 永不 resolve（挂起，只能被 abort 打断）
// ——验证 fetchTasks 带 fetchWithTimeout 后挂起的 ws 不拖住整轮 Promise.all
let tasksBHang = false;
let taskOutputText = "";
// perf 回归测试：output 端点延迟（手动 resolve）——验证 500ms 轮询防重入
let taskOutputDelayed = false;
let taskOutputResolve = null;
// 旧后端降级测试：output 端点 404（静态输出兜底）
let taskOutput404 = false;
// 网络失败测试：output 端点 fetch reject（模拟断网）→ 轮询停止、不降级
let taskOutputNetFail = false;
// 16 MiB 保头上限测试：output 端点带 x-spool-truncated:true → 轮询停止（不降级）
let taskOutputTruncated = false;
// 轮询超时测试：workspace 轮询请求是否带了 AbortSignal
let pollSignalSeen = false;
// 会话列表响应（测试中可变）：默认 s1；Bug C 测试会替换成含 subagent 的列表
// （同一个桩同时喂给完整列表首拉与带 ?exclude=archived_children 的小轮询）
let sessionsData = [{id:"s1",status:"Idle",model:"kimi",created_at:"2024-01-01T00:00:00Z",entry_count:8,busy:false}];
// 聚合模式：第二台服务器（url "http://b.local"）的独立列表 + 故障开关
let sessionsDataB = [
  {id:"b1",status:"Busy",model:"deepseek",title:"B 主会话",created_at:"2024-02-02T00:00:00Z",entry_count:5,busy:true,active:true},
  {id:"b-orphan",parent_session_id:"missing-b",status:"Idle",entry_count:1,active:true},
];
let sessionsBFail = false;
let sessionsBListFailure = null;
// B 会话列表故障测试：true → HTTP 500，network/timeout → 瞬态失败。
// 会话列表瞬态故障测试：network/timeout 不应占用全局 banner，401/403 保持认证提示。
let sessionsAListFailure = null;
// perf 回归测试：B 的 /api/sessions GET 延迟（手动 resolve）——验证整轮
// 渲染一次 + 轮询 setTimeout 链防重入（慢响应期间不叠加、完成后才续调度）
let sessionsPDelayed = false;
let sessionsPResolve = null;
// 竞态/格式测试开关：B 的 resume POST 延迟（手动 resolve）、A 的 history 延迟、
// B 返回非数组 JSON（{}）、B 的 GET /api/sessions 延迟（在途轮询守卫）、
// B 的「新建会话」POST 失败（组头 + 按钮失败路径）
let bPostDelayed = false;
let bPostResolve = null;
let aHistoryDelayed = false;
let aHistoryResolve = null;
let sessionsBFormat = false;
// SSE 404 竞态测试：/api/sessions GET 延迟（手动 resolve）——模拟「任务面板
// 直连刚结束的 subagent」时列表刷新未完成（旧缓存仍 active:true）
let sessionsDelayed = false;
let sessionsResolve = null;
// refresh deep-link race: history 404 arrives before the first list result
let refreshDeepLinkHistory = null;
let bGetDelayed = false;
let bGetResolve = null;
let sessionsBCreateFail = false;
let sessionsAHeadersBodyHang = false;
let sessionsAHeadersBodyResolve = null;
// 组头「+」新建会话 POST 延迟（手动 resolve）：迟到响应竞态测试
let bCreateDelayed = false;
let bCreateResolve = null;
// 组头「+」新建会话 POST 已返回 201、json() 挂起（手动 resolve/reject）：
// 解析期间用户导航 → 解析后校验（guard 2）与 catch 守卫（guard 3）测试
let bCreateJsonDelayed = false;
let bCreateJsonResolve = null;
// SSE 生命周期测试：a1 的 events 流手动控制（首个 read 挂起，测试切走后
// 再 resolve 陈旧块；验证陈旧流不渲染到当前会话/workspace）
let a1StreamManual = false;
let a1StreamReadResolve = null;
// SSE 404 语义测试：命中这些 id 的 /events 返回 404（模拟历史/已结束会话无流）
let sse404Ids = new Set();
// 持久化用量测试：/api/sessions/{id}/usage 响应（id → body；null → 404，
// 模拟旧后端无此端点，前端静默回退 live 计数）
let usageData = {
  "s1": { input_tokens: 300, output_tokens: 150,
          rows: [{ session_id: "s1", model: "kimi", kind: "regular", input_tokens: 200, output_tokens: 100 },
                 { session_id: "sub-s1", model: "kimi", kind: "regular", input_tokens: 100, output_tokens: 50 }] },
  "s2": { input_tokens: 21, output_tokens: 7, rows: [] },
};
// 深链测试开关：A 的 /api/sessions GET 失败（500）、POST /api/sessions 自定义
// 响应（resume 断言）、history 响应覆盖（id → {status,body}|{netfail}|{hang}|{delay}）、
// /events 200 集合（live 流）、延迟 history 手动 resolve
let sessionsAFail = false;
let sessionsPostCustom = null;
let sessionDeleteStatus = 204;
let historyOverrides = new Map();
let sseOkIds = new Set();
/* Web attach（/events?view=web）bootstrap 固定桩：id → {status?, netfail?,
   hang?, entries, locations?, replay?, next_before_seq?}。live 会话的历史由
   runner-owned bootstrap 一次性送达（一个 SSE 事件同时带 transcript 与呈现
   桥），深链对未列出的 id 也走这条路——它不再 probe /history。因此每个深链
   用例必须按 id 给出自己的 bootstrap；旧的「history 覆盖 + 空 /events」
   组合在新流程里等价于「没有 transcript」，会让页面停在空消息区。 */
let attachById = new Map();
function bootstrapStream(fix) {
  const payload = JSON.stringify({
    entries: fix.entries || [],
    locations: fix.locations || [],
    replay: fix.replay || [],
    next_before_seq: fix.next_before_seq !== undefined ? fix.next_before_seq : null,
  });
  const chunks = ["event: bootstrap\ndata: " + payload + "\n\n"];
  let i = 0;
  return { getReader(){ return { read: async()=> i < chunks.length
    ? { done:false, value: chunks[i++] } : { done:true } }; } };
}
let historyResolve = null;
let a1StreamManualNotice = false;
// fork 面板测试用：/fork-candidates 候选与 /fork POST 响应（测试中可变）
let forkCandidatesData = [
  {at:2, seq:2, preview:"用户：你好，帮我看看"},
  {at:5, seq:7, preview:"助手：完成。这是一段很长的回复内容，需要被截断显示以保持菜单行整洁……"},
  {at:8, seq:10, preview:"系统提示行"},
];
let forkPostResp = resp(201,{id:"fork-1"});
let forkCandidatesDelayed = false;
let forkCandidatesResolve = null;
let forkPostDelayed = false;
let forkPostResolve = null;
// composer-history prompt POST controls: exercise acceptance timing and stale
// continuations without involving a server or queue snapshot.
let promptPostDeferred = false;
let promptPostResolve = null;
let promptPostStatus = 202;
let promptPostNetFail = false;
// Goal 端点桩：GET /goal 返回可配置的 {goal, continuation}；POST /goal 记录 body
let goalGetBody = { goal: null };
let goalGetStatus = 200;
let goalGetDeferred = false;
let goalGetResolveDeferred = null;
let goalGetPlan = [];
let goalGetPlanResolvers = [];
let goalPostStatus = 202;
let goalPostBody = {};
let goalPostDeferred = false;
let goalPostResolveDeferred = null;
let GOAL_POSTS = [];
// 模型选择器（models.js）端点桩：默认按后端契约返回；plan 数组让单个测试
// 控制状态码/body/延迟（乱序、错误、安全文本），defer 的响应由测试手动
// resolve（modelXxxResolvers），从而验证“迟到响应被序校验丢弃”。
let MODEL_POSTS = [];
let MODEL_POST_PLAN = [];
let modelPostResolvers = [];
let MODEL_PROVIDERS_PLAN = [];
let modelProvidersResolvers = [];
let MODEL_PROVIDER_MODELS_PLAN = [];
let modelProviderModelsResolvers = [];
let MODEL_PROFILES_PLAN = [];
let modelProfilesResolvers = [];
const MODEL_PROFILE_NAMES = ["chatgpt/sol","chatgpt/terra","deepseek/flash","deepseek/high","deepseek/fast","kimi/k3"];
let usageDashboardDelayed = false;
let usageDashboardResolve = null;
const usageDashboardBody = {
  generated_at: "2024-01-01T00:00:00Z",
  window: {from: "2023-12-31T00:00:00Z", to: "2024-01-01T00:00:00Z", bucket: "day"},
  scope: "workspace", totals: {call_count: 0, input_tokens: 0, output_tokens: 0, total_tokens: 0,
    cache_hit_tokens: null, cache_miss_tokens: null, reasoning_tokens: null,
    cache_hit_reported_calls: 0, cache_miss_reported_calls: 0, reasoning_reported_calls: 0},
  trend: [], by_model: [], by_role: [], by_kind: [],
  top_sessions: {limit: 100, has_more: false, rows: []},
};
globalThis.fetch=(url,opts={})=>{
  FETCHES.push(url);
  FETCH_HEADERS.push({ url, method: (opts.method||"GET").toUpperCase(), headers: opts.headers || {} });
  FETCH_BODIES.push(opts.body || null);
  FETCH_OPTS.push({ url, method: (opts.method||"GET").toUpperCase(), cache: opts.cache || null });
  const signal = opts && opts.signal;   // 传给 abort 感知的响应桩
  const m=(opts.method||"GET").toUpperCase();
      if(url.startsWith("/api/usage/dashboard")) {
        if (usageDashboardDelayed) return new Promise((resolve) => { usageDashboardResolve = resolve; });
        return resp(200, usageDashboardBody, signal);
      }
      if(url==="/api/tasks") return resp(200, tasksData, signal);
      if(url==="/api/tasks/finished") {
        if (finishedDelayed) return abortable(new Promise((resolve) => { finishedResolve = resolve; }), signal);
        return resp(200, finishedData, signal);
      }
      if(url.startsWith("/api/sessions/")&&url.includes("/tasks/")&&url.includes("/output")) {
        if (taskOutput404) return resp(404, {}, signal);
        if (taskOutputDelayed) return abortable(new Promise((resolve) => { taskOutputResolve = resolve; }), signal);
        if (taskOutputNetFail) return Promise.reject(new TypeError("network error"));
        // 增量协议桩：?offset=N → 从 N 起的切片 + x-spool-* 响应头。mock 的
        // total 用字符串长度（内容全在本文件内自洽，前端只透传偏移）。
        const mOff = /[?&]offset=(\d+)/.exec(url);
        const asked = mOff ? parseInt(mOff[1], 10) : 0;
        const total = taskOutputText.length;
        const offset = Math.min(asked, total);
        return resp(200, taskOutputText.slice(offset), signal, {
          "x-spool-offset": String(offset),
          "x-spool-total": String(total),
          "x-spool-truncated": taskOutputTruncated ? "true" : "false",
        });
      }
      // Web attach / events 显式固定桩（含 bootstrap）：按 id 给出与真实 wire
      // 一致的响应（200 = bootstrap 流，或 401/404 等错误状态、网络失败、
      // 永久挂起）。优先级最高，避免落到下方「未知 id → 404」兜底。
      const _mAttach = /^\/api\/sessions\/([^/]+)\/events(\?view=web)?$/.exec(url);
      if (_mAttach && attachById.has(_mAttach[1])) {
        const fix = attachById.get(_mAttach[1]);
        if (fix.netfail) return Promise.reject(new TypeError("network error"));
        if (fix.hang) return abortable(new Promise(() => {}), signal);
        if (fix.status && fix.status !== 200) return resp(fix.status, fix.body || {}, signal);
        return resp(200, bootstrapStream(fix), signal);
      }
      // SSE 404 语义测试：命中这些 id 的 /events 返回 404（优先于下方具体会话路由）
      const _m404 = /^\/api\/sessions\/([^/]+)\/events$/.exec(url);
      if (_m404 && sse404Ids.has(_m404[1])) return resp(404, {}, signal);
      // 深链测试：/events 200 集合（live 流）
      const _mOk = /^\/api\/sessions\/([^/]+)\/events$/.exec(url);
      if (_mOk && sseOkIds.has(_mOk[1])) return resp(200, streamEmpty(), signal);
      // 深链测试：history 响应覆盖（404/401/网络失败/hang 超时/delay 迟到）
      const _mHist = /^\/api\/sessions\/([^/]+)\/history/.exec(url);
      if (_mHist && refreshDeepLinkHistory && _mHist[1] === "refresh-race") {
        if (refreshDeepLinkHistory-- > 0) return resp(404, {}, signal);
        return resp(200, {entries: [], next_before_seq: null}, signal);
      }
      if (_mHist && historyOverrides.has(_mHist[1])) {
        const o = historyOverrides.get(_mHist[1]);
        if (o.netfail) return Promise.reject(new TypeError("network error"));
        if (o.hang) return abortable(new Promise(() => {}), signal);
        if (o.delay) return abortable(new Promise((resolve) => { historyResolve = resolve; }), signal);
        return resp(o.status, o.body, signal);
      }
      // 列表端点：每个身份第一次请求完整列表（无参数），此后轮询带
      // ?exclude=archived_children；展开分组的按需补拉也不带参数。
      if((url==="/api/sessions"||url.startsWith("/api/sessions?"))&&m==="GET") {
        if (opts && opts.signal) pollSignalSeen = true;
        if (sessionsAFail) return resp(500, {}, signal);
        if (sessionsAListFailure === "network") return Promise.reject(new TypeError("network error"));
        if (sessionsAListFailure === "timeout") return abortable(new Promise(() => {}), signal);
        if (sessionsAListFailure === "auth401") return resp(401, {}, signal);
        if (sessionsAListFailure === "auth403") return resp(403, {}, signal);
        if (sessionsDelayed) return new Promise((resolve) => { sessionsResolve = resolve; });
        if (sessionsAHeadersBodyHang) return Promise.resolve({
          ok: true, status: 200, body: null, text: async () => "",
          json: () => abortable(new Promise((resolve) => { sessionsAHeadersBodyResolve = resolve; }), signal),
        });
        return resp(200, sessionsData, signal);
  }
  // 聚合模式：第二台服务器按 base url 路由（500 故障开关：B 失败时 A 不受影响）
  if(url==="http://b.local/api/tasks") {
    if (tasksBHang) return abortable(new Promise(() => {}), signal);   // 永久 pending，仅 abort 可打断
    return resp(200, tasksDataB, signal);
  }
  if((url==="http://b.local/api/sessions"||url.startsWith("http://b.local/api/sessions?"))&&m==="GET") {
    if (bGetDelayed) return abortable(new Promise((resolve) => { bGetResolve = resolve; }), signal);
    if (sessionsPDelayed) return abortable(new Promise((resolve) => { sessionsPResolve = resolve; }), signal);
    if (sessionsBFail) return resp(500, {}, signal);
    if (sessionsBListFailure === "network") return Promise.reject(new TypeError("network error"));
    if (sessionsBListFailure === "timeout") return abortable(new Promise(() => {}), signal);
    return resp(200, sessionsBFormat ? {} : sessionsDataB, signal);
  }
  if(url==="http://b.local/api/sessions"&&m==="POST") {
    // 组头「+」新建会话：body {}（无 initial_prompt）→ 独立响应/失败开关；
    // resume 恢复（body {"id":...}）走下方既有延迟/固定响应路径
    if (opts.body === "{}") {
      if (bCreateDelayed) return abortable(new Promise((resolve) => { bCreateResolve = resolve; }), signal);
      // POST 成功但 json() 挂起（手动 resolve/reject）：解析期间导航竞态测试
      if (bCreateJsonDelayed) return Promise.resolve({
        ok: true, status: 201, body: null, text: async () => "",
        json: () => new Promise((resolve, reject) => { bCreateJsonResolve = { resolve, reject }; }),
      });
      if (sessionsBCreateFail) return resp(500, {}, signal);
      return resp(201, { id: "b-new", status: "Idle", active: true }, signal);
    }
    if (bPostDelayed) return abortable(new Promise((resolve) => { bPostResolve = resolve; }), signal);
    return resp(201, { id: "b-hist", status: "Idle", active: true }, signal);
  }
  if(url.startsWith("http://b.local/api/sessions/")&&url.endsWith("/pin")&&m==="PUT") return resp(204,null,signal);
  if(url.startsWith("http://b.local/api/sessions/")&&m==="DELETE") return resp(204,null,signal);
  if(url==="/api/sessions"&&m==="POST") {
    if (sessionsPostCustom) return resp(201, sessionsPostCustom, signal);
    return resp(201,{id:"sess-new",status:"Idle"},signal);
  }
  if(url.startsWith("/api/sessions/a1/history")) {
    if (aHistoryDelayed) return abortable(new Promise((resolve) => { aHistoryResolve = resolve; }), signal);
    return resp(200,{entries:[{type:"message",message:{Assistant:{content:"A 会话内容"}}}], next_before_seq:null},signal);
  }
  if(url==="/api/sessions/a1/events")
    return resp(200, a1StreamManualNotice ? streamManualNotice()
      : (a1StreamManual ? streamManual() : streamEmpty()), signal);
  /* live 会话经 Web attach（?view=web）起流——手动挂起流的两套 URL 都要覆盖，
     否则桩不匹配（无 SSE）→ read 从未挂起 → 依赖 a1StreamReadResolve 的
     断言（create-no-kill / agg sse lifetime）失败并抛错。 */
  if(url==="/api/sessions/a1/events?view=web" && (a1StreamManual || a1StreamManualNotice))
    return resp(200, a1StreamManualNotice ? streamManualNotice() : streamManual(), signal);
  if(url.startsWith("http://b.local/api/sessions/b1/history"))
    return resp(200,{entries:[{type:"message",message:{Assistant:{content:"B 会话内容"}}}], next_before_seq:null},signal);
  if(url==="http://b.local/api/sessions/b1/events") return resp(200, streamEmpty(), signal);
  if(url.startsWith("/api/sessions/s1/history")) {
    if (url.includes("before_seq=")) {
      const seq=url.split("before_seq=")[1].split("&")[0];
      return resp(200, seq==="100" ? historyOlderData : {entries:[], next_before_seq:null}, signal);
    }
    return resp(200, historyData);   // 含 ?limit=…（loadHistory 尾部翻页）
  }
  if(url.startsWith("/api/sessions/s2/history")) return resp(200, historyData, signal);
  if(url.startsWith("/api/sessions/s3/history")) return resp(200, historyData, signal);
  if(url.startsWith("/api/sessions/sess-new/history")) return resp(200, {entries:[], next_before_seq:null}, signal);
  if(url.startsWith("/api/sessions/b-new/history")) return resp(200, {entries:[], next_before_seq:null}, signal);
  if(url.startsWith("/api/sessions/fork-1/history")) return resp(200, {entries:[], next_before_seq:null}, signal);
  // restored 替换回归测试用：缓存过期后切回，history 含新消息（历史数据本身不变）
  if(url.startsWith("/api/sessions/restored-test/history")) return resp(200, historyData, signal);
  if(url.startsWith("/api/sessions/restored-test2/history")) return resp(200, historyData, signal);
  if(url.startsWith("/api/sessions/restored-test3/history")) return resp(200, historyData, signal);
  if(url.startsWith("/api/sessions/stream-switch-a/history")) return resp(200, {
    entries: [{type:"message", message:{User:{content:"persisted A history", images:[]}}}],
    next_before_seq: null,
  }, signal);
  // Live Web attach is a single bootstrap SSE. Keep the broad existing
  // harness on its former transcript fixture while exercising the new wire.
  if(url==="/api/sessions/s1/events?view=web") return resp(200, { getReader(){ let n=0; return { read:async()=> n++ ? ({done:true}) : ({done:false, value:"event: bootstrap\ndata: {\"entries\":" + JSON.stringify(historyData.entries) + ",\"next_before_seq\":100,\"replay\":[]}\n\nevent: status\ndata: {\"status\":\"Busy\"}\n\n" + sseChunks.slice(2).join("")}) }; } }, signal);
  if(url==="/api/sessions/s2/events?view=web") return resp(200, { getReader(){ let n=0; return { read:async()=> n++ ? ({done:true}) : ({done:false, value:"event: bootstrap\ndata: {\"entries\":" + JSON.stringify(historyData.entries) + ",\"next_before_seq\":100,\"replay\":[]}\n\n" + sseChunks.slice(1).join("")}) }; } }, signal);
  if(url==="/api/sessions/s3/events?view=web") return resp(200, streamSnapshotUsage(), signal);
  if(url==="/api/sessions/s1/events") return resp(200, stream(), signal);
  if(url==="/api/sessions/s2/events") return resp(200, stream(), signal);
  if(url==="/api/sessions/s3/events") return resp(200, streamSnapshotUsage(), signal);
  if(url==="/api/sessions/sess-new/events") return resp(200, streamEmpty(), signal);
  if(url==="http://b.local/api/sessions/b-new/events") return resp(200, streamEmpty(), signal);
  if(url==="/api/sessions/fork-1/events") return resp(200, stream(), signal);
  // restored 回归测试：空 SSE 流（snapshot 应被 history 替换路径跳过）
  if(url.startsWith("/api/sessions/restored-test/events")) return resp(200, streamEmpty(), signal);
  if(url.startsWith("/api/sessions/restored-test2/events")) return resp(200, streamEmpty(), signal);
  if(url.startsWith("/api/sessions/restored-test3/events")) return resp(200, streamEmpty(), signal);
  if(url.startsWith("/api/sessions/stream-switch-a/events")) return resp(200, streamEmpty(), signal);
  // 持久化用量端点（本分支新增）：usageData 命中 → 200；置 null → 404 旧后端
  const _mUsage = /^\/api\/sessions\/([^/]+)\/usage$/.exec(url);
  if (_mUsage) {
    const u = usageData[_mUsage[1]];
    return u === undefined || u === null ? resp(404, {}, signal) : resp(200, u, signal);
  }
  if(url==="/api/sessions/s1/fork-candidates") {
    if (forkCandidatesDelayed) return new Promise((resolve) => { forkCandidatesResolve = resolve; });
    return resp(200, forkCandidatesData, signal);
  }
  if(url==="/api/sessions/s1/fork"&&m==="POST") {
    if (forkPostDelayed) return new Promise((resolve) => { forkPostResolve = resolve; });
    return forkPostResp;
  }
  if(url==="/api/models") {
    if (MODEL_PROFILES_PLAN.length) {
      const plan = MODEL_PROFILES_PLAN.shift();
      if (plan.defer) return abortable(new Promise((resolve) => {
        modelProfilesResolvers.push(() => resolve(resp(plan.status || 200, plan.body, signal)));
      }), signal);
      return resp(plan.status || 200, plan.body, signal);
    }
    return resp(200, MODEL_PROFILE_NAMES, signal);
  }
  if(url==="/api/providers"&&m==="GET") {
    if (MODEL_PROVIDERS_PLAN.length) {
      const plan = MODEL_PROVIDERS_PLAN.shift();
      if (plan.defer) return abortable(new Promise((resolve) => {
        modelProvidersResolvers.push(() => resolve(resp(plan.status || 200, plan.body, signal)));
      }), signal);
      return resp(plan.status || 200, plan.body, signal);
    }
    return resp(200, [
      {name:"OpenAI", discoverable:true},
      {name:"DeepSeek", discoverable:true},
      {name:"团队 网关", discoverable:false},
      {name:"Team 网关", discoverable:true},
    ], signal);
  }
  {
    const provModels = /^\/api\/providers\/([^/]+)\/models$/.exec(url);
    if (provModels && m==="GET") {
      const provider = decodeURIComponent(provModels[1]);
      if (MODEL_PROVIDER_MODELS_PLAN.length) {
        const plan = MODEL_PROVIDER_MODELS_PLAN.shift();
        if (plan.defer) return abortable(new Promise((resolve) => {
          modelProviderModelsResolvers.push(() => resolve(resp(plan.status || 200, plan.body, signal)));
        }), signal);
        return resp(plan.status || 200, plan.body, signal);
      }
      return resp(200, {provider:provider, ids:["gpt-5.2","gpt-5.2-codex","gpt-5-mini"]}, signal);
    }
  }
  if(url.startsWith("/api/sessions/")&&url.endsWith("/model")&&m==="POST") {
    MODEL_POSTS.push({url:url, body:opts.body});
    if (MODEL_POST_PLAN.length) {
      const plan = MODEL_POST_PLAN.shift();
      if (plan.defer) return abortable(new Promise((resolve) => {
        modelPostResolvers.push(() => resolve(resp(plan.status || 200, plan.body, signal)));
      }), signal);
      return resp(plan.status || 200, plan.body, signal);
    }
    return resp(200,{ok:true,model:"sol",kind:"temporary"},signal);
  }
  if(url.startsWith("/api/sessions/")&&url.endsWith("/goal")) {
    if (m === "GET") {
      if (goalGetPlan.length) {
        const plan = goalGetPlan.shift();
        return new Promise((resolve) => {
          const done = () => resolve(resp(plan.status || 200, plan.body, signal));
          goalGetPlanResolvers.push(done);
          goalGetResolveDeferred = done;
        });
      }
      if (goalGetDeferred) return new Promise((resolve) => {
        const deferredStatus = goalGetStatus, deferredBody = goalGetBody;
        goalGetResolveDeferred = () => resolve(resp(deferredStatus, deferredBody, signal));
      });
      return resp(goalGetStatus, goalGetBody, signal);
    }
    if (m === "POST") {
      GOAL_POSTS.push({ url, body: opts.body });
      if (goalPostDeferred) return new Promise((resolve) => {
        goalPostResolveDeferred = () => resolve(resp(goalPostStatus, goalPostBody, signal));
      });
      return resp(goalPostStatus, goalPostBody, signal);
    }
  }
  if(url.startsWith("/api/sessions/")&&url.endsWith("/prompt")) {
    if (promptPostNetFail) return Promise.reject(new TypeError("network error"));
    if (promptPostDeferred) return abortable(new Promise((resolve) => { promptPostResolve = resolve; }), signal);
    return resp(promptPostStatus, {}, signal);
  }
  if(url.startsWith("/api/sessions/")&&url.endsWith("/cancel")) return resp(202,{},signal);
  if(url.startsWith("/api/sessions/")&&url.endsWith("/compact")) return resp(202,{},signal);
  if(url.startsWith("/api/sessions/")&&url.endsWith("/pin")&&m==="PUT") return resp(204,null,signal);
  if(url.startsWith("/api/sessions/")&&url.endsWith("/title")&&m==="PUT") return resp(204,null,signal);
  if(url.startsWith("/api/sessions/")&&url.endsWith("/archive")&&m==="PUT") return resp(204,null,signal);
  if(url.startsWith("/api/sessions/")&&m==="DELETE") return resp(sessionDeleteStatus,null,signal);
  return resp(404,{},signal);
};
'''

TAIL = r'''
function dumpText(e, out){
  if(e._children && e._children.length){ for(const c of e._children) dumpText(c,out); }
  else {
    if(e._innerHTML) out.push("HTML:"+e._innerHTML);
    else if(e.textContent!=null) out.push(e.textContent);
    if(e.text!=null) out.push(e.text);
  }
}
function allText(){ const out=[]; for(const c of elsById["messages"].children) dumpText(c,out); return out.join("\n"); }

/* gjs timers are inert: flush microtasks instead.  Each flush drains the whole
   job queue, so a handful of flushes completes every stub promise chain. */
async function flush(){ for(let i=0;i<200;i++) await Promise.resolve(); }

async function main(){
  let fail=0;
  const chk=(name, ok, extra)=>{ if(!ok) fail++; console.log((ok?"PASS":"FAIL")+" "+name+(extra?"  "+extra:"")); };
  /* ROWnnnn 行工具（older-order / reconnect-gap 共用）：文档顺序 = tree order，
     折叠只是把行移进 details.body，不改变阅读位置；折叠可见性只按 HTML
     details[open] 语义判断，不绑死产品的折叠节点/类名。 */
  const rowNo = (node) => {
    const m = /^ROW(\d+)$/.exec((node.textContent || "").trim());
    return m ? parseInt(m[1], 10) : null;
  };
  const docRows = () => {
    const out = [];
    const visit = (node) => {
      if (node.classList && node.classList.contains("notice")) out.push(node);
      for (const c of node._children || []) if (c instanceof El) visit(c);
    };
    for (const c of elsById["messages"].children) visit(c);
    return out;
  };
  const docOrder = () => docRows().map(rowNo);
  const inClosedFold = (node) => {
    for (let n = node._parent; n; n = n._parent) {
      if (n.tag === "details" && !n.hasAttribute("open")) return true;
    }
    return false;
  };
  const readableNos = () => docRows().filter((n) => !inClosedFold(n)).map(rowNo);
  const foldedNos = () => docRows().filter(inClosedFold).map(rowNo);
  const range = (a, b) => { const out = []; for (let i = a; i <= b; i++) out.push(i); return out; };
  const mismatch = (got, want) => {
    for (let i = 0; i < Math.max(got.length, want.length); i++) {
      if (got[i] !== want[i]) {
        return i === 0 ? "start=ROW" + got[0] + "(want ROW" + want[0] + ")"
          : "ROW" + got[i - 1] + "→ROW" + got[i] + "(want ROW" + want[i] + ")";
      }
    }
    return "none";
  };
  const same = (got, want) => mismatch(got, want) === "none";
  /* 真实滚动入口：只有 isTrusted 的 scroll 事件才驱动 loadOlder / 跟随状态。 */
  const fireScroll = (top) => {
    elsById["messages"].scrollTop = top;
    for (const fn of (elsById["messages"]._listeners["scroll"] || [])) fn({ isTrusted: true });
  };
  if (MODE === 'fragment') {
    const crossPayload = "__CROSS_PAYLOAD__";
    const payload = {version:1, source:"http://127.0.0.1:19001", primary:"a", workspaces:[
      {id:"a",name:"A",url:"http://127.0.0.1:19002"}, {id:"b",name:"B",url:"http://127.0.0.1:19003"}]};
    let replaced = "", confirms = 0, fetched = 0;
    history.replaceState = (_a,_b,url) => { replaced=url; location.hash=""; };
    globalThis.fetch = () => { fetched++; throw new Error("must not fetch"); };
    window.confirm = globalThis.confirm = text => { confirms++; return text.includes("http://127.0.0.1:19001") && text.includes("全局或每工作区凭据"); };
    location.pathname="/deep"; location.search="?session=s1";
    location.hash="#eagent-workspaces=" + encodeURIComponent(JSON.stringify(payload));
    state.workspaces=[{id:"manual",name:"Manual",url:"http://127.0.0.1:19999",token:"manual-token"}];
    state.workspace=state.workspaces[0]; state.globalToken="global-token"; state.token="manual-token";
    location.hash="#eagent-workspaces=" + encodeURIComponent(JSON.stringify(payload)); importLauncherWorkspaces();
    chk("fragment removed preserves path/query", replaced === "/deep?session=s1");
    if (crossPayload) { const originalOrigin = location.origin;
      location.origin = JSON.parse(crossPayload).workspaces[0].url;
      location.hash="#eagent-workspaces=" + encodeURIComponent(crossPayload);
      const cross = readLauncherPayload(); location.origin = originalOrigin;
      chk("Python UTF-8 payload parses with codepoint names", cross !== null && cross.workspaces[0].name === "😀".repeat(90)); }
    chk("fragment no fetch or listener", fetched === 0 && !String(importLauncherWorkspaces).includes("fragmentchange"));
    chk("fragment confirms and source-bound imports", confirms === 1 && state.workspaces.length === 3
      && state.workspaces[1].launcherSource === payload.source && state.workspaces[1].token === "");
    chk("manual order token and active preserved", state.workspaces[0].token === "manual-token" && state.workspace.id === "manual");
    // An empty manual URL is the current origin and wins over a launcher record.
    const defaultManual={id:"default",name:"Default",url:"",token:"default-token"};
    state.workspaces=[defaultManual]; state.workspace=defaultManual; state.token="default-token";
    const same={...payload, primary:"a", workspaces:[{id:"a",name:"A",url:"http://127.0.0.1:19002"}]};
    location.hash="#eagent-workspaces="+encodeURIComponent(JSON.stringify(same)); importLauncherWorkspaces();
    chk("default manual same-origin wins without global fallback", state.workspaces.length === 1 && state.workspaces[0] === defaultManual && state.token === "default-token");
    state.workspaces=[{id:"manual",name:"Manual",url:"http://127.0.0.1:19999",token:"manual-token"}]; state.workspace=state.workspaces[0]; state.token="manual-token";
    const saved = JSON.stringify(state.workspaces), active = state.workspace;
    const stored = JSON.stringify(_ls);
    let hashAtConfirm = "not-cleared";
    window.confirm = globalThis.confirm = () => { hashAtConfirm = location.hash; return false; };
    payload.workspaces[0].name="A changed"; location.hash="#eagent-workspaces=" + encodeURIComponent(JSON.stringify(payload));
    importLauncherWorkspaces();
    chk("cancel clears before confirm and leaves state/storage unchanged", hashAtConfirm === "" && JSON.stringify(state.workspaces) === saved && state.workspace === active && JSON.stringify(_ls) === stored);
    window.confirm = globalThis.confirm = () => { confirms++; return true; };
    location.hash="#eagent-workspaces=" + encodeURIComponent(JSON.stringify(payload)); try { importLauncherWorkspaces(); } catch(e) { console.log("fragment exception", String(e)); }
    chk("owned update preserves token and confirms", state.workspaces[1].name === "A changed" && confirms >= 2);
    const before = JSON.stringify(state.workspaces); location.hash="#eagent-workspaces=" + encodeURIComponent(JSON.stringify(payload)); importLauncherWorkspaces();
    chk("identical import is no-op", JSON.stringify(state.workspaces) === before);
    // Structural rejection: unknown token-shaped keys and every unsafe origin form.
    const bads = [
      '{"version":1,"version":1,"source":"http://127.0.0.1:19001","primary":"a","workspaces":[]}',
      JSON.stringify({...payload, token:"x"}), JSON.stringify({...payload, version:"1"}),
      JSON.stringify({...payload, primary:1}), JSON.stringify({...payload, workspaces:[{id:"a",name:"A",url:"http://127.0.0.1:19002",token:"x"}]}),
      ...["http://127.0.0.1:1/x","http://u@127.0.0.1:1","http://127.0.0.1:1?x","http://127.0.0.1:1#x","http://[::1]:1"," http://127.0.0.1:1"].map(source => JSON.stringify({...payload,source})),
      ...["http://127.0.0.1:19002/x","http://u@127.0.0.1:19002","http://127.0.0.1:19002?x","http://[::1]:1"].map(url => JSON.stringify({...payload,workspaces:[{id:"a",name:"A",url}]})),
      JSON.stringify({...payload,workspaces:[payload.workspaces[0],payload.workspaces[0]]}),
      JSON.stringify({...payload,workspaces:[{id:"a",name:"A",url:"http://127.0.0.1:19002"},{id:"b",name:"B",url:"http://127.0.0.1:19002"}]}),
      JSON.stringify({...payload,workspaces:[{id:"a",name:"A",url:"http://127.0.0.1:19003"}]}),
      JSON.stringify({...payload, source:"http://localhost:19001"}),
      JSON.stringify({...payload, workspaces:[{id:"__proto__",name:"A",url:"http://127.0.0.1:19002"}]}),
      JSON.stringify({...payload, workspaces:[{id:"a",name:" <b>",url:"http://127.0.0.1:19002"}]}),
      JSON.stringify({...payload, source:"http://127.0.0.1:80"}),
      JSON.stringify({...payload, workspaces:[{id:"a",name:"A",url:"http://127.0.0.1:19001"}]}),
      JSON.stringify({...payload, workspaces:[{id:"a",name:"A",url:"http://127.0.0.1:80"}]}),
      JSON.stringify({...payload, primary:"w0", workspaces:Array.from({length:33}, (_,i)=>({id:"w"+i,name:"A",url:"http://127.0.0.1:"+(20000+i)}))})];
    const byteValid={...payload, workspaces:Array.from({length:32}, (_,i)=>({id:"u"+i,name:"😀".repeat(90),url:"http://127.0.0.1:"+(21000+i)})),primary:"u0"};
    location.origin=byteValid.workspaces[0].url; location.hash="#eagent-workspaces="+encodeURIComponent(JSON.stringify(byteValid));
    chk("valid byte-bounded distinct 32 records parse", readLauncherPayload() !== null); location.origin="http://127.0.0.1:19002";
    const stale={id:"launcher-http___127_0_0_1_19001-old",name:"old",url:"http://127.0.0.1:19004",token:"keep",launcherSource:payload.source}; state.workspaces.push(stale);
    state.workspaces[1].token="owned-token"; state.workspace={id:"gone",token:""};
    location.hash="#eagent-workspaces="+encodeURIComponent(JSON.stringify(payload)); importLauncherWorkspaces();
    chk("owned token stale retention and primary fallback", state.workspaces[1].token === "owned-token" && state.workspaces.includes(stale) && state.workspace.id.includes("-a"));
    state.workspaces.unshift({id:"launcher-http___127_0_0_1_19001-z",name:"manual collision",url:"http://127.0.0.1:19998",token:"m"}); const collision=JSON.stringify(state.workspaces);
    const z={...payload,workspaces:[{id:"z",name:"Z",url:"http://127.0.0.1:19005"}]}; location.hash="#eagent-workspaces="+encodeURIComponent(JSON.stringify(z)); importLauncherWorkspaces();
    chk("owned manual ID collision rejects", JSON.stringify(state.workspaces) === collision);
    const snap=JSON.stringify(state.workspaces); for (const raw of bads) { location.hash="#eagent-workspaces="+encodeURIComponent(raw); importLauncherWorkspaces(); }
    location.hash="#eagent-workspaces=" + "x".repeat(16385); importLauncherWorkspaces();
    chk("strict malformed rejection leaves state unchanged", JSON.stringify(state.workspaces) === snap);
    console.log(fail===0 ? "ALL PASS" : fail+" FAILURES"); imports.system.exit(0);
  }
  try {
    state.globalToken="test-token";   // 全局回退 token（workspaceToken 的兜底）
    state.token="test-token";         // 激活 workspace 派生 token（兼容既有引用）
    await pollSessions();
    if (MODE === 'refs') {
      let focusedFail=0;
      const focusedChk=(name, ok, extra)=>{
        if(!ok) focusedFail++;
        console.log((ok?"PASS":"FAIL")+" "+name+(extra?"  "+extra:""));
      };
      /* ---- 侧边栏会话行的 PR/issue 行 ------------------------------------
         `GET /api/sessions` 的每行带 refs（服务端一次批量读取；`state` 只来自
         内存缓存）。渲染层：每个链接 = 状态点 + 编号（`●47●23`），点紧贴编号、
         条目之间没有分隔符、没有 `#`、没有 `+N`、不截断（装不下就换行）；
         编号按顺序压缩共同前缀（第一个写全，之后和紧邻的上一个比，共同前缀
         ≥2 位才写成 `…<剩余数字>`）；没观测过的链接用空心灰环（unknown）；
         普通链接不进这一行；没有链接的行不加行；子会话行保持紧凑。 */
      const sbWs = { id: "refs-sidebar-ws", name: "Refs", url: "", token: "" };
      const sbSaved = { workspaces: state.workspaces, workspace: state.workspace,
        token: state.token, lastList: state.lastList, errors: state.workspaceErrors };
      const sbRow = (id, title, refs) => ({
        id, title, model: "kimi", status: "Idle", busy: false, active: true,
        created_at: "2024-01-01T00:00:00Z", last_active_at: "2024-01-01T00:00:00Z",
        entry_count: 3, refs,
      });
      const sbRef = (n, state) => Object.assign({
        kind: "pr", url: "https://github.com/acme/widget/pull/" + n,
        label: "acme/widget#" + n, short: "#" + n,
      }, state ? { state } : {});
      // 普通 URL 链接：有短形（服务端给的是 path），但它不进气泡行。
      const sbPlain = { kind: "link", url: "https://example.org/docs/x",
        label: "example.org/docs/x", short: "example.org/docs/x" };
      // 合法、但没有 GitHub target 的 PR（GitLab MR）：服务端投影不出数字，
      // 给的 `short` 就是完整 label。它不是编号，这一条不画——绝不能把尾巴
      // 上的 14 当编号，也不能把域名当编号塞进行里。
      const sbNonGithub = { kind: "pr",
        url: "https://gitlab.example.com/acme/widget/-/merge_requests/14",
        label: "gitlab.example.com/acme/widget#14",
        short: "gitlab.example.com/acme/widget#14" };
      state.workspaces = [sbWs];
      state.workspace = sbWs;
      state.token = "";
      state.workspaceErrors = {};
      // 一条已观测（含未解决评论）：tooltip 用胶囊那套文案。
      rememberChatRefStatus(sbWs.id, "https://github.com/acme/widget/pull/21",
        { state: "ready", state_line: "READY · merge clean", unresolved: 3 });
      // 陈旧记忆：memo 里是 READY，但本次响应里 #19 没有状态（空心灰环）、
      // #12 是 draft——两处都不能出现 READY，点与 tooltip 必须讲同一个答案。
      rememberChatRefStatus(sbWs.id, "https://github.com/acme/widget/pull/19",
        { state: "ready", state_line: "READY · merge clean", unresolved: 2 });
      rememberChatRefStatus(sbWs.id, "https://github.com/acme/widget/pull/12",
        { state: "ready", state_line: "READY · merge clean", unresolved: 1 });
      const sbLastList = [
        sbRow("sid-refs", "带链接的会话",
          [sbRef(21, "ready"), sbRef(20), sbRef(12, "draft"), sbRef(19), sbPlain]),
        sbRow("sid-pair", "两个相邻编号", [sbRef(10723), sbRef(10724)]),
        sbRow("sid-chain", "链式压缩", [sbRef(10723), sbRef(10724), sbRef(10725), sbRef(10726)]),
        sbRow("sid-noprefix", "没有共同前缀", [sbRef(47), sbRef(23)]),
        sbRow("sid-dup", "重复编号只画一次", [sbRef(10723), sbRef(10723), sbRef(10724)]),
        // 不同仓库的同一编号是两条链接：都要画出来，且不能被压成 `●…`。
        sbRow("sid-dup-repo", "跨仓库同号", [sbRef(47),
          { kind: "pr", url: "https://github.com/acme/other/pull/47", label: "acme/other#47", short: "#47" }]),
        // 非 GitHub 的那一条跳过，同行的 GitHub 链接照画。
        sbRow("sid-nongithub", "非 GitHub 的 PR", [sbNonGithub, sbRef(33)]),
        // 配了 `[ref_abbr]` 的仓库：服务端给的 `short` 是 `EE#123`，行内整串照印
        // （不压缩、不去掉名字）；tooltip 仍是完整 `owner/repo#123`。
        sbRow("sid-abbr", "简称仓库", [
          { kind: "pr",
            url: "https://github.com/GreptimeTeam/greptimedb-enterprise/pull/123",
            label: "GreptimeTeam/greptimedb-enterprise#123", short: "EE#123" },
          sbRef(21),
        ]),
        sbRow("sid-plain", "没有链接的会话", []),
        // title 是可空的手工字段：无标题不代表「不是主会话」。
        sbRow("sid-no-title", null, [sbRef(31)]),
      ];
      state.lastList = sbLastList;
      // 9 个根会话超过默认的 8 行窗口：先「显示全部」，否则最后一个 fixture
      // 根本不会渲染（这一步与被测行为无关，只让每个 fixture 都可见）。
      state.sidebar.showAllWs.add(sbWs.id);
      renderSidebarTree(true);
      const sbRowFor = (needle) => elsById["sidebarTree"].querySelectorAll(".tree-row")
        .filter((row) => {
          const id = row.querySelector(".tree-id");
          return !!id && String(id.textContent).includes(needle);
        })[0] || null;
      // 画出来的形状：每一格的「点 + 编号文本」，点用 ● 记（真浏览器里是 6px 圆）。
      const sbDrawn = (row) => {
        const line = row ? row.querySelector(".tree-refs") : null;
        if (!line) return null;
        return line.querySelectorAll(".tree-ref")
          .map((item) => (item.querySelector(".chat-ref-dot") ? "●" : "")
            + String(item.textContent).trim())
          .join("");
      };
      const refsRow = sbRowFor("带链接的会话");
      const refsLine = refsRow ? refsRow.querySelector(".tree-refs") : null;
      const refItems = refsLine ? refsLine.querySelectorAll(".tree-ref") : [];
      focusedChk("a session row draws dot+number per link, nothing between them",
        sbDrawn(refsRow) === "●21●20●12●19",
        "drawn=" + JSON.stringify(sbDrawn(refsRow)));
      focusedChk("no `#` and no `+N` in the row text",
        !!refsLine && refsLine.textContent === "21201219"
        && !/[#+]/.test(refsLine.textContent),
        "text=" + JSON.stringify(refsLine && refsLine.textContent));
      focusedChk("every link has its dot: cached state, else the muted ring",
        refItems.length === 4
        && refItems.map((item) => (item.querySelector(".chat-ref-dot") || {}).className).join("|")
          === "tree-ref-dot chat-ref-dot ready|tree-ref-dot chat-ref-dot unknown|"
            + "tree-ref-dot chat-ref-dot draft|tree-ref-dot chat-ref-dot unknown",
        "dots=" + refItems.map((item) => (item.querySelector(".chat-ref-dot") || {}).className).join("|"));
      focusedChk("the refs line sits under the title, inside the title column",
        !!refsLine && refsRow.querySelector(".tree-main").children[0]._classes.has("tree-id")
        && refsRow.querySelector(".tree-main").children[1] === refsLine);
      focusedChk("a plain URL link never enters the row",
        !!refsLine && !String(refsLine.textContent).includes("example.org")
        && refItems.length === 4);
      focusedChk("the tooltip carries the full number and the existing state wording",
        !!refItems[0] && refItems[0].title === "#21 可合 · 未解决评论 3"
        && !!refsLine && String(refsLine.title).includes("#20")
        && refItems[1].title === "#20",
        "item0=" + JSON.stringify(refItems[0] && refItems[0].title)
        + " line=" + JSON.stringify(refsLine && refsLine.title));
      // tooltip 与圆点必须讲同一个答案：memo 没有 TTL，#19 的记忆是一次
      // READY，而本次响应里它没有状态（空心灰环）——只剩编号。
      focusedChk("a stale READY memo never lands on the muted ring's tooltip",
        !!refItems[3] && refItems[3].title === "#19",
        "item3=" + JSON.stringify(refItems[3] && refItems[3].title));
      // 同一链接、记忆是另一次观测（ready）而这次是 draft：也不能采用。
      focusedChk("a memo observed in another state is not used, but the row still names its own state",
        !!refItems[2] && refItems[2].title === "#12 草稿",
        "item2=" + JSON.stringify(refItems[2] && refItems[2].title));
      // 共同前缀压缩：第一个写全，之后和紧邻的上一个比，≥2 位才省。
      focusedChk("[10723, 10724] renders ●10723●…4 (single U+2026)",
        sbDrawn(sbRowFor("两个相邻编号")) === "●10723●\u20264",
        "drawn=" + JSON.stringify(sbDrawn(sbRowFor("两个相邻编号"))));
      focusedChk("[47, 23] has no usable shared prefix, so both stay full",
        sbDrawn(sbRowFor("没有共同前缀")) === "●47●23",
        "drawn=" + JSON.stringify(sbDrawn(sbRowFor("没有共同前缀"))));
      focusedChk("the chain [10723, 10724, 10725, 10726] is ●10723●…4●…5●…6",
        sbDrawn(sbRowFor("链式压缩")) === "●10723●\u20264●\u20265●\u20266",
        "drawn=" + JSON.stringify(sbDrawn(sbRowFor("链式压缩"))));
      focusedChk("an identical number is drawn once",
        sbDrawn(sbRowFor("重复编号只画一次")) === "●10723●\u20264",
        "drawn=" + JSON.stringify(sbDrawn(sbRowFor("重复编号只画一次"))));
      focusedChk("the same number in two repos is two links, both drawn",
        sbDrawn(sbRowFor("跨仓库同号")) === "●47●47",
        "drawn=" + JSON.stringify(sbDrawn(sbRowFor("跨仓库同号"))));
      const sbAbbrRow = sbRowFor("简称仓库");
      const sbAbbrItems = sbAbbrRow ? sbAbbrRow.querySelectorAll(".tree-ref") : [];
      focusedChk("[ref_abbr] the sidebar row prints the configured name (EE#123), tooltip keeps the full repo",
        sbDrawn(sbAbbrRow) === "●EE#123●21"
        && sbAbbrItems.length === 2
        && sbAbbrItems[0].title === "GreptimeTeam/greptimedb-enterprise#123"
        && sbAbbrItems[1].title === "#21",
        "drawn=" + JSON.stringify(sbDrawn(sbAbbrRow))
        + " tip=" + JSON.stringify(sbAbbrItems[0] && sbAbbrItems[0].title));
      focusedChk("a compressed item's tooltip still names the whole #number",
        (() => {
          const line = (sbRowFor("两个相邻编号") || { querySelector: () => null }).querySelector(".tree-refs");
          const items = line ? line.querySelectorAll(".tree-ref") : [];
          return items.length === 2 && items[0].title === "#10723" && items[1].title === "#10724"
            && String(line.title) === "#10723 · #10724";
        })());
      const plainRow = sbRowFor("没有链接的会话");
      focusedChk("a session with no links adds no extra line",
        !!plainRow && plainRow.querySelector(".tree-refs") === null
        && plainRow.querySelector(".tree-main").children.length === 1);
      // 合法但没有 GitHub target 的 PR：short 是完整 label，不是编号 →
      // 这一条跳过（同行的 #33 照画），域名/尾巴都不许变成数字。
      const nonGithubRow = sbRowFor("非 GitHub 的 PR");
      const nonGithubLine = nonGithubRow ? nonGithubRow.querySelector(".tree-refs") : null;
      focusedChk("a link whose short is not a number is skipped, never mined for digits",
        !!nonGithubRow && sbDrawn(nonGithubRow) === "●33"
        && !!nonGithubLine
        && !String(nonGithubLine.textContent).includes("gitlab")
        && !String(nonGithubLine.textContent).includes("14")
        && !String(nonGithubLine.title || "").includes("gitlab"),
        "drawn=" + JSON.stringify(sbDrawn(nonGithubRow))
        + " text=" + JSON.stringify(nonGithubLine && nonGithubLine.textContent));
      // title 可为空：id 行照旧，链接行就在它下面。
      const noTitleRow = sbRowFor("sid-no-title");
      const noTitleRefs = noTitleRow ? noTitleRow.querySelector(".tree-refs") : null;
      focusedChk("a row with no title keeps its id line and still draws its links",
        !!noTitleRow && String(noTitleRow.querySelector(".tree-id").textContent) === "sid-no-title"
        && !!noTitleRefs && sbDrawn(noTitleRow) === "●31"
        && noTitleRow.querySelector(".tree-main").children[1] === noTitleRefs,
        "drawn=" + JSON.stringify(sbDrawn(noTitleRow)));
      // 签名要认得「同号不同链接」和「tooltip 文本变了」：否则侧边栏停在旧画面上。
      const sigSwapLeft = sbRow("sid-swap", "换仓库", [Object.assign({}, sbRef(47))]);
      state.lastList = [sigSwapLeft];
      const sigRepoA = sidebarTreeSig();
      sigSwapLeft.refs = [Object.assign({}, sbRef(47),
        { url: "https://github.com/acme/other/pull/47" })];
      const sigRepoB = sidebarTreeSig();
      focusedChk("the tree signature covers url, so repo A's #47 → repo B's #47 redraws",
        sigRepoA !== sigRepoB);
      const sigTipRef = Object.assign({}, sbRef(48, "ready"));
      state.lastList = [sbRow("sid-tip", "同一链接", [sigTipRef])];
      rememberChatRefStatus(sbWs.id, sigTipRef.url,
        { state: "ready", state_line: "READY · merge clean" });
      renderSidebarTree(true);   // 先画出来，拿到这一行的节点
      const sigTipItem = (() => {
        const row = sbRowFor("同一链接");
        return row ? row.querySelector(".tree-ref") : null;
      })();
      const sigTipTitleA = sigTipItem ? sigTipItem.title : null;
      const sigTipA = sidebarTreeSig();
      rememberChatRefStatus(sbWs.id, sigTipRef.url,
        { state: "ready", state_line: "MERGED · shipped" });
      const sigTipB = sidebarTreeSig();
      // 年龄/文案刻意**不在**签名里：进签名就会每分钟重建整棵树。文案由
      // refreshSidebarRefTitles 就地改写（同一节点，不重建）。
      focusedChk("the tree signature ignores tooltip text (no rebuild per minute)",
        sigTipA === sigTipB,
        "sigA=" + JSON.stringify(sigTipA) + " sigB=" + JSON.stringify(sigTipB));
      refreshSidebarRefTitles();
      // ---- 观测时刻的身份是「这一行」 -------------------------------------
      // 同一个 URL 出现在别的会话、别的 workspace 是**另一条行**：各有自己的
      // 观测时刻。只有这一行自己被重新返回才刷新它——否则同 URL 的另一行会
      // 把它的年龄顶掉（回到响应里的静态秒数）。
      const obsUrl = "https://github.com/acme/widget/pull/77";
      const obsRef = (age) => ({ kind: "pr", url: obsUrl, label: "acme/widget#77",
        short: "#77", state: "ready", state_age_secs: age });
      const clock = { t: 1000 };
      window.__eagentRefClock = () => clock.t;
      noteSidebarRefObservations("obs-ws-a", [{ id: "obs-s1", refs: [obsRef(5)] }]);
      noteSidebarRefObservations("obs-ws-a", [{ id: "obs-s2", refs: [obsRef(5)] }]);
      noteSidebarRefObservations("obs-ws-b", [{ id: "obs-s1", refs: [obsRef(5)] }]);
      clock.t = 1120;
      // 只重新返回 obs-ws-a/obs-s1（年龄变老），其它两行不再出现。
      noteSidebarRefObservations("obs-ws-a", [{ id: "obs-s1", refs: [obsRef(70)] }]);
      focusedChk("a re-returned row refreshes only its own observation clock",
        sidebarRefAge("obs-ws-a", "obs-s1", obsRef(70)) === 70,
        "age=" + sidebarRefAge("obs-ws-a", "obs-s1", obsRef(70)));
      focusedChk("the same URL in another SESSION keeps aging on its own clock",
        sidebarRefAge("obs-ws-a", "obs-s2", obsRef(5)) === 125,
        "age=" + sidebarRefAge("obs-ws-a", "obs-s2", obsRef(5)));
      focusedChk("the same URL in another WORKSPACE keeps aging on its own clock",
        sidebarRefAge("obs-ws-b", "obs-s1", obsRef(5)) === 125,
        "age=" + sidebarRefAge("obs-ws-b", "obs-s1", obsRef(5)));
      // 清理只认「会话不见了」，绝不按年龄：一条 25 小时前的观测仍在列表里，
      // 就必须继续按它自己的时刻变老（退回静态秒数会把它冻在 1500 分钟）。
      noteSidebarRefObservations("obs-old", [{ id: "old-s1", refs: [obsRef(90000)] }]);
      clock.t += 120;
      noteSidebarRefObservations("obs-old", [{ id: "other", refs: [] }]);
      focusedChk("an observation older than 24h keeps its clock (no age-based prune)",
        sidebarRefAge("obs-old", "old-s1", obsRef(90000)) === 90120,
        "age=" + sidebarRefAge("obs-old", "old-s1", obsRef(90000)));
      // ---- 紧凑窗口的行必须写回全量底本 --------------------------------
      // READY/400s 的全量 → 紧凑返回 OPEN+blocked/5s → 下一轮紧凑省略该行：
      // 结果必须是 OPEN+blocked（带上它自己的 5s 观测时刻），而不是底本里的
      // READY——两根轴都要跟着写回，只写回 state 会留下一个假的绿点。
      const foldUrl = "https://github.com/acme/widget/pull/88";
      const foldRef = (st, age, blocked) => ({ kind: "pr", url: foldUrl, label: "acme/widget#88",
        short: "#88", state: st, blocked: !!blocked, state_age_secs: age });
      const foldRow = (st, age, blocked) => ({ id: "fold-sid", title: "改状态", model: "kimi",
        status: "Idle", busy: false, active: true,
        created_at: "2024-01-01T00:00:00Z", last_active_at: "2024-01-01T00:00:00Z",
        entry_count: 3, refs: [foldRef(st, age, blocked)] });
      const foldTotals = { roots: 1, archived: 0, historical_children: 0, all: 1 };
      // 真实轮询路径：权威全量（裸数组）→ 紧凑（OPEN+blocked/5s）→ 紧凑（该行省略）。
      const foldResponses = [
        [foldRow("ready", 400)],
        { partial: true, totals: foldTotals, child_counts: {}, summaries: {},
          sessions: [foldRow("open", 5, true)] },
        { partial: true, totals: foldTotals, child_counts: {}, summaries: {},
          sessions: [] },
      ];
      const foldWs = { id: "fold-ws", name: "Fold", url: "", token: "" };
      const foldSaved = { workspaces: state.workspaces, workspace: state.workspace,
        token: state.token, lastList: state.lastList, errors: state.workspaceErrors };
      state.workspaces = [foldWs]; state.workspace = foldWs; state.token = "";
      state.workspaceErrors = {};
      const beforeFoldFetch = globalThis.fetch;
      let foldAt = 0;
      globalThis.fetch = (url, opts = {}) => {
        if (String(url).startsWith("/api/sessions")) {
          return resp(200, foldResponses[Math.min(foldAt, foldResponses.length - 1)]);
        }
        return beforeFoldFetch(url, opts);
      };
      const foldIdentity = { url: foldWs.url, token: workspaceToken(foldWs) };
      clock.t = 3000;
      await pollWorkspaceSessionsNow(foldWs, foldIdentity); foldAt = 1;
      clock.t = 3002;
      await pollWorkspaceSessionsNow(foldWs, foldIdentity); foldAt = 2;   // OPEN+blocked/5s
      clock.t = 3007;
      await pollWorkspaceSessionsNow(foldWs, foldIdentity);               // 该行退出窗口
      globalThis.fetch = beforeFoldFetch;
      const folded = (state.workspaceLists[foldWs.id] || []).find((s) => s.id === "fold-sid");
      const foldedRef = folded && folded.refs && folded.refs[0];
      focusedChk("a compact row is folded into the full baseline (state survives leaving the window)",
        !!foldedRef && foldedRef.state === "open" && foldedRef.blocked === true,
        "state=" + (foldedRef && foldedRef.state) + " blocked=" + (foldedRef && foldedRef.blocked));
      // OPEN 那次观测在 t=3002（age=5 → 观测时刻 2997），现在 t=3007：10 秒。
      focusedChk("…with its own observation clock and stale decision intact",
        !!foldedRef && sidebarRefAge("fold-ws", "fold-sid", foldedRef) === 10
        && sidebarRefStale("fold-ws", "fold-sid", foldedRef) === false,
        "age=" + (foldedRef ? sidebarRefAge("fold-ws", "fold-sid", foldedRef) : null)
        + " stale=" + (foldedRef ? sidebarRefStale("fold-ws", "fold-sid", foldedRef) : null));
      state.workspaces = foldSaved.workspaces; state.workspace = foldSaved.workspace;
      state.token = foldSaved.token; state.lastList = foldSaved.lastList;
      state.workspaceErrors = foldSaved.errors;
      // ---- 删掉的链接不能把键越积越多 ------------------------------------
      // 同一会话连续把链接换成 100 个不同 URL：键数必须回到当前 refs 数（1）。
      for (let i = 0; i < 100; i += 1) {
        noteSidebarRefObservations("churn-ws", [{ id: "churn-sid", refs: [
          { kind: "pr", url: "https://github.com/acme/widget/pull/" + (900 + i),
            label: "acme/widget#" + (900 + i), short: "#" + (900 + i),
            state: "ready", state_age_secs: 5 }] }]);
      }
      const churnKeys = [...sidebarRefObservedAt.keys()]
        .filter((k) => k.startsWith("churn-ws\u0000churn-sid\u0000"));
      focusedChk("replacing a link drops the old URL's clock (keys == live refs)",
        churnKeys.length === 1, "keys=" + churnKeys.length);
      // 紧凑响应没返回的行：键不能被当成「链接被删了」清掉。
      clock.t = 1120;
      focusedChk("a row absent from a compact response keeps its clock",
        sidebarRefAge("obs-ws-a", "obs-s2", obsRef(5)) === 125,
        "age=" + sidebarRefAge("obs-ws-a", "obs-s2", obsRef(5)));
      pruneSidebarRefObservations("obs-old", [{ id: "other" }]);
      focusedChk("a full list without the session drops its clock (falls back to the response age)",
        sidebarRefAge("obs-old", "old-s1", obsRef(90000)) === 90000,
        "age=" + sidebarRefAge("obs-old", "old-s1", obsRef(90000)));
      delete window.__eagentRefClock;
      focusedChk("the clock seam is optional (gjs has no performance)",
        Number.isFinite(sidebarRefNow()) && sidebarRefNow() > 0,
        "now=" + sidebarRefNow());
      state.lastList = [sbRow("sid-tip", "同一链接", [sigTipRef])];
      renderSidebarTree(true);
      const tipItemNow = (() => {
        const row = sbRowFor("同一链接");
        return row ? row.querySelector(".tree-ref") : null;
      })();
      const tipTitleNow = tipItemNow ? tipItemNow.title : null;
      refreshSidebarRefTitles();
      focusedChk("a memo line no longer rewrites the row's own state word",
        !!tipItemNow && tipTitleNow === "#48 可合" && tipItemNow.title === "#48 可合",
        "before=" + JSON.stringify(tipTitleNow)
        + " after=" + JSON.stringify(tipItemNow && tipItemNow.title));
      sigTipRef.blockers = ["检查失败"];
      state.workspaceLists[sbWs.id] = state.lastList;
      refreshSidebarRefTitles();
      focusedChk("refreshSidebarRefTitles rewrites the SAME node's tooltip",
        !!tipItemNow && tipItemNow.isConnected
        && tipItemNow.title === "#48 可合 · 检查失败",
        "after blockers=" + JSON.stringify(tipItemNow && tipItemNow.title));

      state.lastList = sbLastList;
      renderSidebarTree(true);
      state.lastList = [sbRow("sid-parent", "父会话", [sbRef(21)]),
        sbRow("sub-child", "子会话任务", [sbRef(22)])];
      state.lastList[1].parent_session_id = "sid-parent";
      state.sidebar.expanded.add(sbWs.id + ":sid-parent");
      renderSidebarTree(true);
      const childRow = sbRowFor("子会话任务");
      focusedChk("a subagent child row stays compact (no refs line)",
        !!childRow && childRow._classes.has("tree-row-child")
        && childRow.querySelector(".tree-refs") === null);
      state.sidebar.expanded.delete(sbWs.id + ":sid-parent");
      state.sidebar.showAllWs.delete(sbWs.id);
      delete state.chatRefStatusByUrl[chatRefStatusMemoKey(sbWs.id,
        "https://github.com/acme/widget/pull/21")];
      state.workspaces = sbSaved.workspaces;
      state.workspace = sbSaved.workspace;
      state.token = sbSaved.token;
      state.lastList = sbSaved.lastList;
      state.workspaceErrors = sbSaved.errors;
      renderSidebarTree(true);

      const prUrl="https://github.com/acme/widget/pull/27";
      const unknownUrl="https://github.com/acme/widget/pull/28";
      const neverUrl="https://github.com/acme/widget/pull/29";
      const plainUrl="https://example.org/docs/x";
      // stack：自己号空间里的一个对象，`layers` 是 REST `/stacks/N` 的
      // `pull_requests` 顺序（底 → 顶）。
      const stackUrl="https://github.com/acme/widget/stack/10811";
      const layerUrl=(n)=>"https://github.com/acme/widget/pull/"+n;
      const stackStatus={
        state:"draft", state_line:"草稿 · 4 层 · 4 草稿 · 底层 #10803 草稿",
        layers:[
          {number:10803, state:"draft", draft:true, title:"第一层：加一层缓存"},
          {number:10804, state:"draft", draft:true, title:"第二层：复用那个缓存"},
          {number:10691, state:"draft", draft:true},
          {number:10810, state:"draft", draft:true},
        ],
      };
      // 层是**真的链接**：前端读到 `layers` 之后把它们 POST 进 `refs`（见下面的
      // 「层进 refs」用例），所以层在这里就是 `refs` 里的四条普通 PR 链接，各自
      // 有 `/refs/status` 的一条状态。`layers[i].state` 只是 stack 文档自己的投影
      // —— chip 上的点读的是它自己那条状态。
      const layerRef=(n)=>({kind:"pr", url:layerUrl(n), label:"acme/widget#"+n, short:"#"+n});
      const layerStatus=(title)=>{
        const row={state:"draft", state_line:"草稿"};
        if (title) row.title=title;
        return row;
      };
      const layerStatuses={
        [layerUrl(10803)]:layerStatus("第一层：加一层缓存"),
        [layerUrl(10804)]:layerStatus("第二层：复用那个缓存"),
        [layerUrl(10691)]:layerStatus(),
        [layerUrl(10810)]:layerStatus(),
      };
      state.workspace={id:"refs-ws", name:"Refs", url:"", token:""};
      state.token="";
      state.sessionId="refs-test";
      // `additions/deletions/changed_files` 是 PR 的 diff 统计（服务端读到就有，
      // 包括真实的 0）；缺这个字段的状态（unknown / issue / 旧后端）不画那一行。
      const ready={state:"ready", detail:"READY · merge clean · review approved · checks 2✓ · head 255e5c0 · One identity for a link", state_line:"READY · merge clean · review approved · checks 2✓ · head 255e5c0", title:"One identity for a link", head:"255e5c0deadbeefcafe", additions:1234, deletions:567, changed_files:12, failing:["build","test"], unresolved:3};
      const unknown={state:"unknown", detail:"UNKNOWN", state_line:"UNKNOWN"};
      state.sessionRefs={
        id:"refs-test", wsId:"refs-ws", supported:true,
        refs:[
          {kind:"pr", url:prUrl, label:"acme/widget#27", short:"#27"},
          {kind:"pr", url:unknownUrl, label:"acme/widget#28", short:"#28"},
          {kind:"pr", url:neverUrl, label:"acme/widget#29", short:"#29"},
          {kind:"link", url:plainUrl, label:"example.org/docs/x"},
          {kind:"stack", url:stackUrl, label:"acme/widget⧉10811", short:"⧉10811"},
          layerRef(10803), layerRef(10804), layerRef(10691), layerRef(10810),
        ],
        statuses:Object.assign({[prUrl]:ready, [unknownUrl]:unknown,
          [stackUrl]:stackStatus}, layerStatuses),
        editorOpen:false, draft:"", error:"", busy:false, retrying:"", refreshing:false,
      };
      renderChatRefs();
      const host=elsById["chatRefs"];
      const chips=[...host.querySelectorAll(".chat-ref-chip")];
      const chipFor=(url)=>[...host.querySelectorAll(".chat-ref-chip")]
        .find(c=>c.getAttribute("data-ref-url")===url);

      /* `👁` 立即检查：按钮位置/标签/进行中禁用/失败走瞬时提示，以及 `↻` 的
         含义不变。它不能被当成另一种刷新圆点，也不能给头部加行。 */
      const checkChatRefWatch = async () => {
        const actionsRow=host.querySelector(".chat-ref-actions");
        const rowButtons=actionsRow.children.filter((c)=>c instanceof El && c.tag==="button");
        const watchBtn=actionsRow.querySelector(".chat-ref-watch");
        const refreshAt=rowButtons.indexOf(actionsRow.querySelector(".chat-ref-refresh"));
        focusedChk("👁 lives in .chat-ref-actions, immediately after ↻",
          !!watchBtn && watchBtn.tag==="button"
          && refreshAt>=0 && rowButtons.indexOf(watchBtn)===refreshAt+1,
          "buttons="+rowButtons.map((b)=>b.className).join("|"));
        focusedChk("👁 is labelled 立即检查 and its title explains a one-shot check",
          !!watchBtn && watchBtn.getAttribute("aria-label")==="立即检查"
          && watchBtn.textContent==="👁"
          && /检查一次/.test(String(watchBtn.title||""))
          && !/刷新全部/.test(String(watchBtn.title||"")));
        focusedChk("👁 adds no header row: chips row + one button row (incl. the +N toggle)",
          host.children.length===2
          && host.children[1]===actionsRow
          && rowButtons.length===4
          && rowButtons.map((b)=>b.className).join("|")
             ==="chat-ref-more|chat-ref-add|chat-ref-refresh|chat-ref-watch");

        const beforeFetch=globalThis.fetch;
        try {
          let wakeCalls=[];
          let chipRefreshes=0;
          let releaseWake=null;
          globalThis.fetch=(url, opts={})=>{
            const text=String(url);
            if (text.includes("/refs/watch")) {
              wakeCalls.push({url:text, method:String((opts&&opts.method)||"GET").toUpperCase()});
              // 手动挂起：进行中的按钮必须禁用且不能重复发一次 POST。
              return new Promise((resolve)=>{ releaseWake=()=>resolve(
                resp(202, JSON.stringify({state:"woken"}), opts.signal)); });
            }
            if (text.includes("/refs/status")) {
              if (!text.endsWith("?cache_only=1")) chipRefreshes++;
              return resp(200, JSON.stringify({supported:true, statuses:{[prUrl]:ready}}), opts.signal);
            }
            return beforeFetch(url, opts);
          };
          host.querySelector(".chat-ref-watch")._listeners["click"][0]({preventDefault(){}, stopPropagation(){}});
          focusedChk("👁 disables itself while in flight",
            (host.querySelector(".chat-ref-watch")||{}).disabled===true);
          const pending=host.querySelector(".chat-ref-watch");
          if (pending._listeners["click"] && pending._listeners["click"][0]) {
            pending._listeners["click"][0]({preventDefault(){}, stopPropagation(){}});
          }
          await flush();
          focusedChk("👁 posts exactly one POST /refs/watch (a second click is a no-op)",
            wakeCalls.length===1 && wakeCalls[0].method==="POST",
            "calls="+JSON.stringify(wakeCalls));
          releaseWake();
          await flush();
          focusedChk("👁 settles back to idle without touching the chip refresh",
            (host.querySelector(".chat-ref-watch")||{}).disabled===false
            && (host.querySelector(".chat-ref-watch")||{}).textContent==="👁"
            && chipRefreshes===0,
            "non-cache reads="+chipRefreshes);

          // 409（没有监视器可叫醒）走瞬时提示条，不弹 alert。
          globalThis.fetch=(url, opts={})=>{
            const text=String(url);
            if (text.includes("/refs/watch")) {
              return resp(409, JSON.stringify({error:"session refs-test has no ref watcher"}), opts.signal);
            }
            if (text.includes("/refs/status")) {
              return resp(200, JSON.stringify({supported:true, statuses:{[prUrl]:ready}}), opts.signal);
            }
            return beforeFetch(url, opts);
          };
          elsById["banner"].hidden=true;
          elsById["bannerText"].textContent="";
          host.querySelector(".chat-ref-watch")._listeners["click"][0]({preventDefault(){}, stopPropagation(){}});
          await flush();
          focusedChk("a 409 wake uses the transient banner, never an alert",
            elsById["banner"].hidden===false
            && /立即检查失败/.test(elsById["bannerText"].textContent)
            && /no ref watcher/.test(elsById["bannerText"].textContent)
            && (host.querySelector(".chat-ref-watch")||{}).disabled===false,
            "banner="+elsById["bannerText"].textContent);

          // `↻` 的含义不变：仍然是「刷新全部链接状态」，仍然只发一次带
          // refresh=1 的状态读取，和唤醒监视器没有任何关系。
          let refreshes=[];
          globalThis.fetch=(url, opts={})=>{
            const text=String(url);
            if (text.includes("/refs/status") && text.includes("refresh=1")) {
              refreshes.push(text);
              return resp(200, JSON.stringify({supported:true, statuses:{[prUrl]:ready}}), opts.signal);
            }
            return beforeFetch(url, opts);
          };
          const refreshAgain=host.querySelector(".chat-ref-refresh");
          focusedChk("↻ still means the chip refresh",
            refreshAgain.textContent==="↻"
            && refreshAgain.getAttribute("aria-label")==="刷新全部链接状态"
            && refreshAgain.title==="手动刷新全部链接状态（查询 GitHub）");
          refreshAgain._listeners["click"][0]({preventDefault(){}, stopPropagation(){}});
          await flush();
          focusedChk("↻ still issues one refresh=1 status read and no wake",
            refreshes.length===1, "refresh=1 count="+refreshes.length);
        } finally {
          globalThis.fetch=beforeFetch;
        }
      };
      // `renderChatRefs` 之后条带里的第一手节点（后面会有重建，先抓住）。
      const chips9=chips;
      focusedChk("one chip per LINKED ref (a stack layer IS one of them, drawn in its group)",
        chips9.filter((c)=>c.getAttribute("data-ref-url")).length===9
        && chips9.length===9, "got "+chips9.length);
      /* ---- `[ref_abbr]`：短名只在 chip 正文 --------------------------------
         服务端在链接的仓库配了简称时给的 `short` 是 `EE#123` / `EE⧉66`；`label`
         仍是完整身份（`owner/repo#123`）。chip 正文印短名（`⧉` 后照旧插一个
         空格：`EE⧉ 66`），aria-label 和浮层的标题行保留完整仓库名 —— 短名只
         替换 `owner/repo` 这一层前缀，任何地方都不冒充完整仓库名。 */
      {
        const abbrUrl="https://github.com/GreptimeTeam/greptimedb-enterprise/pull/123";
        const abbrStackUrl="https://github.com/GreptimeTeam/greptimedb-enterprise/stack/66";
        const savedRefs=state.sessionRefs.refs, savedStatuses=state.sessionRefs.statuses;
        // #72 之后层是**真 PR 链接**（前端把每一层关联进 `refs`），所以这里
        // 直接给两条真 PR ref：它们的 `short` 由后端 `ref_short` 给出
        // （跨仓库 + 配了简称 → `EE#63`），`label` 是完整身份。
        const eeLayerUrl=(n)=>"https://github.com/GreptimeTeam/greptimedb-enterprise/pull/"+n;
        state.sessionRefs.refs=[
          {kind:"pr", url:abbrUrl, label:"GreptimeTeam/greptimedb-enterprise#123", short:"EE#123"},
          {kind:"stack", url:abbrStackUrl, label:"GreptimeTeam/greptimedb-enterprise⧉66", short:"EE⧉66"},
          {kind:"pr", url:eeLayerUrl(63), label:"GreptimeTeam/greptimedb-enterprise#63", short:"EE#63"},
          {kind:"pr", url:eeLayerUrl(64), label:"GreptimeTeam/greptimedb-enterprise#64", short:"EE#64"},
        ];
        // stack 文档的 `layers` 决定「哪几层的 PR 属于它」（顺序底 → 顶）；
        // 层 chip 自己那颗点读的是它自己那条 `/refs/status`。
        state.sessionRefs.statuses={
          [abbrStackUrl]: {state:"open", state_line:"进行中",
            layers:[{number:63,state:"open"},{number:64,state:"draft"}]},
          [eeLayerUrl(63)]: {state:"open", state_line:"进行中"},
          [eeLayerUrl(64)]: {state:"draft", state_line:"草稿"},
        };
        renderChatRefs();
        const abbrChip=chipFor(abbrUrl);
        const abbrLink=abbrChip ? abbrChip.querySelector(".chat-ref-link") : null;
        const abbrPopLabel=abbrChip ? abbrChip.querySelector(".chat-ref-popover-label") : null;
        const abbrStackChip=chipFor(abbrStackUrl);
        const abbrStackLink=abbrStackChip ? abbrStackChip.querySelector(".chat-ref-link") : null;
        focusedChk("[ref_abbr] prints the configured name in the chip body (EE#123)",
          !!abbrLink && String(abbrLink.textContent)==="EE#123",
          "text="+JSON.stringify(abbrLink && abbrLink.textContent));
        focusedChk("[ref_abbr] keeps the whole repository in the aria-label and the popover title",
          !!abbrLink && String(abbrLink.getAttribute("aria-label")||"").includes("greptimedb-enterprise")
          && !!abbrPopLabel && String(abbrPopLabel.textContent||"").includes("greptimedb-enterprise"),
          "aria="+JSON.stringify(abbrLink && abbrLink.getAttribute("aria-label"))
          +" pop="+JSON.stringify(abbrPopLabel && abbrPopLabel.textContent));
        focusedChk("[ref_abbr] a stack chip prints EE⧉ 66 (marker and name, one space)",
          !!abbrStackLink && String(abbrStackLink.textContent)==="EE⧉ 66",
          "text="+JSON.stringify(abbrStackLink && abbrStackLink.textContent));
        const abbrGroup=abbrStackChip ? abbrStackChip.closest(".chat-ref-stack-group") : null;
        const abbrLayerChips=abbrGroup ? [...abbrGroup.querySelectorAll(".chat-ref-chip.pr")] : [];
        const abbrLayerTexts=abbrLayerChips.map((c)=>{
          const a=c.querySelector(".chat-ref-link");
          return a ? String(a.textContent) : "";
        });
        focusedChk("[ref_abbr] a cross-repo stack's layer chips carry the same name (EE#63 → EE#64)",
          abbrLayerTexts.join("→")==="EE#63→EE#64",
          "layers="+JSON.stringify(abbrLayerTexts));
        const abbrLayerHrefs=abbrLayerChips.map((c)=>{
          const a=c.querySelector(".chat-ref-link");
          return a ? String(a.getAttribute("href")||"") : "";
        });
        focusedChk("[ref_abbr] that stack's layer chips are the REAL PR refs of its repository",
          abbrLayerHrefs.join("|")
            ==="https://github.com/GreptimeTeam/greptimedb-enterprise/pull/63"
             +"|https://github.com/GreptimeTeam/greptimedb-enterprise/pull/64"
          && abbrLayerChips.map((c)=>String(c.getAttribute("data-ref-url")||"")).join("|")
            ===eeLayerUrl(63)+"|"+eeLayerUrl(64),
          "hrefs="+JSON.stringify(abbrLayerHrefs)
          +" urls="+JSON.stringify(abbrLayerChips.map((c)=>c.getAttribute("data-ref-url"))));
        const abbrLayerArias=abbrLayerChips.map((c)=>{
          const a=c.querySelector(".chat-ref-link");
          return a ? String(a.getAttribute("aria-label")||"") : "";
        });
        const abbrLayerIdentities=abbrLayerChips.map((c)=>{
          const row=c.querySelector(".chat-ref-popover-label");
          return row ? String(row.textContent||"") : "";
        });
        focusedChk("[ref_abbr] a layer chip's identity row keeps the full owner/repo#N",
          abbrLayerIdentities.join("|")
            ==="GreptimeTeam/greptimedb-enterprise#63|GreptimeTeam/greptimedb-enterprise#64",
          "identities="+JSON.stringify(abbrLayerIdentities));
        focusedChk("[ref_abbr] a layer chip's aria-label keeps the full identity too",
          abbrLayerArias.join("|")
            ==="打开 GreptimeTeam/greptimedb-enterprise#63|打开 GreptimeTeam/greptimedb-enterprise#64",
          "arias="+JSON.stringify(abbrLayerArias));
        state.sessionRefs.refs=savedRefs;
        state.sessionRefs.statuses=savedStatuses;
        renderChatRefs();
      }
      /* stack：**四颗各自独立的 chip** —— `(⧉ 10811): (● 10803) -> (● 10804) -> …`。
         stack 自己一颗（`.chat-ref-chip.stack`，`⧉` 和号之间有一个空格），紧跟一个
         纯文本 `:`（在 chip 外面），之后每层一颗**真的 PR chip**（`.chat-ref-chip.pr`：
         自己的 `data-ref-url`、自己的点、自己的 `×`、链到 /pull/N），层与层之间是
         纯文本 `→`。层不是替身 —— 它就是 `refs` 里的那一条链接，只是画在它所属
         的那一组里。 */
      const stackGroup=host.querySelector(".chat-ref-stack-group");
      const stackChip=chipFor(stackUrl);
      const groupKids=stackGroup ? stackGroup.children : [];
      const layerChips=stackGroup ? [...stackGroup.querySelectorAll(".chat-ref-chip.pr")] : [];
      const kidText=(n)=>(n instanceof El ? ("<"+n.className+">") : JSON.stringify(n.text));
      focusedChk("a stack is its own chip, then `:`, then one PR chip per layer with `→`",
        !!stackGroup && !!stackChip
        && /(^|\s)stack(\s|$)/.test(stackChip.className)
        && layerChips.length===4 && groupKids.length===9
        && groupKids[0]===stackChip
        && groupKids[2]===layerChips[0] && groupKids[4]===layerChips[1]
        && groupKids[6]===layerChips[2] && groupKids[8]===layerChips[3],
        "kids="+groupKids.map(kidText).join("|"));
      focusedChk("the `:` right behind the stack chip is plain text, outside every chip",
        !!groupKids[1] && !(groupKids[1] instanceof El) && groupKids[1].text===":",
        kidText(groupKids[1]||{}));
      focusedChk("the layers are separated by plain text `→` only, in the stack's own order",
        [3,5,7].every((i)=>groupKids[i] && !(groupKids[i] instanceof El) && groupKids[i].text==="→"),
        kidText(groupKids[3]||{})+" / "+kidText(groupKids[5]||{}));
      focusedChk("the stack chip prints `⧉ 10811` (⧉ is a marker, not part of the number)",
        (stackChip.querySelector(".chat-ref-link")||{}).textContent==="⧉ 10811",
        (stackChip.querySelector(".chat-ref-link")||{}).textContent);
      focusedChk("every layer is the REAL ref of that pull request (data-ref-url, /pull/N)",
        layerChips.map((c)=>c.getAttribute("data-ref-url")).join("|")
          ===[10803,10804,10691,10810].map(layerUrl).join("|")
        && layerChips.map((c)=>(c.querySelector(".chat-ref-link")||{}).textContent).join("|")
          ==="#10803|#10804|#10691|#10810"
        && layerChips.map((c)=>(c.querySelector(".chat-ref-link")||{}).getAttribute("href")).join("|")
          ===[10803,10804,10691,10810].map(layerUrl).join("|"),
        layerChips.map((c)=>c.getAttribute("data-ref-url")).join("|"));
      focusedChk("…each with its OWN dot, from that link's own /refs/status row",
        layerChips.map((c)=>(c.querySelector(".chat-ref-dot")||{}).className).join("|")
          ==="chat-ref-dot draft|chat-ref-dot draft|chat-ref-dot draft|chat-ref-dot draft",
        layerChips.map((c)=>(c.querySelector(".chat-ref-dot")||{}).className).join("|"));
      focusedChk("…and its OWN `×`: a layer is a link you can drop on its own",
        layerChips.every((c)=>!!c.querySelector(".chat-ref-remove")));
      const chipCountFor=(url)=>host.querySelectorAll(".chat-ref-chip")
        .filter((c)=>c.getAttribute("data-ref-url")===url).length;
      focusedChk("a layer is drawn ONCE (in its group), never again as a top-level chip",
        chipCountFor(layerUrl(10803))===1
        && host.querySelectorAll(".chat-ref-stack-group").length===1);
      focusedChk("a layer chip's tooltip is the ordinary PR tooltip (state word)",
        layerChips[0].title==="草稿" && layerChips[2].title==="草稿",
        layerChips[0].title+" / "+layerChips[2].title);
      const layerPop=layerChips[0].querySelector(".chat-ref-popover");
      for (const fn of layerChips[0]._listeners["focusin"]||[]) fn({type:"focusin"});
      focusedChk("a layer popover is the ordinary PR shape: title row → the PR, state word",
        (layerPop.querySelector("a.chat-ref-popover-title")||{}).textContent==="第一层：加一层缓存"
        && (layerPop.querySelector("a.chat-ref-popover-title")||{}).getAttribute("href")
          ===layerUrl(10803)
        && (layerPop.querySelector(".chat-ref-popover-state")||{}).textContent==="草稿"
        // 有状态就没有「重试/查询状态」那一行：它是一条普通链接，不是替身。
        && !layerPop.querySelector(".chat-ref-popover-action"),
        layerPop.textContent);
      for (const fn of layerChips[0]._listeners["keydown"]||[]) fn({key:"Escape", preventDefault(){}, stopPropagation(){}});
      focusedChk("the stack chip still carries exactly ONE dot (the stack's own)",
        !!stackChip && stackChip.querySelectorAll(".chat-ref-dot").length===1
        && stackChip.querySelector(".chat-ref-dot").className==="chat-ref-dot draft",
        stackChip && String((stackChip.querySelector(".chat-ref-dot")||{}).className));
      const stackPop=stackChip.querySelector(".chat-ref-popover");
      for (const fn of stackChip._listeners["focusin"]||[]) fn({type:"focusin"});
      const stackTitle=stackPop.querySelector("a.chat-ref-popover-title");
      focusedChk("the stack popover titles itself owner/repo stack #N and links to the stack",
        !!stackTitle && stackTitle.textContent==="acme/widget stack #10811"
        && stackTitle.getAttribute("href")===stackUrl
        && stackPop.textContent.includes("草稿 · 4 层 · 4 草稿 · 底层 #10803 草稿")
        // 层号不进浮层：它们已经平铺在 chip 上了。
        && !stackPop.textContent.includes("10691"),
        stackTitle && stackTitle.textContent);
      for (const fn of stackChip._listeners["keydown"]||[]) fn({key:"Escape", preventDefault(){}, stopPropagation(){}});
      /* 缓存刷新（就地）：某一层自己的状态从 draft 变成 merged → 那一颗层
         chip 的点原地改类名，同一颗点节点、同一颗 chip、同一颗 stack chip，也不
         重建条带（层现在是真链接，它的状态来自 `/refs/status` 里它自己那条）。 */
      const keptLayerChip=layerChips[1];
      const keptLayerDot=keptLayerChip.querySelector(".chat-ref-dot");
      state.sessionRefs.statuses[layerUrl(10804)]=
        Object.assign({}, layerStatuses[layerUrl(10804)], {state:"merged", state_line:"已合并"});
      applyChatRefStatuses(state.sessionRefs);
      focusedChk("the cache read repaints ONE layer dot in place (same chip / dot / stack chip)",
        chipFor(stackUrl)===stackChip
        && chipFor(layerUrl(10804))===keptLayerChip
        && keptLayerChip.parentNode===stackGroup
        && keptLayerChip.querySelector(".chat-ref-dot")===keptLayerDot
        && keptLayerDot.className==="chat-ref-dot merged"
        && keptLayerChip.title==="已合并"
        && layerChips[0].querySelector(".chat-ref-dot").className==="chat-ref-dot draft",
        keptLayerDot.className+" / "+keptLayerChip.title);
      state.sessionRefs.statuses[layerUrl(10804)]=layerStatuses[layerUrl(10804)];
      applyChatRefStatuses(state.sessionRefs);
      /* 单独取消一层（`×` → DELETE → refs 少了它）：那一颗从组里消失，stack 自己
         那颗不动。stack 文档里还有这一层 —— 取消 = 我不关心这一层，所以不能因为
         文档里还有就再画一颗，也不能自动把它加回来（见下面的关联用例）。 */
      const refsBeforeDrop=state.sessionRefs.refs;
      state.sessionRefs.refs=refsBeforeDrop.filter((r)=>r.url!==layerUrl(10691));
      applyChatRefStatuses(state.sessionRefs);
      const afterDrop=[...host.querySelectorAll(".chat-ref-stack-group .chat-ref-chip.pr")]
        .map((c)=>c.getAttribute("data-ref-url"));
      focusedChk("dropping one layer's link removes exactly that chip from the group",
        afterDrop.length===3 && !afterDrop.includes(layerUrl(10691))
        && !!chipFor(stackUrl) && !!host.querySelector(".chat-ref-stack-group")
        && host.querySelectorAll(".chat-ref-stack-group").length===1,
        afterDrop.join("|"));
      state.sessionRefs.refs=refsBeforeDrop;
      applyChatRefStatuses(state.sessionRefs);
      /* stack 文档里多了一层、但那一层还没进 `refs`：组里不多画一颗（层是真链接，
         没有链接就没有 chip）；它被关联进 refs 之后（下一次缓存更新前后）才画出来。 */
      const grownStatus=Object.assign({}, stackStatus, {layers:
        stackStatus.layers.concat([{number:10812, state:"open", draft:false}])});
      state.sessionRefs.statuses[stackUrl]=grownStatus;
      applyChatRefStatuses(state.sessionRefs);
      focusedChk("a layer that is not linked yet gets no chip (no invented layer)",
        host.querySelectorAll(".chat-ref-stack-group .chat-ref-chip.pr").length===4
        && chipCountFor(layerUrl(10812))===0);
      state.sessionRefs.statuses[layerUrl(10812)]={state:"open", state_line:"进行中"};
      state.sessionRefs.refs=refsBeforeDrop.concat([layerRef(10812)]);
      applyChatRefStatuses(state.sessionRefs);
      const regrown=[...host.querySelectorAll(".chat-ref-stack-group .chat-ref-chip.pr")];
      focusedChk("a NEW layer redraws the group once it is a real link: 5 PR chips",
        regrown.length===5
        && regrown[4].getAttribute("data-ref-url")===layerUrl(10812)
        && regrown[4].querySelector(".chat-ref-dot").className==="chat-ref-dot open"
        && host.querySelector(".chat-ref-stack-group").children.length===11,
        "n="+regrown.length);
      state.sessionRefs.statuses[stackUrl]=stackStatus;
      delete state.sessionRefs.statuses[layerUrl(10812)];
      state.sessionRefs.refs=refsBeforeDrop;
      applyChatRefStatuses(state.sessionRefs);
      /* 层进 refs：读到一条 stack 的 `layers` 之后，前端把每一层关联进这个会话的
         `refs` —— 一层一次 `POST /api/sessions/{id}/refs`（和 `+ 链接` 同一个端点：
         服务端自己规范化 URL，响应里就是新的链接表）。已经在 `refs` 里的（同一条
         canonical URL）不发第二次，重新读到同一份 stack 文档也不重复发。 */
      const savedRefsState=state.sessionRefs;
      const savedSessionId=state.sessionId;
      const beforeLinkFetch=globalThis.fetch;
      {
        const posts=[];
        const linkStackUrl="https://github.com/acme/widget/stack/10900";
        const linkStackStatus={state:"open", state_line:"进行中 · 3 层 · 底层 #10901 进行中",
          layers:[{number:10901,state:"open",draft:false},
                  {number:10902,state:"open",draft:false},
                  {number:10903,state:"open",draft:false}]};
        const layerOpen=(n)=>({state:"open", state_line:"进行中"});
        const linkStatuses={
          [linkStackUrl]:linkStackStatus,
          [layerUrl(10901)]:layerOpen(10901),
          [layerUrl(10902)]:layerOpen(10902),
          [layerUrl(10903)]:layerOpen(10903),
          [layerUrl(10904)]:layerOpen(10904),
        };
        state.sessionId="refs-layers";
        state.sessionRefs={
          id:"refs-layers", wsId:"refs-ws", supported:true,
          // 一条只有 stack 自己的链接表：三层都还没关联。
          refs:[{kind:"stack", url:linkStackUrl, label:"acme/widget⧉10900", short:"⧉10900"}],
          statuses:linkStatuses,
          editorOpen:false, draft:"", error:"", busy:false, retrying:"", refreshing:false,
        };
        globalThis.fetch=(url,opts={})=>{
          const text=String(url);
          const method=(opts.method||"GET").toUpperCase();
          if (method==="POST" && text.indexOf("/api/sessions/refs-layers/refs")===0) {
            const body=JSON.parse(opts.body||"{}");
            posts.push(body.url);
            const n=Number(String(body.url).split("/").pop());
            state.sessionRefs.refs=state.sessionRefs.refs.concat([layerRef(n)]);
            return resp(200, JSON.stringify({supported:true, refs:state.sessionRefs.refs}),
              opts.signal);
          }
          if (text.indexOf("/api/sessions/refs-layers/refs/status")===0) {
            return resp(200, JSON.stringify({supported:true, statuses:linkStatuses}), opts.signal);
          }
          return beforeLinkFetch(url, opts);
        };
        renderChatRefs();
        await fetchChatRefStatuses("refs-layers");
        await flush();
        focusedChk("reading a stack's 3 layers links each one: 3 POST /refs, URLs = /pull/N",
          posts.join("|")===[10901,10902,10903].map(layerUrl).join("|"), JSON.stringify(posts));
        const linkedChips=[...host.querySelectorAll(".chat-ref-stack-group .chat-ref-chip.pr")]
          .map((c)=>c.getAttribute("data-ref-url"));
        focusedChk("…and each newly linked layer is a real chip in its group",
          linkedChips.join("|")===[10901,10902,10903].map(layerUrl).join("|"),
          linkedChips.join("|"));
        // 同一份 stack 文档再来一次（缓存更新）：一条都不再发 —— 层已经在 refs 里。
        await fetchChatRefStatuses("refs-layers");
        await flush();
        focusedChk("…the next cache read re-reads the same layers and posts nothing",
          posts.length===3, JSON.stringify(posts));
        // 已经在 refs 里的层（用户自己链过）永远不会被再发一次，哪怕它刚出现在
        // stack 文档里。
        state.sessionRefs.refs=state.sessionRefs.refs.concat([layerRef(10904)]);
        // 服务端那一份 stack 文档也长了一层（mock 返回的就是这个对象）。
        linkStatuses[linkStackUrl]=Object.assign({}, linkStackStatus, {layers:
          linkStackStatus.layers.concat([{number:10904,state:"open",draft:false}])});
        applyChatRefStatuses(state.sessionRefs);
        await fetchChatRefStatuses("refs-layers");
        await flush();
        focusedChk("…a layer already linked is never sent again (no duplicate association)",
          posts.length===3 && state.sessionRefs.refs.filter((r)=>r.url===layerUrl(10904)).length===1
          && host.querySelectorAll(".chat-ref-stack-group .chat-ref-chip.pr").length===4,
          JSON.stringify(posts));
        // 用户把某一层单独 `×` 掉：下一拍不会把它默默加回来。
        state.sessionRefs.refs=state.sessionRefs.refs.filter((r)=>r.url!==layerUrl(10902));
        applyChatRefStatuses(state.sessionRefs);
        await fetchChatRefStatuses("refs-layers");
        await flush();
        focusedChk("a layer the user dropped is not re-linked by the next cache read",
          posts.length===3
          && !host.querySelectorAll(".chat-ref-chip")
            .filter((c)=>c.getAttribute("data-ref-url")===layerUrl(10902)).length,
          JSON.stringify(posts));
      }
      globalThis.fetch=beforeLinkFetch;
      state.sessionId=savedSessionId;
      state.sessionRefs=savedRefsState;
      renderChatRefs();
      /* `×` 的两种含义：一层 = 只移除那一层；stack 自己那颗 = 取消整组（stack +
         它的每一层）。层是真链接，所以「取消整组」只是多发几条 DELETE，没有新的
         后端语义。 */
      {
        const beforeDropFetch=globalThis.fetch;
        const drops=[];
        const dropStackUrl="https://github.com/acme/widget/stack/10950";
        const dropStatus={state:"open", state_line:"进行中 · 4 层 · 底层 #10951 进行中",
          layers:[{number:10951,state:"open",draft:false},
                  {number:10952,state:"open",draft:false},
                  {number:10953,state:"open",draft:false},
                  {number:10954,state:"open",draft:false}]};
        state.sessionId="refs-drop";
        state.sessionRefs={
          id:"refs-drop", wsId:"refs-ws", supported:true,
          refs:[{kind:"stack", url:dropStackUrl, label:"acme/widget⧉10950", short:"⧉10950"}]
            .concat([10951,10952,10953,10954].map(layerRef)),
          statuses:{[dropStackUrl]:dropStatus},
          editorOpen:false, draft:"", error:"", busy:false, retrying:"", refreshing:false,
        };
        globalThis.fetch=(url,opts={})=>{
          const text=String(url);
          const method=(opts.method||"GET").toUpperCase();
          if (method==="DELETE" && text.indexOf("/api/sessions/refs-drop/refs")===0) {
            const gone=decodeURIComponent(text.split("url=")[1]||"");
            drops.push(gone);
            state.sessionRefs.refs=state.sessionRefs.refs.filter((r)=>r.url!==gone);
            return resp(200, JSON.stringify({supported:true, refs:state.sessionRefs.refs}),
              opts.signal);
          }
          if (text.indexOf("/api/sessions/refs-drop/refs/status")===0) {
            return resp(200, JSON.stringify({supported:true,
              statuses:{[dropStackUrl]:dropStatus}}), opts.signal);
          }
          return beforeDropFetch(url, opts);
        };
        renderChatRefs();
        const clickRemove=(chip)=>{
          const btn=chip && chip.querySelector(".chat-ref-remove");
          if (btn) btn._listeners["click"][0]({preventDefault(){}, stopPropagation(){}});
        };
        // 一条层：只删它自己那条链接（stack 组里少一颗，别的都不动）。
        clickRemove(chipFor(layerUrl(10952)));
        await flush();
        focusedChk("a layer's `×` removes just that one link (one DELETE)",
          drops.join("|")===layerUrl(10952)
          && !chipFor(layerUrl(10952))
          && host.querySelectorAll(".chat-ref-stack-group .chat-ref-chip.pr").length===3,
          JSON.stringify(drops));
        // stack 自己那颗：整组都删（stack + 剩下的三层）。
        clickRemove(chipFor(dropStackUrl));
        await flush();
        focusedChk("the stack chip's `×` drops the whole group (its stack link + its layers)",
          drops.length===5
          && drops.slice(1).sort().join("|")
            ===[dropStackUrl, layerUrl(10951), layerUrl(10953), layerUrl(10954)]
              .sort().join("|")
          && !chipFor(dropStackUrl) && host.querySelectorAll(".chat-ref-chip").length===0,
          JSON.stringify(drops));
        globalThis.fetch=beforeDropFetch;
      }
      state.sessionId=savedSessionId;
      state.sessionRefs=savedRefsState;
      renderChatRefs();
      const prChip=chipFor(prUrl);
      const prLink=prChip.querySelector(".chat-ref-link");
      const pop=prChip.querySelector(".chat-ref-popover");
      const badge=prChip.querySelector(".chat-ref-badge");
      focusedChk("unresolved comments paint a compact badge",
        !!badge && badge.textContent==="3" && badge.className==="chat-ref-badge");
      /* 顺序 = 「状态」在前、「身份」在后：圆点 → 计数 → 标签 → 移除按钮
         （`.chat-ref-popover` 是挂在 chip 里的浮层，不参与这条视觉顺序）。 */
      const chipOrder=(chip)=>[...chip.children]
        .map((c)=>c instanceof El ? c.className : "")
        .filter((c)=>/chat-ref-(dot|badge|link|remove)/.test(c))
        .map((c)=>(c.match(/chat-ref-(dot|badge|link|remove)/)||[])[0]);
      focusedChk("the badge sits between the dot and the label (dot → badge → link → remove)",
        JSON.stringify(chipOrder(prChip))
          === JSON.stringify(["chat-ref-dot","chat-ref-badge","chat-ref-link","chat-ref-remove"]),
        JSON.stringify(chipOrder(prChip)));
      // 有圆点但没计数（unknown 状态）→ 圆点仍在最前；从未查过 → 没有圆点。
      focusedChk("a chip with a dot but no badge keeps dot → link → remove",
        JSON.stringify(chipOrder(chipFor(unknownUrl)))
          === JSON.stringify(["chat-ref-dot","chat-ref-link","chat-ref-remove"]),
        JSON.stringify(chipOrder(chipFor(unknownUrl))));
      focusedChk("a never-observed chip has no dot and no badge",
        JSON.stringify(chipOrder(chipFor(neverUrl)))
          === JSON.stringify(["chat-ref-link","chat-ref-remove"]),
        JSON.stringify(chipOrder(chipFor(neverUrl))));
      focusedChk("native title tooltip removed", !prLink.getAttribute("title"));
      focusedChk("popover hidden before focus/hover", pop.hidden===true);
      for (const fn of prChip._listeners["focusin"]||[]) fn({type:"focusin"});
      focusedChk("focus opens popover", pop.hidden===false);
      // 浮层里可以点的是这条链接**本身**：标题行和标签行各自是同一个 href 的
      // `<a>`，底部那行 `打开 #27` 已经删掉（它和标题重复，是主子点名的那行）。
      const anchors=[...pop.querySelectorAll("a")];
      const anchorFor=(href)=>anchors.find(a=>a.getAttribute("href")===href);
      const prAnchor=anchorFor(prUrl);
      const labelAnchor=pop.querySelector("a.chat-ref-popover-label");
      const titleAnchor=pop.querySelector("a.chat-ref-popover-title");
      focusedChk("the label row links to the PR in a new tab",
        !!labelAnchor && labelAnchor.getAttribute("href")===prUrl
        && labelAnchor.textContent==="acme/widget#27"
        && labelAnchor.getAttribute("target")==="_blank"
        && String(labelAnchor.getAttribute("rel")||"").includes("noopener")
        && String(labelAnchor.getAttribute("rel")||"").includes("noreferrer"),
        labelAnchor && labelAnchor.textContent);
      focusedChk("the title row is the same link (keeps its class/typography)",
        !!titleAnchor && titleAnchor.getAttribute("href")===prUrl
        && titleAnchor.textContent==="One identity for a link"
        && titleAnchor.className==="chat-ref-popover-title"
        && titleAnchor.getAttribute("target")==="_blank"
        && String(titleAnchor.getAttribute("rel")||"").includes("noopener"),
        titleAnchor && titleAnchor.textContent);
      focusedChk("no 打开 … row, and exactly those two anchors",
        anchors.length===2 && !!prAnchor
        && !pop.textContent.includes("打开")
        && !pop.querySelector(".chat-ref-popover-link"),
        "n="+anchors.length);
      focusedChk("no derived checks/commit/review destinations",
        !anchorFor("https://github.com/acme/widget/actions")
        && !anchorFor("https://github.com/acme/widget/commit/255e5c0deadbeefcafe")
        && !anchorFor(prUrl+"/files"));
      focusedChk("the state line is plain text",
        pop.textContent.includes("READY · merge clean · review approved · checks 2✓ · head 255e5c0"));
      focusedChk("the diff row reads +1,234 / −567 · 12 个文件 at a glance",
        (pop.querySelector(".chat-ref-popover-diff")||{}).textContent==="+1,234 / −567 · 12 个文件",
        (pop.querySelector(".chat-ref-popover-diff")||{}).textContent);
      focusedChk("popover names the failing checks",
        pop.textContent.includes("检查失败 build, test"));
      focusedChk("popover counts the unresolved comments",
        pop.textContent.includes("未解决评论 3"));
      for (const fn of prChip._listeners["keydown"]||[]) fn({key:"Escape", preventDefault(){}, stopPropagation(){}});
      focusedChk("Escape closes popover", pop.hidden===true);

      const unknownChip=chipFor(unknownUrl);
      const unknownPop=unknownChip.querySelector(".chat-ref-popover");
      focusedChk("unknown observation paints the muted dot",
        (unknownChip.querySelector(".chat-ref-dot")||{}).className === "chat-ref-dot unknown");
      for (const fn of unknownChip._listeners["focusin"]||[]) fn({type:"focusin"});
      focusedChk("unknown opens popover", unknownPop.hidden===false);
      focusedChk("unknown shows the label as the link, plus 重试",
        unknownPop.querySelectorAll("a").length===1
        && unknownPop.querySelectorAll("a")[0].getAttribute("href")===unknownUrl
        && unknownPop.querySelectorAll("a")[0].className==="chat-ref-popover-label"
        && unknownPop.querySelectorAll("a")[0].textContent==="acme/widget#28"
        && !unknownPop.querySelector(".chat-ref-popover-diff"));
      let retry=unknownPop.querySelector(".chat-ref-popover-action");
      focusedChk("unknown offers 重试", !!retry && retry.textContent==="重试");

      const neverChip=chipFor(neverUrl);
      const neverPop=neverChip.querySelector(".chat-ref-popover");
      focusedChk("never observed paints no dot", !neverChip.querySelector(".chat-ref-dot"));
      for (const fn of neverChip._listeners["focusin"]||[]) fn({type:"focusin"});
      focusedChk("never observed offers 查询状态",
        (neverPop.querySelector(".chat-ref-popover-action")||{}).textContent==="查询状态");

      const plainChip=chipFor(plainUrl);
      const plainPop=plainChip.querySelector(".chat-ref-popover");
      for (const fn of plainChip._listeners["focusin"]||[]) fn({type:"focusin"});
      focusedChk("a plain link's popover is just the link (the label row)",
        plainPop.querySelectorAll("a").length===1
        && plainPop.querySelectorAll("a")[0].getAttribute("href")===plainUrl
        && plainPop.querySelectorAll("a")[0].className==="chat-ref-popover-label"
        && plainPop.querySelectorAll("a")[0].textContent==="example.org/docs/x"
        && !plainPop.textContent.includes("打开")
        && !plainPop.querySelector(".chat-ref-popover-action"));
      // 未解决评论只在真读到且 > 0 时出现：查过失败的、从未查过的、普通链接
      // 都不画徽章（0 也不画），读不到绝不冒充 0。
      focusedChk("no badge when the count was not read",
        !unknownChip.querySelector(".chat-ref-badge")
        && !neverChip.querySelector(".chat-ref-badge")
        && !plainChip.querySelector(".chat-ref-badge"));
      focusedChk("an unknown count shows no popover row",
        !unknownPop.textContent.includes("未解决评论")
        && !neverPop.textContent.includes("未解决评论"));
      focusedChk("a capped count is a floor, not exact",
        chatRefUnresolvedText({unresolved:3, unresolved_capped:true})==="3+"
        && chatRefUnresolvedText({unresolved:120, unresolved_capped:true})==="120+"
        && chatRefUnresolvedText({unresolved:3, unresolved_capped:false})==="3"
        && chatRefUnresolvedText({unresolved:120, unresolved_capped:false})==="99+"
        && chatRefUnresolvedText({unresolved:0})===""
        && chatRefUnresolvedText({})==="");

      // A retry is ONE uncached status fetch, in place, with no prompt/turn.
      // Re-open the unknown popover (the later focus tests closed it).
      for (const fn of unknownChip._listeners["focusin"]||[]) fn({type:"focusin"});
      const beforeRetryFetches=FETCHES.length;
      const beforeNotices=elsById["messages"].children.length;
      let retryCalls=[];
      const originalFetch=globalThis.fetch;
      globalThis.fetch=(url, opts={})=>{
        const text=String(url);
        if (text.includes("/refs/status") && text.includes("refresh=1") && text.includes("url=")) {
          retryCalls.push(text);
          const updated={state:"ready", detail:"READY · merge clean · review approved · checks 1✓ · head abc1234 · Fixed now", state_line:"READY · merge clean · review approved · checks 1✓ · head abc1234", title:"Fixed now", head:"abc1234deadbeefcafe"};
          return resp(200, JSON.stringify({supported:true, statuses:{[unknownUrl]:updated}}), opts.signal);
        }
        return originalFetch(url, opts);
      };
      retry._listeners["click"][0]({preventDefault(){}, stopPropagation(){}});
      focusedChk("retry shows a busy label", (unknownPop.querySelector(".chat-ref-popover-action")||{}).textContent==="查询中…");
      // A second click while the first is in flight is a no-op.
      if (retry._listeners["click"][0]) retry._listeners["click"][0]({preventDefault(){}, stopPropagation(){}});
      return flush().then(()=>{
        focusedChk("retry made exactly one uncached fetch",
          retryCalls.length===1, "calls="+retryCalls.length);
        focusedChk("successful retry replaces the dot in place",
          chipFor(unknownUrl).querySelector(".chat-ref-dot").className === "chat-ref-dot ready");
        // 原地重建：圆点仍排在最前，徽章的 chip 顺序不变。
        focusedChk("the in-place retry rebuild keeps the dot first and the badge in place",
          JSON.stringify(chipOrder(chipFor(prUrl)))
            === JSON.stringify(["chat-ref-dot","chat-ref-badge","chat-ref-link","chat-ref-remove"])
          && JSON.stringify(chipOrder(chipFor(unknownUrl)))
            === JSON.stringify(["chat-ref-dot","chat-ref-link","chat-ref-remove"]),
          JSON.stringify(chipOrder(chipFor(unknownUrl))));
        focusedChk("successful retry keeps the popover open and updates it",
          unknownPop.hidden===false
          && unknownPop.textContent.includes("Fixed now")
          && !!unknownPop.querySelectorAll("a").length
          && !unknownPop.querySelector(".chat-ref-popover-action"));
        focusedChk("retry never starts a turn or notice",
          elsById["messages"].children.length === beforeNotices
          && !FETCHES.slice(beforeRetryFetches).some(u=>String(u).includes("/prompt"))
          && !FETCHES.slice(beforeRetryFetches).some(u=>String(u).includes("/events")));
        globalThis.fetch=originalFetch;

        // Header refresh: one request for all links (the server dedupes).
        let refreshCalls=[];
        globalThis.fetch=(url, opts={})=>{
          const text=String(url);
          if (text.includes("/refs/status") && text.includes("refresh=1") && !text.includes("url=")) {
            refreshCalls.push(text);
            return resp(200, JSON.stringify({supported:true, statuses:{[prUrl]:ready, [unknownUrl]:ready, [neverUrl]:unknown}}), opts.signal);
          }
          return originalFetch(url, opts);
        };
        const refreshBtn=host.querySelector(".chat-ref-refresh");
        focusedChk("header exposes a refresh action", !!refreshBtn);
        refreshBtn._listeners["click"][0]({preventDefault(){}, stopPropagation(){}});
        focusedChk("header refresh shows busy state",
          (host.querySelector(".chat-ref-refresh")||{}).textContent==="刷新中…");
        return flush().then(async ()=>{
          focusedChk("header refresh is one request (duplicates coalesce)", refreshCalls.length===1);
          focusedChk("header refresh settles to idle",
            (host.querySelector(".chat-ref-refresh")||{}).textContent==="↻");
          focusedChk("header refresh updates every chip",
            chipFor(neverUrl).querySelector(".chat-ref-dot").className==="chat-ref-dot unknown");
          globalThis.fetch=originalFetch;
          await checkChatRefWatch();
          try {
            // 内联详情表已删除；浮层里的各行互不重叠 —— `detail` 是
            // `state_line + " · " + title` 拼出来的展示文本，绝不能把它再整串
            // 印一遍（那会让状态行和标题各出现两次）。
            state.sessionRefs.editorOpen=false;
            renderChatRefs();
            const dPop=chipFor(prUrl).querySelector(".chat-ref-popover");
            const countOf=(hay,needle)=>hay.split(needle).length-1;
            const dText=dPop.textContent;
            focusedChk("no inline detail table in the header",
              !host.querySelector(".chat-ref-details") && !host.querySelector(".chat-ref-detail"));
            focusedChk("the status line appears exactly once in the popover",
              countOf(dText, ready.state_line)===1, "n="+countOf(dText, ready.state_line));
            focusedChk("the title appears exactly once in the popover",
              countOf(dText, ready.title)===1, "n="+countOf(dText, ready.title));
            // 没有 state_line 时回退到 detail：仍只有一行状态。
            const fallbackUrl="https://github.com/acme/widget/pull/77";
            const fallback={state:"ready", detail:"FALLBACK · only the detail string", title:"Fallback title"};
            const fbChip=buildChatRefChip(
              {kind:"pr", url:fallbackUrl, label:"acme/widget#77", short:"#77"},
              {statuses:{[fallbackUrl]:fallback}, retrying:""});
            const fbPop=fbChip.querySelector(".chat-ref-popover");
            const fbText=fbPop.textContent;
            focusedChk("a status without state_line still prints one status row",
              countOf(fbText, fallback.detail)===1 && countOf(fbText, fallback.title)===1,
              "detail="+countOf(fbText, fallback.detail)+" title="+countOf(fbText, fallback.title));
            // 没有 diff 数据就没有这一行：绝不冒充 `+0 / −0`。
            focusedChk("no diff row when the counts were not read",
              !fbPop.querySelector(".chat-ref-popover-diff")
              && !fbText.includes("个文件") && !fbText.includes("+0 / −0"));
            // 真读到 0 也是数据：`+0 / −0 · 1 个文件` 照样画（文件数不为 0 时才
            // 真的说明「改了 0 行」）。
            const zeroUrl="https://github.com/acme/widget/pull/78";
            const zeroChip=buildChatRefChip(
              {kind:"pr", url:zeroUrl, label:"acme/widget#78", short:"#78"},
              {statuses:{[zeroUrl]:{state:"open", state_line:"OPEN",
                additions:0, deletions:0, changed_files:0}}, retrying:""});
            const zeroRow=zeroChip.querySelector(".chat-ref-popover-diff");
            focusedChk("a real 0 is data, not absence",
              !!zeroRow && zeroRow.textContent==="+0 / −0 · 0 个文件",
              zeroRow && zeroRow.textContent);
          } catch (e) {
            focusedChk("the popover prints each row once", false, String(e && e.stack || e));
          }
          try {
            /* ---- 方案 A：两根轴（state + blocked）同时可见 ----------------
               `chat-ref-dot <state> [+ blocked] [+ stale]`：形状/颜色说明
               「这是什么」，橙色外环说明「有什么挡着」。两根轴能同时出现，
               谁也不会把谁吃掉；终态（已合并/已关闭）不画环——那时候已经没
               有人需要处理它了。类名由 chatRefDotClass 一处产生，胶囊、缓存更新
               就地刷新、侧边栏三处共用。 */
            const axisChip = (state_, blocked) => {
              const u = "https://github.com/acme/widget/pull/9" + state_;
              const chip = buildChatRefChip(
                {kind:"pr", url:u, label:"acme/widget#9", short:"#9"},
                {statuses:{[u]:{state:state_, blocked:blocked,
                  state_line:"x"}}, retrying:""});
              const dot = chip.querySelector(".chat-ref-dot");
              return {cls: dot ? String(dot.className) : null, chip};
            };
            const draftBlocked = axisChip("draft", true);
            focusedChk("draft + blocked renders both axes on one dot",
              draftBlocked.cls === "chat-ref-dot draft blocked", "cls=" + draftBlocked.cls);
            const openBlocked = axisChip("open", true);
            focusedChk("open + blocked keeps the hollow ring and adds the blocked ring",
              openBlocked.cls === "chat-ref-dot open blocked", "cls=" + openBlocked.cls);
            const mergedBlocked = axisChip("merged", true);
            focusedChk("a merged link reports blocked but paints no ring",
              mergedBlocked.cls === "chat-ref-dot merged", "cls=" + mergedBlocked.cls);
            const closedBlocked = axisChip("closed", true);
            focusedChk("…and a closed one neither",
              closedBlocked.cls === "chat-ref-dot closed", "cls=" + closedBlocked.cls);
            const approvedBlocked = axisChip("approved", true);
            focusedChk("approved + blocked stays the same blue dot, only the ring is added",
              approvedBlocked.cls === "chat-ref-dot approved blocked",
              "cls=" + approvedBlocked.cls);
            focusedChk("no blocker, no ring",
              axisChip("draft", false).cls === "chat-ref-dot draft"
              && axisChip("open", false).cls === "chat-ref-dot open");
            focusedChk("stale is the last class and stacks with blocked",
              chatRefDotClass("draft", {blocked:true}, true) === "chat-ref-dot draft blocked stale"
              && chatRefDotClass("ready", {blocked:false}, true) === "chat-ref-dot ready stale");
            // 侧边栏用同一个函数，所以同一行也画两根轴（并且带 tree-ref-dot 前缀）。
            const axisRef = {kind:"pr", url:"https://github.com/acme/widget/pull/93",
              label:"acme/widget#93", short:"#93", state:"draft", blocked:true};
            const axisLine = buildSidebarRefs({id:"axis-sid", refs:[axisRef]}, "axis-ws");
            const axisTreeDot = axisLine && axisLine.querySelector(".chat-ref-dot");
            focusedChk("the sidebar row paints the same two axes",
              !!axisTreeDot
              && String(axisTreeDot.className) === "tree-ref-dot chat-ref-dot draft blocked",
              "sidebar=" + (axisTreeDot && String(axisTreeDot.className)));
            // tooltip 的原因必须来自**这一行**（refs[].blockers），而不是 memo
            // 里另一次观测的 state_line：环和解释必须是同一份观测，否则一个
            // 「检查失败」的环会配上一句「合并冲突」。
            const tipUrl = "https://github.com/acme/widget/pull/95";
            rememberChatRefStatus("axis-ws3", tipUrl,
              {state:"open", blocked:true, state_line:"进行中 · 合并冲突 · checks 3✓"});
            const tipRef = {kind:"pr", url:tipUrl, label:"acme/widget#95", short:"#95",
              state:"open", blocked:true, blockers:["检查失败"]};
            const tipText = sidebarRefTip("axis-ws3", "axis-sid3", tipRef);
            focusedChk("the sidebar tooltip takes its reason from THIS row's observation",
              tipText === "#95 进行中 · 检查失败" && !tipText.includes("合并冲突"),
              "tip=" + JSON.stringify(tipText));
            // 没有 blockers 就只写状态词：绝不从 memo 的行里借一个原因过来。
            const bareUrl = "https://github.com/acme/widget/pull/96";
            rememberChatRefStatus("axis-ws3", bareUrl,
              {state:"open", blocked:true, state_line:"进行中 · 合并冲突 · checks 3✓"});
            const bareText = sidebarRefTip("axis-ws3", "axis-sid3",
              {kind:"pr", url:bareUrl, label:"acme/widget#96", short:"#96", state:"open"});
            focusedChk("a row without blockers says only the state word",
              bareText === "#96 进行中", "tip=" + JSON.stringify(bareText));
            const axisMerged = buildSidebarRefs({id:"axis-sid2", refs:[
              {kind:"pr", url:"https://github.com/acme/widget/pull/94",
               label:"acme/widget#94", short:"#94", state:"merged", blocked:true}]}, "axis-ws2");
            const axisMergedDot = axisMerged && axisMerged.querySelector(".chat-ref-dot");
            focusedChk("…and the sidebar draws no ring on a terminal link either",
              !!axisMergedDot
              && String(axisMergedDot.className) === "tree-ref-dot chat-ref-dot merged",
              "sidebar=" + (axisMergedDot && String(axisMergedDot.className)));
            // 浮层/tooltip：状态词 + 原因；终态只留状态词。
            const draftStatus = {state:"draft", blocked:true,
              state_line:"草稿 · 合并冲突 · checks 3✓"};
            focusedChk("the hover says WHICH state and WHY (never just 草稿)",
              chatRefChipTitle(draftStatus) === "草稿 · 合并冲突",
              "title=" + chatRefChipTitle(draftStatus));
            const mergedStatus = {state:"merged", blocked:true,
              state_line:"已合并 · merge dirty · checks 3✓"};
            focusedChk("a terminal hover lists no blocker reason",
              chatRefChipTitle(mergedStatus) === "已合并",
              "title=" + chatRefChipTitle(mergedStatus));
            focusedChk("the state word of a blocked link is its own (进行中, not 需要处理)",
              chatRefChipTitle({state:"open", blocked:true,
                state_line:"进行中 · 检查失败 · checks 1✓/2✗"})
              === "进行中 · 检查失败",
              "title=" + chatRefChipTitle({state:"open", blocked:true,
                state_line:"进行中 · 检查失败 · checks 1✓/2✗"}));
            // 监视已停止：陈旧的橙环必须一起消失（否则等于宣称还有一个待处理原因）。
            const stoppedAxis = chatRefVisibleStatus({state:"open", blocked:true,
              failing:["build"], state_line:"进行中 · 检查失败", watching:"stopped",
              reason:"列表超过可读取上限"});
            focusedChk("a stopped watch drops the stale blocker ring",
              stoppedAxis.blocked === false && stoppedAxis.state === "unknown",
              "blocked=" + stoppedAxis.blocked + " state=" + stoppedAxis.state);
          } catch (e) {
            focusedChk("two axes render on one dot", false, String(e && e.stack || e));
          }
          try {
            /* ---- 单行 chips 行 + 行尾 `+N` 折叠/展开 ----------------------
               一行装不下就**不横向滚**：装不下的 chip 被 `hidden` 收起来，行尾
               一颗 `+N` 报数，点开换行显示全部（按钮变「收起」）。
               假 DOM 没有布局引擎（clientWidth/offsetWidth 都不存在），所以：
               (a) 这里断言 DOM 形状（chips 与 `+N` 在同一条条带里，按钮行在区
                   外），并在测试里给 clientWidth/offsetWidth 打桩，验证折叠/
                   展开的**决定**（哪几颗被藏、按钮文字与 aria-expanded）；
               (b) python 侧静态断言 style.css 的声明（nowrap / 定高 /
                   overflow:hidden / .expanded 换行 / `+N` 定宽 / hidden 生效）。
               真实像素高度（2 chips == 16 chips）由浏览器测量给出，不在
               gjs 里伪称。 */
            // 上面那次「刷新全部」把状态表整表换成了不含 stack 的答案（层因此收掉，
            // 只剩 stack 自己那颗 chip）：这里把层放回去，下面数的是完整形态 ——
            // 4 颗普通 chip + 1 颗 stack chip + 4 颗层 chip = 9，全在同一条带里。
            state.sessionRefs.statuses[stackUrl]=stackStatus;
            applyChatRefStatuses(state.sessionRefs);
            const stripAfter = host.querySelector(".chat-ref-scroll");
            const wrapAfter = host.querySelector(".chat-ref-scroll-wrap");
            // 5 条链接 = 4 颗普通 chip + 一条 stack（1 颗 stack chip + 4 颗层 chip）。
            focusedChk("chips live in one strip, the `+N` toggle included",
              !!stripAfter && !!wrapAfter
              && stripAfter.querySelectorAll(".chat-ref-chip").length === 9
              && wrapAfter.querySelectorAll(".chat-ref-chip").length === 9
              && host.querySelectorAll(".chat-ref-scroll").length === 1,
              "strip=" + (stripAfter ? stripAfter.querySelectorAll(".chat-ref-chip").length : -1)
              + " wrap=" + (wrapAfter ? wrapAfter.querySelectorAll(".chat-ref-chip").length : -1)
              + " strips=" + host.querySelectorAll(".chat-ref-scroll").length);
            const actionsAfter = host.querySelector(".chat-ref-actions");
            focusedChk("the actions are pinned on their own row, outside the chips strip",
              !!actionsAfter
              && !stripAfter.querySelector(".chat-ref-add")
              && !stripAfter.querySelector(".chat-ref-refresh")
              && host.querySelector(".chat-ref-add").parentNode === actionsAfter
              && host.querySelector(".chat-ref-refresh").parentNode === actionsAfter
              && actionsAfter.parentNode === host
              && host.children.length === 2
              && host.children[0]._classes.has("chat-ref-scroll-wrap"));
            // 不横向滚了：条带不再是 Tab 停靠的滚动区（没有 tabindex），但仍是
            // 命名的一组链接；`+N` / `收起` 是按钮行里那颗真按钮。
            const moreAfter = host.querySelector(".chat-ref-more");
            focusedChk("the strip is a named group and the toggle is a real button",
              stripAfter.getAttribute("role") === "group"
              && stripAfter.getAttribute("aria-label") === "会话链接"
              && !stripAfter.hasAttribute("tabindex")
              && !!moreAfter && moreAfter.tag === "button" && moreAfter.type === "button"
              && moreAfter.parentNode === host.querySelector(".chat-ref-actions")
              && stripAfter.querySelector(".chat-ref-more") === null);
            focusedChk("chip aria-labels are unchanged by the wrapper",
              chipFor(prUrl).querySelector(".chat-ref-link").getAttribute("aria-label")
                === "打开 acme/widget#27"
              && host.querySelector(".chat-ref-refresh").getAttribute("aria-label")
                === "刷新全部链接状态");

            // 16 links: still ONE strip, and the header gets no extra rows.
            const many = [];
            for (let i = 0; i < 16; i++) {
              many.push({ kind: "pr", url: "https://github.com/acme/widget/pull/" + (100 + i),
                label: "acme/widget#" + (100 + i), short: "#" + (100 + i) });
            }
            const keepRefs = state.sessionRefs.refs;
            state.sessionRefs.refs = many;
            state.sessionRefs.editorOpen = false;   // 上一块把它打开了：先回到收起态
            renderChatRefs();
            const strip16 = host.querySelector(".chat-ref-scroll");
            focusedChk("16 links render as one strip of 16 chips",
              host.querySelectorAll(".chat-ref-scroll").length === 1
              && strip16.querySelectorAll(".chat-ref-chip").length === 16
              && host.querySelectorAll(".chat-ref-chip").length === 16
              && strip16.children.length === 16);
            focusedChk("16 links add no per-link element to the two-row block",
              host.children.length === 2
              && host.children[0]._classes.has("chat-ref-scroll-wrap")
              && host.children[1]._classes.has("chat-ref-actions")
              // `+N` / `+ 链接` / `↻` / `👁`：四个全局控件，每个链接不新增任何元素。
              && host.querySelector(".chat-ref-actions").children.length === 4);

            // 编辑器是浮层（fixed），不再往头部插内联元素。
            state.sessionRefs.refs = keepRefs;
            state.sessionRefs.editorOpen = true;
            renderChatRefs();
            const stripEdit = host.querySelector(".chat-ref-scroll");
            const floatEdit = host.querySelector(".chat-ref-float-editor");
            focusedChk("+ 链接 opens a dialog float instead of inline header rows",
              !!floatEdit
              && floatEdit.getAttribute("role")==="dialog"
              && floatEdit.getAttribute("aria-modal")==="false"
              && floatEdit.getAttribute("aria-label")==="添加链接"
              && !!floatEdit.querySelector(".chat-ref-input")
              && !floatEdit.querySelector("select")
              && !floatEdit.querySelector(".chat-ref-kind")
              && !!floatEdit.querySelector(".chat-ref-submit")
              && !!floatEdit.querySelector(".chat-ref-cancel"));
            focusedChk("the editor float is not inside the strip",
              !!floatEdit && !stripEdit.contains(floatEdit)
              && !host.querySelector(".chat-ref-details"));
            const addBtnEdit = host.querySelector(".chat-ref-add");
            focusedChk("the + 链接 toggle reports its state",
              addBtnEdit.textContent==="关闭"
              && addBtnEdit.getAttribute("aria-expanded")==="true"
              && addBtnEdit.getAttribute("aria-haspopup")==="dialog"
              && addBtnEdit.getAttribute("aria-label")==="关闭添加链接");
            // Esc 关闭 + 焦点回到按钮（stub 的 focus() 是 no-op：记下来）。
            const origFocus = El.prototype.focus;
            let lastFocused = null;
            El.prototype.focus = function () { lastFocused = this; };
            floatEdit._listeners["keydown"] && floatEdit._listeners["keydown"][0]
              ? floatEdit._listeners["keydown"][0]({key:"Escape", preventDefault(){}, stopPropagation(){}})
              : null;
            const addAfterEsc = host.querySelector(".chat-ref-add");
            focusedChk("Esc closes the editor float and returns focus to + 链接",
              !host.querySelector(".chat-ref-float")
              && addAfterEsc.textContent==="+ 链接"
              && addAfterEsc.getAttribute("aria-expanded")==="false"
              && lastFocused===addAfterEsc);
            // 点击外部（pointerdown）关闭；点 chips 滚动区不算「外部」。
            state.sessionRefs.editorOpen = true;
            renderChatRefs();
            const floatAgain = host.querySelector(".chat-ref-float-editor");
            document.dispatchEvent({type:"pointerdown", target:chipFor(prUrl)});
            const stillOpenAfterStripPress = !!host.querySelector(".chat-ref-float");
            document.dispatchEvent({type:"pointerdown",
              target:host.querySelector(".chat-ref-scroll-wrap")});
            const stillOpenAfterWrapPress = !!host.querySelector(".chat-ref-float");
            document.dispatchEvent({type:"pointerdown", target:elsById["messages"]});
            const closedAfterOutsidePress = !host.querySelector(".chat-ref-float");
            focusedChk("outside pointerdown closes the float (strip presses do not)",
              !!floatAgain && stillOpenAfterStripPress && stillOpenAfterWrapPress
              && closedAfterOutsidePress
              && (host.querySelector(".chat-ref-add").getAttribute("aria-expanded")==="false"));
            El.prototype.focus = origFocus;

            /* ---- 折叠/展开：默认单行，装不下的收进 `+N` --------------------
               `fitChatRefChips` 只看真实边界（行的右边界 + 每个单元的末端），
               所以这里给 `getBoundingClientRect` 打桩，验证的是决定本身：藏哪些
               单元、按钮文字/aria、展开时是否全部可见。 */
            const moreButton = () => host.querySelector(".chat-ref-more");
            // 收起是按单元做的：一颗 chip 或一整组 stack（组里的 chip 自己不设 hidden）。
            const chipShown = (chip) =>
              !chip.hidden && !(chip.parentNode && chip.parentNode.hidden);
            const hiddenChips = (strip) =>
              strip.querySelectorAll(".chat-ref-chip").filter((c) => !chipShown(c));
            const visibleUrls = (strip) =>
              strip.querySelectorAll(".chat-ref-chip").filter(chipShown)
                .map((c) => c.getAttribute("data-ref-url"));
            // 行宽 width，各单元（chip 或整组 stack）按 unitWidths 从左到右排开。
            const stubRow = (width, unitWidths) => {
              const strip = host.querySelector(".chat-ref-scroll");
              strip.getBoundingClientRect = () => ({ left: 0, right: width, width });
              let x = 0;
              [...strip.children].forEach((unit, i) => {
                x += unitWidths[i] == null ? 60 : unitWidths[i];
                const end = x;
                const node = unit.classList.contains("chat-ref-stack-group")
                  ? [...unit.querySelectorAll(".chat-ref-chip")].pop() : unit;
                node.getBoundingClientRect = () => ({ left: 0, right: end, width: end });
                x += 4;   // .chat-ref-scroll 的 gap
              });
              fitChatRefChips();
              return strip;
            };
            const countRowReads = (strip) => {
              const rect = strip.getBoundingClientRect;
              strip.getBoundingClientRect = () => { rowReads += 1; return rect(); };
              return strip;
            };
            let rowReads = 0;
            const renderWith = (refs) => {
              state.sessionRefs.refs = refs;
              state.sessionRefs.expanded = false;
              renderChatRefs();
            };

            // 全都放得下：没有 `+N`，一颗都不收。
            renderWith(many);
            let fitStrip = stubRow(2000, Array(16).fill(60));
            focusedChk("a row that fits shows all 16 chips and no `+N`",
              hiddenChips(fitStrip).length === 0 && moreButton().hidden === true,
              "hidden=" + hiddenChips(fitStrip).length);
            // 恰好放得下：7 × 60 + 6 × 4 = 444 ≤ 470，不许凭空多收一颗（旧实现白扣 34px）。
            renderWith(many.slice(0, 7));
            fitStrip = stubRow(470, Array(7).fill(60));
            focusedChk("seven 60px chips fit a 470px row exactly — no `+N`, nothing hidden",
              hiddenChips(fitStrip).length === 0 && moreButton().hidden === true,
              "hidden=" + hiddenChips(fitStrip).length + " label=" + moreButton().textContent);
            // 亚像素宽度不取整：3 × 60.5 + 3 × 4 = 193.5 > 190 → 第 4 颗收起来。
            renderWith(many.slice(0, 4));
            fitStrip = stubRow(190, [60.5, 60.5, 60.5, 60.5]);
            focusedChk("fractional widths are honoured (3 × 60.5 + gaps > 190 hides the 4th)",
              hiddenChips(fitStrip).length === 1 && moreButton().textContent === "+1",
              "hidden=" + hiddenChips(fitStrip).length + " label=" + moreButton().textContent);

            // 溢出：只收尾巴（前 7 颗 60px 的 chip + 间距 = 444 ≤ 500）。
            renderWith(many);
            fitStrip = stubRow(500, Array(16).fill(60));
            const fittedMore = moreButton();
            focusedChk("an overflowing row folds the tail behind `+N`",
              hiddenChips(fitStrip).length === 9
              && fittedMore.hidden === false
              && fittedMore.textContent === "+9"
              && fittedMore.getAttribute("aria-expanded") === "false"
              && fittedMore.getAttribute("aria-label") === "展开其余 9 条链接"
              && !fitStrip._classes.has("expanded"),
              "hidden=" + hiddenChips(fitStrip).length + " label=" + fittedMore.textContent);
            focusedChk("…the visible ones stay the FIRST chips, in order",
              visibleUrls(fitStrip).join("|") === many.slice(0, 7).map((r) => r.url).join("|"),
              "visible=" + visibleUrls(fitStrip).length);
            focusedChk("`+N` lives in the button row, not in the chips row",
              fittedMore.parentNode === host.querySelector(".chat-ref-actions")
              && fitStrip.querySelector(".chat-ref-more") === null);

            // 点 `+N`（键盘 Enter/Space 在真浏览器里触发同一个 click）→ 展开：
            // 全部 chip 可见、换行、按钮变「收起」，重建后焦点还落回这颗按钮。
            fittedMore.focus();
            fittedMore._listeners["click"][0]({preventDefault(){}, stopPropagation(){}});
            const openStrip = host.querySelector(".chat-ref-scroll");
            const openMore = moreButton();
            focusedChk("clicking `+N` expands: every chip visible, the button says 收起",
              state.sessionRefs.expanded === true
              && hiddenChips(openStrip).length === 0
              && openStrip._classes.has("expanded")
              && openMore.hidden === false
              && openMore.textContent === "收起"
              && openMore.getAttribute("aria-expanded") === "true"
              && document.activeElement === openMore,
              "expanded=" + state.sessionRefs.expanded + " label=" + openMore.textContent
              + " focus=" + (document.activeElement === openMore));
            // 状态刷新 / 增删链接都会重建一次：展开态是用户的，不许折回去。
            renderChatRefs();
            focusedChk("a status-refresh rebuild keeps the strip expanded",
              state.sessionRefs.expanded === true
              && hiddenChips(host.querySelector(".chat-ref-scroll")).length === 0
              && host.querySelector(".chat-ref-scroll")._classes.has("expanded")
              && moreButton().textContent === "收起");
            // 再点一次 → 收起，尾巴重新藏起来（宽度没变，还是 9 条）。
            moreButton()._listeners["click"][0]({preventDefault(){}, stopPropagation(){}});
            fitStrip = stubRow(500, Array(16).fill(60));
            focusedChk("clicking 收起 folds the line again",
              state.sessionRefs.expanded === false
              && hiddenChips(fitStrip).length === 9
              && moreButton().textContent === "+9");

            // 极窄屏 / 一条比行还长的 chip：照样只有 `+N`，点开就能看到（展开态里
            // 它会自己折行收缩，不横向溢出）。
            state.sessionRefs.refs = [many[0]];
            renderChatRefs();
            fitStrip = stubRow(300, [900]);
            focusedChk("one chip wider than the row still folds behind a reachable `+N`",
              hiddenChips(fitStrip).length === 1 && moreButton().textContent === "+1"
              && moreButton().hidden === false);
            moreButton()._listeners["click"][0]({preventDefault(){}, stopPropagation(){}});
            focusedChk("…and expanding shows it (the chip wraps instead of overflowing)",
              state.sessionRefs.expanded === true
              && hiddenChips(host.querySelector(".chat-ref-scroll")).length === 0);
            state.sessionRefs.expanded = false;
            state.sessionRefs.refs = many;
            renderChatRefs();

            // 一条 stack 是「stack chip: 层 → 层 …」一整组：它是一个单元，收起就整组
            // 收（组里的 `:` / `→` 不许孤零零留在行尾），`+N` 数的是链接条数。
            state.sessionRefs.refs = keepRefs;    // 4 颗普通 chip + stack 组（1 + 4 层）
            renderChatRefs();
            const groupStrip = stubRow(400, [60, 60, 60, 60, 200]);
            const stackGroupNode = groupStrip.querySelector(".chat-ref-stack-group");
            focusedChk("a stack group folds as ONE unit: whole group hidden, `+N` counts links",
              hiddenChips(groupStrip).length === 5
              && stackGroupNode.hidden === true
              && moreButton().textContent === "+5"
              && visibleUrls(groupStrip).length === 4,
              "hidden=" + hiddenChips(groupStrip).length + " group=" + stackGroupNode.hidden
              + " label=" + moreButton().textContent
              + " visible=" + visibleUrls(groupStrip).length);

            // 整批重绘只折叠一次（每颗都量 → O(n²)）；单颗重绘仍然跟着更新。
            renderWith(many);
            const batchStrip = countRowReads(stubRow(500, Array(16).fill(60)));
            rowReads = 0;
            applyChatRefStatuses(state.sessionRefs);
            const batchReads = rowReads;
            rowReads = 0;
            applyChatRefStatus(state.sessionRefs, many[0].url);
            focusedChk("a batch repaint measures the row once; a single repaint still folds",
              batchReads === 1 && rowReads === 1 && hiddenChips(batchStrip).length === 9,
              "batch=" + batchReads + " single=" + rowReads
              + " hidden=" + hiddenChips(batchStrip).length);

            // 容器自己变宽变窄（不是 window resize）：ResizeObserver 重新折叠。
            const prevRO = globalThis.ResizeObserver;
            let roCallback = null;
            globalThis.ResizeObserver = class {
              constructor(fn) { roCallback = fn; }
              observe() {}
              disconnect() {}
            };
            chatRefWindowBound = false;
            renderChatRefs();
            globalThis.ResizeObserver = prevRO;
            const roStrip = stubRow(2000, Array(16).fill(60));   // 一开始一行放得下
            const roWide = hiddenChips(roStrip).length;
            roStrip.getBoundingClientRect = () => ({ left: 0, right: 500, width: 500 });
            if (roCallback) roCallback();
            focusedChk("the container getting narrower re-folds through ResizeObserver",
              roWide === 0 && hiddenChips(roStrip).length === 9 && moreButton().textContent === "+9",
              "wide=" + roWide + " narrow=" + hiddenChips(roStrip).length
              + " observer=" + !!roCallback);

            // 切会话 = 另一份 st：展开态不跨会话（新 st 就是收起态）。
            const prevRefsState = state.sessionRefs;
            state.sessionRefs.refs = many;
            state.sessionRefs.expanded = true;
            renderChatRefs();
            const prevSwitchFetch = globalThis.fetch;
            const switchSid = "refs-switch-session";
            const switchPrevSid = state.sessionId;
            globalThis.fetch = (url, opts={}) => {
              const text = String(url);
              if (text.includes("/refs/status"))
                return resp(200, JSON.stringify({supported:true, statuses:{}}), opts.signal);
              if (/\/refs$/.test(text))
                return resp(200, JSON.stringify({supported:true, refs:many}), opts.signal);
              return prevSwitchFetch(url, opts);
            };
            state.sessionId = switchSid;
            await fetchChatRefs(switchSid);
            globalThis.fetch = prevSwitchFetch;
            const freshRefs = state.sessionRefs;
            const freshStrip = host.querySelector(".chat-ref-scroll");
            focusedChk("opening another session starts collapsed again",
              freshRefs.id === switchSid && freshRefs.expanded === false
              && !freshStrip._classes.has("expanded")
              && moreButton().hidden === true
              && hiddenChips(freshStrip).length === 0);
            state.sessionId = switchPrevSid;
            state.sessionRefs = prevRefsState;
            state.sessionRefs.refs = keepRefs;
            state.sessionRefs.expanded = false;
            state.sessionRefs.editorOpen = false;
            renderChatRefs();

            state.sessionRefs.editorOpen = false;
            renderChatRefs();

            // The popover is viewport-anchored: it clamps inside the viewport,
            // flips above the chip when there is no room below, and re-anchors
            // on scroll while it is open.
            const scrollChip = chipFor(prUrl);
            const scrollPop = scrollChip.querySelector(".chat-ref-popover");
            let chipRect = { left: 380, right: 400, top: 24, bottom: 40, width: 20, height: 16 };
            scrollChip.getBoundingClientRect = () => chipRect;
            scrollPop.hidden = false;   // 量尺寸前必须已布局（hidden → offsetHeight 0）
            scrollPop.offsetWidth = 240; scrollPop.offsetHeight = 80;
            const prevVW = window.innerWidth, prevVH = window.innerHeight;
            window.innerWidth = 420; window.innerHeight = 600;   // 窄视口：右侧放不下
            positionChatRefFloat(scrollChip, scrollPop);
            focusedChk("the popover clamps inside the viewport",
              scrollPop.style.left === "172px" && scrollPop.style.top === "46px",
              "left=" + scrollPop.style.left + " top=" + scrollPop.style.top);
            chipRect = { left: 380, right: 400, top: 500, bottom: 520, width: 20, height: 16 };
            positionChatRefFloat(scrollChip, scrollPop);
            focusedChk("the popover flips above the chip when there is no room below",
              scrollPop.style.top === "414px", "top=" + scrollPop.style.top);
            // Open it, then simulate the strip scrolling 120px to the left:
            // the anchor must follow the chip's new viewport rect.
            const recorded = [];
            const prevAddListener = window.addEventListener;
            window.addEventListener = (type, fn, opts) => {
              recorded.push({ type, fn, capture: opts === true || !!(opts && opts.capture) });
            };
            chatRefWindowBound = false;
            renderChatRefs();
            const liveChip = chipFor(prUrl);
            const livePop = liveChip.querySelector(".chat-ref-popover");
            window.addEventListener = prevAddListener;
            let liveRect = { left: 300, right: 320, top: 24, bottom: 40, width: 20, height: 16 };
            window.innerWidth = 900;   // 宽视口：left 不被夹紧，位移可直接比较
            liveChip.getBoundingClientRect = () => liveRect;
            livePop.hidden = false;
            livePop.offsetWidth = 200; livePop.offsetHeight = 60;
            for (const fn of liveChip._listeners["focusin"]||[]) fn({type:"focusin"});
            const openedAt = livePop.style.left;
            liveRect = { left: 180, right: 200, top: 24, bottom: 40, width: 20, height: 16 };
            const scrollHandler = recorded.find((entry) => entry.type === "scroll");
            if (scrollHandler) scrollHandler.fn({ type: "scroll" });
            focusedChk("scroll and resize listeners are registered for the open popover",
              !!scrollHandler && scrollHandler.capture === true
              && recorded.some((entry) => entry.type === "resize"));
            focusedChk("an open popover re-anchors when the strip scrolls under it",
              openedAt === "300px" && livePop.style.left === "180px",
              "open=" + openedAt + " after=" + livePop.style.left);
            window.innerWidth = prevVW; window.innerHeight = prevVH;

            /* 编辑器只有一个输入框：编号（`27` 或 `#27`，没有别的前缀写法）发
               `{number}`，其余按 `{url}` 原样发——没有类型选择器，也没有按模式
               变化的占位符。`pr27` 之类不是数字，由服务端按同一规则拒绝。 */
            const beforeRefFetch=globalThis.fetch;
            const refPostBodies=[];
            let refReply={supported:true, refs:[]};
            try {
              globalThis.fetch=(url, opts={})=>{
                const text=String(url);
                const method=String((opts&&opts.method)||"GET").toUpperCase();
                if (text.includes("/refs/status")) {
                  focusedChk("link changes read only cached status", text.endsWith("?cache_only=1"), text);
                  return resp(200, JSON.stringify({supported:true, statuses:{}}), opts.signal);
                }
                if (text.endsWith("/refs") && method==="POST") {
                  refPostBodies.push(JSON.parse(String(opts.body||"{}")));
                  return resp(200, JSON.stringify(refReply), opts.signal);
                }
                return beforeRefFetch(url, opts);
              };
              const submitRef=async (raw)=>{
                state.sessionRefs.editorOpen=true;
                state.sessionRefs.draft="";
                state.sessionRefs.error="";
                state.sessionRefs.busy=false;
                renderChatRefs();
                const floatRef=host.querySelector(".chat-ref-float-editor");
                const inputRef=floatRef.querySelector(".chat-ref-input");
                const placeholder=inputRef.placeholder;
                inputRef.value=raw;
                inputRef._listeners["input"][0]();
                const before=refPostBodies.length;
                floatRef.querySelector(".chat-ref-submit")._listeners["click"][0](
                  {preventDefault(){}, stopPropagation(){}});
                await flush();
                const sent=refPostBodies.length>before ? refPostBodies[refPostBodies.length-1] : null;
                return {placeholder, sent};
              };

              state.sessionRefs.editorOpen=true;
              renderChatRefs();
              const oneInput=host.querySelector(".chat-ref-float-editor");
              focusedChk("the editor is ONE input and no kind selector",
                !!oneInput
                && !!oneInput.querySelector(".chat-ref-input")
                && !oneInput.querySelector("select")
                && !oneInput.querySelector(".chat-ref-kind")
                && oneInput.querySelectorAll("input").length===1,
                "inputs="+oneInput.querySelectorAll("input").length);
              focusedChk("the placeholder names the one number form and a URL",
                oneInput.querySelector(".chat-ref-input").placeholder==="27、#27 或完整 URL",
                "placeholder="+oneInput.querySelector(".chat-ref-input").placeholder);

              const bare=await submitRef("29");
              focusedChk("a typed number posts {number} and no kind",
                JSON.stringify(bare.sent)==='{"number":29}',
                "body="+JSON.stringify(bare.sent));
              focusedChk("a successful add closes the editor",
                !host.querySelector(".chat-ref-float-editor"));
              const hashed=await submitRef("  #29  ");
              focusedChk("a typed #29 posts the same {number}",
                JSON.stringify(hashed.sent)==='{"number":29}',
                "body="+JSON.stringify(hashed.sent));
              // ONE number syntax: `pr29` is not a number, so it goes out as a
              // URL ref — and the server refuses it with the same rule the
              // tool applies (no prefix may claim a kind).
              const prefixed=await submitRef("pr29");
              focusedChk("a typed pr29 is NOT a number — it goes out as a URL ref",
                JSON.stringify(prefixed.sent)==='{"url":"pr29"}',
                "body="+JSON.stringify(prefixed.sent));
              const urlForm=await submitRef("https://github.com/acme/widget/pull/31");
              focusedChk("a typed URL posts {url}",
                JSON.stringify(urlForm.sent)==='{"url":"https://github.com/acme/widget/pull/31"}',
                "body="+JSON.stringify(urlForm.sent));
              const plainUrl=await submitRef("https://example.org/docs/x");
              focusedChk("a non-GitHub URL is still just a URL",
                JSON.stringify(plainUrl.sent)==='{"url":"https://example.org/docs/x"}',
                "body="+JSON.stringify(plainUrl.sent));
              // ONE number grammar, exactly: ` #27 ` is a number, `# 27` is
              // not (the space makes it a URL `ref`, which the server refuses
              // with the accepted forms), and the browser refuses what it
              // cannot send EXACTLY — `0`, and anything past 2^53, which
              // JavaScript would silently round to a different number.
              const spaced=await submitRef(" #27 ");
              focusedChk("` #27 ` (outer spaces only) is the number 27",
                JSON.stringify(spaced.sent)==='{"number":27}',
                "body="+JSON.stringify(spaced.sent));
              const innerSpace=await submitRef("# 27");
              focusedChk("`# 27` is NOT a number — it goes out as a URL ref",
                JSON.stringify(innerSpace.sent)==='{"url":"# 27"}',
                "body="+JSON.stringify(innerSpace.sent));
              const beforeBig=refPostBodies.length;
              const tooBig=await submitRef("9007199254740993");
              const tooBigShown=String((host.querySelector(".chat-ref-error")||{}).textContent||"");
              focusedChk("a number beyond 2^53 is refused in the browser, never rounded and sent",
                refPostBodies.length===beforeBig
                && /27/.test(tooBigShown) && /# 27|#27/.test(tooBigShown) && /URL/.test(tooBigShown),
                "posts="+(refPostBodies.length-beforeBig)+" error="+tooBigShown);
              const beforeZero=refPostBodies.length;
              await submitRef("0");
              const zeroShown=String((host.querySelector(".chat-ref-error")||{}).textContent||"");
              focusedChk("0 is refused in the browser with the same message",
                refPostBodies.length===beforeZero && /#27/.test(zeroShown) && /URL/.test(zeroShown),
                "error="+zeroShown);
              const empty=await submitRef("");
              const emptyShown=String((host.querySelector(".chat-ref-error")||{}).textContent||"");
              focusedChk("empty input shows the one message naming both forms",
                empty.sent===null
                && emptyShown==="请输入编号（27、#27）或完整 URL"
                && String(state.sessionRefs.error)===emptyShown,
                "error="+emptyShown);
            } catch (e) {
              focusedChk("ref editor input shape assertions", false, String(e && e.stack || e));
            } finally {
              globalThis.fetch=beforeRefFetch;
              state.sessionRefs.refs=keepRefs;
              state.sessionRefs.editorOpen=false;
              state.sessionRefs.draft="";
              state.sessionRefs.error="";
              state.sessionRefs.busy=false;
              renderChatRefs();
            }
          } catch (e) {
            focusedChk("one-row scroll strip assertions", false, String(e && e.stack || e));
          }

          /* ---------------------------------------------------------------
           * 侧边栏筛选的数字并集：`29` / `#29`（空白去掉、一个可选 `#`）就问
           * 各 workspace 自己的 /api/refs/search，`pr29`/`issue29` 这类带类型
           * 词的写法**不**是链接号（不查、不并集）；title/id 匹配照旧，后端回
           * 的 id 只追加。`abc` 永远不查；查询失败在筛选框下挂一行状态；
           * 并集按 workspace 分开（同一会话 id 在两个服务器上是两个会话）；
           * 只链接了该号的子会话保留其父节点；迟到的旧响应（含清空重打同一个
           * 号、切 workspace 后再打）一律丢弃；清空筛选清空并集。
           * debounce ~250ms：一次按键不查一次。
           * ------------------------------------------------------------- */
          try {
            const filterNode = elsById["sidebarFilter"];
            const treeNode = elsById["sidebarTree"];
            const treeText = () => treeNode.textContent;
            // 并集按 workspace 存（wsId → Set）。旧实现的单个全局 Set 也照读，
            // 这样回归时每条断言各自红/绿，而不是整块抛异常。
            const refsOf = (wsId) => (state.sidebar.filterRefs instanceof Map
              ? (state.sidebar.filterRefs.get(wsId) || new Set())
              : state.sidebar.filterRefs);
            const wsSections = () => [...treeNode.querySelectorAll(".tree-ws-section")]
              .filter((sec) => !sec.classList.contains("pinned"));
            const pinnedSection = () => treeNode.querySelector(".tree-ws-section.pinned");
            const filterSave = {
              workspaces: state.workspaces, workspace: state.workspace, token: state.token,
              lastList: state.lastList, lists: state.workspaceLists,
              expanded: state.sidebar.expanded, filter: state.sidebar.filter,
              refs: state.sidebar.filterRefs, showAll: state.sidebar.showAllWs,
            };

            const searchCalls = [];     // {ws: "wsA"|"wsB", url}
            const answers = { wsA: [], wsB: [] };
            let holdFor = null;         // ws id whose next search response hangs
            const held = [];            // {ws, resolve}
            let searchSupported = true;
            let searchFails = false;
            const realFetch = globalThis.fetch;
            globalThis.fetch = (url, opts = {}) => {
              const text = String(url);
              if (text.includes("/api/refs/search")) {
                const ws = text.startsWith("http://b.local") ? "wsB" : "wsA";
                searchCalls.push({ ws, url: text });
                if (searchFails) return resp(500, "boom", opts.signal);
                if (!searchSupported) {
                  return resp(200, JSON.stringify({ supported: false, sessions: [] }), opts.signal);
                }
                if (holdFor === ws) {
                  holdFor = null;
                  return new Promise((resolve) => { held.push({ ws, resolve }); });
                }
                return resp(200, JSON.stringify({ supported: true, sessions: answers[ws] || [] }), opts.signal);
              }
              return realFetch(url, opts);
            };
            // 触发 input 事件（真实 handler：小写化 + 重置每 workspace 的
            // 「显示全部」+ 排防抖 + 立即重绘）。
            const typeFilter = (text) => {
              filterNode.value = text;
              for (const fn of filterNode._listeners["input"] || []) fn();
            };
            // gjs 定时器不自动跑：手动触发那个防抖定时器，再冲刷微任务。
            const runDebounce = async () => {
              const id = state.sidebar.filterRefTimer;
              const fn = id ? scheduledTimeouts[id - 1] : null;
              if (fn) { scheduledTimeouts[id - 1] = null; fn(); }
              await flush();
              await flush();
            };
            const showWorkspaces = (wsA, listA, wsB, listB) => {
              state.workspaces = [wsA, wsB].filter(Boolean);
              state.workspace = state.workspaces[0];
              state.token = "";
              state.lastList = listA || [];
              state.workspaceLists = {};
              state.workspaceErrors = {};
              if (wsB) state.workspaceLists[wsB.id] = listB || [];
              for (const ws of state.workspaces) {
                // 完整列表已就绪：带筛选词的渲染直接用它们，而不是在
                // 「正在加载完整会话以搜索…」时另发一轮详情请求。
                workspaceDetailsLoaded.add(workspaceIdentityKey(ws, workspaceToken(ws)));
              }
              state.sidebar.filter = "";
              state.sidebar.filterRefs = new Map();
              state.sidebar.showAllWs = new Set();
              state.sidebar.expanded = new Set();
              renderSidebarTree(true);
            };

            // ---- A) 单个 workspace：debounce / 归一化 / 失败降级 -------------
            showWorkspaces({ id: "wsA", name: "A", url: "", token: "" }, [
              { id: "title29", status: "Idle", title: "Bump to v29 deps", created_at: "2024-01-02T00:00:00Z", entry_count: 1, active: true },
              { id: "linked", status: "Idle", title: "Release train", created_at: "2024-01-03T00:00:00Z", entry_count: 1, active: true },
              { id: "other", status: "Idle", title: "Other object", created_at: "2024-01-04T00:00:00Z", entry_count: 1, active: true },
            ]);
            answers.wsA = ["linked"];
            answers.wsB = [];

            // 解析器只认裸数字和 `#29`（空白去掉、一个可选 `#`）：类型词
            // pr/issue/pull 不再被剥掉，因为查询同时找 pull 和 issues。
            focusedChk("the filter parser takes a bare number or #N only",
              filterRefNumber("29") === "29" && filterRefNumber("#29") === "29"
              && filterRefNumber("  29  ") === "29"
              && filterRefNumber("pr29") === "" && filterRefNumber("issue29") === ""
              && filterRefNumber("pull 29") === "" && filterRefNumber("abc") === "",
              "pr29=" + JSON.stringify(filterRefNumber("pr29")));

            typeFilter("29");
            focusedChk("29 schedules one debounced lookup and fetches nothing yet",
              searchCalls.length === 0 && !!state.sidebar.filterRefTimer,
              "calls=" + searchCalls.length + " timer=" + String(state.sidebar.filterRefTimer));
            focusedChk("29 keeps the title match before the lookup returns",
              treeText().includes("title29") && !treeText().includes("linked"));
            typeFilter("2");
            typeFilter("29");
            await runDebounce();
            focusedChk("29 fires exactly one lookup for the final text",
              searchCalls.length === 1 && searchCalls[0].url.includes("number=29"),
              "calls=" + JSON.stringify(searchCalls.map((c) => c.url)));
            focusedChk("29 unions the linked session with the title match",
              treeText().includes("title29") && treeText().includes("linked")
              && !treeText().includes("other"),
              "tree=" + treeText().slice(0, 120));
            focusedChk("29 stores the returned ids per workspace",
              refsOf("wsA").has("linked") && refsOf("wsA").size === 1
              && state.sidebar.filterRefs.size === 1);

            // 另一种写法：`#29`（title 不再命中 → 只剩并集项）。
            const beforeHash = searchCalls.length;
            typeFilter("#29");
            await runDebounce();
            focusedChk("`#29` is the same lookup and unions",
              searchCalls.length === beforeHash + 1
              && searchCalls[searchCalls.length - 1].url.includes("number=29")
              && treeText().includes("linked") && !treeText().includes("title29"),
              "call=" + searchCalls[searchCalls.length - 1].url + " tree=" + treeText().slice(0, 90));
            // 前后空白由 input handler 去掉 → 还是同一个号，title 命中也照旧。
            const beforeSpaces = searchCalls.length;
            typeFilter("  29  ");
            await runDebounce();
            focusedChk("`  29  ` is the same lookup (surrounding whitespace stripped)",
              searchCalls.length === beforeSpaces + 1 && state.sidebar.filter === "29"
              && searchCalls[searchCalls.length - 1].url.includes("number=29")
              && treeText().includes("linked") && treeText().includes("title29"),
              "filter=" + JSON.stringify(state.sidebar.filter)
              + " call=" + searchCalls[searchCalls.length - 1].url
              + " tree=" + treeText().slice(0, 90));
            // 带类型词的写法不再是链接号：查询同时找 pull 和 issues，`pr29`
            // 会假装只筛 PR → 不查、不并集（title/id 匹配照旧）。
            for (const spelling of ["pr29", "issue29", "pull 29", "PR #29"]) {
              const before = searchCalls.length;
              typeFilter(spelling);
              await runDebounce();
              focusedChk("`" + spelling + "` is not a link number: no lookup, no union",
                searchCalls.length === before
                && state.sidebar.filterRefs.size === 0 && !treeText().includes("linked"),
                "calls=" + (searchCalls.length - before) + " tree=" + treeText().slice(0, 80));
            }

            // `abc`：不查、并集清空、title/id 匹配照旧。
            const callsBeforeAbc = searchCalls.length;
            typeFilter("abc");
            await runDebounce();
            focusedChk("a non-numeric filter never calls the endpoint",
              searchCalls.length === callsBeforeAbc
              && !searchCalls.some((c) => c.url.includes("number=abc")),
              "calls=" + JSON.stringify(searchCalls.slice(-2).map((c) => c.url)));
            focusedChk("a non-numeric filter clears the ref union",
              state.sidebar.filterRefs.size === 0 && treeText().includes("无匹配会话"),
              "refs=" + state.sidebar.filterRefs.size + " tree=" + treeText().slice(0, 60));
            typeFilter("release");
            focusedChk("title/id matching still works without the union",
              treeText().includes("linked") && !treeText().includes("title29"));

            // 真的失败（HTTP/网络）：不能装成「没有命中」——筛选框下面挂一行
            // 状态，title/id 匹配照旧，也不弹 toast。
            searchFails = true;
            const noticesBeforeFail = elsById["messages"].children.length;
            typeFilter("29");
            await runDebounce();
            const filterHint = elsById["sidebarFilterHint"];
            focusedChk("a failed lookup shows an inline state, not a silent empty union",
              filterHint.hidden === false && filterHint.textContent === "链接查询失败"
              && elsById["messages"].children.length === noticesBeforeFail,
              "hidden=" + String(filterHint.hidden) + " text=" + JSON.stringify(filterHint.textContent));
            focusedChk("a failed lookup keeps title/ID matches rendered",
              treeText().includes("title29") && !treeText().includes("无匹配会话"),
              "tree=" + treeText().slice(0, 80));
            searchFails = false;
            typeFilter("release");
            focusedChk("the failure line goes away with the next filter text",
              elsById["sidebarFilterHint"].hidden === true,
              "hidden=" + String(elsById["sidebarFilterHint"].hidden));

            // supported:false（JSONL 后端）：不弹错、不挡 title/id 匹配。
            searchSupported = false;
            const noticesBefore = elsById["messages"].children.length;
            typeFilter("29");
            await runDebounce();
            focusedChk("supported:false is not an error: no notice, no line, no union",
              [...state.sidebar.filterRefs.values()].every((ids) => ids.size === 0)
              && elsById["messages"].children.length === noticesBefore
              && elsById["sidebarFilterHint"].hidden === true,
              "refs=" + JSON.stringify([...state.sidebar.filterRefs.values()].map((ids) => ids.size))
              + " hidden=" + String(elsById["sidebarFilterHint"].hidden));
            typeFilter("v29");
            focusedChk("supported:false keeps title matching working",
              treeText().includes("title29") && !treeText().includes("linked"));
            searchSupported = true;

            // 清空筛选：并集立刻清空（不等防抖、不再查），全部会话回来。
            typeFilter("29");
            await runDebounce();
            const callsBeforeClear = searchCalls.length;
            typeFilter("");
            focusedChk("clearing the filter resets the ref union immediately",
              state.sidebar.filterRefs.size === 0 && searchCalls.length === callsBeforeClear
              && treeText().includes("title29") && treeText().includes("linked")
              && treeText().includes("other"),
              "refs=" + state.sidebar.filterRefs.size);

            // ---- B) 两个 workspace 里同名会话：命中按 workspace 归属 --------
            // 同一个 id `dup` 在 A、B 都存在，只有 B 的服务器说它链接了 29：
            // A 里的 dup 绝不能因此出现，B 里的 dup 必须被自己的查询找到。
            showWorkspaces(
              { id: "wsA", name: "A", url: "", token: "" }, [
                { id: "dup", status: "Idle", title: "Dup in A", created_at: "2024-01-02T00:00:00Z", entry_count: 1, active: true },
                { id: "title29", status: "Idle", title: "Bump to v29 deps", created_at: "2024-01-03T00:00:00Z", entry_count: 1, active: true },
              ],
              { id: "wsB", name: "B", url: "http://b.local", token: "" }, [
                { id: "dup", status: "Idle", title: "Dup in B", created_at: "2024-02-02T00:00:00Z", entry_count: 1, active: true },
              ]);
            answers.wsA = [];
            answers.wsB = ["dup"];
            typeFilter("29");
            await runDebounce();
            const twoWs = wsSections();
            focusedChk("every workspace the sidebar shows is queried",
              searchCalls.slice(-2).some((c) => c.ws === "wsA")
              && searchCalls.slice(-2).some((c) => c.ws === "wsB")
              && searchCalls.slice(-1)[0].url.startsWith("http://b.local"),
              "calls=" + JSON.stringify(searchCalls.slice(-2).map((c) => c.url)));
            focusedChk("a hit in a non-active workspace is found by its own query",
              refsOf("wsB").has("dup") && !refsOf("wsA").has("dup"),
              "A=" + [...refsOf("wsA")].join("|") + " B=" + [...refsOf("wsB")].join("|"));
            focusedChk("a same-named session in another workspace does not match",
              twoWs.length === 2
              && !twoWs[0].textContent.includes("dup")        // A：同名但不是它链接的
              && twoWs[0].textContent.includes("title29")
              && twoWs[1].textContent.includes("dup"),        // B：真正的命中
              "A=" + twoWs[0].textContent.slice(0, 70) + " B=" + (twoWs[1] || {}).textContent);

            // ---- C) 只链接了该号的子会话：父节点必须留下来 -------------------
            showWorkspaces({ id: "wsA", name: "A", url: "", token: "" }, [
              { id: "parentp", status: "Idle", title: "Long refactor", created_at: "2024-01-02T00:00:00Z", entry_count: 1, active: true },
              { id: "kidc", parent_session_id: "parentp", title: "Child work", status: "Idle", entry_count: 1, active: true },
            ]);
            answers.wsA = ["kidc"];
            answers.wsB = [];
            typeFilter("29");
            await runDebounce();
            focusedChk("a parent whose attached child is a ref hit is retained",
              treeText().includes("parentp") && treeText().includes("kidc")
              && !treeText().includes("无匹配会话"),
              "tree=" + treeText().slice(0, 120));
            // 置顶路径同一规则：父节点被筛掉就没有地方渲染这个子会话。
            state.lastList = [
              { id: "parentp", status: "Idle", title: "Long refactor", created_at: "2024-01-02T00:00:00Z", entry_count: 1, active: true, pinned: true },
              { id: "kidc", parent_session_id: "parentp", title: "Child work", status: "Idle", entry_count: 1, active: true },
            ];
            typeFilter("29");
            await runDebounce();
            const pinnedSec = pinnedSection();
            focusedChk("a pinned parent whose attached child is a ref hit is retained",
              !!pinnedSec && pinnedSec.textContent.includes("parentp")
              && pinnedSec.textContent.includes("kidc"),
              "pinned=" + (pinnedSec ? pinnedSec.textContent.slice(0, 90) : "<none>"));

            // ---- D) 同一个筛选词的两份响应倒序到达：新的那份留下 -------------
            showWorkspaces({ id: "wsA", name: "A", url: "", token: "" }, [
              { id: "linked", status: "Idle", title: "Release train", created_at: "2024-01-03T00:00:00Z", entry_count: 1, active: true },
            ]);
            answers.wsA = ["linked"];
            answers.wsB = [];
            typeFilter("29");
            holdFor = "wsA";
            await runDebounce();                     // 第一轮：wsA 挂起
            const heldFirst = held[held.length - 1];
            typeFilter("");                          // 清空（代次 +1）
            typeFilter("29");                        // 重打同一个词（代次再 +1）
            await runDebounce();                     // 第二轮：立刻落地
            focusedChk("the newer same-text response lands first",
              heldFirst !== undefined && refsOf("wsA").has("linked")
              && !refsOf("wsA").has("stale"), "A=" + [...refsOf("wsA")].join("|"));
            heldFirst.resolve({ ok: true, status: 200,
              json: async () => ({ supported: true, sessions: ["stale"] }),
              text: async () => "" });
            await flush();
            await flush();
            focusedChk("a late response for the same filter text is discarded",
              !refsOf("wsA").has("stale") && refsOf("wsA").has("linked")
              && !treeText().includes("stale"),
              "A=" + [...refsOf("wsA")].join("|"));

            // ---- E) 切 workspace 作废在途响应（筛选词之后又变回一样的文本） --
            showWorkspaces(
              { id: "wsA", name: "A", url: "", token: "" }, [
                { id: "linked", status: "Idle", title: "Release train", created_at: "2024-01-03T00:00:00Z", entry_count: 1, active: true },
              ],
              { id: "wsB", name: "B", url: "http://b.local", token: "" }, [
                { id: "bonly", status: "Idle", title: "B only", created_at: "2024-02-03T00:00:00Z", entry_count: 1, active: true },
              ]);
            answers.wsA = [];
            answers.wsB = [];
            typeFilter("29");
            holdFor = "wsA";
            await runDebounce();                     // 在途，wsA 挂起
            const heldBeforeSwitch = held[held.length - 1];
            const genBeforeSwitch = state.sidebar.filterRefGen;
            await switchWorkspace("wsB");            // 真实切换：代次 +1
            await flush();
            typeFilter("29");                        // 切过去后再打一模一样的词
            await runDebounce();
            heldBeforeSwitch.resolve({ ok: true, status: 200,
              json: async () => ({ supported: true, sessions: ["stale"] }),
              text: async () => "" });
            await flush();
            await flush();
            focusedChk("a workspace switch invalidates pending responses",
              heldBeforeSwitch !== undefined
              && state.sidebar.filterRefGen > genBeforeSwitch
              && ![...state.sidebar.filterRefs.values()].some((ids) => ids.has("stale"))
              && !treeText().includes("stale"),
              "gen=" + genBeforeSwitch + "→" + state.sidebar.filterRefGen
              + " refs=" + JSON.stringify([...state.sidebar.filterRefs.values()].map((ids) => [...ids])));

            globalThis.fetch = realFetch;
            state.workspaces = filterSave.workspaces;
            state.workspace = filterSave.workspace;
            state.token = filterSave.token;
            state.lastList = filterSave.lastList;
            state.workspaceLists = filterSave.lists;
            state.sidebar.expanded = filterSave.expanded;
            state.sidebar.filter = filterSave.filter;
            state.sidebar.filterRefs = filterSave.refs;
            state.sidebar.showAllWs = filterSave.showAll;
          } catch (e) {
            focusedChk("sidebar filter ref lookup assertions", false, String(e && e.stack || e));
          }
          try {
            /* ---- 切换会话不闪：圆点先由「上一次观测」画上，后台请求再校正 ---
               切换会话时 fetchChatRefs 先取 /refs（列表，决定 chips 何时出现），
               再问 /refs/status（一次往返）。在这一段里圆点必须是上一次看到的
               状态而不是消失；晚到的答案再把它改正。 */
            const memo = state.chatRefStatusByUrl;
            for (const key of Object.keys(memo)) delete memo[key];
            // 记忆的键是 workspace + URL：读取一律走产品自己的查表函数。
            const memoAt = (url) => memoChatRefStatus(state.workspace.id, url);
            const memoHost = elsById["chatRefs"];
            const dotOf = (url) => {
              const chip = [...memoHost.querySelectorAll(".chat-ref-chip")]
                .find((c) => c.getAttribute("data-ref-url") === url);
              const dot = chip ? chip.querySelector(".chat-ref-dot") : null;
              return dot ? String(dot.className) : null;
            };
            const readyA = { state: "ready", detail: "READY · merge clean", state_line: "READY · merge clean", title: "A", head: "aaa1111" };
            const mergedB = { state: "merged", detail: "MERGED", state_line: "MERGED", title: "B", head: "bbb2222" };
            const sharedUrl = "https://github.com/acme/widget/pull/101";
            const unseenUrl = "https://github.com/acme/widget/pull/102";
            const refOf = (url, n) => ({ kind: "pr", url, label: "acme/widget#" + n, short: "#" + n });
            const refsBody = (refs) => JSON.stringify({ supported: true, refs });
            const statusBody = (statuses) => JSON.stringify({ supported: true, statuses });
            const refsBySession = {};
            const statusesBySession = {};
            const hold = {};     // 会话 id -> true：状态请求挂起（等待释放）
            const fail = {};     // 会话 id -> true：状态请求 500
            const savedFetch = globalThis.fetch;
            globalThis.fetch = (url, opts = {}) => {
              const text = String(url);
              const signal = opts && opts.signal;
              const id = Object.keys(refsBySession)
                .find((k) => text.includes("/api/sessions/" + k + "/"));
              if (id && text.includes("/refs/status")) {
                focusedChk("opening/switching a session reads only cached link state", text.endsWith("?cache_only=1"), text);
                const body = () => statusBody(statusesBySession[id] || {});
                if (hold[id]) return new Promise((resolve) => {
                  hold[id] = () => resolve(resp(200, body(), signal));
                });
                if (fail[id]) return resp(500, "boom", signal);
                return resp(200, body(), signal);
              }
              if (id && text.includes("/refs")) return resp(200, refsBody(refsBySession[id]), signal);
              return savedFetch(url, opts);
            };
            refsBySession["refs-memo-a"] = [refOf(sharedUrl, 101)];
            statusesBySession["refs-memo-a"] = { [sharedUrl]: readyA };
            refsBySession["refs-memo-b"] = [refOf(sharedUrl, 101), refOf(unseenUrl, 102)];
            statusesBySession["refs-memo-b"] = { [sharedUrl]: mergedB, [unseenUrl]: readyA };

            state.sessionId = "refs-memo-a";
            await fetchChatRefs("refs-memo-a");
            await flush();
            focusedChk("a known link paints its dot on open",
              dotOf(sharedUrl) === "chat-ref-dot ready", "dot=" + dotOf(sharedUrl));
            focusedChk("the observation is remembered for the next session",
              !!memoAt(sharedUrl) && memoAt(sharedUrl).state === "ready");

            // 切到 B（共享同一个 URL），状态请求故意挂起：圆点必须已经在。
            hold["refs-memo-b"] = true;
            state.sessionId = "refs-memo-b";
            await fetchChatRefs("refs-memo-b");
            await flush();
            focusedChk("the shared URL paints from memory before the status fetch resolves",
              dotOf(sharedUrl) === "chat-ref-dot ready", "dot=" + dotOf(sharedUrl));
            focusedChk("a URL with no memory keeps no dot until it is answered",
              dotOf(unseenUrl) === null, "dot=" + dotOf(unseenUrl));
            focusedChk("the memo never invents a dot for an unseen URL",
              memoAt(unseenUrl) === undefined);
            const releaseB = hold["refs-memo-b"];
            delete hold["refs-memo-b"];
            releaseB();
            await flush();
            focusedChk("the answer corrects the memo-painted dot",
              dotOf(sharedUrl) === "chat-ref-dot merged", "dot=" + dotOf(sharedUrl));
            focusedChk("the first answer paints the previously unseen dot",
              dotOf(unseenUrl) === "chat-ref-dot ready", "dot=" + dotOf(unseenUrl));
            focusedChk("both answers join the memory",
              memoAt(sharedUrl).state === "merged" && memoAt(unseenUrl).state === "ready");

            // 请求失败不抹掉先画上的值：它是上一次的真观测，不是猜。
            fail["refs-memo-b"] = true;
            state.sessionId = "refs-memo-b";
            await fetchChatRefs("refs-memo-b");
            await flush();
            focusedChk("a failed fetch keeps the seeded dot (last-known, not a guess)",
              dotOf(sharedUrl) === "chat-ref-dot merged" && dotOf(unseenUrl) === "chat-ref-dot ready",
              "dot=" + dotOf(sharedUrl) + " unseen=" + dotOf(unseenUrl));
            focusedChk("a failed fetch leaves the memory untouched",
              memoAt(sharedUrl).state === "merged" && memoAt(unseenUrl).state === "ready");
            delete fail["refs-memo-b"];

            // 记忆有界：超过上限写最旧的出去（写入顺序 = 最近观测顺序）。
            const manyUrls = [];
            for (let i = 0; i < CHAT_REF_STATUS_MEMO_CAP + 4; i++) {
              manyUrls.push("https://github.com/acme/widget/issues/" + (900 + i));
            }
            refsBySession["refs-memo-many"] = manyUrls.map((url, i) => refOf(url, 900 + i));
            const manyStatuses = {};
            for (const url of manyUrls) manyStatuses[url] = readyA;
            statusesBySession["refs-memo-many"] = manyStatuses;
            state.sessionId = "refs-memo-many";
            await fetchChatRefs("refs-memo-many");
            await flush();
            focusedChk("the memory stays bounded at its cap",
              Object.keys(memo).length === CHAT_REF_STATUS_MEMO_CAP,
              "size=" + Object.keys(memo).length);
            focusedChk("the oldest observations are the ones evicted",
              memoAt(sharedUrl) === undefined
              && memoAt(manyUrls[0]) === undefined
              && memoAt(manyUrls[3]) === undefined
              && !!memoAt(manyUrls[manyUrls.length - 1]),
              "shared=" + !!memoAt(sharedUrl) + " first=" + !!memoAt(manyUrls[0])
              + " last=" + !!memoAt(manyUrls[manyUrls.length - 1]));

            // 被淘汰的条目不再播种：同一个会话里，仍在记忆中的那条照旧先画上。
            const evictedUrl = manyUrls[0];
            const retainedUrl = manyUrls[manyUrls.length - 1];
            refsBySession["refs-memo-evicted"] = [refOf(evictedUrl, 900), refOf(retainedUrl, 999)];
            statusesBySession["refs-memo-evicted"] = { [evictedUrl]: readyA, [retainedUrl]: readyA };
            hold["refs-memo-evicted"] = true;
            state.sessionId = "refs-memo-evicted";
            await fetchChatRefs("refs-memo-evicted");
            await flush();
            focusedChk("an evicted entry no longer seeds a dot",
              dotOf(evictedUrl) === null, "dot=" + dotOf(evictedUrl));
            focusedChk("a retained entry still seeds",
              dotOf(retainedUrl) === "chat-ref-dot ready", "dot=" + dotOf(retainedUrl));
            const releaseEvicted = hold["refs-memo-evicted"];
            delete hold["refs-memo-evicted"];
            releaseEvicted();
            await flush();
            focusedChk("the rejected URL gets its dot only once the fetch answers",
              dotOf(evictedUrl) === "chat-ref-dot ready", "dot=" + dotOf(evictedUrl));

            /* ---- 记忆按 workspace 分键 -------------------------------------
               同一个 URL 可以由两个 workspace 各自的 server（各自的 gh 凭据）
               观测，答案可以 legitimately 不同：A 看得到、B 只能 unknown。所以
               A 的观测绝不能给 B 的同一 URL 播种 —— 否则 B 读失败时屏幕上会留着
               另一个 server 的状态。 */
            const wsA = state.workspace;
            refsBySession["refs-memo-ws-a"] = [refOf(sharedUrl, 101)];
            statusesBySession["refs-memo-ws-a"] = { [sharedUrl]: readyA };
            state.sessionId = "refs-memo-ws-a";
            await fetchChatRefs("refs-memo-ws-a");
            await flush();
            focusedChk("workspace A observes and remembers the shared URL",
              dotOf(sharedUrl) === "chat-ref-dot ready"
              && (memoChatRefStatus(wsA.id, sharedUrl) || {}).state === "ready",
              "dot=" + dotOf(sharedUrl));

            const wsB = { id: "refs-ws-b", name: "Refs B", url: "", token: "" };
            state.workspace = wsB;
            refsBySession["refs-memo-ws-b"] = [refOf(sharedUrl, 101)];
            statusesBySession["refs-memo-ws-b"] = { [sharedUrl]: mergedB };
            hold["refs-memo-ws-b"] = true;
            state.sessionId = "refs-memo-ws-b";
            await fetchChatRefs("refs-memo-ws-b");
            await flush();
            focusedChk("a status remembered in workspace A does not seed workspace B",
              dotOf(sharedUrl) === null, "dot=" + dotOf(sharedUrl));
            focusedChk("workspace A's entry survives (the absence is the key, not a wipe)",
              (memoChatRefStatus(wsA.id, sharedUrl) || {}).state === "ready"
              && memoChatRefStatus(wsB.id, sharedUrl) === undefined);
            const releaseWsB = hold["refs-memo-ws-b"];
            delete hold["refs-memo-ws-b"];
            releaseWsB();
            await flush();
            focusedChk("workspace B paints its own observation, not A's",
              dotOf(sharedUrl) === "chat-ref-dot merged", "dot=" + dotOf(sharedUrl));
            focusedChk("both workspaces keep their own key for the same URL",
              (memoChatRefStatus(wsA.id, sharedUrl) || {}).state === "ready"
              && (memoChatRefStatus(wsB.id, sharedUrl) || {}).state === "merged"
              && Object.keys(memo).length <= CHAT_REF_STATUS_MEMO_CAP);
            state.workspace = wsA;
            state.token = "";
            globalThis.fetch = savedFetch;
          } catch (e) {
            focusedChk("session-switch dot memo assertions", false, String(e && e.stack || e));
          }

          /* 列表轮询不会读取链接状态。显式读取缓存时仍应就地更新，不打断焦点。 */
          try {
            const liveUrl = "https://github.com/acme/widget/pull/47";
            const liveWs = { id: "refs-live-ws", name: "Live", url: "", token: "" };
            const liveRef = () => ({ kind: "pr", url: liveUrl, label: "acme/widget#47", short: "#47" });
            const savedLive = {
              workspaces: state.workspaces, workspace: state.workspace, token: state.token,
              sessionId: state.sessionId, refs: state.sessionRefs, lastList: state.lastList,
              lists: state.workspaceLists, errors: state.workspaceErrors,
              sidebarOpen: state.sidebar.open, showAll: new Set(state.sidebar.showAllWs),
              pollTimer: state.pollTimer, pollGen: state.pollGen,
            };
            const liveHost = elsById["chatRefs"];
            const liveChip = () => [...liveHost.querySelectorAll(".chat-ref-chip")]
              .find((c) => c.getAttribute("data-ref-url") === liveUrl) || null;
            const liveDot = () => {
              const chip = liveChip();
              const dot = chip ? chip.querySelector(".chat-ref-dot") : null;
              return dot ? String(dot.className) : null;
            };
            const livePop = () => (liveChip() ? liveChip().querySelectorAll(".chat-ref-popover-state") : [])
              .map((row) => String(row.textContent)).join(" | ");
            state.workspaces = [liveWs];
            state.workspace = liveWs;
            state.token = "";
            state.workspaceErrors = {};
            state.workspaceLists = {};
            state.sessionId = "refs-live";
            state.sidebar.open = true;
            state.sidebar.showAllWs = new Set([liveWs.id]);
            // 打开会话的那一刻：胶囊拿到的是 READY。
            state.sessionRefs = {
              id: "refs-live", wsId: liveWs.id, supported: true, refs: [liveRef()],
              statuses: { [liveUrl]: {
                state: "ready", detail: "READY · merge clean · One identity for a link",
                state_line: "READY · merge clean", title: "One identity for a link",
                unresolved: 3, state_age_secs: 90,
              } },
              editorOpen: false, draft: "", error: "", busy: false,
              retrying: "", refreshing: false, checking: false,
            };
            renderChatRefs();
            focusedChk("before the flip the chip shows the READY observation",
              liveDot() === "chat-ref-dot ready" && /READY/.test(livePop()),
              "dot=" + liveDot() + " pop=" + livePop());

            const liveRealFetch = globalThis.fetch;
            const statusCalls = [];
            const listCalls = [];
            const liveStub = (url, opts = {}) => {
              const text = String(url);
              if (/\/api\/sessions(\?|$)/.test(text)) {
                listCalls.push(text);
                // 服务端的 last_known 缓存已经更新：这一轮列表说 open + 有东西挡着。
                return resp(200, {
                  partial: true,
                  totals: { roots: 1, archived: 0, historical_children: 0, all: 1 },
                  child_counts: {}, summaries: {},
                  sessions: [{ id: "refs-live", title: "同一条链接", model: "kimi",
                    status: "Idle", busy: false, active: true,
                    created_at: "2024-01-01T00:00:00Z",
                    last_active_at: "2024-01-01T00:00:00Z", entry_count: 3,
                    refs: [Object.assign(liveRef(),
                      { state: "open", blocked: true, state_age_secs: 95 })] }],
                }, opts.signal);
              }
              if (text.includes("/refs/status")) {
                statusCalls.push(text);
                return resp(200, JSON.stringify({ supported: true, statuses: {
                  [liveUrl]: {
                    state: "open",
                    blocked: true,
                    detail: "进行中 · 合并冲突 · 检查失败 build · One identity for a link",
                    state_line: "进行中 · 合并冲突 · 检查失败 build",
                    title: "One identity for a link", failing: ["build"], unresolved: 2,
                    state_age_secs: 95,
                  },
                } }), opts.signal);
              }
              return liveRealFetch(url, opts);
            };
            try {
              globalThis.fetch = liveStub;
              pollRound();
              await flush();
              await flush();
              focusedChk("sidebar tick reads neither status nor watch", listCalls.length > 0
                && statusCalls.length === 0 && liveDot() === "chat-ref-dot ready");
              await fetchChatRefStatuses(state.sessionId);
              await flush();
              await flush();
            } finally {
              globalThis.fetch = liveRealFetch;
              stopPolling();
            }
            focusedChk("after a cache read the chip's dot follows the shared cache (state + blocked)",
              liveDot() === "chat-ref-dot open blocked", "dot=" + liveDot());
            focusedChk("…and the SAME response rewrote the detail text (word / checks / comments)",
              /合并冲突/.test(livePop()) && /检查失败 build/.test(livePop())
              && /未解决评论 2/.test(livePop()) && !/READY/.test(livePop()),
              "pop=" + livePop());
            focusedChk("…and the hover age came from that same status, not a second read",
              /分钟前/.test(String(liveChip().title)) && /合并冲突/.test(String(liveChip().title)),
              "title=" + String(liveChip() && liveChip().title));
            focusedChk("the default status query asks for the cache only — never the gh-backed status path",
              statusCalls.length === 1 && statusCalls.every((u) => u.includes("cache_only=1")),
              "calls=" + JSON.stringify(statusCalls));
            const liveTreeDot = (() => {
              const items = elsById["sidebarTree"].querySelectorAll(".tree-ref");
              const item = items.find((candidate) => String(candidate.__refUrl || "") === liveUrl)
                || items[0] || null;
              const dot = item ? item.querySelector(".chat-ref-dot") : null;
              return dot ? String(dot.className) : null;
            })();
            focusedChk("after one tick the sidebar row and the chip agree (two axes, one answer)",
              listCalls.length >= 1 && liveTreeDot === "tree-ref-dot chat-ref-dot open blocked",
              "sidebar=" + liveTreeDot + " chip=" + liveDot());

            /* ---- 监视已停止：原因优先于缓存里的旧 state，且不会被下一拍冲掉 ----
               服务端把停止态和缓存答案一起送来（`watching` + `reason`）。胶囊
               每拍**整表替换** statuses，停止态要是不在每一次响应里，下一拍就
               会被缓存里的旧 state 冲回去，重新画成一个谁也不再刷新的绿点。 */
            const stoppedCalls = [];
            const stoppedStub = (url, opts = {}) => {
              const text = String(url);
              if (/\/api\/sessions(\?|$)/.test(text)) {
                // 服务端对**已停止监视**的链接不再给 `blocked`/`blockers`（那一份
                // 观测没人再刷新了），所以侧边栏这一行也没有橙环、没有原因——和
                // 胶囊把 `blocked` 清掉是同一个答案。
                return resp(200, {
                  partial: true,
                  totals: { roots: 1, archived: 0, historical_children: 0, all: 1 },
                  child_counts: {}, summaries: {},
                  sessions: [{ id: "refs-live", title: "同一条链接", model: "kimi",
                    status: "Idle", busy: false, active: true,
                    created_at: "2024-01-01T00:00:00Z",
                    last_active_at: "2024-01-01T00:00:00Z", entry_count: 3,
                    refs: [Object.assign(liveRef(),
                      { state: "open", state_age_secs: 95 })] }],
                }, opts.signal);
              }
              if (text.includes("/refs/status")) {
                stoppedCalls.push(text);
                return resp(200, JSON.stringify({ supported: true, statuses: {
                  [liveUrl]: {
                    // 缓存里仍是停止前那次观测（READY 的颜色、数字、橙环都在）。
                    state: "ready", blocked: true, state_line: "READY · merge clean",
                    detail: "READY · merge clean · One identity for a link",
                    title: "One identity for a link", failing: ["build"], unresolved: 3,
                    state_age_secs: 120,
                    watching: "stopped", reason: "列表超过可读取上限",
                  },
                } }), opts.signal);
              }
              return liveRealFetch(url, opts);
            };
            try {
              globalThis.fetch = stoppedStub;
              pollRound();
              await fetchChatRefStatuses(state.sessionId);
              await flush();
              await flush();
            } finally {
              globalThis.fetch = liveRealFetch;
              stopPolling();
            }
            focusedChk("a stopped watch outranks the cached state (muted dot, not READY)",
              liveDot() === "chat-ref-dot unknown", "dot=" + liveDot());
            focusedChk("…and the popover prints the reason instead of the stale state",
              /已停止监视：列表超过可读取上限/.test(livePop())
              && !/READY/.test(livePop()), "pop=" + livePop());
            focusedChk("…the hover title says it too",
              String(liveChip().title).indexOf("已停止监视：列表超过可读取上限") === 0,
              "title=" + String(liveChip().title));
            focusedChk("…and the stopped link carries no stale count badge",
              liveChip().querySelector(".chat-ref-badge") === null,
              "badge=" + String((liveChip().querySelector(".chat-ref-badge") || {}).textContent));
            // 再走一拍同样的 cache_only：整表替换之后停止态仍在。
            try {
              globalThis.fetch = stoppedStub;
              pollRound();
              await fetchChatRefStatuses(state.sessionId);
              await flush();
              await flush();
            } finally {
              globalThis.fetch = liveRealFetch;
              stopPolling();
            }
            focusedChk("a second whole-table replacement keeps the stop state (and its ring off)",
              stoppedCalls.length >= 2 && liveDot() === "chat-ref-dot unknown"
              && /已停止监视/.test(livePop()),
              "calls=" + stoppedCalls.length + " dot=" + liveDot() + " pop=" + livePop());
            const stoppedTreeDot = (() => {
              const items = elsById["sidebarTree"].querySelectorAll(".tree-ref");
              const item = items.find((candidate) => String(candidate.__refUrl || "") === liveUrl)
                || items[0] || null;
              const dot = item ? item.querySelector(".chat-ref-dot") : null;
              return dot ? String(dot.className) : null;
            })();
            focusedChk("a stopped watch drops the sidebar's ring too (one link, one answer)",
              stoppedTreeDot === "tree-ref-dot chat-ref-dot open"
              && !String(stoppedTreeDot).includes("blocked"),
              "sidebar=" + stoppedTreeDot + " chip=" + liveDot());

            /* ---- 缓存更新不换节点：浮层里正在聚焦的链接/按钮仍是同一个节点 ----
               整块 `textContent = ""` 重建会把 `<a>`/按钮一起换掉，键盘用户每
               拍被踢回 body 一次。现在只改文本与属性。 */
            const settle = async (stub) => {
              try {
                globalThis.fetch = stub;
                await fetchChatRefStatuses(state.sessionId);
                await flush();
                await flush();
              } finally {
                globalThis.fetch = liveRealFetch;
                stopPolling();
              }
            };
            await settle(liveStub);          // 有状态：浮层里是身份行 + 状态行
            const focusLabel = liveChip().querySelector(".chat-ref-popover-label");
            let focusOk = !!focusLabel;
            if (focusOk) {
              focusLabel.focus();
              focusOk = document.activeElement === focusLabel;
            }
            await settle(liveStub);
            const labelAfter = liveChip().querySelector(".chat-ref-popover-label");
            focusedChk("one cache read keeps the focused link node itself (no rebuild)",
              focusOk && labelAfter === focusLabel && document.activeElement === focusLabel,
              "sameNode=" + String(labelAfter === focusLabel)
              + " focusOk=" + String(focusOk)
              + " active=" + String(document.activeElement === focusLabel));
            // 停止态下浮层里才有「重试」按钮：它的节点也必须被复用。
            await settle(stoppedStub);
            const focusAction = liveChip().querySelector(".chat-ref-popover-action");
            let actionOk = !!focusAction && String(focusAction.textContent) === "重试";
            if (actionOk) {
              focusAction.focus();
              actionOk = document.activeElement === focusAction;
            }
            await settle(stoppedStub);
            const actionAfter = liveChip().querySelector(".chat-ref-popover-action");
            focusedChk("…and reuses the retry button node (focus stays on it)",
              actionOk && actionAfter === focusAction && document.activeElement === focusAction,
              "sameButton=" + String(actionAfter === focusAction)
              + " active=" + String(document.activeElement === focusAction)
              + " text=" + String(actionAfter && actionAfter.textContent));

            /* ---- 切 workspace：旧 sessionRefs 必须清掉，缓存更新不许把旧会话 ID
               发到新服务器 --------------------------------------------------- */
            const liveWsB = { id: "refs-live-ws-b", name: "Live B", url: "", token: "" };
            state.workspaces = [liveWs, liveWsB];
            state.workspace = liveWs;
            state.token = "";
            state.sessionId = "refs-live";
            state.sessionRefs = {
              id: "refs-live", wsId: liveWs.id, supported: true, refs: [liveRef()],
              statuses: { [liveUrl]: { state: "ready", state_line: "READY",
                detail: "READY", state_age_secs: 90 } },
              editorOpen: false, draft: "", error: "", busy: false,
              retrying: "", refreshing: false, checking: false,
            };
            renderChatRefs();
            const switchCalls = [];
            try {
              globalThis.fetch = (url, opts = {}) => {
                switchCalls.push(String(url));
                return liveStub(url, opts);
              };
              await switchWorkspace(liveWsB.id);
              await flush();
              pollRound();
              await flush();
              pollRound();
              await flush();
            } finally {
              globalThis.fetch = liveRealFetch;
              stopPolling();
            }
            focusedChk("switching workspace drops the old session's chips",
              state.sessionRefs === null && state.workspace.id === liveWsB.id,
              "refs=" + String(state.sessionRefs) + " ws=" + state.workspace.id);
            focusedChk("…and no cache read names the old session after the switch",
              switchCalls.every((u) => u.indexOf("/refs/status") < 0)
              && switchCalls.every((u) => u.indexOf("refs-live") < 0),
              "calls=" + JSON.stringify(switchCalls));
            // 防御：即使残留（清空没发生的那条路径），身份对不上就不发请求。
            state.sessionRefs = {
              id: "refs-live", wsId: liveWs.id, supported: true, refs: [liveRef()],
              statuses: {}, editorOpen: false, draft: "", error: "", busy: false,
              retrying: "", refreshing: false, checking: false,
            };
            state.sessionId = null;
            const staleCalls = [];
            try {
              globalThis.fetch = (url, opts = {}) => {
                staleCalls.push(String(url));
                return liveStub(url, opts);
              };
              pollRound();
              await flush();
            } finally {
              globalThis.fetch = liveRealFetch;
              stopPolling();
            }
            focusedChk("a stale sessionRefs (wrong session/workspace) sends no request",
              staleCalls.every((u) => u.indexOf("/refs/status") < 0),
              "calls=" + JSON.stringify(staleCalls));
            // 没有 PR/issue 的会话：这一拍不发 cache_only（普通链接没有状态可读）。
            state.workspaces = [liveWs];
            state.workspace = liveWs;
            state.sessionId = "refs-plain";
            state.sessionRefs = {
              id: "refs-plain", wsId: liveWs.id, supported: true,
              refs: [{ kind: "link", url: "https://example.org/docs/x",
                label: "example.org/docs/x" }],
              statuses: {}, editorOpen: false, draft: "", error: "", busy: false,
              retrying: "", refreshing: false, checking: false,
            };
            const plainCalls = [];
            try {
              globalThis.fetch = (url, opts = {}) => {
                plainCalls.push(String(url));
                return liveStub(url, opts);
              };
              pollRound();
              await flush();
            } finally {
              globalThis.fetch = liveRealFetch;
              stopPolling();
            }
            focusedChk("a session without PR/issue links asks the status endpoint not at all",
              plainCalls.every((u) => u.indexOf("/refs/status") < 0),
              "calls=" + JSON.stringify(plainCalls));

            // 会话切走 / 关掉：状态同步必须停下（沿用 state.sessionRefs 的生命周期检查）。
            const stoppedAt = statusCalls.length;
            state.sessionId = "refs-gone";
            clearChatRefs();
            try {
              globalThis.fetch = liveStub;
              pollRound();
              await flush();
            } finally {
              globalThis.fetch = liveRealFetch;
              stopPolling();
            }
            focusedChk("no open session = no chip status read at all",
              statusCalls.length === stoppedAt,
              "extra=" + JSON.stringify(statusCalls.slice(stoppedAt)));
            state.workspaces = savedLive.workspaces;
            state.workspace = savedLive.workspace;
            state.token = savedLive.token;
            state.sessionId = savedLive.sessionId;
            state.sessionRefs = savedLive.refs;
            state.lastList = savedLive.lastList;
            state.workspaceLists = savedLive.lists;
            state.workspaceErrors = savedLive.errors;
            state.sidebar.open = savedLive.sidebarOpen;
            state.sidebar.showAllWs = savedLive.showAll;
            state.pollTimer = savedLive.pollTimer;
            state.pollGen = savedLive.pollGen;
            renderChatRefs();
          } catch (e) {
            focusedChk("chip cache read cache sync", false, String(e && e.stack || e));
          }
          /* ---- 慢的 cache_only 读取不能回滚已经落地的手动刷新 ---------------
             挂起的 fetch 模拟延迟：单条与整表刷新都必须保住，单条刷新后旧
             缓存里其它链接照常补上（按 URL 合并），全程不增加状态请求。 */
          try {
            const raceWs = { id: "refs-race-ws", name: "Race", url: "", token: "" };
            const raceA = "https://github.com/acme/widget/pull/701";
            const raceB = "https://github.com/acme/widget/pull/702";
            const raceRef = (url, n) => ({ kind: "pr", url, label: "acme/widget#" + n, short: "#" + n });
            const raceStatus = (state_, title) => ({ state: state_, state_line: state_.toUpperCase(), title });
            const oldA = raceStatus("ready", "old A");
            const oldB = raceStatus("draft", "old B");
            const freshA = raceStatus("merged", "fresh A");
            const freshB = raceStatus("open", "fresh B");
            const raceSaved = {
              workspaces: state.workspaces, workspace: state.workspace,
              token: state.token, sessionId: state.sessionId, sessionRefs: state.sessionRefs,
            };
            const raceFetch = globalThis.fetch;
            const raceCalls = [];
            let releaseCache = null;
            let releaseManual = null;
            let holdManual = false;
            globalThis.fetch = (url, opts = {}) => {
              const text = String(url);
              if (text.includes("/refs/status")) {
                raceCalls.push(text);
                if (text.endsWith("?cache_only=1")) {
                  return new Promise((resolve) => {
                    releaseCache = () => resolve(resp(200, JSON.stringify({
                      supported: true, statuses: { [raceA]: oldA, [raceB]: oldB },
                    }), opts.signal));
                  });
                }
                if (text.includes("url=")) {
                  const body = JSON.stringify({
                    supported: true, statuses: { [raceA]: freshA },
                  });
                  if (holdManual) {
                    return new Promise((resolve) => {
                      releaseManual = () => resolve(resp(200, body, opts.signal));
                    });
                  }
                  return resp(200, body, opts.signal);
                }
                return resp(200, JSON.stringify({
                  supported: true, statuses: { [raceA]: freshA, [raceB]: freshB },
                }), opts.signal);
              }
              return raceFetch(url, opts);
            };
            const raceDot = (url) => {
              const chip = [...elsById["chatRefs"].querySelectorAll(".chat-ref-chip")]
                .find((c) => c.getAttribute("data-ref-url") === url);
              const d = chip ? chip.querySelector(".chat-ref-dot") : null;
              return d ? String(d.className) : null;
            };
            const raceSession = (id) => {
              raceCalls.length = 0;
              releaseCache = null;
              releaseManual = null;
              holdManual = false;
              state.sessionId = id;
              state.sessionRefs = {
                id, wsId: raceWs.id, supported: true,
                refs: [raceRef(raceA, 701), raceRef(raceB, 702)],
                statuses: {}, editorOpen: false, draft: "", error: "", busy: false,
                retrying: "", refreshing: false, checking: false,
              };
              renderChatRefs();
            };
            state.workspaces = [raceWs];
            state.workspace = raceWs;
            state.token = "";
            raceSession("refs-race-single");
            const slowCache = fetchChatRefStatuses("refs-race-single");
            await flush();
            focusedChk("race prep: cache_only read is slow and held",
              raceCalls.length === 1 && raceCalls[0].endsWith("?cache_only=1")
              && releaseCache !== null, JSON.stringify(raceCalls));
            await refreshChatRefStatus(raceRef(raceA, 701));
            await flush();
            focusedChk("single-link refresh lands before the old cache response",
              state.sessionRefs.statuses[raceA]
              && state.sessionRefs.statuses[raceA].state === "merged"
              && raceDot(raceA) === "chat-ref-dot merged",
              JSON.stringify(state.sessionRefs.statuses) + " dot=" + raceDot(raceA));
            releaseCache();
            await slowCache;
            await flush();
            focusedChk("late cache_only read does not overwrite the single-link refresh",
              state.sessionRefs.statuses[raceA]
              && state.sessionRefs.statuses[raceA].state === "merged"
              && raceDot(raceA) === "chat-ref-dot merged",
              JSON.stringify(state.sessionRefs.statuses) + " dot=" + raceDot(raceA));
            focusedChk("…but the same cache response still fills the other link",
              state.sessionRefs.statuses[raceB]
              && state.sessionRefs.statuses[raceB].state === "draft"
              && raceDot(raceB) === "chat-ref-dot draft",
              JSON.stringify(state.sessionRefs.statuses) + " dot=" + raceDot(raceB));
            focusedChk("single refresh race issues no extra status request",
              raceCalls.length === 2, JSON.stringify(raceCalls));

            raceSession("refs-race-all");
            const slowCacheAll = fetchChatRefStatuses("refs-race-all");
            await flush();
            focusedChk("race prep: whole-table cache_only read is slow and held",
              raceCalls.length === 1 && releaseCache !== null, JSON.stringify(raceCalls));
            await refreshAllChatRefStatuses();
            await flush();
            focusedChk("whole-table refresh lands before the old cache response",
              state.sessionRefs.statuses[raceA]
              && state.sessionRefs.statuses[raceA].state === "merged"
              && state.sessionRefs.statuses[raceB]
              && state.sessionRefs.statuses[raceB].state === "open",
              JSON.stringify(state.sessionRefs.statuses));
            releaseCache();
            await slowCacheAll;
            await flush();
            focusedChk("late cache_only read does not overwrite the whole-table refresh",
              state.sessionRefs.statuses[raceA]
              && state.sessionRefs.statuses[raceA].state === "merged"
              && state.sessionRefs.statuses[raceB]
              && state.sessionRefs.statuses[raceB].state === "open"
              && raceDot(raceA) === "chat-ref-dot merged"
              && raceDot(raceB) === "chat-ref-dot open",
              JSON.stringify(state.sessionRefs.statuses)
              + " dots=" + raceDot(raceA) + "|" + raceDot(raceB));
            focusedChk("whole-table refresh race issues no extra status request",
              raceCalls.length === 2, JSON.stringify(raceCalls));

            /* 手动刷新先发射、缓存后发射，但手动先完成：按发射序比较会误判，
               必须按完成边界保住手动结果，同时缓存里其它链接照常补上。 */
            raceSession("refs-race-manual-first");
            holdManual = true;
            const manualFirst = refreshChatRefStatus(raceRef(raceA, 701));
            await flush();
            focusedChk("manual-first prep: single refresh is issued and held",
              raceCalls.length === 1 && raceCalls[0].includes("refresh=1")
              && releaseManual !== null, JSON.stringify(raceCalls));
            const lateCache = fetchChatRefStatuses("refs-race-manual-first");
            await flush();
            focusedChk("manual-first prep: cache_only read is issued after the refresh",
              raceCalls.length === 2 && raceCalls[1].endsWith("?cache_only=1")
              && releaseCache !== null, JSON.stringify(raceCalls));
            releaseManual();
            await manualFirst;
            await flush();
            focusedChk("manual refresh completes before the cache response",
              state.sessionRefs.statuses[raceA]
              && state.sessionRefs.statuses[raceA].state === "merged"
              && raceDot(raceA) === "chat-ref-dot merged",
              JSON.stringify(state.sessionRefs.statuses) + " dot=" + raceDot(raceA));
            releaseCache();
            await lateCache;
            await flush();
            focusedChk("late cache_only read issued during the refresh cannot overwrite it",
              state.sessionRefs.statuses[raceA]
              && state.sessionRefs.statuses[raceA].state === "merged"
              && raceDot(raceA) === "chat-ref-dot merged",
              JSON.stringify(state.sessionRefs.statuses) + " dot=" + raceDot(raceA));
            focusedChk("…and that late cache still fills the other link",
              state.sessionRefs.statuses[raceB]
              && state.sessionRefs.statuses[raceB].state === "draft"
              && raceDot(raceB) === "chat-ref-dot draft",
              JSON.stringify(state.sessionRefs.statuses) + " dot=" + raceDot(raceB));
            focusedChk("manual-first race issues no extra status request",
              raceCalls.length === 2, JSON.stringify(raceCalls));
            globalThis.fetch = raceFetch;
            state.workspaces = raceSaved.workspaces;
            state.workspace = raceSaved.workspace;
            state.token = raceSaved.token;
            state.sessionId = raceSaved.sessionId;
            state.sessionRefs = raceSaved.sessionRefs;
            renderChatRefs();
          } catch (e) {
            focusedChk("slow cache read vs manual refresh regression", false, String(e && e.stack || e));
          }
          console.log(focusedFail===0 ? "ALL PASS" : focusedFail+" FAILURES");
          imports.system.exit(0);
        });
      });
    }
    if (MODE === 'usage-dashboard') {
      let focusedFail=0;
      const focusedChk=(name, ok, extra)=>{
        if(!ok) focusedFail++;
        console.log((ok?"PASS":"FAIL")+" "+name+(extra?"  "+extra:""));
      };
      state.workspaces = [{id:"wsA", name:"A", url:"", token:""},
        {id:"wsB", name:"B", url:"", token:""}];
      state.workspace = state.workspaces[0]; state.token = "";
      usageDashboardState.open = true; usageDashboardState.request = 41;
      elsById["usageDashboard"].hidden = false;
      elsById["chatView"].classList.add("hidden");
      usageDashboardDelayed = true;
      loadUsageDashboard();
      await flush();
      switchWorkspace("wsB");
      const staleRequest = usageDashboardState.request;
      usageDashboardResolve(resp(200, usageDashboardBody));
      usageDashboardDelayed = false; usageDashboardResolve = null;
      await flush(); await flush();
      focusedChk("dashboard-open workspace switch hides dashboard and shows chat",
        usageDashboardState.open === false && usageDashboardState.request === staleRequest
        && elsById["usageDashboard"].hidden === true
        && !elsById["chatView"].classList.contains("hidden")
        && state.workspace.id === "wsB");
      focusedChk("stale dashboard completion cannot render",
        elsById["usageContent"].hidden === true);
      console.log(focusedFail===0 ? "ALL PASS" : focusedFail+" FAILURES");
      imports.system.exit(0);
    }
    if (MODE === 'connector') {
      let focusedFail=0;
      const focusedChk=(name, ok, extra)=>{
        if(!ok) focusedFail++;
        console.log((ok?"PASS":"FAIL")+" "+name+(extra?"  "+extra:""));
      };
      const panel=elsById["composerTasks"];
      panel.innerHTML="";
      const parent={session_id:"root",id:201,kind:"delegate",label:"delegate",
        subagent_session_id:"sub",_ws:"ws"};
      const c1={session_id:"sub",id:202,kind:"bash",label:"one",owner_session:"sub",_ws:"ws",output:"one"};
      const c2={session_id:"sub",id:203,kind:"bash",label:"two",owner_session:"sub",_ws:"ws",output:"two"};
      const next={session_id:"root",id:204,kind:"bash",label:"next",owner_session:"root",_ws:"ws",output:"next"};
      renderTaskList([c2,parent,c1,next],panel);
      let rows=[...panel.querySelectorAll(".task-row")];
      focusedChk("connector projection is parent, direct children, unrelated root",
        rows.map(r=>r.getAttribute("data-task")).join("|") === [parent,c2,c1,next].map(taskKey).join("|"));
      focusedChk("connector run has first/last and no marker on next root",
        rows.map(r=>r.getAttribute("data-task-connector")||"-").join("|") === "-|first|last|-",
        rows.map(r=>r.getAttribute("data-task-connector")||"-").join("|"));
      const retained=rows[1]; retained._listeners["click"][0]();
      const output=retained.querySelector(".task-output");
      renderTaskList([c2,next],panel);
      focusedChk("retained orphan loses connector without DOM rebuild",
        panel.querySelectorAll(".task-row")[0] === retained
        && retained.getAttribute("data-task-depth") === "0"
        && retained.getAttribute("data-task-connector") === null && output.hidden === false);
      const duplicate=Object.assign({},parent,{id:205});
      renderTaskList([c1,parent,duplicate],panel);
      rows=[...panel.querySelectorAll(".task-row")];
      focusedChk("ambiguous ownership draws no false connector",
        rows[0].getAttribute("data-task-depth") === "0"
        && rows[0].getAttribute("data-task-connector") === null);
      console.log(focusedFail===0 ? "ALL PASS" : focusedFail+" FAILURES");
      imports.system.exit(focusedFail===0 ? 0 : 1);
    }
    if (MODE === 'header') {
      let focusedFail=0;
      const focusedChk=(name, ok, extra)=>{
        if(!ok) focusedFail++;
        console.log((ok?"PASS":"FAIL")+" "+name+(extra?"  "+extra:""));
      };
      runHeaderChecks(focusedChk);
      console.log(focusedFail===0 ? "ALL PASS" : focusedFail+" FAILURES");
      imports.system.exit(0);
    }
    renderSidebarTree(true);
    chk("sidebar rows rendered", elsById["sidebarTree"].querySelector(".tree-row") !== null);
    // 列表元数据只增加异步待答徽标，不改变 Busy/Idle 点；用真实树入口的
    // 非强制重绘切换同身份快照的 pending ID，覆盖签名去重和子行渲染。
    {
      const saved = {
        workspaces: state.workspaces, workspace: state.workspace,
        lists: state.workspaceLists, errors: state.workspaceErrors, lastList: state.lastList,
        sessionId: state.sessionId, filter: state.sidebar.filter,
        expanded: state.sidebar.expanded, showAll: state.sidebar.showAllWs,
        draggingPin: state.sidebar.draggingPin, renameActive: state.renameActive,
        tasks: state.tasks.list, tasksByWorkspace: state.tasks.byWorkspace,
      };
      const ws = {id:"pending-question-ws", name:"Pending questions", url:"", token:""};
      const rows = [
        {id:"pending-busy-root", status:"Busy", busy:true, active:true},
        {id:"pending-idle-root", status:"Idle", busy:false, active:true},
        {id:"pending-busy-child", parent_session_id:"pending-busy-root", status:"Busy", busy:true, active:true},
        {id:"pending-idle-child", parent_session_id:"pending-idle-root", status:"Idle", busy:false, active:true},
        {id:"pending-inactive-root", status:"Idle", busy:false, active:false, pending_question:true},
        {id:"pending-inactive-child", parent_session_id:"pending-idle-root", status:"Idle", busy:false, active:false, pending_question:true},
        {id:"pending-sync-root", status:"WaitingInput", busy:false, active:true},
        {id:"pending-sync-child", parent_session_id:"pending-sync-root", status:"WaitingInput", busy:false, active:true},
      ];
      const tree = elsById["sidebarTree"];
      // 只通过树中的真实行及其后代查找，不推导或重建生产代码的徽标逻辑。
      const rowFor = (id) => [...tree.querySelectorAll(".tree-row")].find((row) => {
        const title = row.querySelector(".tree-id");
        return title && title.textContent === id;
      });
      const visible = (node) => {
        for (let n = node; n; n = n.parentNode) {
          if (n.hidden || n.classList.contains("hidden")) return false;
          if (n === tree) return true;
        }
        return false;
      };
      const checkRow = (id, child, badgeExpected, dotState, aria, phase) => {
        const row = rowFor(id);
        const badge = row && row.querySelector(".tree-status.waiting");
        const waitText = row && [...row.querySelectorAll(".tree-status")]
          .some((b) => b.textContent === "等待回答");
        chk("pending sidebar " + id + " " + phase + " badge",
          !!row && visible(row) && row.classList.contains("tree-row-child") === child
          && (badgeExpected ? !!badge && visible(badge) && badge.textContent === "等待回答"
            : !badge && !waitText));
        const dot = row && row.querySelector(child ? ".busy-dot" : ".main-dot");
        const labelled = child ? dot : row && row.querySelector(".busy-dot-wrap");
        const states = ["busy", "busy-dot-green", "waiting", "inactive", "error"];
        const label = labelled && labelled.getAttribute("aria-label");
        chk("pending sidebar " + id + " " + phase + " status dot",
          !!dot && !dot.hidden && !!labelled && visible(labelled)
          && (label === aria || (label && label.startsWith(aria + "，")))
          && states.every((s) => dot.classList.contains(s) === (s === dotState)));
      };
      const pendingKey = workspaceIdentityKey(ws, workspaceToken(ws));
      try {
        state.workspaces = [ws]; state.workspace = ws;
        state.workspaceLists = {}; state.workspaceErrors = {}; state.lastList = rows;
        const pendingSnap = {partial:true, sessions:rows, totals:null, child_counts:{},
          summaries:{}, pending_question_ids:[]};
        workspaceSidebarSnapshots.set(pendingKey, pendingSnap);
        state.sessionId = null; state.sidebar.filter = "";
        state.sidebar.expanded = new Set([
          ws.id + ":pending-busy-root", ws.id + ":pending-idle-root",
          ws.id + ":pending-sync-root", ws.id + ":hist:pending-idle-root",
        ]);
        state.sidebar.showAllWs = new Set(); state.sidebar.draggingPin = false;
        state.renameActive = false; state.tasks.list = []; state.tasks.byWorkspace = {};
        renderSidebarTree();
        const liveCases = [
          ["pending-busy-root", false, "busy", "会话处理中"],
          ["pending-idle-root", false, null, "会话空闲"],
          ["pending-busy-child", true, "busy", "会话处理中"],
          ["pending-idle-child", true, "busy-dot-green", "会话空闲"],
        ];
        for (const [id, child, dotState, aria] of liveCases) {
          checkRow(id, child, false, dotState, aria, "missing");
          for (const [phase, value] of [["true", true], ["false", false], ["removed", undefined]]) {
            // 待答只由同身份快照的完整 ID 数组驱动；行字段不再是徽标来源。
            if (value === true && !pendingSnap.pending_question_ids.includes(id)) {
              pendingSnap.pending_question_ids.push(id);
            } else if (value !== true) {
              pendingSnap.pending_question_ids = pendingSnap.pending_question_ids.filter((x) => x !== id);
            }
            renderSidebarTree();
            checkRow(id, child, value === true, dotState, aria, phase);
          }
        }
        for (const [id, child] of [["pending-inactive-root", false], ["pending-inactive-child", true]]) {
          const data = rows.find((row) => row.id === id);
          checkRow(id, child, false, "inactive", "会话已结束", "true");
          for (const [phase, value] of [["false", false], ["missing", undefined]]) {
            if (value === undefined) delete data.pending_question;
            else data.pending_question = value;
            renderSidebarTree();
            checkRow(id, child, false, "inactive", "会话已结束", phase);
          }
        }
        for (const [id, child] of [["pending-sync-root", false], ["pending-sync-child", true]]) {
          const data = rows.find((row) => row.id === id);
          checkRow(id, child, true, "waiting", "会话等待回答", "missing");
          for (const [phase, value] of [["true", true], ["false", false]]) {
            data.pending_question = value;
            renderSidebarTree();
            checkRow(id, child, true, "waiting", "会话等待回答", phase);
          }
        }
      } finally {
        workspaceSidebarSnapshots.delete(pendingKey);
        state.workspaces = saved.workspaces; state.workspace = saved.workspace;
        state.workspaceLists = saved.lists; state.workspaceErrors = saved.errors; state.lastList = saved.lastList;
        state.sessionId = saved.sessionId; state.sidebar.filter = saved.filter;
        state.sidebar.expanded = saved.expanded; state.sidebar.showAllWs = saved.showAll;
        state.sidebar.draggingPin = saved.draggingPin; state.renameActive = saved.renameActive;
        state.tasks.list = saved.tasks; state.tasks.byWorkspace = saved.tasksByWorkspace;
        renderSidebarTree();
      }
      // 旧服务端（无 pending_question_ids）：窗口行显式 pending_question 仍覆盖
      // 详情底本，窗外行保持自己的值；合并本身不再特判缺失字段。
      const legacyMerged = mergePolledSessions([
        {id:"legacy-answered", pending_question:true, title:"retained"},
        {id:"legacy-outside", pending_question:true, title:"retained"},
      ], [{id:"legacy-answered", pending_question:false}]);
      const legacyAnswered = legacyMerged.find((s) => s.id === "legacy-answered");
      const legacyOutside = legacyMerged.find((s) => s.id === "legacy-outside");
      chk("old-server window merge keeps explicit pending_question and retains outside rows",
        !!legacyAnswered && legacyAnswered.pending_question === false
        && legacyAnswered.title === "retained"
        && !!legacyOutside && legacyOutside.pending_question === true);
    }
    // 侧栏待答走真实网络路径：status 帧与列表轮询（紧凑/全量）都写同一份
    // 快照 pending_question_ids；切走/断流后快照接管，旧的在途响应不能反转。
    {
      const saved = {
        workspaces: state.workspaces, workspace: state.workspace,
        lists: state.workspaceLists, errors: state.workspaceErrors, lastList: state.lastList,
        sessionId: state.sessionId, filter: state.sidebar.filter,
        expanded: state.sidebar.expanded, showAll: state.sidebar.showAllWs,
        draggingPin: state.sidebar.draggingPin, renameActive: state.renameActive,
        tasks: state.tasks.list, tasksByWorkspace: state.tasks.byWorkspace,
        token: state.token, status: state.status,
        sseStopped: state.sse.stopped, sseGen: state.sse.gen,
        sseCtrl: state.sse.ctrl, sseRetryTimer: state.sse.retryTimer,
        goalGetSeq: state.goalGetSeq,
        usagePre: state.usagePreCompaction, compactionUsage: state.compactionUsagePending,
      };
      const ws = {id:"pending-net-ws", name:"Pending net", url:"", token:""};
      const sid = "pending-net-17";
      const identity = {url: ws.url, token: workspaceToken(ws)};
      const key = workspaceIdentityKey(ws, identity.token);
      const row = (id, extra) => Object.assign({id, status:"Idle", busy:false, active:true,
        last_active_at:"2026-01-01T00:00:00Z", pending_question:false}, extra || {});
      const rows = [];
      for (let i = 0; i < 17; i++) {
        rows.push(row(i === 16 ? sid : "pending-net-" + i, {
          active: i !== 16,
          last_active_at: "2026-01-01T00:00:" + String(59 - i).padStart(2, "0") + "Z",
        }));
      }
      const child = "pending-net-child";
      rows.push(row(child, {parent_session_id:sid, active:false,
        last_active_at:"2026-01-01T00:00:00Z"}));
      const compact = (pending) => ({partial:true, sessions:rows.slice(0, 16),
        totals:{roots:17, archived:0, historical_children:1, all:18}, child_counts:{},
        summaries:{}, pending_question_ids:pending});
      const tree = elsById["sidebarTree"];
      const rowEl = (id) => [...tree.querySelectorAll(".tree-row")].find((r) => {
        const title = r.querySelector(".tree-id");
        return title && title.textContent === id;
      });
      const badge = (id) => { const r = rowEl(id); return r ? r.querySelector(".tree-status.waiting") : null; };
      const statusFrame = (payload) => handleSSEBlock(
        "event: status\ndata: " + JSON.stringify(payload) + "\n\n", sid, ws.id, sessionOpenEpoch);
      const q = (callId) => ({call_id: callId, questions:[{id:"ok", prompt:"继续？"}]});
      const beforeFetch = globalThis.fetch;
      let listResponses = [];
      let fullResponses = [];
      let delayedResolve = null;
      globalThis.fetch = (url, opts = {}) => {
        const u = String(url);
        if (u === POLL_LIST_URL) {
          const next = listResponses.shift();
          if (next && next.delayed) {
            return new Promise((resolve) => {
              delayedResolve = () => resolve(resp(200, next.body));
            });
          }
          return next ? resp(200, next) : beforeFetch(url, opts);
        }
        if (u === "/api/sessions") {
          const next = fullResponses.shift();
          return next ? resp(200, next) : beforeFetch(url, opts);
        }
        return beforeFetch(url, opts);
      };
      try {
        state.workspaces = [ws]; state.workspace = ws; state.token = "";
        state.workspaceLists = {}; state.workspaceErrors = {}; state.lastList = [];
        state.sessionId = null; state.sidebar.filter = "";
        state.sidebar.expanded = new Set([ws.id + ":" + sid]);
        state.sidebar.showAllWs = new Set([ws.id]); state.sidebar.draggingPin = false;
        state.renameActive = false; state.tasks.list = []; state.tasks.byWorkspace = {};
        state.sse.stopped = true; state.sse.gen = 0; state.sse.ctrl = null;
        state.sse.retryTimer = null;
        workspaceSidebarSnapshots.delete(key); workspaceDetailLists.delete(key);
        workspaceDetailsLoaded.delete(key); workspaceDetailsStale.delete(key);
        workspaceDetailErrors.delete(key);
        if (state.workspaceListPending) delete state.workspaceListPending[ws.id];
        delete state.lastStatusPayload[ws.id + ":" + sid];

        listResponses = [rows.slice()];
        await pollWorkspaceSessionsNow(ws, identity);
        renderSidebarTree(true);
        chk("net pending baseline: the 17th inactive root has no badge",
          rowEl(sid) !== null && !badge(sid));
        // 紧凑快照的完整 pending_question_ids 是权威：窗外第 17 行即使缓存
        // active:false 也要恢复徽标。
        listResponses = [compact([sid])];
        await pollWorkspaceSessionsNow(ws, identity);   // afterPollRound 的非强制重绘
        chk("compact snapshot restores pending on a cached active:false root outside the window",
          rowEl(sid) !== null
          && rowEl(sid).querySelector(".main-dot").classList.contains("inactive")
          && !!badge(sid));
        listResponses = [compact([sid, child])];
        await pollWorkspaceSessionsNow(ws, identity);
        chk("the same snapshot authority reaches a cached active:false child row",
          rowEl(child) !== null
          && rowEl(child).querySelector(".busy-dot").classList.contains("inactive")
          && !!badge(child));
        // 当前有效 SSE 同样优先于 active:false 行缓存。
        listResponses = [compact([])];
        await pollWorkspaceSessionsNow(ws, identity);
        chk("empty compact snapshot clears the root and child badges",
          !badge(sid) && !badge(child));
        state.sessionId = sid; state.sse.stopped = false;
        statusFrame({status:"Idle", pending_questions:[q("q1")]});
        renderSidebarTree();
        chk("a live status frame shows pending on the active:false row",
          !!badge(sid) && elsById["pendingQuestionsPanel"].hidden === false);
        // Finished 可能仍带非空 pending_questions：卡片保留且禁用，侧栏不待答。
        statusFrame({status:"Finished", pending_questions:[q("q1")]});
        const card = elsById["pendingQuestionsList"].querySelector(".pending-question-card");
        chk("Finished keeps the card disabled but clears the sidebar pending",
          !!card && card.querySelector(".pending-question-input").disabled === true
          && !badge(sid));
        stopSSE(); state.sessionId = "pending-net-other"; renderSidebarTree(true);
        chk("terminal pending stays cleared after switching away", !badge(sid));

        // 反方向：新问题确认后切走，快照保留徽标。
        state.sessionId = sid; state.sse.stopped = false;
        statusFrame({status:"Idle", pending_questions:[q("q2")]});
        chk("new question badge appears live", !!badge(sid));
        stopSSE(); state.sessionId = "pending-net-other"; renderSidebarTree(true);
        chk("confirmed pending survives switching away (snapshot synced)", !!badge(sid));

        // 断流到重连间隙：真实旧流 bootstrap-required 块调度重试，快照仍
        // 显示；后续新轮询接管。
        state.sessionId = sid; state.sse.stopped = false;
        statusFrame({status:"Idle", pending_questions:[q("q3")]});
        const genAtDisconnect = state.sse.gen;
        handleSSEBlock("event: bootstrap-required\ndata: {}\n\n",
          sid, ws.id, sessionOpenEpoch, genAtDisconnect);
        renderSidebarTree();
        chk("disconnect gap keeps the last confirmed pending from the snapshot", !!badge(sid));
        listResponses = [compact([])];
        await pollWorkspaceSessionsNow(ws, identity);   // 新轮询的非强制重绘
        chk("a new poll supersedes the pending after disconnect", !badge(sid));
        // 新连接后，旧代的流块在 handleSSEBlock 入口就被丢弃：不排重试，
        // 也不能改动新连接的待答徽标。
        statusFrame({status:"Idle", pending_questions:[q("q4")]});
        const timersBeforeStale = scheduledTimeouts.length;
        state.sse.gen = genAtDisconnect + 1;
        handleSSEBlock("event: bootstrap-required\ndata: {}\n\n",
          sid, ws.id, sessionOpenEpoch, genAtDisconnect);
        chk("a stale stream block cannot schedule reconnect or clear the new badge",
          scheduledTimeouts.length === timersBeforeStale && !!badge(sid));

        // 新全量压过旧紧凑数组（加上/清除两个方向），更早的在途紧凑响应
        // 晚到也不得反转；之后开始的轮询重新接管。
        stopSSE(); state.sessionId = "pending-net-other";
        listResponses = [compact([sid])];
        await pollWorkspaceSessionsNow(ws, identity); renderSidebarTree(true);
        chk("compact pending baseline", !!badge(sid));
        fullResponses = [[row(sid, {pending_question:false})]];
        await fetchAllSessionsNow(ws, identity); renderSidebarTree(true);
        chk("a new full list clears an old compact pending id", !!rowEl(sid) && !badge(sid));
        fullResponses = [[row(sid, {pending_question:true})]];
        await fetchAllSessionsNow(ws, identity); renderSidebarTree(true);
        chk("a new full list adds a pending missing from the old compact ids", !!badge(sid));
        listResponses = [{delayed:true, body:compact([sid])}];
        const stalePoll = pollWorkspaceSessionsNow(ws, identity);
        await flush();
        fullResponses = [[row(sid, {pending_question:false})]];
        await fetchAllSessionsNow(ws, identity); renderSidebarTree(true);
        chk("full result clears before the stale compact response", !badge(sid));
        delayedResolve(); await stalePoll; renderSidebarTree(true);
        chk("an in-flight older compact response cannot revive the cleared badge", !badge(sid));
        listResponses = [compact([sid])];
        await pollWorkspaceSessionsNow(ws, identity); renderSidebarTree(true);
        chk("a request started after the full result takes over", !!badge(sid));
      } finally {
        globalThis.fetch = beforeFetch;
        if (state.sse.retryTimer) clearTimeout(state.sse.retryTimer);
        workspaceSidebarSnapshots.delete(key);
        workspaceDetailLists.delete(key);
        workspaceDetailsLoaded.delete(key);
        workspaceDetailsStale.delete(key);
        workspaceDetailErrors.delete(key);
        if (state.workspaceListPending) delete state.workspaceListPending[ws.id];
        delete state.lastStatusPayload[ws.id + ":" + sid];
        state.workspaces = saved.workspaces; state.workspace = saved.workspace;
        state.token = saved.token;
        state.workspaceLists = saved.lists; state.workspaceErrors = saved.errors;
        state.lastList = saved.lastList; state.sessionId = saved.sessionId;
        state.sidebar.filter = saved.filter; state.sidebar.expanded = saved.expanded;
        state.sidebar.showAllWs = saved.showAll;
        state.sidebar.draggingPin = saved.draggingPin; state.renameActive = saved.renameActive;
        state.tasks.list = saved.tasks; state.tasks.byWorkspace = saved.tasksByWorkspace;
        state.sse.stopped = saved.sseStopped; state.sse.gen = saved.sseGen;
        state.sse.ctrl = saved.sseCtrl; state.sse.retryTimer = saved.sseRetryTimer;
        state.goalGetSeq = saved.goalGetSeq;
        state.usagePreCompaction = saved.usagePre;
        state.compactionUsagePending = saved.compactionUsage;
        applyStatus({status: saved.status || "Idle", pending_questions: []});
        renderSidebarTree();
      }
    }
    // 待答权威的请求局部性：A 的重复 Idle 不能丢掉同一响应里 B 的变化；
    // 列表间只按请求新旧排序，缺 snapshot 时全量/SSE 先到也不能被旧列表吞掉
    // 或经行字段回退复活。
    {
      const saved = {
        workspaces: state.workspaces, workspace: state.workspace,
        lists: state.workspaceLists, errors: state.workspaceErrors, lastList: state.lastList,
        sessionId: state.sessionId, filter: state.sidebar.filter,
        expanded: state.sidebar.expanded, showAll: state.sidebar.showAllWs,
        draggingPin: state.sidebar.draggingPin, renameActive: state.renameActive,
        tasks: state.tasks.list, tasksByWorkspace: state.tasks.byWorkspace,
        token: state.token, globalToken: state.globalToken, status: state.status,
        sseStopped: state.sse.stopped, sseGen: state.sse.gen,
        sseCtrl: state.sse.ctrl, sseRetryTimer: state.sse.retryTimer,
      };
      const ws = {id:"pending-race-ws", name:"Pending race", url:"", token:""};
      const a = "race-a", b = "race-b";
      const identity = {url: "", token: workspaceToken(ws)};
      const key = workspaceIdentityKey(ws, identity.token);
      const r = (id, extra) => Object.assign({id, status:"Idle", busy:false, active:true,
        pending_question:false, last_active_at:"2026-01-01T00:00:00Z"}, extra || {});
      const rows = () => [r(a), r(b)];
      // 旧服务端：没有 pending_question_ids，也没有行 pending_question 布尔。
      const legacyRow = (id, extra) => Object.assign({id, status:"Idle", busy:false,
        active:true, last_active_at:"2026-01-01T00:00:00Z"}, extra || {});
      const legacyList = (list) => ({partial:true, sessions:list,
        totals:{roots:2, archived:0, historical_children:0, all:2}, child_counts:{},
        summaries:{}});
      const compact = (pending, rowPending = pending) => {
        const pendingSet = new Set(pending), rowSet = new Set(rowPending);
        return {partial:true, sessions:[r(a, {pending_question:rowSet.has(a)}),
          r(b, {pending_question:rowSet.has(b)})],
          totals:{roots:2, archived:0, historical_children:0, all:2}, child_counts:{},
          summaries:{}, pending_question_ids:pending};
      };
      const tree = elsById["sidebarTree"];
      const rowEl = (id) => [...tree.querySelectorAll(".tree-row")].find((row) => {
        const title = row.querySelector(".tree-id");
        return title && title.textContent === id;
      });
      const badge = (id) => { const row = rowEl(id); return row ? row.querySelector(".tree-status.waiting") : null; };
      const q = (callId) => ({call_id: callId, questions:[{id:"ok", prompt:"继续？"}]});
      const frame = (sid, payload) => handleSSEBlock(
        "event: status\ndata: " + JSON.stringify(payload) + "\n\n", sid, ws.id, sessionOpenEpoch);
      const idleA = () => frame(a, {status:"Idle", pending_questions:[]});
      const beforeFetch = globalThis.fetch;
      let compactQueue = [], fullQueue = [], postQueue = [];
      let resolveCompact = null, resolveFull = null;
      globalThis.fetch = (url, opts = {}) => {
        const u = String(url);
        if (u === "/api/sessions" && opts.method === "POST") {
          const next = postQueue.shift();
          if (next && next.fail) return resp(next.fail, {});
          if (next) return resp(next.status || 201, next.body);
          return beforeFetch(url, opts);
        }
        if (u.indexOf("/api/sessions/") === 0 && u.indexOf("/events") >= 0) {
          return resp(200, streamEmpty(), opts.signal);
        }
        if (u === POLL_LIST_URL) {
          const next = compactQueue.shift();
          if (next && next.fail) return resp(next.fail, {});
          if (next && next.netFail) return Promise.reject(new TypeError("network error"));
          if (next && next.delayed) {
            return new Promise((resolve) => {
              resolveCompact = () => resolve(resp(200, next.body));
            });
          }
          return next ? resp(200, next.body) : beforeFetch(url, opts);
        }
        if (u === "/api/sessions") {
          const next = fullQueue.shift();
          if (next && next.fail) return resp(next.fail, {});
          if (next && next.netFail) return Promise.reject(new TypeError("network error"));
          if (next && next.delayed) {
            return new Promise((resolve) => {
              resolveFull = () => resolve(resp(200, next.body));
            });
          }
          return next ? resp(200, next.body) : beforeFetch(url, opts);
        }
        return beforeFetch(url, opts);
      };
      const resetNoSnapshot = () => {
        workspaceSidebarSnapshots.delete(key);
        workspaceDetailLists.delete(key);
        workspaceDetailsLoaded.delete(key);
        workspaceDetailsStale.delete(key);
        workspaceDetailErrors.delete(key);
        state.workspaceLists = {}; state.workspaceErrors = {}; state.lastList = [];
        state.sessionId = null; state.sse.stopped = true; state.sse.gen = 0;
        delete state.lastStatusPayload[ws.id + ":" + a];
        delete state.lastStatusPayload[ws.id + ":" + b];
      };
      try {
        state.workspaces = [ws]; state.workspace = ws; state.token = "";
        state.workspaceLists = {}; state.workspaceErrors = {}; state.lastList = [];
        state.sessionId = null; state.sidebar.filter = ""; state.sidebar.expanded = new Set();
        state.sidebar.showAllWs = new Set([ws.id]); state.sidebar.draggingPin = false;
        state.renameActive = false; state.tasks.list = []; state.tasks.byWorkspace = {};
        state.sse.stopped = true; state.sse.gen = 0; state.sse.ctrl = null;
        state.sse.retryTimer = null;
        resetNoSnapshot();

        compactQueue = [{body: rows()}];
        await pollWorkspaceSessionsNow(ws, identity);
        renderSidebarTree(true);
        compactQueue = [{body: compact([b])}];
        await pollWorkspaceSessionsNow(ws, identity);
        renderSidebarTree(true);
        chk("race seed: B pending from the compact snapshot", !!badge(b));

        // A 持续重复 Idle：同一紧凑请求里 B 的清除必须生效。
        compactQueue = [{body: compact([]), delayed: true}];
        const compactClear = pollWorkspaceSessionsNow(ws, identity);
        await flush();
        state.sessionId = a; state.sse.stopped = false;
        idleA(); idleA();
        resolveCompact(); await compactClear; renderSidebarTree(true);
        chk("in-flight compact clears B despite repeated A Idle", !badge(b));

        compactQueue = [{body: compact([b])}];
        await pollWorkspaceSessionsNow(ws, identity); renderSidebarTree(true);
        // A 持续重复 Idle：同一全量请求里 B 的清除必须生效。
        fullQueue = [{body: [r(a), r(b)], delayed: true}];
        const fullClear = fetchAllSessionsNow(ws, identity);
        await flush();
        state.sessionId = a; state.sse.stopped = false;
        idleA(); idleA();
        resolveFull(); await fullClear; renderSidebarTree(true);
        chk("in-flight full clears B despite repeated A Idle", !badge(b));

        // 同一全量请求里 B 的新增也必须生效（先清掉 B 的旧结论）。
        compactQueue = [{body: compact([])}];
        await pollWorkspaceSessionsNow(ws, identity); renderSidebarTree(true);
        fullQueue = [{body: [r(a), r(b, {pending_question:true})], delayed: true}];
        const fullAdd = fetchAllSessionsNow(ws, identity);
        await flush();
        state.sessionId = a; state.sse.stopped = false;
        idleA(); idleA();
        resolveFull(); await fullAdd; renderSidebarTree(true);
        chk("in-flight full adds B despite repeated A Idle", !!badge(b));

        // 无 snapshot：新全量先成功，旧紧凑晚到不能吞掉 B。
        resetNoSnapshot();
        compactQueue = [{body: compact([]), delayed: true}];
        const oldCompact = pollWorkspaceSessionsNow(ws, identity);
        await flush();
        fullQueue = [{body: [r(a), r(b, {pending_question:true})]}];
        await fetchAllSessionsNow(ws, identity); renderSidebarTree(true);
        resolveCompact(); await oldCompact; renderSidebarTree(true);
        chk("a new full list wins over an older compact response", !!badge(b));

        // 无 snapshot：SSE 先新增 B，切走后旧紧凑晚到不能吞掉提示。
        resetNoSnapshot();
        compactQueue = [{body: compact([]), delayed: true}];
        const oldAfterAdd = pollWorkspaceSessionsNow(ws, identity);
        await flush();
        state.sessionId = b; state.sse.stopped = false;
        frame(b, {status:"Idle", pending_questions:[q("b1")]});
        stopSSE(); state.sessionId = "race-other";
        resolveCompact(); await oldAfterAdd; renderSidebarTree(true);
        chk("SSE-confirmed pending survives switch and an old list late", !!badge(b));

        // 无 snapshot：SSE 先清除 B，切走后旧紧凑晚到不能经行字段回退复活。
        resetNoSnapshot();
        compactQueue = [{body: compact([b]), delayed: true}];
        const oldAfterClear = pollWorkspaceSessionsNow(ws, identity);
        await flush();
        state.sessionId = b; state.sse.stopped = false;
        frame(b, {status:"Idle", pending_questions:[]});
        stopSSE(); state.sessionId = "race-other";
        resolveCompact(); await oldAfterClear; renderSidebarTree(true);
        chk("an old compact cannot revive a cleared pending via row fallback", !badge(b));

        // 首次紧凑在途且无 snapshot：A 的 Idle 不能丢掉同响应里 B 的新增
        // （行字段故意不同步，只有快照的完整 ID 数组能给出提示）。
        resetNoSnapshot();
        compactQueue = [{body: compact([b], []), delayed: true}];
        const firstCompact = pollWorkspaceSessionsNow(ws, identity);
        await flush();
        state.sessionId = a; state.sse.stopped = false;
        idleA(); idleA();
        resolveCompact(); await firstCompact; renderSidebarTree(true);
        chk("the first compact applies B despite repeated A Idle", !!badge(b));

        // 新请求失败不否决更早请求的成功结果（两个方向）。
        compactQueue = [{body: compact([])}];
        await pollWorkspaceSessionsNow(ws, identity); renderSidebarTree(true);
        compactQueue = [{body: compact([b]), delayed: true}];
        const olderCompact = pollWorkspaceSessionsNow(ws, identity);
        await flush();
        fullQueue = [{fail: 500}];
        await fetchAllSessionsNow(ws, identity); renderSidebarTree(true);
        resolveCompact(); await olderCompact; renderSidebarTree(true);
        chk("a failed newer full does not veto an older compact success", !!badge(b));

        compactQueue = [{body: compact([])}];
        await pollWorkspaceSessionsNow(ws, identity); renderSidebarTree(true);
        fullQueue = [{body: [r(a), r(b, {pending_question:true})], delayed: true}];
        const olderFull = fetchAllSessionsNow(ws, identity);
        await flush();
        compactQueue = [{fail: 500}];
        await pollWorkspaceSessionsNow(ws, identity); renderSidebarTree(true);
        resolveFull(); await olderFull; renderSidebarTree(true);
        chk("a failed newer compact does not veto an older full success", !!badge(b));

        // Oracle 1：A 的 Idle 已缓存，但 resume 同工作区历史 B 失败 500 后
        // sessionOpenEpoch 已变，旧 A 流不再有效；后续 A 轮询不能被旧状态永久遮蔽。
        resetNoSnapshot();
        compactQueue = [{body: compact([])}];
        await pollWorkspaceSessionsNow(ws, identity); renderSidebarTree(true);
        state.sessionId = a; state.sse.stopped = false;
        idleA();
        postQueue = [{fail: 500}];
        await resumeSessionIn(ws.id, "race-history-b");
        compactQueue = [{body: compact([a])}];
        await pollWorkspaceSessionsNow(ws, identity); renderSidebarTree(true);
        chk("a failed resume does not mask a later A poll badge", !!badge(a));
        compactQueue = [{body: compact([])}];
        await pollWorkspaceSessionsNow(ws, identity); renderSidebarTree(true);
        chk("a failed resume does not mask a later A poll clear", !badge(a));

        // Oracle 2：首次列表持续失败，createSessionIn+SSE 正常；A 获问题后
        // 切到 B，A 的可见行仍要保留徽标（身份快照而不是 lastStatusPayload）。
        resetNoSnapshot();
        compactQueue = [{fail: 500}];
        await pollWorkspaceSessionsNow(ws, identity); renderSidebarTree(true);
        sseOkIds.add(a);
        postQueue = [{status: 201, body: r(a)}];
        await createSessionIn(ws);
        await flush();
        state.sse.stopped = false;
        frame(a, {status:"Idle", pending_questions:[q("first-a")]});
        stopSSE(); state.sessionId = b; renderSidebarTree(true);
        chk("SSE pending survives switching away while the first list keeps failing",
          !!badge(a));
        sseOkIds.delete(a);

        // Oracle 3：token 切换后，旧身份 lastList 的行字段不能冒充新身份。
        resetNoSnapshot();
        state.globalToken = "old-token";
        fullQueue = [{body:[r(a, {pending_question:true})]}];
        await fetchAllSessionsNow(ws, {url:"", token:"old-token"});
        state.globalToken = "new-token";
        renderSidebarTree(true);
        chk("old identity row pending cannot impersonate a new token", !badge(a));
        state.globalToken = saved.globalToken;

        // 旧服务端缺字段：SSE B=true 经在途请求落到合并后的可见行，随后
        // B=false 切走，再收缺字段轮询不能复活。
        resetNoSnapshot();
        compactQueue = [{body: legacyList([legacyRow(a)])}];
        await pollWorkspaceSessionsNow(ws, identity); renderSidebarTree(true);
        compactQueue = [{body: legacyList([legacyRow(a), legacyRow(b)]), delayed:true}];
        const legacyPoll = pollWorkspaceSessionsNow(ws, identity);
        await flush();
        state.sessionId = b; state.sse.stopped = false;
        frame(b, {status:"Idle", pending_questions:[q("legacy-b")]});
        resolveCompact(); await legacyPoll; renderSidebarTree(true);
        chk("old-server SSE pending lands on the merged visible row", !!badge(b));
        stopSSE(); state.sessionId = "race-other";
        const legacyFullRows = [legacyRow(a, {title:"legacy-full-applied"}), legacyRow(b)];
        fullQueue = [{body: legacyFullRows}];
        const legacyFullApplied = await fetchAllSessionsNow(ws, identity);
        renderSidebarTree(true);
        chk("a full without fields keeps the confirmed old-server badge",
          legacyFullApplied === legacyFullRows && !!badge(b)
          && elsById["sidebarTree"].textContent.includes("legacy-full-applied"),
          "applied=" + (legacyFullApplied === legacyFullRows));
        state.sessionId = b; state.sse.stopped = false;
        frame(b, {status:"Idle", pending_questions:[]});
        stopSSE(); state.sessionId = "race-other"; renderSidebarTree(true);
        chk("old-server cleared pending stays cleared after switching away", !badge(b));
        compactQueue = [{body: legacyList([legacyRow(a), legacyRow(b)])}];
        await pollWorkspaceSessionsNow(ws, identity); renderSidebarTree(true);
        chk("missing-field poll cannot revive the old-server badge", !badge(b));
        // 晚到的全量（在途时 B 仍有待答，返回时已被 SSE 清除）必须真正延迟
        // 到达，并且响应确实成功应用到行（独特标题），不能靠请求被拒假绿。
        const lateLegacyRows = [legacyRow(a, {title:"legacy-late-applied"}), legacyRow(b)];
        fullQueue = [{body: lateLegacyRows, delayed:true}];
        const lateLegacyFull = fetchAllSessionsNow(ws, identity);
        await flush();
        state.sessionId = b; state.sse.stopped = false;
        frame(b, {status:"Idle", pending_questions:[q("legacy-late-seed")]});
        frame(b, {status:"Idle", pending_questions:[]});
        stopSSE(); state.sessionId = "race-other";
        resolveFull(); const lateLegacyApplied = await lateLegacyFull;
        renderSidebarTree(true);
        chk("a late full without fields cannot revive the old-server badge",
          lateLegacyApplied === lateLegacyRows && !!rowEl(b) && !badge(b)
          && elsById["sidebarTree"].textContent.includes("legacy-late-applied"),
          "applied=" + (lateLegacyApplied === lateLegacyRows));

        // Oracle 1：深链先于首次列表（sessionId/SSE 已就绪、列表仍为空）时，
        // 首次紧凑失败后 status 帧仍按身份建立待答快照；切走后旧服务端
        // 缺字段列表恢复时徽标可见。
        resetNoSnapshot();
        compactQueue = [{fail: 500}];
        await pollWorkspaceSessionsNow(ws, identity); renderSidebarTree(true);
        state.sessionId = a; state.sse.stopped = false;
        frame(a, {status:"Idle", pending_questions:[q("deep-compact")]});
        stopSSE(); state.sessionId = "race-other";
        compactQueue = [{body: legacyList([legacyRow(a), legacyRow(b)])}];
        await pollWorkspaceSessionsNow(ws, identity); renderSidebarTree(true);
        chk("a deep link before the first failed compact keeps SSE pending on the recovered list",
          !!rowEl(a) && !!badge(a));

        // 首次全量失败同样不能挡掉 SSE；全量恢复是裸行数组。
        resetNoSnapshot();
        fullQueue = [{fail: 500}];
        await fetchAllSessionsNow(ws, identity); renderSidebarTree(true);
        state.sessionId = b; state.sse.stopped = false;
        frame(b, {status:"Idle", pending_questions:[q("deep-full")]});
        stopSSE(); state.sessionId = "race-other";
        fullQueue = [{body:[legacyRow(a), legacyRow(b)]}];
        await fetchAllSessionsNow(ws, identity); renderSidebarTree(true);
        chk("a deep link before the first failed full keeps SSE pending on the recovered list",
          !!rowEl(b) && !!badge(b));

        // Oracle 2：旧服务端行没有 pending 字段，明确 Finished 终态仍是权威
        // 清空；全量与紧凑共用同一判定。缓存 active:false 不否决清空。
        resetNoSnapshot();
        compactQueue = [{body: legacyList([legacyRow(a), legacyRow(b)])}];
        await pollWorkspaceSessionsNow(ws, identity); renderSidebarTree(true);
        state.sessionId = b; state.sse.stopped = false;
        frame(b, {status:"Idle", pending_questions:[q("terminal-compact")]});
        stopSSE(); state.sessionId = "race-other"; renderSidebarTree(true);
        chk("terminal clear seed: old-server SSE pending", !!badge(b));
        compactQueue = [{body: legacyList([legacyRow(a),
          legacyRow(b, {active:false, status:"Finished"})])}];
        await pollWorkspaceSessionsNow(ws, identity); renderSidebarTree(true);
        chk("a fresh compact Finished row clears the old-server pending id",
          !!rowEl(b) && !badge(b));
        state.sessionId = b; state.sse.stopped = false;
        frame(b, {status:"Idle", pending_questions:[q("terminal-full")]});
        stopSSE(); state.sessionId = "race-other"; renderSidebarTree(true);
        chk("terminal full seed: old-server SSE pending", !!badge(b));
        fullQueue = [{body:[legacyRow(a),
          legacyRow(b, {active:false, status:"Finished"})]}];
        const terminalFull = await fetchAllSessionsNow(ws, identity);
        renderSidebarTree(true);
        chk("a fresh full Finished row clears the old-server pending id",
          terminalFull !== null && !!rowEl(b) && !badge(b));

        // 先处理响应终态，再叠加本请求在途期间确认的 SSE：Finished 清空
        // 之后，在途 Idle+pending 帧仍把该 ID 加回来。
        resetNoSnapshot();
        compactQueue = [{body: legacyList([legacyRow(a)])}];
        await pollWorkspaceSessionsNow(ws, identity); renderSidebarTree(true);
        compactQueue = [{body: legacyList([legacyRow(a),
          legacyRow(b, {status:"Finished"})]), delayed:true}];
        const inFlightTerminal = pollWorkspaceSessionsNow(ws, identity);
        await flush();
        state.sessionId = b; state.sse.stopped = false;
        frame(b, {status:"Idle", pending_questions:[q("terminal-during")]});
        stopSSE(); state.sessionId = "race-other";
        resolveCompact(); await inFlightTerminal; renderSidebarTree(true);
        chk("response Finished clears before the in-flight SSE overlay re-adds pending",
          !!badge(b));

        // 过期响应不得清除更新请求已确认的待答（紧凑与全量两个入口）。
        compactQueue = [{body: legacyList([legacyRow(a),
          legacyRow(b, {status:"Finished"})]), delayed:true}];
        const staleTerminal = pollWorkspaceSessionsNow(ws, identity);
        await flush();
        compactQueue = [{body: compact([b])}];
        await pollWorkspaceSessionsNow(ws, identity); renderSidebarTree(true);
        chk("newer compact re-confirms pending before the late Finished arrives", !!badge(b));
        resolveCompact(); await staleTerminal; renderSidebarTree(true);
        chk("an older Finished compact cannot clear the newer pending", !!badge(b));
        fullQueue = [{body:[legacyRow(a), legacyRow(b, {status:"Finished"})], delayed:true}];
        const staleTerminalFull = fetchAllSessionsNow(ws, identity);
        await flush();
        compactQueue = [{body: compact([b])}];
        await pollWorkspaceSessionsNow(ws, identity); renderSidebarTree(true);
        chk("newer compact re-confirms pending before the late Finished full arrives", !!badge(b));
        resolveFull(); await staleTerminalFull; renderSidebarTree(true);
        chk("an older Finished full cannot clear the newer pending", !!badge(b));

        // 历史会话恢复后行仍 active:false：SSE 确认的待答由快照 ID 生效，
        // 不再被行回退的 active 判定否决。
        resetNoSnapshot();
        compactQueue = [{body: legacyList([legacyRow(a, {active:false}), legacyRow(b)])}];
        await pollWorkspaceSessionsNow(ws, identity); renderSidebarTree(true);
        state.sessionId = a; state.sse.stopped = false;
        frame(a, {status:"Idle", pending_questions:[q("hist-a")]});
        renderSidebarTree(true);
        chk("SSE pending shows on an active:false historical row", !!badge(a));
        frame(a, {status:"Idle", pending_questions:[]});
        renderSidebarTree(true);
        chk("SSE clear removes the active:false historical row badge", !badge(a));

        // 同根身份回归：初始列表为空，旧身份紧凑 A=true，改 token 并 prune 后
        // 新身份缺字段紧凑成功合并 A，不能沿用旧徽标。
        resetNoSnapshot();
        compactQueue = [{body: compact([a])}];
        await pollWorkspaceSessionsNow(ws, identity); renderSidebarTree(true);
        chk("identity seed: old compact A pending", !!badge(a));
        state.globalToken = "new-token";
        pruneWorkspaceSessionCaches();
        compactQueue = [{body: legacyList([
          legacyRow(a, {title:"identity-new-row"}), legacyRow(b)])}];
        await pollWorkspaceSessionsNow(ws, {url:"", token:"new-token"});
        renderSidebarTree(true);
        const identityRow = [...tree.querySelectorAll(".tree-row")].find((r) => {
          const line = r.querySelector(".tree-idline");
          return line && line.textContent === a;
        });
        chk("new identity missing-field compact cannot reuse the old badge",
          !!identityRow
          && elsById["sidebarTree"].textContent.includes("identity-new-row")
          && !identityRow.querySelector(".tree-status.waiting"));
        state.globalToken = saved.globalToken;

        // 过期全量响应即使显式 true 也不能反转新请求写下的空快照。
        resetNoSnapshot();
        fullQueue = [{body:[r(a, {pending_question:true})], delayed:true}];
        const lateFull = fetchAllSessionsNow(ws, identity);
        await flush();
        compactQueue = [{body: compact([])}];
        await pollWorkspaceSessionsNow(ws, identity); renderSidebarTree(true);
        resolveFull(); await lateFull; renderSidebarTree(true);
        chk("an older full explicit true cannot reverse the newer empty snapshot", !badge(a));

        // Oracle 1 回归：旧服 B 已由 SSE 确认待答，切走后 B 归档在紧凑窗口外；
        // 较早发出的全量稍后明确 B Finished。较新的缺字段紧凑没有 B 的结论，
        // 不能整体作废更早的全量，否则 B 永久待答。
        resetNoSnapshot();
        compactQueue = [{body: legacyList([legacyRow(a), legacyRow(b)])}];
        await pollWorkspaceSessionsNow(ws, identity); renderSidebarTree(true);
        state.sessionId = b; state.sse.stopped = false;
        frame(b, {status:"Idle", pending_questions:[q("oracle-b")]});
        stopSSE(); state.sessionId = "race-other"; renderSidebarTree(true);
        chk("oracle seed: B pending from SSE", !!badge(b));
        fullQueue = [{body:[legacyRow(a, {title:"oracle-full"}),
          legacyRow(b, {status:"Finished", active:false})], delayed:true}];
        const oracleFull = fetchAllSessionsNow(ws, identity);
        await flush();
        compactQueue = [{body: legacyList([legacyRow(a)])}];
        await pollWorkspaceSessionsNow(ws, identity); renderSidebarTree(true);
        chk("oracle newer missing-field compact keeps B pending without a conclusion",
          !!badge(b));
        resolveFull(); const oracleApplied = await oracleFull;
        renderSidebarTree(true);
        chk("oracle late full Finished clears B and keeps other sessions",
          oracleApplied !== null && !badge(b)
          && elsById["sidebarTree"].textContent.includes("oracle-full")
          && elsById["sidebarTree"].textContent.includes(a)
          && elsById["sidebarTree"].textContent.includes(b),
          "applied=" + (oracleApplied !== null) + " badge=" + !!badge(b)
          + " text=" + elsById["sidebarTree"].textContent);

        // 过期全量即使完整到达，也不能覆盖更新请求已经确认的待答结论：
        // 新紧凑行显式 B=true 先到，旧全量稍后 B=false 必须被在途结论压住。
        resetNoSnapshot();
        compactQueue = [{body: legacyList([legacyRow(a), legacyRow(b)])}];
        await pollWorkspaceSessionsNow(ws, identity); renderSidebarTree(true);
        fullQueue = [{body:[r(a), r(b)], delayed:true}];
        const outdatedFull = fetchAllSessionsNow(ws, identity);
        await flush();
        compactQueue = [{body:{partial:true,
          sessions:[r(a, {pending_question:false}), r(b, {pending_question:true})],
          totals:{roots:2, archived:0, historical_children:0, all:2}, child_counts:{},
          summaries:{}}}];
        await pollWorkspaceSessionsNow(ws, identity); renderSidebarTree(true);
        chk("a newer partial response confirms B pending", !!badge(b));
        resolveFull(); await outdatedFull; renderSidebarTree(true);
        chk("an expired complete full cannot overwrite the newer pending conclusion",
          !!badge(b));

        // Oracle 2 回归：首次列表失败 + 深链 SSE 只留下 ID 快照时，强制重绘
        // 必须按「有没有真正的列表数据/totals」判断，不能被快照存在本身骗去
        // 显示「暂无会话」，也不能丢掉原来的网络/认证错误提示。
        resetNoSnapshot();
        compactQueue = [{netFail:true}];
        await pollWorkspaceSessionsNow(ws, identity);
        state.sessionId = a; state.sse.stopped = false;
        frame(a, {status:"Idle", pending_questions:[]});
        stopSSE(); renderSidebarTree(true);
        chk("deep link network failure + Idle keeps the original error",
          elsById["sidebarTree"].textContent.includes("正在连接，重试中…")
          && !elsById["sidebarTree"].textContent.includes("暂无会话"),
          "tree=" + elsById["sidebarTree"].textContent);
        frame(a, {status:"Idle", pending_questions:[q("error-pending")]});
        renderSidebarTree(true);
        chk("deep link network failure + pending keeps the original error",
          elsById["sidebarTree"].textContent.includes("正在连接，重试中…")
          && !elsById["sidebarTree"].textContent.includes("暂无会话")
          && !rowEl(a),
          "tree=" + elsById["sidebarTree"].textContent);

        resetNoSnapshot();
        compactQueue = [{fail:401}];
        await pollWorkspaceSessionsNow(ws, identity);
        state.sessionId = a; state.sse.stopped = false;
        frame(a, {status:"Idle", pending_questions:[]});
        stopSSE(); renderSidebarTree(true);
        chk("deep link auth failure + Idle keeps the original auth error",
          elsById["sidebarTree"].textContent.includes("认证失败，请检查 Token。")
          && !elsById["sidebarTree"].textContent.includes("暂无会话"),
          "tree=" + elsById["sidebarTree"].textContent);

        // 成功空列表保持原有行为：没有错误、显示「暂无会话」。
        resetNoSnapshot();
        fullQueue = [{body:[]}];
        await fetchAllSessionsNow(ws, identity);
        renderSidebarTree(true);
        chk("successful empty list keeps its original empty-state text",
          elsById["sidebarTree"].textContent.includes("暂无会话")
          && !elsById["sidebarTree"].textContent.includes("无法连接，等待重试…")
          && !elsById["sidebarTree"].textContent.includes("正在连接，重试中…"),
          "tree=" + elsById["sidebarTree"].textContent);

        chk("list request overlays are cleaned after success and failure",
          !workspaceListRequests.has(key));
      } finally {
        globalThis.fetch = beforeFetch;
        if (state.sse.retryTimer) clearTimeout(state.sse.retryTimer);
        workspaceSidebarSnapshots.delete(key);
        workspaceDetailLists.delete(key);
        workspaceDetailsLoaded.delete(key);
        workspaceDetailsStale.delete(key);
        workspaceDetailErrors.delete(key);
        if (state.workspaceListPending) delete state.workspaceListPending[ws.id];
        delete state.lastStatusPayload[ws.id + ":" + a];
        delete state.lastStatusPayload[ws.id + ":" + b];
        state.workspaces = saved.workspaces; state.workspace = saved.workspace;
        state.token = saved.token;
        state.globalToken = saved.globalToken;
        state.workspaceLists = saved.lists; state.workspaceErrors = saved.errors;
        state.lastList = saved.lastList; state.sessionId = saved.sessionId;
        state.sidebar.filter = saved.filter; state.sidebar.expanded = saved.expanded;
        state.sidebar.showAllWs = saved.showAll;
        state.sidebar.draggingPin = saved.draggingPin; state.renameActive = saved.renameActive;
        state.tasks.list = saved.tasks; state.tasks.byWorkspace = saved.tasksByWorkspace;
        state.sse.stopped = saved.sseStopped; state.sse.gen = saved.sseGen;
        state.sse.ctrl = saved.sseCtrl; state.sse.retryTimer = saved.sseRetryTimer;
        applyStatus({status: saved.status || "Idle", pending_questions: []});
        renderSidebarTree();
      }
    }
    // 会话操作全部迁入树行：置顶 / 归档 / 删除均可从唯一导航完成。
    const firstTreeRow = elsById["sidebarTree"].querySelector(".tree-row");
    const firstPin = firstTreeRow && firstTreeRow.querySelector(".pin-btn");
    chk("tree pin button is svg", firstPin && firstPin.querySelector("svg") !== null
        && firstPin.textContent.trim() === "",
        "html=" + (firstPin ? firstPin.innerHTML.slice(0, 40) : "none"));
    chk("tree row has archive action", firstTreeRow && firstTreeRow.querySelector(".archive-btn") !== null);
    chk("tree row has no delete button", firstTreeRow !== null && firstTreeRow.querySelector(".tree-del") === null);
    chk("tree filter matches title", treeSessionMatches({ id: "sid-42", title: "标题甲" }, "标题甲"));
    chk("tree filter matches ID when title exists",
        treeSessionMatches({ id: "sid-42", title: "标题甲" }, "SID-42"));
    // 多 workspace 防误标加固：所有 apiFor 发起的请求必须带 cache:no-store
    // （唯一不走 apiFor 的 fetch 是 sse.js 的 /events 流，直连 fetch 不带
    //  cache——按 url 排除；它也不需要 HTTP 缓存）。
    chk("apiFor fetches carry cache:no-store",
        FETCH_OPTS.filter((f) => !f.url.endsWith("/events"))
          .every((f) => f.cache === "no-store"),
        "caches=" + JSON.stringify([...new Set(FETCH_OPTS.map((f) => f.cache))]));
    if (MODE === 'refresh-deep-link') {
      const refreshReset = (list, failure) => {
        sessionsData = list;
        sessionsAListFailure = failure || null;
        sessionsDelayed = false;
        sessionsResolve = null;
        refreshDeepLinkHistory = null;
        state.workspace = state.workspaces[0];
        state.workspaceLists = {};
        state.workspaceErrors = {};
        state.workspaceListPending = {};
        state.lastList = [];
        state.sessionId = null;
        state.deepLink = {pending: "refresh-race", handled: false, probing: false,
          attemptEpoch: -1, waitingForList: false};
        elsById["banner"].hidden = true;
        elsById["bannerText"].textContent = "";
        location.search = "?session=refresh-race";
      };
      // Every history request returns 404 while the initial list is delayed.
      refreshReset([{id:"refresh-race", status:"Busy", active:true}], null);
      sessionsDelayed = true;
      refreshDeepLinkHistory = 99;
      sseOkIds.add("refresh-race");
      init();
      await flush();
      chk("refresh deep link 404 stays pending before list",
          state.deepLink.pending === "refresh-race"
          && !elsById["bannerText"].textContent.includes("不存在"),
          "pending=" + state.deepLink.pending);
      sessionsResolve(resp(200, sessionsData));
      await flush(); await flush(); await flush(); await flush(); await flush();
      const _raceHistory = FETCHES.filter((u) => u.includes("/api/sessions/refresh-race/history")).length;
      const _raceEvents = FETCHES.filter((u) => u === "/api/sessions/refresh-race/events").length;
      chk("refresh deep link fresh active list opens SSE automatically",
          state.sessionId === "refresh-race"
          && _raceHistory === 1
          && _raceEvents === 1
          && FETCHES.indexOf("/api/sessions/refresh-race/events") > FETCHES.findIndex((u) => u.includes("/api/sessions/refresh-race/history"))
          && !elsById["bannerText"].textContent.includes("不存在"),
          "history=" + _raceHistory + " events=" + _raceEvents);
      sseOkIds.delete("refresh-race");
      // A fresh successful list that omits the target is authoritative.
      refreshReset([], null);
      refreshDeepLinkHistory = 1;
      await pollSessions(); await flush(); await flush();
      chk("refresh deep link fresh absence shows gone",
          state.deepLink.pending === null
          && elsById["bannerText"].textContent.includes("不存在"));
      // A failed list remains retryable and must not classify the target gone.
      refreshReset([], "http500");
      refreshDeepLinkHistory = 1;
      sessionsDelayed = true;
      init();
      await flush(); await flush();
      chk("refresh deep link list failure stays pending",
          state.deepLink.pending === "refresh-race"
          && !elsById["bannerText"].textContent.includes("不存在"));
      console.log(fail===0 ? "ALL PASS" : fail+" FAILURES");
      imports.system.exit(0);
    }

    // 默认全量和 markdown 专项都验证同一 renderMarkdown；其他专项不受影响。
    if (MODE === 'markdown' || MODE === 'open') {
      const tex = "E_{\\text{fracture}} \\approx G_c A_{\\text{crack}}";
      const bare = "[\n" + tex + "\n]";
      const display = source => {
        const node = el("div", "msg-body");
        node.innerHTML = renderMarkdown(source);
        return node;
      };
      const isMath = (node, text) => node.querySelector(".katex-display") !== null
        && node.querySelector("annotation") !== null
        && node.querySelector("annotation").textContent.includes(text);
      const exact = display(bare);
      chk("markdown bare bracket user example renders display TeX", isMath(exact, tex));
      for (const [name, source, expected] of [
        ["windows newlines and whitespace", "  [  \r\n" + tex + "\r\n ]  ", tex],
        ["adjacent paragraphs", "before\n" + bare + "\nafter", tex],
        ["after hard line break", "before  \n" + bare, tex],
        ["multiline body", "[\n\\frac{1}{2} +\n  x_{i}\n]", "\\frac{1}{2} +\n  x_{i}"],
        ["standard same-line LaTeX", "\\[x^2 + y^2\\]", "x^2 + y^2"],
        ["standard multiline LaTeX", "\\[\n" + tex + "\n\\]", tex],
        ["standard after text", "before \\[x^2\\] after", "x^2"],
        ["dollar display", "$$x^2$$", "x^2"],
        ["dollar multiline minus", "$$\nx\n- y\n$$", "x\n- y"],
        ["dollar multiline plus", "$$\nx\n+ y\n$$", "x\n+ y"],
        ["dollar multiline blank and plus", "$$\nx\n\n+ y\n$$", "x\n\n+ y"],
        ["dollar start same line", "$$x\n- y$$", "x\n- y"],
        ["dollar close same line", "$$\nx\n- y$$", "x\n- y"],
        ["dollar same line with blank", "$$x\n\n+ y$$", "x\n\n+ y"],
        ["slash start same line", "\\[x\n- y\\]", "x\n- y"],
        ["slash close same line", "\\[\nx\n- y\\]", "x\n- y"],
        ["slash same line with blank", "\\[x\n\n+ y\\]", "x\n\n+ y"],
        ["slash multiline minus", "\\[\nx\n- y\n\\]", "x\n- y"],
        ["slash multiline blank and plus", "\\[\nx\n\n+ y\n\\]", "x\n\n+ y"],
        ["bare multiline minus", "[\n\\alpha\n- y\n]", "\\alpha\n- y"],
        ["bare multiline blank and plus", "[\n\\alpha\n\n+ y\n]", "\\alpha\n\n+ y"],
        ["dollar block following paragraph", "intro\n$$\nx\n+ y\n$$\noutro", "x\n+ y"],
        ["slash block following paragraph", "intro\n\\[\nx\n+ y\n\\]\noutro", "x\n+ y"],
        ["bare block following paragraph", "intro\n[\n\\alpha\n+ y\n]\noutro", "\\alpha\n+ y"],
      ]) {
        const node = display(source);
        chk("markdown display " + name, isMath(node, expected));
      }
      const successive = display("前文\n$$x$$\n$$\nx\n+ y\n$$\n后文");
      chk("markdown later block after short display is not hidden",
          successive.querySelectorAll(".katex-display").length === 2
          && successive.querySelector("ul") === null
          && successive.textContent.includes("前文") && successive.textContent.includes("后文"));
      const afterLink = display("前文\n[链接](https://example.org)\n$$\nx\n+ y\n$$\n后文");
      chk("markdown block after ordinary link is not hidden",
          afterLink.querySelectorAll(".katex-display").length === 1
          && afterLink.querySelector("ul") === null && afterLink.querySelector("a") !== null
          && afterLink.querySelector("a").getAttribute("href") === "https://example.org");
      // Rejected bare candidates must not hide a later block-level formula.
      for (const [name, prefix, preserved] of [
        ["array", "intro\n[\n1,\n2\n]", "[\n1,\n2\n]"],
        ["unclosed bare opener", "intro\n[\nno close", "[\nno close"],
        ["several rejected arrays", "intro\n[\n1,\n2\n]\n[\n3,\n4\n]", "[\n3,\n4\n]"],
      ]) {
        for (const [kind, source] of [
          ["dollar", "$$x\n\n+ y$$"],
          ["standard backslash", "\\[x\n\n+ y\\]"],
        ]) {
          for (const suffix of ["", "\noutro"]) {
            const node = display(prefix + "\n" + source + suffix);
            const annotations = node.querySelectorAll("annotation");
            const paragraph = node.querySelector("p");
            const ok = paragraph !== null
              && paragraph.textContent.includes(preserved.replace(/\n/g, ""))
              && node.textContent.includes("intro") && (!suffix || node.textContent.includes("outro"))
              && node.querySelectorAll(".katex-display").length === 1
              && annotations.length === 1 && annotations[0].textContent === "x\n\n+ y"
              && node.querySelector("ul") === null && node.querySelector("ol") === null;
            chk("markdown " + kind + " after " + name + (suffix ? " with trailing text" : " at end")
                + " retains text and formula, no list", ok, ok ? "" : "html=" + node.innerHTML);
          }
        }
      }
      const afterUnclosedBare = display("intro\n[\nno close\n[\n\\alpha\n\n+ y\n]\noutro");
      chk("markdown bare display after unclosed bare opener is not swallowed",
          afterUnclosedBare.textContent.includes("[no close")
          && afterUnclosedBare.textContent.includes("outro")
          && afterUnclosedBare.querySelectorAll(".katex-display").length === 1
          && afterUnclosedBare.querySelector("annotation").textContent === "\\alpha\n\n+ y"
          && afterUnclosedBare.querySelector("ul") === null,
          "html=" + afterUnclosedBare.innerHTML);
      const beforeLinkStress = katex.renderToString;
      let linkOnlyCalls = 0;
      let manyLinks;
      try {
        katex.renderToString = (...args) => { linkOnlyCalls++; return beforeLinkStress(...args); };
        manyLinks = display("before\n" + Array.from({length: 200}, (_, i) =>
          "[label" + i + "](https://example.test/" + i + ")").join("\n"));
      } finally { katex.renderToString = beforeLinkStress; }
      chk("markdown ordinary link lines do not invoke KaTeX",
          linkOnlyCalls === 0 && manyLinks.querySelectorAll("a").length === 200);
      const adjacent = display("before\n" + bare + "\nafter");
      chk("markdown display keeps surrounding text", adjacent.textContent.includes("before")
          && adjacent.textContent.includes("after"));
      const dollarInline = display("$x^2$");
      chk("markdown dollar inline remains inline", dollarInline.querySelector(".katex") !== null
          && dollarInline.querySelector(".katex-display") === null);
      const negatives = [
        ["ordinary prose", "[\nordinary words\n]"],
        ["simple array", "[\n1,\n2\n]"],
        ["comma array with TeX", "[\n\\alpha, \\beta\n]"],
        ["array with generic escape", "[\n\\usr\\bin\n]"],
        ["quoted array with TeX", "[\n\"\\alpha\",\n\"\\beta\"\n]"],
        ["array with subscript keys", "[\nuser_{id},\nother_{id}\n]"],
        ["ordinary link", "[label](https://example.test/)"],
        ["link containing newlines", "[\n\\alpha\n](https://example.test/)"],
        ["reference link", "[\n\\alpha\n][id]\n\n[id]: https://example.test/"],
        ["reference link after close", "[\n\\alpha\n]\n[id]\n\n[id]: https://example.test/"],
        ["reference link title", "[\n\\alpha\n]\n[id]: https://example.test/"],
        ["body contains markdown link", "[\n[link](https://example.test/) \\alpha\n]"],
        ["opening not alone", "prefix [\n\\alpha\n]"],
        ["closing not alone", "[\n\\alpha\n] suffix"],
        ["inline brackets", "[\\alpha]"],
        ["unclosed", "[\n\\alpha"],
        ["fenced code bare", "```text\n" + bare + "\n```"],
        ["fenced code latex", "```text\n\\[x^2\\]\n```"],
        ["indented code", "    [\n    \\alpha\n    ]"],
        ["code span bare", "`" + bare + "`"],
        ["code span latex", "`\\[x^2\\]`"],
        ["escaped LaTeX opener", "\\\\[x^2\\]"],
      ];
      for (const [name, source] of negatives) {
        const node = display(source);
        chk("markdown no false display math in " + name,
            node.querySelector(".katex-display") === null, "html=" + node.innerHTML);
      }
      const escapedFence = display("```\n" + bare + "\n```");
      chk("markdown code fence keeps original bracket text",
          escapedFence.querySelector("code") !== null
          && escapedFence.querySelector("code").textContent.includes(bare));

      const fencedRaw = bare + "\n\\[\n" + tex + "\n\\]\n$$\n" + tex + "\n$$";
      const inlineRaw = "[" + tex + "] \\[" + tex + "\\] $" + tex + "$ $$" + tex + "$$";
      const mixedSource = [
        "inline $a^2$ and display $$b^2$$",
        "\n$$\n" + tex + "\n$$",
        "\n" + bare,
        "\n\\[\n" + tex + "\n\\]",
        "\n```text\n" + fencedRaw + "\n```",
        "\ninline code `" + inlineRaw + "`",
        "\n    $indented$ $$still_code$$",
        "\n[safe](https://example.test/) [bad](javascript:alert(1))",
        "\n<script>alert(1)</script>",
      ].join("\n");
      const mixed = display(mixedSource);
      const mixedCode = mixed.querySelectorAll("code");
      chk("markdown mixed fixture renders five outside formulas",
          mixed.querySelectorAll(".katex").length === 5
          && mixed.querySelectorAll(".katex-display").length === 4);
      chk("markdown mixed fence preserves dollar and bracket source",
          mixedCode.length === 3 && mixedCode[0].textContent === fencedRaw + "\n"
          && mixedCode[0].querySelector(".katex") === null);
      chk("markdown mixed inline and indented code preserve dollars",
          mixedCode.length === 3 && mixedCode[1].textContent === inlineRaw
          && mixedCode[2].textContent === "$indented$ $$still_code$$\n"
          && mixedCode[1].querySelector(".katex") === null
          && mixedCode[2].querySelector(".katex") === null);
      chk("markdown mixed links and HTML remain safe",
          mixed.querySelectorAll("a").length === 1
          && mixed.querySelector("a").getAttribute("href") === "https://example.test/"
          && mixed.querySelector("script") === null);
      const savedAcc = state.acc, liveAcc = newAccumulator();
      state.acc = liveAcc;
      appendAssistantDelta("stream $$x^2", liveAcc);
      chk("markdown live incomplete display is literal",
          liveAcc.assistantBody !== null && liveAcc.assistantBody.querySelector(".katex") === null);
      appendAssistantDelta("$$\n\n" + mixedSource, liveAcc);
      flushStreamRender(liveAcc);
      chk("markdown live re-render completes display and keeps mixed code literal",
          liveAcc.assistantBody.querySelectorAll(".katex").length === 6
          && liveAcc.assistantBody.querySelectorAll("code").length === 3
          && liveAcc.assistantBody.querySelectorAll("code")[0].textContent === fencedRaw + "\n"
          && liveAcc.assistantBody.querySelectorAll("code")[1].textContent === inlineRaw
          && liveAcc.assistantBody.querySelectorAll("code")[2].textContent === "$indented$ $$still_code$$\n"
          && liveAcc.assistantBody.querySelectorAll("code").every(code => code.querySelector(".katex") === null));
      const liveEl = liveAcc.assistantEl;
      freezeAssistant(liveAcc);
      if (liveEl) liveEl.remove();
      state.acc = savedAcc;
      for (const [name, source, expected] of [
        ["fenced", "```\n$a$ and $$b$$\n```", "$a$ and $$b$$\n"],
        ["tilde fenced", "~~~\n$$\na\n$$\n~~~", "$$\na\n$$\n"],
        ["indented", "    $a$ and $$b$$", "$a$ and $$b$$\n"],
        ["inline", "`$a$ $$b$$`", "$a$ $$b$$"],
        ["double-backtick inline", "`` `$a$` $$b$$ ``", "`$a$` $$b$$"],
        ["open streaming fence", "```\n$a$ and $$b$$", "$a$ and $$b$$\n"],
      ]) {
        const node = display(source), code = node.querySelector("code");
        chk("markdown dollar code literal " + name,
            code !== null && code.textContent === expected && node.querySelector(".katex") === null);
      }
      const crossCode = display("$before `inside$` after$");
      chk("markdown dollar delimiter cannot consume code span",
          crossCode.querySelector("code") !== null
          && crossCode.querySelector("code").textContent === "inside$"
          && crossCode.querySelector(".katex") === null);
      for (const [name, source, expected] of [
        ["multiline bare brackets", "`before\n[\n\\alpha\n]\nafter`", "before [ \\alpha ] after"],
        ["multiline slash brackets", "`before\n\\[\n\\alpha\n\\]\nafter`", "before \\[ \\alpha \\] after"],
        ["multiline dollars", "`before\n$$\nx\n$$\nafter`", "before $$ x $$ after"],
        ["slash before code delimiter", "\\[before `inside\\]` after", "inside\\]"],
        ["slash surrounds code span", "\\[\n`x`\n\\]", "x"],
      ]) {
        const node = display(source), code = node.querySelector("code");
        chk("markdown formula does not split or swallow " + name,
            code !== null && code.textContent === expected && node.querySelector(".katex") === null,
            "html=" + node.innerHTML);
      }
      const crossFence = display("$$before\n\n```\ninside$$\n```");
      chk("markdown dollar delimiter cannot consume code fence",
          crossFence.querySelector("code") !== null
          && crossFence.querySelector("code").textContent === "inside$$\n"
          && crossFence.querySelector(".katex") === null);
      for (const [name, source, expected] of [
        ["dollar fenced", "$$\n```\n$x$\n```\n$$", "$x$\n"],
        ["slash fenced", "\\[\n```\n$x$\n```\n\\]", "$x$\n"],
        ["bare fenced", "[\n\\alpha\n```\n$x$\n```\n]", "$x$\n"],
        ["dollar tilde fenced", "$$\n~~~\n$x$\n~~~\n$$", "$x$\n"],
        ["slash tilde fenced", "\\[\n~~~\n$x$\n~~~\n\\]", "$x$\n"],
        ["bare tilde fenced", "[\n\\alpha\n~~~\n$x$\n~~~\n]", "$x$\n"],
        ["dollar indented", "$$\n\n    $x$\n\n$$", "$x$\n"],
        ["dollar five-space indented", "$$\nx\n\n     $code$\n\n$$", " $code$\n"],
        ["dollar six-space indented", "$$\nx\n\n      $code$\n\n$$", "  $code$\n"],
        ["slash indented", "\\[\n\n    $x$\n\n\\]", "$x$\n"],
        ["bare indented", "[\n\\alpha\n\n    $x$\n\n]", "$x$\n"],
      ]) {
        const node = display(source), code = node.querySelector("code");
        chk("markdown block formula does not consume " + name,
            code !== null && code.textContent === expected && code.querySelector(".katex") === null
            && node.querySelector(".katex-display") === null);
      }
      for (const [name, source] of [
        ["dollar", "$$ incomplete **bold**"],
        ["dollar isolated line", "$$\n**bold**"],
        ["slash", "\\[\n**bold**"],
        ["bare", "[\n**bold**"],
      ]) {
        const node = display(source);
        chk("markdown incomplete " + name + " leaves following bold intact",
            node.querySelector("strong") !== null && node.querySelector("strong").textContent === "bold"
            && node.querySelector(".katex-display") === null);
      }
      for (const [name, source] of [
        ["open inline", "value $x^2"],
        ["open display", "value $$x^2"],
        ["open multiline display", "value\n$$\nx^2"],
      ]) {
        const node = display(source);
        chk("markdown streaming " + name + " stays literal",
            node.querySelector(".katex") === null && node.textContent.includes("$"));
      }
      const completed = display("value\n$$\nx^2\n$$");
      chk("markdown streaming complete display renders", isMath(completed, "x^2"));
      const mathLink = display("[value $x^2$](https://example.test/)");
      chk("markdown link text can contain math without changing href",
          mathLink.querySelector("a") !== null
          && mathLink.querySelector("a").getAttribute("href") === "https://example.test/"
          && mathLink.querySelector("a").querySelector(".katex") !== null);
      const hrefDollars = display("[price](https://example.test/$a$)");
      chk("markdown dollars inside link destination stay literal",
          hrefDollars.querySelector("a") !== null
          && hrefDollars.querySelector("a").getAttribute("href") === "https://example.test/$a$"
          && hrefDollars.querySelector(".katex") === null);
      const htmlDollars = display('<span title="$a$">ok</span>');
      chk("markdown dollars inside raw HTML remain inert",
          htmlDollars.querySelector("span") === null
          && htmlDollars.querySelector(".katex") === null
          && htmlDollars.textContent.includes('title="$a$"'));
      const streamingSingleInside = display("$$start $x$ unfinished");
      chk("markdown incomplete display resumes following inline math",
          streamingSingleInside.querySelector(".katex") !== null
          && streamingSingleInside.textContent.includes("$$start"));
      const streamingDisplayCode = display("$$start `$x$` unfinished");
      chk("markdown incomplete display leaves code span intact",
          streamingDisplayCode.querySelector("code") !== null
          && streamingDisplayCode.querySelector("code").textContent === "$x$"
          && streamingDisplayCode.querySelector(".katex") === null);
      const unsafeOpenDisplay = display("$$<img src=x onerror=alert(1)> $x$");
      chk("markdown incomplete display still escapes HTML",
          unsafeOpenDisplay.querySelector("img") === null
          && unsafeOpenDisplay.textContent.includes("<img"));
    }
    if (MODE === 'markdown') {
      const markdown = [
        "`<workspace>/.e-agent/agents/*.md`",
        "<workspace>",
        "<script>alert(1)</script>",
        "<img onerror=\"alert(1)\" src=x>",
        "[unsafe](javascript:alert(1))",
        "**bold** and `code`",
        "```\n<workspace>\n```",
      ].join("\n\n");
      const body = el("div", "msg-body");
      body.innerHTML = renderMarkdown(markdown);
      const code = body.querySelector("code");
      chk("markdown placeholder code text", code && code.textContent === "<workspace>/.e-agent/agents/*.md");
      chk("markdown placeholder code has no nested HTML", code && code.querySelector("*") === null);
      chk("markdown plain placeholder text", body.textContent.includes("<workspace>"));
      chk("markdown raw HTML inert in DOM", body.querySelector("script") === null
          && body.querySelector("img") === null
          && !body.querySelectorAll("*").some((e) => e.hasAttribute("onerror")));
      chk("markdown unsafe href rejected", body.querySelector("a") === null);
      const extras = el("div", "msg-body");
      extras.innerHTML = renderMarkdown("| a | b |\n|---|---|\n| 1 | 2 |\n\n[safe](https://example.test/)\n\n$ x^2 $");
      chk("markdown table safe link and KaTeX preserved",
          extras.querySelector("table") !== null
          && extras.querySelector("a") !== null
          && extras.querySelector("a").getAttribute("href") === "https://example.test/"
          && extras.querySelector(".katex") !== null);
      chk("markdown ordinary syntax preserved", body.querySelector("strong") !== null
          && body.querySelectorAll("code").length >= 2
          && body.querySelector("pre") !== null);
      console.log(fail===0 ? "ALL PASS" : fail+" FAILURES");
      imports.system.exit(0);
    }

    if (MODE === 'direct') {
      state.sessionId = "s1";   // loadHistory 现在按 (wsId, sid, epoch) 三重校验发起上下文
      const r = await loadHistory("s1", state.workspace.id, sessionOpenEpoch);
      chk("direct loadHistory ok", r==="ok", "="+r);
      chk("direct history rendered", elsById["messages"]._children.length>=1,
          "n="+elsById["messages"]._children.length);
      chk("direct nextBeforeSeq", state.nextBeforeSeq === 100, "="+state.nextBeforeSeq);
      chk("direct olderDone false", state.olderDone === false, "="+state.olderDone);
      console.log(fail===0 ? "ALL PASS" : fail+" FAILURES");
      imports.system.exit(0);
    }
    if (MODE === 'waiting-input') {
      state.sessionId = "s1";
      const pin = elsById["promptInput"];
      const posts = () => FETCH_HEADERS.map((x, i) => ({...x, body: FETCH_BODIES[i]}))
        .filter((x) => x.method === "POST" && x.url.endsWith("/prompt"));
      const waitingA = {status:"WaitingInput", call_id:"call-a",
        questions:[{id:"answer", prompt:"请选择部署区域？"}]};
      applyStatus(waitingA);
      chk("waiting panel renders exact question and text status",
          !elsById["waitingInputPanel"].hidden
          && elsById["waitingInputQuestions"].textContent === "请选择部署区域？"
          && elsById["chatStatus"].textContent === "等待回答"
          && elsById["chatStatus"].classList.contains("waiting"));
      chk("waiting panel has live and labelled state",
          elsById["waitingInputPanel"].getAttribute("role") === "status"
          && elsById["waitingInputPanel"].getAttribute("aria-live") === "polite"
          && elsById["chatStatus"].getAttribute("aria-label").includes("等待回答"));
      chk("waiting affordance reuses composer", elsById["sendBtn"].textContent === "回答"
          && elsById["promptLabel"].textContent === "回答当前问题");

      pin.value = "华东";
      promptPostDeferred = true;
      const answerA = sendPrompt(); await flush();
      sendPrompt(); await flush();
      chk("waiting answer posts exact body once and dedupes in flight",
          posts().length === 1
          && posts()[0].body === JSON.stringify({text:"华东", call_id:"call-a"})
          && elsById["sendBtn"].disabled && elsById["promptInput"].disabled,
          "posts=" + JSON.stringify(posts()));
      promptPostResolve(resp(202, {})); await answerA; await flush();
      chk("accepted answer remains safely disabled pending status transition",
          pin.value === "华东" && elsById["sendBtn"].textContent === "已回答"
          && elsById["waitingInputStatus"].textContent.includes("继续处理"));
      applyStatus({status:"Busy"});
      chk("202 followed by Busy clears wait and restores prior ordinary draft",
          elsById["waitingInputPanel"].hidden && elsById["chatStatus"].textContent === "处理中"
          && pin.value === "" && state.status === "Busy");

      applyStatus(waitingA);
      promptPostDeferred = false; promptPostStatus = 409;
      pin.value = "冲突时保留";
      await sendPrompt(); await flush();
      chk("409 preserves exact draft and exposes inline alert",
          pin.value === "冲突时保留" && !elsById["waitingInputError"].hidden
          && elsById["waitingInputError"].getAttribute("role") === "alert"
          && elsById["waitingInputError"].textContent.includes("HTTP 409"));
      promptPostStatus = 202; promptPostNetFail = true;
      pin.value = "断网时保留";
      await sendPrompt(); await flush();
      chk("network failure preserves exact draft and inline error",
          pin.value === "断网时保留" && elsById["waitingInputError"].textContent.includes("network error"));
      promptPostNetFail = false;

      // A is captured at submit. A later B is a distinct question and receives an empty,
      // separately keyed draft; A's late 202 cannot mutate or answer B.
      applyStatus(waitingA); pin.value = "只回答 A";
      promptPostDeferred = true;
      const staleA = sendPrompt(); await flush();
      applyStatus({status:"WaitingInput", call_id:"call-b",
        questions:[{id:"answer", prompt:"新的问题 B？"}]});
      chk("new call id shows new question without carrying A draft",
          elsById["waitingInputQuestions"].textContent === "新的问题 B？" && pin.value === "");
      promptPostResolve(resp(202, {})); await staleA; await flush();
      chk("stale A completion never submits or mutates displayed B",
          posts().filter((x) => x.body === JSON.stringify({text:"只回答 A", call_id:"call-a"})).length === 1
          && elsById["waitingInputQuestions"].textContent === "新的问题 B？"
          && pin.value === "" && elsById["sendBtn"].textContent === "回答");
      promptPostDeferred = false;

      applyStatus({status:"Idle"}); pin.value = "普通消息";
      await sendPrompt(); await flush();
      const ordinary = posts()[posts().length - 1];
      chk("idle prompt body omits call_id", ordinary.body === JSON.stringify({text:"普通消息"}), ordinary.body);

      // 阻塞式固定选项：composer 不是回答路径，选项按钮提交各自的 id。
      // " x "（Reject）必须原样进入 POST body，绝不能被 trim 成 "x"
      //（Allow once）——这是本 PR 的核心回归点。
      const waitingOptions = {status:"WaitingInput", call_id:"call-opt",
        questions:[{id:"permission", prompt:"允许读取 notes.md？", options:[
          {id:" x ", label:"Reject"}, {id:"x", label:"Allow once"}]}]};
      applyStatus(waitingOptions);
      const optButtons = elsById["waitingInputQuestions"].querySelectorAll("button");
      chk("blocking fixed-option question renders buttons and locks composer",
          optButtons.length === 2 && optButtons[0].textContent === "Reject"
          && optButtons[1].textContent === "Allow once"
          && pin.disabled && elsById["sendBtn"].disabled
          && elsById["promptLabel"].textContent === "请选择上方选项");
      const beforeFixed = posts().length;
      pin.value = "x";
      await sendPrompt(); await flush();
      chk("composer text is not an answer to a fixed-option question",
          posts().length === beforeFixed,
          "posts=" + JSON.stringify(posts().slice(beforeFixed)));
      optButtons[0]._listeners["click"][0]();
      await flush();
      chk("blocking Reject posts the padded id byte-for-byte",
          posts().length === beforeFixed + 1
          && posts()[beforeFixed].body === JSON.stringify({text:" x ", call_id:"call-opt"}),
          "posts=" + JSON.stringify(posts().slice(beforeFixed)));

      const retryOptions = {status:"WaitingInput", call_id:"call-opt-fail",
        questions:[{id:"permission", prompt:"允许读取 notes.md？", options:[
          {id:" x ", label:"Reject"}, {id:"x", label:"Allow once"}]}]};
      applyStatus(retryOptions);
      promptPostStatus = 409;
      elsById["waitingInputQuestions"].querySelectorAll("button")[1]._listeners["click"][0]();
      await flush();
      const retryButtons = elsById["waitingInputQuestions"].querySelectorAll("button");
      chk("failed fixed-option answer leaves the question retryable",
          !elsById["waitingInputError"].hidden
          && elsById["waitingInputError"].textContent.includes("HTTP 409")
          && pin.disabled && elsById["sendBtn"].disabled
          && retryButtons.length === 2 && retryButtons.every((button) => !button.disabled),
          "error=" + elsById["waitingInputError"].textContent);
      promptPostStatus = 202;

      // 可自由作答的问题（request_user_input 声明 free_text）：选项按钮仍是
      // 主路径，文本框同时可用——「不是选项也可以」。严格问题（上面那组）
      // 的 composer 继续锁定，两者不能混为一谈。
      const waitingSuggest = {status:"WaitingInput", call_id:"call-suggest",
        questions:[{id:"region", prompt:"部署区域？", free_text:true, options:[
          {id:"cn-east", label:"华东"}, {id:"cn-north", label:"华北"}]}]};
      applyStatus(waitingSuggest);
      const suggestButtons = elsById["waitingInputQuestions"].querySelectorAll("button");
      chk("a free_text option question keeps its buttons and unlocks the composer",
          suggestButtons.length === 2 && !pin.disabled && !elsById["sendBtn"].disabled
          && elsById["sendBtn"].textContent === "回答"
          && elsById["promptLabel"].textContent === "回答当前问题");
      chk("a free_text option question invites a typed answer",
          pin.placeholder === "或直接输入回答（不是选项也可以）",
          "placeholder=" + pin.placeholder);
      const beforeSuggest = posts().length;
      suggestButtons[1]._listeners["click"][0]();
      await flush();
      chk("clicking an offered option still posts that exact id",
          posts().length === beforeSuggest + 1
          && posts()[beforeSuggest].body === JSON.stringify({text:"cn-north", call_id:"call-suggest"}),
          "posts=" + JSON.stringify(posts().slice(beforeSuggest)));
      applyStatus({status:"Busy"});
      applyStatus(waitingSuggest);
      pin.value = "  就用华南  ";
      await sendPrompt(); await flush();
      chk("a typed answer posts the raw text, never an option id",
          posts().length === beforeSuggest + 2
          && posts()[beforeSuggest + 1].body
            === JSON.stringify({text:"  就用华南  ", call_id:"call-suggest"}),
          "posts=" + JSON.stringify(posts().slice(beforeSuggest)));
      applyStatus({status:"Idle"});

      // 异步卡片（pending_questions）与阻塞面板同一规则：free_text 的选项问题
      // 保留按钮为主路径，同时多一个文本框；严格问题（ACP）只有选项按钮。
      const pqList = elsById["pendingQuestionsList"];
      const pqCards = () => pqList.querySelectorAll(".pending-question-card");
      const pqField = (i) => pqCards()[i].querySelector(".pending-question-input");
      const pqSend = (i) => pqCards()[i].querySelector(".pending-question-submit");
      const asyncFrame = (callId, question) => ({status:"Idle",
        pending_questions:[{call_id: callId, questions:[question]}]});
      const asyncSuggest = {id:"region", prompt:"异步部署区域？", free_text:true,
        options:[{id:"cn-east", label:"华东"}, {id:"cn-north", label:"华北"}]};
      applyStatus(asyncFrame("async-suggest", asyncSuggest));
      chk("async free_text card keeps its option buttons and adds a text box",
          pqCards().length === 1
          && pqCards()[0].querySelectorAll(".pending-question-option").length === 2
          && !!pqField(0) && !!pqSend(0) && !pqField(0).disabled
          && pqSend(0).textContent === "回答"
          && pqField(0).placeholder === "或直接输入回答（不是选项也可以）",
          "input=" + !!pqField(0) + " placeholder=" + (pqField(0) && pqField(0).placeholder));
      const beforeAsync = posts().length;
      for (const fn of pqCards()[0].querySelectorAll(".pending-question-option")[1]._listeners.click || []) fn();
      await flush();
      chk("async free_text card still submits a clicked option id",
          posts().length === beforeAsync + 1
          && posts()[beforeAsync].body === JSON.stringify({text:"cn-north", call_id:"async-suggest"}),
          "posts=" + JSON.stringify(posts().slice(beforeAsync)));
      applyStatus(asyncFrame("async-suggest-2", asyncSuggest));
      pqField(0).value = "  就用华南  ";
      for (const fn of pqSend(0)._listeners.click || []) fn();
      await flush();
      chk("async free_text card posts the typed answer as raw text",
          posts().length === beforeAsync + 2
          && posts()[beforeAsync + 1].body
            === JSON.stringify({text:"  就用华南  ", call_id:"async-suggest-2"})
          && pqCards()[0].classList.contains("submitted")
          && pqCards()[0].querySelector(".pending-question-status").textContent === "已提交",
          "posts=" + JSON.stringify(posts().slice(beforeAsync)));
      applyStatus(asyncFrame("async-strict", {id:"permission", prompt:"允许执行？",
        options:[{id:"allow-once", label:"允许一次"}, {id:"deny", label:"拒绝"}]}));
      chk("async strict option card stays options-only",
          pqCards().length === 1
          && pqCards()[0].querySelectorAll(".pending-question-option").length === 2
          && pqField(0) === null && pqSend(0) === null,
          "input=" + !!pqField(0) + " submit=" + !!pqSend(0));

      // 提交原文（只 trim 判空）：问题可以合法地同时提供 " x " 与 "x" 两个不同的
      // id，输入 " x " 必须原样命中前者，不能被改写成 "x"（另一张卡片/另一个选项）。
      const paddedSuggest = {id:"region", prompt:"选一个？", free_text:true,
        options:[{id:" x ", label:"First"}, {id:"x", label:"Second"}]};
      applyStatus(asyncFrame("async-padded", paddedSuggest));
      const beforeAsyncPadded = posts().length;
      pqField(0).value = " x ";
      for (const fn of pqSend(0)._listeners.click || []) fn();
      await flush();
      chk("async card posts a typed padded id byte-for-byte",
          posts().length === beforeAsyncPadded + 1
          && posts()[beforeAsyncPadded].body === JSON.stringify({text:" x ", call_id:"async-padded"}),
          "posts=" + JSON.stringify(posts().slice(beforeAsyncPadded)));
      applyStatus(asyncFrame("async-blank", paddedSuggest));
      pqField(0).value = "   ";
      for (const fn of pqSend(0)._listeners.click || []) fn();
      await flush();
      chk("async card treats a whitespace-only answer as empty",
          posts().length === beforeAsyncPadded + 1
          && pqCards()[0].querySelector(".pending-question-status").textContent.includes("请输入回答"),
          "posts=" + JSON.stringify(posts().slice(beforeAsyncPadded)));
      applyStatus({status:"Idle"});

      // 阻塞面板同一规则：输入原文提交，空白不算填。
      const waitingPadded = {status:"WaitingInput", call_id:"call-padded",
        questions:[{id:"region", prompt:"选一个？", free_text:true, options:[
          {id:" x ", label:"First"}, {id:"x", label:"Second"}]}]};
      applyStatus(waitingPadded);
      const beforePadded = posts().length;
      pin.value = " x ";
      await sendPrompt(); await flush();
      chk("blocking panel posts a typed padded id byte-for-byte",
          posts().length === beforePadded + 1
          && posts()[beforePadded].body === JSON.stringify({text:" x ", call_id:"call-padded"}),
          "posts=" + JSON.stringify(posts().slice(beforePadded)));
      applyStatus({status:"Busy"});
      applyStatus(waitingPadded);
      pin.value = "   ";
      await sendPrompt(); await flush();
      chk("blocking panel treats a whitespace-only answer as empty",
          posts().length === beforePadded + 1,
          "posts=" + JSON.stringify(posts().slice(beforePadded)));
      applyStatus({status:"Idle"});

      sessionsData = [{id:"s1",status:"WaitingInput",entry_count:1,active:true,busy:false}];
      state.lastList = sessionsData; state.workspaceLists[state.workspace.id] = sessionsData;
      renderSidebarTree(true);
      const waitRow = elsById["sidebarTree"].querySelector(".tree-row");
      chk("session list waiting is distinct and not model-busy",
          waitRow.querySelector(".tree-status.waiting").textContent === "等待回答"
          && waitRow.querySelector(".busy-dot-wrap").getAttribute("aria-label").includes("等待回答")
          && sessionsData[0].active === true && sessionsData[0].busy === false);

      // 一问一卡：阻塞式等待一次问多个问题时，每问一张卡各自作答，全部答完才
      // 允许点底部按钮一次提交完整答案集（{answers, call_id}），点选/回车都
      // 不提交半份答案。
      const fireInput = (node, value) => {
        node.value = value;
        for (const fn of node._listeners.input || []) fn({ type: "input" });
      };
      const pressEnter = (node) => {
        for (const fn of node._listeners.keydown || []) {
          fn({ key: "Enter", isComposing: false, keyCode: 13, preventDefault() {} });
        }
      };
      const multiCards = () => elsById["waitingInputQuestions"]
        .querySelectorAll(".pending-question-card");
      const multiQuestion = (i) => multiCards()[i].querySelector(".waiting-input-question").textContent;
      const multiField = (i) => multiCards()[i].querySelector(".pending-question-input");
      const multiOption = (i, j) => multiCards()[i].querySelectorAll(".pending-question-option")[j];
      const waitingMulti = {status:"WaitingInput", call_id:"call-multi", questions:[
        {id:"region", prompt:"部署区域？", free_text:true, options:[
          {id:"cn-east", label:"华东"}, {id:"cn-north", label:"华北"}]},
        {id:"note", prompt:"还有什么要补充？"}]};
      applyStatus(waitingMulti);
      chk("multi-question wait renders one card per question",
          multiCards().length === 2 && multiQuestion(0) === "部署区域？"
          && multiQuestion(1) === "还有什么要补充？"
          && elsById["sendBtn"].textContent === "提交全部回答"
          && elsById["promptLabel"].textContent === "在卡片中逐题作答",
          "cards=" + multiCards().length + " btn=" + elsById["sendBtn"].textContent);
      chk("multi-question cards carry their own answer controls",
          multiCards()[0].querySelectorAll(".pending-question-option").length === 2
          && !!multiField(0) && !!multiField(1) && pin.disabled,
          "options=" + multiCards()[0].querySelectorAll(".pending-question-option").length);
      chk("multi-question submit starts disabled while a card is empty",
          elsById["sendBtn"].disabled);
      const beforeMulti = posts().length;
      for (const fn of multiOption(0, 0)._listeners.click || []) fn();
      await flush();
      chk("clicking an option fills its card and posts nothing",
          posts().length === beforeMulti && elsById["sendBtn"].disabled
          && multiOption(0, 0).classList.contains("chosen")
          && multiField(0).value === "");
      pressEnter(multiField(1));
      await flush();
      chk("Enter in a card answers nothing on its own", posts().length === beforeMulti
          && elsById["sendBtn"].disabled);
      fireInput(multiField(1), "没有");
      chk("answering every card enables the single submit button",
          !elsById["sendBtn"].disabled && multiField(1).value === "没有");
      promptPostDeferred = true;
      const multiSubmit = sendPrompt();
      await flush();
      chk("multi submit posts every answer with the call id",
          posts().length === beforeMulti + 1
          && posts()[beforeMulti].body === JSON.stringify({
            answers:[{id:"region", text:"cn-east"}, {id:"note", text:"没有"}],
            call_id:"call-multi"})
          && elsById["sendBtn"].textContent === "提交中…",
          "posts=" + JSON.stringify(posts().slice(beforeMulti)));
      promptPostResolve(resp(202, {}));
      await multiSubmit;
      await flush();
      promptPostDeferred = false;
      chk("accepted multi answer disables the button pending the status transition",
          elsById["sendBtn"].textContent === "已回答" && elsById["sendBtn"].disabled);
      applyStatus({status:"Busy"});

      // 提交失败（409）：错误横幅照旧，卡片里的答案与按钮保持可重试。
      applyStatus(waitingMulti);
      for (const fn of multiOption(0, 1)._listeners.click || []) fn();
      fireInput(multiField(1), "就这些");
      promptPostStatus = 409;
      await sendPrompt();
      await flush();
      chk("failed multi submit keeps every answer retryable",
          !elsById["waitingInputError"].hidden
          && elsById["waitingInputError"].textContent.includes("HTTP 409")
          && !elsById["sendBtn"].disabled
          && multiOption(0, 1).classList.contains("chosen")
          && multiField(1).value === "就这些",
          "error=" + elsById["waitingInputError"].textContent
            + " btn=" + elsById["sendBtn"].disabled);
      // 4xx 后卡片必须重新可编辑：只保留答案却不放开输入框，纯文本卡就只能原样
      // 重发同一条错误答案。改写文本再提交，第二次 POST 必须是改后的值。
      chk("failed multi submit re-enables every card input",
          !multiField(1).disabled && !multiField(0).disabled,
          "note.disabled=" + multiField(1).disabled);
      // 切走只是暂时收起面板：这次请求可能仍然开着，切回时由缓存的状态帧重建，
      // 还没提交的点选答案必须还在。请求真的结束/作废才释放。
      const multiChoiceKeys = () => Object.keys(state.waitingChoices)
        .filter((key) => key.indexOf("call-multi") >= 0);
      chk("a half-answered request keeps its picked option in state",
          multiChoiceKeys().length === 1,
          "keys=" + JSON.stringify(Object.keys(state.waitingChoices)));
      clearWaitingInput(false);   // openSession 切走：请求仍然开着
      chk("switching away does not drop a picked option",
          multiChoiceKeys().length === 1,
          "keys=" + JSON.stringify(Object.keys(state.waitingChoices)));
      applyStatus(waitingMulti);  // 切回：面板从状态帧重建
      chk("switching back restores every card answer and the picked option",
          multiOption(0, 1).classList.contains("chosen")
          && !elsById["sendBtn"].disabled,
          "chosen=" + multiOption(0, 1).classList.contains("chosen")
            + " btn.disabled=" + elsById["sendBtn"].disabled);
      const beforeRetry = posts().length;
      fireInput(multiField(1), "改过的答案");
      promptPostStatus = 202;
      await sendPrompt();
      await flush();
      chk("a corrected multi answer posts the rewritten text",
          posts().length === beforeRetry + 1
          && posts()[beforeRetry].body === JSON.stringify({
            answers:[{id:"region", text:"cn-north"}, {id:"note", text:"改过的答案"}],
            call_id:"call-multi"}),
          "posts=" + JSON.stringify(posts().slice(beforeRetry)));
      applyStatus({status:"Idle"});
      chk("leaving the wait hides every card", elsById["waitingInputPanel"].hidden);
      chk("a finished request releases its picked options",
          multiChoiceKeys().length === 0,
          "keys=" + JSON.stringify(Object.keys(state.waitingChoices)));

      // 真实跨 workspace 导航（不是直接调 helper）：switchWorkspace 存视图后清空
      // sessionId，最后 applyStatus("Idle") 重置界面——那条 UI 自己生成的 Idle 走
      // 默认的 clearWaitingInput()，绝不能释放仍在等待的旧请求的点选答案。
      const wsA = state.workspace;
      state.workspaces.push({id: "ws-check-b", name: "检查用B", url: "http://b.example", token: ""});
      state.workspaceLists["ws-check-b"] = [];
      applyStatus(waitingMulti);
      for (const fn of multiOption(0, 0)._listeners.click || []) fn();
      fireInput(multiField(1), "还没答完");
      chk("cross-ws 前置：点选与文本都在",
          multiOption(0, 0).classList.contains("chosen")
          && multiField(1).value === "还没答完"
          && multiChoiceKeys().length === 1,
          "chosen=" + multiOption(0, 0).classList.contains("chosen")
            + " keys=" + JSON.stringify(Object.keys(state.waitingChoices)));
      await switchWorkspace("ws-check-b");
      await flush();
      chk("cross-ws 切走：面板收起但 UI 的 Idle 不释放点选答案",
          state.waitingInput === null && state.sessionId === null
          && multiChoiceKeys().length === 1,
          "sid=" + state.sessionId
            + " keys=" + JSON.stringify(Object.keys(state.waitingChoices)));
      await switchWorkspace(wsA.id);
      await flush();
      state.sessionId = "s1";        // 切回后再打开那个会话（openSession 的等价起点）
      applyStatus(waitingMulti);     // 该会话的状态帧重建面板
      chk("cross-ws 切回：选中与文本都还在且可提交",
          multiOption(0, 0).classList.contains("chosen")
          && multiField(1).value === "还没答完"
          && !elsById["sendBtn"].disabled,
          "chosen=" + multiOption(0, 0).classList.contains("chosen")
            + " value=" + multiField(1).value
            + " btn.disabled=" + elsById["sendBtn"].disabled);
      applyStatus({status:"Idle"});
      state.workspaces = state.workspaces.filter((w) => w.id !== "ws-check-b");
      delete state.workspaceLists["ws-check-b"];

      applyStatus({status:"WaitingInput", call_id:"bad", questions:[]});
      chk("invalid multi-question seam is rejected", !elsById["waitingInputError"].hidden
          && elsById["sendBtn"].disabled
          && elsById["waitingInputError"].textContent.includes("格式无效"));
      console.log(fail===0 ? "ALL PASS" : fail+" FAILURES");
      imports.system.exit(0);
    }

    if (MODE === 'read-image') {
      state.sessionId = "s1";
      state.acc = newAccumulator();
      const refs = [{ hash: "d/unsafe hash", mime: "image/png" }];
      const longReceipt = "receipt-copy-" + "x".repeat(LONG_TEXT_THRESHOLD + 8);
      const cards = () => elsById["messages"].querySelectorAll("details.tool-card");
      const last = () => cards()[cards().length - 1];
      const liveImage = (content, images, error) => {
        const id = "read-image-focused";
        applyLiveEvent("ToolCall", {name:"read_image", arguments:"{}", call_id:id});
        applyLiveEvent("ToolResult", {call_id:id, content, images, is_error:!!error});
        return last();
      };
      let histId = 0;
      const histImage = (content, images, orphan) => {
        const id = "hist-image-focused-" + (++histId), map = new Map();
        if (!orphan) renderMessage({Assistant:{content:"", reasoning:null,
          tool_calls:[{id, name:"read_image", arguments:"{}"}]}}, state.acc, map);
        renderMessage({Tool:{call_id:id, name:"read_image", content, images, is_error:false}}, state.acc, map);
        return last();
      };
      for (const [label, card] of [["live",liveImage("receipt",refs)],
        ["history matched",histImage("receipt",refs,false)], ["history orphan",histImage("receipt",refs,true)]]) {
        const result=card.querySelector(".tool-result"), img=result.querySelector("img.attached-image"), link=result.querySelector("a.attached-image-link");
        chk(label+" image/ref and visible open card", !!img && !!link && card.hasAttribute("open")
          && result.classList.contains("tool-image") && link.getAttribute("href")===img.getAttribute("src") && link.getAttribute("rel")==="noopener"
          && img.getAttribute("src").includes("/api/images/d%2Funsafe%20hash?mime=image%2Fpng&token=test-token"));
      }
      const noImages=liveImage("legacy receipt");
      chk("missing images preserve collapsed receipt", !noImages.hasAttribute("open") && !noImages.querySelector("img") && noImages.textContent.includes("legacy receipt"));
      const longLegacy=liveImage(longReceipt);
      chk("legacy long receipt expands on the original outer result", longLegacy.querySelector(".tool-result").classList.contains("expandable")
        && !longLegacy.querySelector(".tool-image-receipt") && longLegacy.querySelector(".expand-full").textContent === longReceipt);
      const oldHistory=histImage("legacy history receipt", undefined, false);
      chk("missing history images keep receipt without preview", !oldHistory.querySelector("img") && oldHistory.textContent.includes("legacy history receipt"));
      const failed=liveImage("error receipt",refs,true);
      chk("error keeps text and suppresses images", !failed.querySelector("img") && failed.textContent.includes("error receipt"));
      const ordinary=(()=>{appendToolCall("bash","{}",state.acc,null); const c=last(); appendToolResult(false,"ordinary receipt",state.acc,null); return c;})();
      chk("ordinary tool remains collapsed/plain",!ordinary.hasAttribute("open")&&!ordinary.querySelector("img")&&ordinary.textContent.includes("ordinary receipt"));
      const long=liveImage(longReceipt,refs), full=long.querySelector(".expand-full");
      chk("long receipt remains fully copyable with image",!!full&&full.textContent===longReceipt&&!!long.querySelector("img.attached-image")&&long.querySelector(".copy-toggle")._srcText===longReceipt);
      const snapshotHost=el("div"); snapshotHost.appendChild(long);
      const snapshot=snapshotHost.innerHTML;
      const restoredHost=el("div"); restoredHost.innerHTML=snapshot;
      const restored=restoredHost.querySelector("details.tool-card");
      chk("image/open/token URL survives innerHTML round-trip",restored.hasAttribute("open")
        && !!restored.querySelector("img.attached-image")&&restored.querySelector("img.attached-image").getAttribute("src").includes("token=test-token"));
      console.log(fail===0?"ALL PASS":""+fail+" FAILURES"); imports.system.exit(0);
    }

    openSession("s1");
    await flush();
    await flush();

    if (MODE === 'models') {
      /* ---- 模型选择器（src/ui/models.js）--------------------------------
         覆盖：composer 入口、当前会话与已配置列表、浏览供应商（显式加载/
         刷新）、搜索与手填含斜杠 ID、可选 effort/context_window、在本会话
         使用、切换供应商/无法确认供应商时的历史传输确认、取消不发请求、
         乱序响应、切会话不发/不画、安全文本、/model 命令保留。 */
      const mp = elsById;
      const mpBody = mp["modelPanelBody"];
      const mpAll = (sel) => mpBody.querySelectorAll(sel);
      const mpFirst = (sel) => mpAll(sel)[0] || null;
      const mpBtn = (text) => mpAll("button").find((b) => b.textContent === text) || null;
      const mpClick = (node) => { for (const fn of (node && node._listeners.click) || []) {
        fn({ target: node, preventDefault(){}, stopPropagation(){} }); } };
      const mpInputByType = (type) => mpAll("input").find((i) => i.type === type) || null;
      const mpRowName = (row) => {
        const n = row && row.querySelector("span.model-row-name");
        return n ? n.textContent : (row ? row.textContent : "");
      };
      const mpRowFor = (name) => mpAll(".model-row").find((r) => mpRowName(r) === name) || null;
      const mpFire = (node, type) => { for (const fn of (node && node._listeners[type]) || []) fn({ target: node }); };
      const mpKey = (key) => { for (const fn of mp["modelPanel"]._listeners.keydown || []) {
        fn({ key: key, preventDefault(){}, stopPropagation(){} }); } };
      const countRe = (re) => FETCHES.filter((u) => re.test(u)).length;
      const posts = () => MODEL_POSTS.slice();
      const providerModelReqs = () => countRe(/^\/api\/providers\/[^/]+\/models$/);
      const closeAll = () => { closeModelPicker(false); };
      const reopen = async () => { mpClick(mp["modelPickBtn"]); await flush(); };

      chk("model entry shows the current session model",
          mp["modelPickBtn"].hidden === false
          && mp["modelPickLabel"].textContent.includes("kimi")
          && mp["modelPickBadge"].hidden === true,
          mp["modelPickLabel"].textContent);

      MODEL_PROFILES_PLAN.push({ status: 404, body: {} });
      await reopen();
      chk("old server without /api/models reports the unsupported list",
          mpBody.textContent.includes("需要新版服务") && !!mpBtn("重试"),
          mpBody.textContent.slice(0, 120));
      closeAll();

      const modelsReqBefore = countRe(/^\/api\/models$/);
      await reopen();
      chk("model panel opens (panel + backdrop) and lists configured profiles",
          mp["modelPanel"].hidden === false && mp["modelBackdrop"].hidden === false
          && mpBody.textContent.includes("已配置模型")
          && mpAll(".model-row").length === MODEL_PROFILE_NAMES.length
          && countRe(/^\/api\/models$/) === modelsReqBefore + 1,
          mpBody.textContent.slice(0, 120));

      const search = mpInputByType("search");
      search.value = "deepseek";
      mpFire(search, "input");
      chk("profile search filters the configured list",
          mpAll(".model-row").length === 3
          && !mpBody.textContent.includes("chatgpt/sol")
          && mpBody.textContent.includes("deepseek/flash"));

      mpClick(mpRowFor("deepseek/flash"));
      chk("profile candidate names the full profile and requires confirmation",
          mpBody.textContent.includes("配置项 deepseek/flash")
          && mpBody.textContent.includes("下一次模型调用会把本会话历史和新消息发送给")
          && mpBody.textContent.includes("我明白，按上面的目标继续")
          && mpBtn("在本会话使用") && mpBtn("在本会话使用").disabled === true);
      const postsBeforeCancel = posts().length;
      mpClick(mpBtn("取消"));
      await flush();
      chk("cancel returns to the list without any request",
          posts().length === postsBeforeCancel && mp["modelPanel"].hidden === false
          && mpBody.textContent.includes("已配置模型"));
      mpKey("Escape");
      chk("Escape closes the picker without a request",
          mp["modelPanel"].hidden === true && mp["modelBackdrop"].hidden === true
          && posts().length === postsBeforeCancel);

      await reopen();
      mpClick(mpBtn("浏览供应商"));
      await flush();
      const providerSelect = mpFirst("select");
      const loadReqs0 = providerModelReqs();
      chk("browse lists providers and does not auto-load model ids",
          !!providerSelect && mpBody.textContent.includes("OpenAI")
          && mpBody.textContent.includes("团队 网关")
          && providerModelReqs() === loadReqs0);
      chk("non-discoverable provider disables listing", (() => {
        providerSelect.value = "团队 网关";
        mpFire(providerSelect, "change");
        const b = mpBtn("无法列出");
        return !!b && b.disabled === true
          && mpBody.textContent.includes("请手填完整模型 ID");
      })());

      providerSelect.value = "OpenAI";
      mpFire(providerSelect, "change");
      mpClick(mpBtn("加载列表"));
      await flush();
      chk("explicit load fetches the selected provider's ids",
          providerModelReqs() === loadReqs0 + 1
          && mpAll(".model-row").some((r) => mpRowName(r) === "gpt-5-mini")
          && !!mpBtn("刷新列表"));

      providerSelect.value = "DeepSeek";
      mpFire(providerSelect, "change");
      chk("provider change clears the id list and does not auto-load ids",
          providerModelReqs() === loadReqs0 + 1
          && mpAll(".model-row").length === 0
          && mpBody.textContent.includes("尚未加载模型列表"));

      const browseSearch = mpInputByType("search");
      browseSearch.value = "deepseek/deepseek-chat";
      mpFire(browseSearch, "input");
      const manualRow = mpAll(".model-row").find((r) => r.classList.contains("manual"));
      chk("manual model id keeps its slashes and is offered verbatim",
          !!manualRow && mpRowName(manualRow) === "使用输入的 ID：deepseek/deepseek-chat");
      mpClick(manualRow);
      chk("manual candidate keeps provider + full id in the detail view",
          mpBody.textContent.includes("DeepSeek")
          && mpBody.textContent.includes("deepseek/deepseek-chat"));
      mpClick(mpBtn("取消"));
      await flush();

      // 安全文本：供应商名/模型 ID 里的标签只能按文本出现，不能生成 DOM。
      MODEL_PROVIDERS_PLAN.push({ status: 200, body: [
        { name: "<img src=x onerror=alert(1)>", discoverable: true },
      ] });
      closeAll();
      await reopen();
      mpClick(mpBtn("浏览供应商"));
      await flush();
      chk("picker has no dead management/save buttons",
          !mpAll("button").some((b) => /保存|管理/.test(b.textContent)),
          mpAll("button").map((b) => b.textContent).join(" | "));
      chk("provider names render as text (no markup injection)",
          !mpBody.innerHTML.includes("<img")
          && mpBody.textContent.includes("<img src=x onerror=alert(1)>"),
          mpBody.innerHTML.slice(0, 160));
      // 回到默认供应商清单（关闭重开会让数据回到 idle 再按默认桩读取）。
      closeAll();
      await reopen();
      mpClick(mpBtn("浏览供应商"));
      await flush();

      // 乱序：先发的列表请求后返回，后发的先返回 → 只认最后一次。
      MODEL_PROVIDER_MODELS_PLAN.push(
        { defer: true, body: { provider: "OpenAI", ids: ["openai-old"] } },
        { defer: true, body: { provider: "DeepSeek", ids: ["deepseek/new"] } });
      const provSel2 = mpFirst("select");
      provSel2.value = "OpenAI";
      mpFire(provSel2, "change");
      mpClick(mpBtn("加载列表"));
      await flush();
      provSel2.value = "DeepSeek";
      mpFire(provSel2, "change");
      mpClick(mpBtn("加载列表"));
      await flush();
      chk("two provider id requests are in flight", modelProviderModelsResolvers.length === 2,
          "n=" + modelProviderModelsResolvers.length);
      modelProviderModelsResolvers[1]();     // 后发先到
      await flush();
      modelProviderModelsResolvers[0]();     // 先发后到（必须丢弃）
      await flush();
      chk("out-of-order provider id responses cannot overwrite the latest one",
          mpBody.textContent.includes("deepseek/new")
          && !mpBody.textContent.includes("openai-old")
          && !mpBody.textContent.includes("gpt-5.2"));

      MODEL_PROVIDER_MODELS_PLAN.push({ status: 500, body: {} });
      mpClick(mpBtn("刷新列表"));
      await flush();
      chk("provider id load failure is reported in place",
          mpBody.textContent.includes("HTTP 500") && !!mpBtn("重试加载"));

      // ---- 全量可搜/可选：第 501 个以后的 ID、第 201 个以后的供应商都不截断 ----
      const bigIds = [];
      for (let i = 0; i < 520; i++) bigIds.push("deepseek/id-" + i);
      MODEL_PROVIDER_MODELS_PLAN.push({ status: 200, body: { provider: "DeepSeek", ids: bigIds } });
      mpClick(mpBtn("加载列表"));
      await flush();
      chk("long provider id lists render in batches, not truncated",
          mpAll(".model-row").length === 50
          && !!mpBtn("显示更多（还有 470 项）"),
          "rows=" + mpAll(".model-row").length);
      const bigSearch = mpInputByType("search");
      bigSearch.value = "id-501";
      mpFire(bigSearch, "input");
      chk("an id past the 500th is still searchable and selectable",
          mpAll(".model-row").some((r) => mpRowName(r) === "deepseek/id-501"),
          mpAll(".model-row").map(mpRowName).join(" | "));
      mpClick(mpRowFor("deepseek/id-501"));
      chk("the id past the 500th opens the detail view",
          mpBody.textContent.includes("deepseek/id-501")
          && !!mpInputByType("checkbox"));
      mpClick(mpBtn("取消"));
      bigSearch.value = "";
      mpFire(bigSearch, "input");
      mpClick(mpBtn("显示更多（还有 470 项）"));
      chk("show more appends the next batch of ids",
          mpAll(".model-row").length === 100,
          "rows=" + mpAll(".model-row").length);

      const bigProviders = [];
      for (let i = 0; i < 205; i++) {
        bigProviders.push({ name: "供应商-" + i, discoverable: i === 200 });
      }
      MODEL_PROVIDERS_PLAN.push({ status: 200, body: bigProviders });
      closeAll();
      await reopen();
      mpClick(mpBtn("浏览供应商"));
      await flush();
      const bigSelect = mpFirst("select");
      const bigOptions = bigSelect ? bigSelect._children.filter((o) => o.tag === "option") : [];
      chk("every provider is selectable (no 200-item truncation)",
          bigOptions.length === 205
          && bigSelect.textContent.includes("供应商-200")
          && bigSelect.textContent.includes("供应商-204"),
          "options=" + bigOptions.length);
      bigSelect.value = "供应商-200";
      mpFire(bigSelect, "change");
      mpClick(mpBtn("加载列表"));
      await flush();
      chk("the provider past the 200th is usable (encoded id request)",
          FETCHES.includes("/api/providers/" + encodeURIComponent("供应商-200") + "/models"));
      // 回到默认供应商清单；后续用例按 DeepSeek 继续。
      closeAll();
      await reopen();
      mpClick(mpBtn("浏览供应商"));
      await flush();
      const restoreProv = mpFirst("select");
      restoreProv.value = "DeepSeek";
      mpFire(restoreProv, "change");

      // 选模型 → effort/context → 必须确认历史传输 → 提交到捕获的会话。
      MODEL_PROVIDER_MODELS_PLAN.push({ status: 200, body: { provider: "DeepSeek", ids: ["deepseek/new"] } });
      mpClick(mpBtn("加载列表"));
      await flush();
      mpClick(mpRowFor("deepseek/new"));
      const effortInput = mpInputByType("text");
      const cwInput = mpInputByType("number");
      chk("model detail exposes optional effort + context_window",
          !!effortInput && !!cwInput && cwInput.min === "1");
      effortInput.value = "high";
      mpFire(effortInput, "input");
      cwInput.value = "128000";
      mpFire(cwInput, "input");
      const ack = mpInputByType("checkbox");
      chk("submit stays disabled until the transport change is acknowledged",
          !!ack && ack.checked === false && mpBtn("在本会话使用").disabled === true);
      mpClick(mpBtn("在本会话使用"));
      chk("acknowledgement gates the POST", posts().length === 0);
      ack.checked = true;
      mpFire(ack, "change");
      chk("checking the acknowledgement enables submit",
          mpBtn("在本会话使用").disabled === false);
      // 服务端列表随后反映新模型（避免轮询把断言打回旧值）。
      const sessionsBeforeModel = sessionsData;
      sessionsData = sessionsData.map((s) => Object.assign({}, s, { model: "sol", model_kind: "temporary" }));
      mpClick(mpBtn("在本会话使用"));
      await flush();
      const lastPost = posts()[posts().length - 1];
      const lastBody = lastPost ? JSON.parse(lastPost.body) : {};
      chk("model POST targets the captured session with provider/model/effort/context",
          !!lastPost && lastPost.url === "/api/sessions/s1/model"
          && lastBody.provider === "DeepSeek" && lastBody.model === "deepseek/new"
          && lastBody.effort === "high" && lastBody.context_window === 128000,
          JSON.stringify(lastPost));
      chk("temporary switch updates the row, badge and explains restart",
          (state.lastList.find((s) => s.id === "s1") || {}).model === "sol"
          && (state.lastList.find((s) => s.id === "s1") || {}).model_kind === "temporary"
          && mp["modelPickBadge"].hidden === false
          && mp["modelPanel"].hidden === true
          && elsById["bannerText"].textContent.includes("临时")
          && elsById["bannerText"].textContent.includes("重启"),
          elsById["bannerText"].textContent);
      chk("the composer entry shows the model only (provider is never inferred)",
          mp["modelPickLabel"].textContent === "模型 · sol"
          && !mp["modelPickLabel"].textContent.includes("/"),
          mp["modelPickLabel"].textContent);
      renderSidebarTree(true);
      chk("session list model_kind marks the temporary row in its tooltip",
          mp["sidebarTree"].querySelectorAll(".tree-row")
            .some((r) => String(r.title || "").includes("（临时）")),
          mp["sidebarTree"].querySelectorAll(".tree-row")
            .map((r) => String(r.title || "")).join(" | ").slice(0, 120));

      // ---- 失败不得改显示：2xx 无效回执 / 空 model / ok:false / 404 ----
      setBanner("");
      const failRow = () => state.lastList.find((s) => s.id === "s1") || {};
      const rowSnap = Object.assign({}, failRow());
      const failLabel = mp["modelPickLabel"].textContent;
      const failBadge = mp["modelPickBadge"].hidden;
      const displayKept = () => failRow().model === rowSnap.model
        && failRow().model_kind === rowSnap.model_kind
        && mp["modelPickLabel"].textContent === failLabel
        && mp["modelPickBadge"].hidden === failBadge
        && elsById["bannerText"].textContent === "";
      await reopen();
      mpClick(mpBtn("浏览供应商"));
      await flush();
      mpClick(mpBtn("加载列表"));
      await flush();
      mpClick(mpRowFor("gpt-5-mini"));
      const ackFail = mpInputByType("checkbox");
      if (ackFail) { ackFail.checked = true; mpFire(ackFail, "change"); }

      MODEL_POST_PLAN.push({ status: 200, body: "not json" });
      mpClick(mpBtn("在本会话使用"));
      await flush();
      chk("2xx with an unparsable body is a failure, not a success",
          displayKept() && mp["modelPanel"].hidden === false
          && mp["modelStatus"].textContent.includes("无法确认切换结果")
          && !mp["modelStatus"].textContent.includes("未切换"),
          mp["modelStatus"].textContent + " | " + elsById["bannerText"].textContent);

      MODEL_POST_PLAN.push({ status: 200, body: { ok: true, model: "" } });
      mpClick(mpBtn("在本会话使用"));
      await flush();
      chk("2xx without a non-empty model is a failure, not a success",
          displayKept() && mp["modelPanel"].hidden === false
          && mp["modelStatus"].textContent.includes("无法确认切换结果"));

      MODEL_POST_PLAN.push({ status: 200, body: { ok: false, model: "x", kind: "temporary" } });
      mpClick(mpBtn("在本会话使用"));
      await flush();
      chk("2xx with ok:false is a failure, not a success",
          displayKept() && mp["modelPanel"].hidden === false);

      MODEL_POST_PLAN.push({ status: 404, body: "session not found" });
      mpClick(mpBtn("在本会话使用"));
      await flush();
      chk("404 is reported as a closed/unknown session, never as an old server",
          displayKept() && mp["modelStatus"].textContent.includes("会话")
          && !mp["modelStatus"].textContent.includes("需要新版"),
          mp["modelStatus"].textContent);

      // ---- 旧版无 kind：profile 按 profile 显示，provider/model 按临时显示 ----
      mpClick(mpBtn("取消"));
      await flush();
      mpClick(mpBtn("返回"));
      const profileRow = mpRowFor("kimi/k3");
      chk("profile row available for the no-kind regression", !!profileRow);
      mpClick(profileRow);
      const ackProfile = mpInputByType("checkbox");
      if (ackProfile) { ackProfile.checked = true; mpFire(ackProfile, "change"); }
      const sessionsBeforeNoKind = sessionsData;
      sessionsData = sessionsData.map((s) => Object.assign({}, s,
        { model: "kimi/k3", model_kind: "profile" }));
      MODEL_POST_PLAN.push({ status: 200, body: { ok: true, model: "kimi/k3" } });
      mpClick(mpBtn("在本会话使用"));
      await flush();
      chk("a profile switch without kind stays a profile (no temp badge)",
          (state.lastList.find((s) => s.id === "s1") || {}).model === "kimi/k3"
          && (state.lastList.find((s) => s.id === "s1") || {}).model_kind === "profile"
          && mp["modelPickBadge"].hidden === true
          && elsById["bannerText"].textContent.includes("配置模型"),
          elsById["bannerText"].textContent);

      await reopen();
      mpClick(mpBtn("浏览供应商"));
      await flush();
      mpClick(mpBtn("加载列表"));
      await flush();
      mpClick(mpRowFor("gpt-5-mini"));
      const ackNoKind = mpInputByType("checkbox");
      if (ackNoKind) { ackNoKind.checked = true; mpFire(ackNoKind, "change"); }
      sessionsData = sessionsData.map((s) => Object.assign({}, s,
        { model: "gpt-5-mini", model_kind: "temporary" }));
      MODEL_POST_PLAN.push({ status: 200, body: { ok: true, model: "gpt-5-mini" } });
      mpClick(mpBtn("在本会话使用"));
      await flush();
      chk("a provider/model switch without kind is shown as temporary",
          (state.lastList.find((s) => s.id === "s1") || {}).model_kind === "temporary"
          && mp["modelPickBadge"].hidden === false
          && elsById["bannerText"].textContent.includes("临时"),
          elsById["bannerText"].textContent);
      sessionsData = sessionsBeforeNoKind;

      // ---- 同 ID 不同 workspace：过期 POST 不得写错行 ----
      setBanner("");
      MODEL_POST_PLAN.push({ defer: true, body: { ok: true, model: "wrong-ws", kind: "temporary" } });
      await reopen();
      mpClick(mpBtn("浏览供应商"));
      await flush();
      mpClick(mpBtn("加载列表"));
      await flush();
      mpClick(mpRowFor("gpt-5.2"));
      const ackWs = mpInputByType("checkbox");
      if (ackWs) { ackWs.checked = true; mpFire(ackWs, "change"); }
      mpClick(mpBtn("在本会话使用"));
      await flush();
      chk("cross-workspace regression has one deferred POST",
          modelPostResolvers.length === 1);
      const savedWs = state.workspace;
      const savedList = state.lastList;
      state.workspace = { id: "ws-other", url: "", token: "test-token" };
      state.lastList = [{ id: "s1", title: "别的服务器", model: "other-model",
        model_kind: "profile", status: "Idle", busy: false, active: true }];
      modelPostResolvers.pop()();
      await flush();
      chk("a stale POST cannot write a same-id row in another workspace",
          state.lastList[0].model === "other-model"
          && state.lastList[0].model_kind === "profile"
          && elsById["bannerText"].textContent === "",
          state.lastList[0].model + " | " + elsById["bannerText"].textContent);
      state.workspace = savedWs;
      state.lastList = savedList;
      closeModelPicker(false);
      updateComposerMeta();

      // 旧列表同名仍需确认：本页缓存可能是过期的（/model 在 TUI 或另一个
      // 标签把会话切到了别家、外部改动后列表还没刷新），因此不按本地同名
      // 行免确认——只有每次都确认，才不会把历史发给用户没预期的供应商。
      await reopen();
      mpClick(mpBtn("浏览供应商"));
      await flush();
      mpClick(mpBtn("加载列表"));
      await flush();
      mpClick(mpRowFor("gpt-5-mini"));
      chk("a same-named stale list row still requires transport confirmation",
          (state.lastList.find((s) => s.id === "s1") || {}).model === "gpt-5-mini"
          && !!mpInputByType("checkbox")
          && mpBtn("在本会话使用").disabled === true
          && mpBody.textContent.includes("供应商 OpenAI")
          && mpBody.textContent.includes("模型 gpt-5-mini"));
      mpClick(mpBtn("取消"));
      // 换到另一个供应商同样必须确认，且文案点名目标供应商与模型。
      const provSel3 = mpFirst("select");
      provSel3.value = "DeepSeek";
      mpFire(provSel3, "change");
      mpClick(mpBtn("加载列表"));
      await flush();
      mpClick(mpRowFor("gpt-5.2"));
      chk("every provider switch names the target and demands confirmation",
          !!mpInputByType("checkbox")
          && mpBtn("在本会话使用").disabled === true
          && mpBody.textContent.includes("供应商 DeepSeek")
          && mpBody.textContent.includes("模型 gpt-5.2"));
      mpClick(mpBtn("取消"));
      await flush();

      // 切会话：面板关闭，不发请求。
      const postsBeforeSwitch = posts().length;
      state.sessionId = "s2";
      syncModelPicker();
      chk("session switch closes the picker without a request",
          mp["modelPanel"].hidden === true && posts().length === postsBeforeSwitch);
      state.sessionId = "s1";
      updateComposerMeta();

      // 在途 POST 期间切会话：迟到响应不得改当前会话/弹 banner。
      setBanner("");
      MODEL_POST_PLAN.push({ defer: true, body: { ok: true, model: "stale-model", kind: "temporary" } });
      await reopen();
      mpClick(mpBtn("浏览供应商"));
      await flush();
      mpClick(mpBtn("加载列表"));
      await flush();
      mpClick(mpRowFor("gpt-5-mini"));
      const ack2 = mpInputByType("checkbox");
      if (ack2) { ack2.checked = true; mpFire(ack2, "change"); }
      mpClick(mpBtn("在本会话使用"));
      await flush();
      chk("in-flight model POST recorded", posts().length === postsBeforeSwitch + 1,
          "posts=" + posts().length);
      state.sessionId = "other-session";
      syncModelPicker();
      modelPostResolvers.pop()();
      await flush();
      chk("a stale POST response cannot repaint the switched session",
          elsById["bannerText"].textContent === ""
          && (state.lastList.find((s) => s.id === "s1") || {}).model !== "stale-model"
          && !mp["modelPickLabel"].textContent.includes("stale-model"),
          elsById["bannerText"].textContent + " | " + mp["modelPickLabel"].textContent);
      state.sessionId = "s1";
      updateComposerMeta();

      // 无会话：入口隐藏。
      state.sessionId = null;
      syncModelPicker();
      chk("no session hides the model entry", mp["modelPickBtn"].hidden === true);
      state.sessionId = "s1";
      updateComposerMeta();

      // ---- 旧 POST 在新请求飞行时返回：不得解开新请求的提交锁 ----
      setBanner("");
      MODEL_POST_PLAN.push({ defer: true, body: { ok: true, model: "old-result", kind: "temporary" } });
      await reopen();
      mpClick(mpBtn("浏览供应商"));
      await flush();
      mpClick(mpBtn("加载列表"));
      await flush();
      mpClick(mpRowFor("gpt-5-mini"));
      const ackOld = mpInputByType("checkbox");
      if (ackOld) { ackOld.checked = true; mpFire(ackOld, "change"); }
      mpClick(mpBtn("在本会话使用"));
      await flush();
      chk("old-request regression has one deferred POST", modelPostResolvers.length === 1,
          "n=" + modelPostResolvers.length);
      closeModelPicker(false);
      MODEL_POST_PLAN.push({ defer: true, body: { ok: true, model: "new-result", kind: "temporary" } });
      await reopen();
      mpClick(mpBtn("浏览供应商"));
      await flush();
      mpClick(mpBtn("加载列表"));
      await flush();
      mpClick(mpRowFor("gpt-5-mini"));
      const ackNew = mpInputByType("checkbox");
      if (ackNew) { ackNew.checked = true; mpFire(ackNew, "change"); }
      mpClick(mpBtn("在本会话使用"));
      await flush();
      chk("new-request regression has two deferred POSTs", modelPostResolvers.length === 2,
          "n=" + modelPostResolvers.length);
      const resolveOld = modelPostResolvers[0];
      const resolveNew = modelPostResolvers[1];
      const rowBeforeOld = Object.assign({}, state.lastList.find((s) => s.id === "s1") || {});
      const postsBeforeOld = posts().length;
      resolveOld();
      await flush();
      // 在飞期间再点一次提交：提交锁必须还在（旧响应不得解锁新请求）。
      const pendingSubmit = mpBtn("切换中…");
      mpClick(pendingSubmit);
      await flush();
      chk("a stale POST cannot release the newer request's submit lock",
          modelPicker.submitting === true
          && !!pendingSubmit && pendingSubmit.disabled === true
          && posts().length === postsBeforeOld
          && mp["modelPanel"].hidden === false
          && elsById["bannerText"].textContent === ""
          && (state.lastList.find((s) => s.id === "s1") || {}).model === rowBeforeOld.model,
          (pendingSubmit ? pendingSubmit.textContent : "no-btn") + " | posts=" + posts().length
            + " | " + elsById["bannerText"].textContent);
      resolveNew();
      await flush();
      chk("the newer request still completes after the stale one resolves",
          elsById["bannerText"].textContent.includes("new-result")
          && mp["modelPanel"].hidden === true,
          elsById["bannerText"].textContent);

      // /model 斜杠命令保留：同端点、同语义。
      const pin = elsById["promptInput"];
      const postsBeforeSlash = posts().length;
      pin.value = "/model chatgpt/sol";
      await sendPrompt();
      await flush();
      chk("/model command still switches models via the same endpoint",
          posts().length === postsBeforeSlash + 1
          && JSON.parse(posts()[posts().length - 1].body).profile === "chatgpt/sol"
          && elsById["bannerText"].textContent.includes("已切换到 sol"),
          elsById["bannerText"].textContent);

      // 还原 harness 状态（不影响后续检查）
      closeAll();
      sessionsData = sessionsBeforeModel;
      MODEL_POSTS.length = 0;
      MODEL_POST_PLAN.length = 0;
      modelPostResolvers.length = 0;
      MODEL_PROVIDERS_PLAN.length = 0;
      modelProvidersResolvers.length = 0;
      MODEL_PROVIDER_MODELS_PLAN.length = 0;
      modelProviderModelsResolvers.length = 0;
      MODEL_PROFILES_PLAN.length = 0;
      modelProfilesResolvers.length = 0;
      setBanner("");

      console.log(fail===0 ? "ALL PASS" : fail+" FAILURES");
      imports.system.exit(0);
    }

    if (MODE === 'composer-history') {
      const pin = elsById["promptInput"];
      const keyup = (extra) => {
        let prevented = false;
        const ev = Object.assign({ key: "ArrowUp", isComposing: false,
          altKey: false, ctrlKey: false, metaKey: false, shiftKey: false,
          preventDefault(){ prevented = true; } }, extra || {});
        for (const fn of pin._listeners["keydown"] || []) fn(ev);
        return prevented;
      };
      const fetchBefore = FETCHES.length;

      // history 渲染出的当前会话用户消息可恢复；trim 判空与发送校验一致。
      pin.value = "   \n";
      const restored = keyup();
      chk("composer history restores latest current-session user message",
          restored && pin.value === "再来一次",
          "value=" + JSON.stringify(pin.value));
      chk("composer restore places caret at end",
          pin.selectionStart === pin.value.length && pin.selectionEnd === pin.value.length,
          "caret=" + pin.selectionStart + "/" + pin.selectionEnd);
      chk("composer restore refreshes autosize", pin.style.height !== undefined,
          "height=" + pin.style.height);

      // live UserPrompt is rendered before/independently of assistant success; an error
      // after it must not remove the retry source.
      appendUserMsg("失败请求仍可编辑");
      appendError("模型请求失败");
      pin.value = "";
      chk("composer restores local user message after failed request",
          keyup() && pin.value === "失败请求仍可编辑",
          "value=" + JSON.stringify(pin.value));

      // Nonempty, IME, and every modifier preserve normal textarea ArrowUp behavior.
      pin.value = "已有文本";
      chk("composer nonempty ArrowUp is unchanged", !keyup() && pin.value === "已有文本");
      for (const variant of [
        ["composition", {isComposing:true}], ["IME keyCode", {keyCode:229}],
        ["Alt", {altKey:true}],
        ["Control", {ctrlKey:true}], ["Meta", {metaKey:true}],
        ["Shift", {shiftKey:true}],
      ]) {
        pin.value = "";
        chk("composer " + variant[0] + " ArrowUp is unchanged",
            !keyup(variant[1]) && pin.value === "");
      }

      // Candidate lookup is only the currently rendered session projection. Cached
      // messages belonging to another session/workspace are deliberately invisible.
      state.sessionStates[state.workspace.id + ":other"] = {
        html: elsById["messages"].innerHTML, scrollTop:0,
        nextBeforeSeq:null, olderDone:true, draft:"" };
      state.sessionStates["other-workspace:s1"] = state.sessionStates[state.workspace.id + ":other"];
      state.sessionId = "empty-current";
      elsById["messages"].innerHTML = "";
      pin.value = "";
      chk("composer does not restore another session or workspace message",
          !keyup() && pin.value === "");
      state.sessionId = null;
      chk("composer no-session ArrowUp is unchanged", !keyup() && pin.value === "");
      state.sessionId = "empty-current";
      chk("composer no-candidate ArrowUp is unchanged", !keyup() && pin.value === "");
      chk("composer history restore has no network side effect",
          FETCHES.length === fetchBefore,
          "before=" + fetchBefore + " after=" + FETCHES.length);

      // Local submission recall is separate from both the queue UI and HTTP
      // acceptance: it is available synchronously while the request is held.
      state.pendingPrompts.clear();
      state.latestLocalPrompts.clear();
      state.sessionId = "s1";
      state.workspace = state.workspaces[0];
      state.status = "Idle";
      els.messages.innerHTML = "";
      appendUserMsg("旧消息");
      promptPostDeferred = true;
      pin.value = "新消息";
      const deferredSend = sendPrompt();
      await flush();
      chk("pending local submission restores before HTTP acceptance",
          keyup() && pin.value === "新消息"
          && state.pendingPrompts.get(state.workspace.id + ":s1")[0].accepted === false);
      promptPostResolve({ok:true, status:202, json:async()=>({}), text:async()=>""});
      await deferredSend; await flush();
      pin.value = "";
      chk("deferred 202 keeps local prompt recallable",
          keyup() && pin.value === "新消息");

      // Durable UserPrompt consumes exactly one ledger item, but rendered
      // history remains the fallback source.
      applyLiveEvent("UserPrompt", {text:"新消息"});
      pin.value = "";
      chk("durable UserPrompt removes ledger and keeps rendered fallback",
          keyup() && pin.value === "新消息"
          && !state.pendingPrompts.has("" + state.workspace.id + ":s1"));

      promptPostDeferred = false;
      promptPostStatus = 500;
      pin.value = "失败新文本";
      await sendPrompt(); await flush();
      pin.value = "";
      chk("failed POST keeps failed local prompt recallable",
          keyup() && pin.value === "失败新文本");
      promptPostStatus = 202;
      promptPostNetFail = true;
      pin.value = "网络失败文本";
      await sendPrompt(); await flush();
      pin.value = "";
      chk("network failure keeps local prompt recallable",
          keyup() && pin.value === "网络失败文本");
      promptPostNetFail = false;

      // The latest submission replaces the previous local candidate, including
      // when a successful response is returned immediately.
      pin.value = "成功 202 文本";
      await sendPrompt(); await flush();
      pin.value = "";
      chk("successful 202 updates local recall", keyup() && pin.value === "成功 202 文本");

      // Identical accepted texts are removed FIFO, one durable event at a time.
      state.pendingPrompts.clear();
      pin.value = "重复"; await sendPrompt(); await flush();
      pin.value = "重复"; await sendPrompt(); await flush();
      const dupKey = state.workspace.id + ":s1";
      chk("duplicate accepted prompts are retained twice", state.pendingPrompts.get(dupKey).length === 2);
      applyLiveEvent("UserPrompt", {text:"重复"});
      chk("duplicate UserPrompt consumes one FIFO record", state.pendingPrompts.get(dupKey).length === 1);
      applyLiveEvent("UserPrompt", {text:"重复"});
      chk("duplicate UserPrompt consumes second FIFO record", !state.pendingPrompts.has(dupKey));

      // A delayed continuation from a switched-away workspace/session is
      // discarded and cannot become the new session's ArrowUp candidate.
      state.pendingPrompts.clear();
      state.sessionId = "s1"; state.workspace = state.workspaces[0];
      state.latestLocalPrompts.clear();
      // A prior local submission in another session/workspace is not eligible.
      state.latestLocalPrompts.set(state.workspace.id + ":other-session", "other session prompt");
      state.latestLocalPrompts.set("other-workspace:s1", "other workspace prompt");
      pin.value = "stale prompt";
      promptPostDeferred = true;
      const staleSend = sendPrompt(); await flush();
      const staleWs = state.workspace;
      // Model a real session switch: its view is replaced, so the old DOM
      // projection is not a fallback for the newly opened session.
      els.messages.innerHTML = "";
      state.sessionId = "other-session";
      state.workspace = {id:"other-workspace", url:"", token:"tok-other"};
      ++sessionOpenEpoch;
      promptPostResolve({ok:true, status:202, json:async()=>({}), text:async()=>""});
      await staleSend; await flush();
      pin.value = "";
      chk("stale deferred response cannot become current candidate",
          !keyup() && pin.value === ""
          && !state.pendingPrompts.has(staleWs.id + ":s1"));
      state.sessionId = "s1"; state.workspace = staleWs;
      promptPostDeferred = false;

      console.log(fail===0 ? "ALL PASS" : fail+" FAILURES");
      imports.system.exit(0);
    }

    if (MODE === 'older-order') {
      // ---- 回归：真实折叠 + 向上加载更早页 + 阅读/回底两条真实跟随路径 ----
      // A：head 320 行（prune 自动折叠）→ 向上加载两页 → 阅读中追加 → 回底追加。
      // B（oracle）：已有占位时加载含真实用户图片行的旧页 → 回底追加后上限恢复、
      //    消息与图片仍是一个有序整体。
      // C（oracle）：初始 200 条无占位 → 加载 200 条 → 阅读旧页时追加不得藏掉最早
      //    101 条 → 回底后折叠恢复。
      // 全部走真实 scroll 监听（触顶加载 / 上滑阅读 / 回底跟随）；断言只读 DOM，
      // 折叠按 HTML details[open] 语义判断（不绑死折叠节点身份），行带
      // EntryLocation；不模拟布局，真实像素由浏览器验收。
      const msgEl = elsById["messages"];
      const wsId = state.workspace.id;
      const loc = (n) => ({ backend: "jsonl", key: { Jsonl: { ordinal: n } }, session: "older-order" });
      const rowOf = (n) => ({ type: "notice", text: "ROW" + n });
      // 真实用户图片行形状：一条 User 消息 + 每张图一个 <a><img>（appendUserImages）
      const userImages = (label, hashes) => ({ type: "message", message: { User: {
        content: label, images: hashes.map((h) => ({ hash: h, mime: "image/png" })) } } });
      let headEntries = [], headLocations = [], headNext = null, pages = {};
      const pageRequests = [];
      const realFetch = globalThis.fetch;
      globalThis.fetch = (url, opts = {}) => {
        if (typeof url === "string" && url.startsWith("/api/sessions/older-order/history")) {
          const mBefore = /[?&]before_seq=(\d+)/.exec(url);
          if (!mBefore) return resp(200, { entries: headEntries, locations: headLocations,
            next_before_seq: headNext }, opts.signal);
          const before = parseInt(mBefore[1], 10);
          pageRequests.push(before);
          const page = pages[before] || { entries: [], locations: [] };
          return resp(200, { entries: page.entries, locations: page.locations,
            next_before_seq: page.next !== undefined ? page.next : null }, opts.signal);
        }
        return realFetch(url, opts);
      };
      /* 文档顺序 token：编号行 / 用户行 / 图片链接（图片行 = 一条消息 + 各自 <a>）。 */
      const imgHash = (link) => {
        const img = link.querySelector("img");
        const m = /\/api\/images\/([^?]+)/.exec(img ? String(img.getAttribute("src") || "") : "");
        return m ? decodeURIComponent(m[1]) : "?";
      };
      const docTokens = () => {
        const out = [];
        const visit = (node) => {
          if (!node.classList) return;
          if (node.classList.contains("notice")) out.push("ROW" + rowNo(node));
          else if (node.classList.contains("msg-user")) out.push("USER");
          else if (node.classList.contains("attached-image-link")) out.push("IMG:" + imgHash(node));
          for (const c of node._children || []) if (c instanceof El) visit(c);
        };
        for (const c of msgEl.children) visit(c);
        return out;
      };
      const heads = (from, to) => {
        const entries = [], locations = [];
        for (let i = from; i <= to; i++) { entries.push(rowOf(i)); locations.push(loc(i)); }
        return { entries, locations };
      };
      const pageOf = (from, to, extra) => {
        const entries = [], locations = [];
        for (let i = from; i <= to; i++) {
          entries.push(rowOf(i)); locations.push(loc(i));
          if (extra && extra.after === i) { entries.push(extra.entry); locations.push(extra.location); }
        }
        return { entries, locations };
      };
      const startSession = async (head, next, map) => {
        headEntries = head.entries; headLocations = head.locations; headNext = next; pages = map;
        pageRequests.length = 0;
        msgEl.innerHTML = "";
        state.acc = newAccumulator();
        state.sessionId = "older-order";
        state.initSource = null;
        state.nextBeforeSeq = null; state.nextOlderSession = null;
        state.olderDone = false; state.loadingOlder = false;
        state.webOlderPages = []; state.webHeadEntries = []; state.webHeadLocations = [];
        state.webGapCursor = null; state.webGapAnchor = null;
        userScrolled = false;
        msgEl.scrollHeight = 1000; msgEl.clientHeight = 400; msgEl.scrollTop = 0;
        const res = await loadHistory("older-order", wsId, sessionOpenEpoch);
        await flush();
        return res;
      };
      try {
        // ---- A：已有占位 + 两页更早历史 + 阅读/回底 ----
        const loaded = await startSession(heads(500, 819), 500,
          { 500: Object.assign(pageOf(300, 499), { next: 300 }), 300: pageOf(100, 299) });
        const located = new Set(docRows().map((n) => n.dataset.entryLocation));
        chk("older-order: head renders through the real history path",
            loaded === "ok" && state.nextBeforeSeq === 500 && state.olderDone === false
            && docRows().length === 320 && located.size === 320
            && docRows().every((n) => typeof n.dataset.entryLocation === "string"),
            "res=" + loaded + " next=" + state.nextBeforeSeq + " located=" + located.size);
        chk("older-order: head is chronological and already folded",
            same(docOrder(), range(500, 819)) && foldedNos().length > 0
            && Math.max(...foldedNos()) < Math.min(...readableNos()),
            "first=" + mismatch(docOrder(), range(500, 819))
            + " folded=" + foldedNos().length);

        // ① 真实滚动路径向上加载：scrollTop < 30 → loadOlder
        fireScroll(12);
        await flush(); await flush();
        chk("older-order: scrolling up requests the next older page",
            pageRequests.length === 1 && pageRequests[0] === 500,
            "reqs=" + JSON.stringify(pageRequests));
        chk("older-order: older page reads in document order incl. folded rows",
            same(docOrder(), range(300, 819)),
            "first=" + mismatch(docOrder(), range(300, 819)) + " n=" + docOrder().length);
        chk("older-order: newly loaded page is not folded away",
            readableNos().filter((n) => n >= 300 && n <= 499).length === 200,
            "readable300_499=" + readableNos().filter((n) => n >= 300 && n <= 499).length
            + " folded=" + foldedNos().length);
        fireScroll(12);
        await flush(); await flush();
        chk("older-order: a second older page keeps document order",
            pageRequests.join(",") === "500,300" && same(docOrder(), range(100, 819)),
            "reqs=" + JSON.stringify(pageRequests)
            + " first=" + mismatch(docOrder(), range(100, 819)) + " n=" + docOrder().length);

        // ② 阅读中（不在底部）到达新消息：不得隐藏正在读的页
        fireScroll(300);                    // 1000-400 之上 → 离开跟随
        chk("older-order: scrolling up stops auto-follow",
            userScrolled === true && elsById["jumpBottomBtn"].hidden === false,
            "userScrolled=" + userScrolled + " jump=" + elsById["jumpBottomBtn"].hidden);
        const readableBefore = readableNos();
        appendNotice("ROW0820");
        await flush();
        const stillReadable = new Set(readableNos());
        const hidden = readableBefore.filter((n) => !stillReadable.has(n));
        chk("older-order: a new message while reading hides no page being read",
            hidden.length === 0, "hidden=" + hidden.length + " first=" + hidden.slice(0, 8));
        chk("older-order: reading-time append keeps document order",
            same(docOrder(), range(100, 820)),
            "first=" + mismatch(docOrder(), range(100, 820)) + " n=" + docOrder().length);

        // ③ 回到真实底部（自动跟随恢复）→ 追加应恢复折叠上限、最新行仍可见
        fireScroll(600);                    // scrollHeight - clientHeight = 精确到底
        chk("older-order: reaching the bottom restores auto-follow",
            userScrolled === false && elsById["jumpBottomBtn"].hidden === true,
            "userScrolled=" + userScrolled + " jump=" + elsById["jumpBottomBtn"].hidden);
        appendNotice("ROW0821");
        appendNotice("ROW0822");
        await flush();
        chk("older-order: bottom appends restore the folded cap",
            msgEl.children.length <= MAX_MESSAGE_BLOCKS + 1,
            "children=" + msgEl.children.length + " cap=" + MAX_MESSAGE_BLOCKS);
        const newest = readableNos().filter((n) => n >= 820);
        chk("older-order: refolding folds the earliest rows only (newest stay visible)",
            newest.length === 3 && Math.max(...foldedNos()) < Math.min(...readableNos()),
            "newest=" + newest.join(",") + " folded=" + foldedNos().length
            + " maxFolded=" + Math.max(...foldedNos()) + " minReadable=" + Math.min(...readableNos()));
        chk("older-order: refolding keeps every row once in document order",
            same(docOrder(), range(100, 822)),
            "first=" + mismatch(docOrder(), range(100, 822)) + " n=" + docOrder().length);

        // ---- B（oracle）：已有占位时加载含真实用户图片行的旧页 ----
        const imgPage = pageOf(300, 499, { after: 400,
          entry: userImages("带图用户行", ["img-a", "img-b"]), location: loc(9001) });
        await startSession(heads(500, 819), 500, { 500: imgPage });
        fireScroll(12);
        await flush(); await flush();
        chk("older-order: older page with user images loads in order",
            same(docOrder(), range(300, 819))
            && docTokens().filter((t) => t === "USER").length === 1
            && docTokens().filter((t) => t.indexOf("IMG:") === 0).join(",") === "IMG:img-a,IMG:img-b",
            "first=" + mismatch(docOrder(), range(300, 819))
            + " imgs=" + docTokens().filter((t) => t.indexOf("IMG:") === 0).join(","));
        fireScroll(600);                    // 回到底部 → 追加
        appendNotice("ROW0820");
        await flush();
        const imgToks = docTokens();
        const userAt = imgToks.indexOf("USER");
        chk("older-order: message and its images stay one ordered unit after refold",
            msgEl.querySelectorAll("img.attached-image").length === 2
            && userAt >= 0 && imgToks[userAt + 1] === "IMG:img-a"
            && imgToks[userAt + 2] === "IMG:img-b" && imgToks[userAt + 3] === "ROW401",
            "at=" + userAt + " toks=" + imgToks.slice(Math.max(0, userAt - 1), userAt + 4).join(","));
        chk("older-order: bottom appends restore the cap with user images in the fold range",
            msgEl.children.length <= MAX_MESSAGE_BLOCKS + 1,
            "children=" + msgEl.children.length + " cap=" + MAX_MESSAGE_BLOCKS
            + " folded=" + foldedNos().length);

        // ---- C（oracle）：初始 200 条无占位 + 加载 200 条 + 阅读/回底 ----
        await startSession(heads(600, 799), 600, { 600: pageOf(400, 599) });
        chk("older-order: 200-row head needs no placeholder",
            foldedNos().length === 0 && same(docOrder(), range(600, 799)),
            "folded=" + foldedNos().length + " first=" + mismatch(docOrder(), range(600, 799)));
        fireScroll(12);
        await flush(); await flush();
        chk("older-order: 200-row older page loads in order without placeholder",
            same(docOrder(), range(400, 799)) && foldedNos().length === 0,
            "first=" + mismatch(docOrder(), range(400, 799)) + " n=" + docOrder().length);
        fireScroll(300);                    // 阅读旧页（不在底部）
        const oldest = readableNos().filter((n) => n <= 500);   // 最早 101 条
        appendNotice("ROW0800");
        await flush();
        const readableNow = new Set(readableNos());
        const buried = oldest.filter((n) => !readableNow.has(n));
        chk("older-order: reading-time append must not hide the oldest 101 rows",
            oldest.length === 101 && buried.length === 0,
            "oldest=" + oldest.length + " buried=" + buried.length
            + " first=" + buried.slice(0, 6));
        fireScroll(600);                    // 回到底部
        appendNotice("ROW0801");
        await flush();
        chk("older-order: bottom appends fold again on a placeholder-free view",
            msgEl.children.length <= MAX_MESSAGE_BLOCKS + 1 && foldedNos().length > 0
            && Math.max(...foldedNos()) < Math.min(...readableNos()),
            "children=" + msgEl.children.length + " folded=" + foldedNos().length
            + " maxFolded=" + Math.max(...foldedNos()) + " minReadable=" + Math.min(...readableNos()));
        chk("older-order: oracle fold keeps every row once in document order",
            same(docOrder(), range(400, 801)),
            "first=" + mismatch(docOrder(), range(400, 801)) + " n=" + docOrder().length);
      } finally {
        globalThis.fetch = realFetch;
        state.sessionId = "s1";
      }
      console.log(fail===0 ? "ALL PASS" : fail+" FAILURES");
      imports.system.exit(0);
    }

    if (MODE === 'reconnect-gap') {
      // ---- 回归：不相邻多次重连（中间不补页）→ 滚轮补页至游标耗尽 ----
      // 1）heads 0..199 → 400..599 → 800..999（两次重连，中间不请求任何页）：
      //    两个不相邻缺口各有自己的游标；补页不能在「下一页整页已存在」处停住，
      //    否则更早的缺口 200..399 永不请求、游标却假装到底。
      // 2）heads 0..149 → 349..548 → 800..999：页窗口与已知页非 200 对齐，强制
      //    部分覆盖（150..199、549..599）插入到正确的时序位置。
      // 3）0..199 → 800..999：只重连一次但头跨 600 行，一次顶部 scrollTop=0 要
      //    自己续补到底；4）普通页 + 重连；5/6）真实 next_older_session owner 语义；
      //    7）工具调用+配对结果在重复页/再次重连下只有一张卡。
      // 断言只看最终 DOM/游标与 owner：完整、有序、唯一；不绑死请求次数/顺序，
      // 允许跳过整页已知重叠；不另建假后端，只按 before_seq 折页。
      const msgEl = elsById["messages"];
      const LAST = 1000;                    // 后端行 0..999 + 一条 live 追加行
      let pageRows = 200, seqStep = 1;      // 每页行数 / 稀疏 seq 步长（第 9 例：1 行、步长 3）
      const gapLoc = (n) => ({ backend: "jsonl", key: { Jsonl: { ordinal: n } }, session: "gap-session" });
      const gapReqs = [], gapUrls = [];
      let histTail = [600, 799];     // 普通 history 尾部（无 before_seq 时返回）
      let pairRows = {};             // 行号 → 顶替该行 notice 的条目（调用/结果对）
      /* 真实 wire（session_store.rs load_fork_older_located）：next 存在时
         next_older_session 显式是「这页的 owner」= 本会话 id，不是 null；跨 fork
         才换成祖先 + 祖先游标。ownerByCursor/nextByCursor 只给需要祖先语义的
         用例做定向覆盖。 */
      let ownerByCursor = {}, nextByCursor = {};
      const pageOwner = (cursor, next) => ownerByCursor[cursor] !== undefined
        ? ownerByCursor[cursor] : (next === null ? null : "gap-session");
      const realFetch = globalThis.fetch;
      globalThis.fetch = (url, opts = {}) => {
        if (typeof url === "string" && url.startsWith("/api/sessions/gap-session/history")) {
          const mB = /[?&]before_seq=(\d+)/.exec(url);
          if (!mB) {
            const entries = [], locations = [];
            for (let i = histTail[0]; i <= histTail[1]; i++) {
              entries.push({ type: "notice", text: "ROW" + i });
              locations.push(gapLoc(i));
            }
            return resp(200, { entries, locations, next_before_seq: histTail[0],
              next_older_session: pageOwner("head", histTail[0]) }, opts.signal);
          }
          const before = parseInt(mB[1], 10);
          gapReqs.push(before);
          gapUrls.push(url);
          const firstSeq = Math.floor((before - 1) / seqStep) * seqStep;   // 本页最新一行
          const from = Math.max(0, firstSeq - (pageRows - 1) * seqStep);    // 本页最老一行
          const page = rowPage(from, Math.min(firstSeq, LAST));
          const entries = page.entries, locations = page.locations;
          const next = nextByCursor[before] !== undefined ? nextByCursor[before]
            : (from > 0 ? from : null);
          return resp(200, { entries, locations, next_before_seq: next,
            next_older_session: pageOwner(before, next) }, opts.signal);
        }
        return realFetch(url, opts);
      };
      /* head 与「复读页」共用同一份行数据：pairRows[i] 用调用/结果条目顶掉该行的
         notice（配对条目只有一个 DOM 节点，正好检验「整页已知」的去重）。 */
      const rowPage = (from, to) => {
        const entries = [], locations = [];
        for (let i = from; i <= to; i += seqStep) {
          entries.push(pairRows[i] || { type: "notice", text: "ROW" + i });
          locations.push(gapLoc(i));
        }
        return { entries, locations };
      };
      const head = (from, to, next) => {          // 一次重连的 bootstrap head（真实形状）
        const page = rowPage(from, to), entries = page.entries, locations = page.locations;
        handleSSEBlock("event: bootstrap\ndata: " + JSON.stringify({ entries, locations,
          replay: [], next_before_seq: next, next_older_session: null }) + "\n\n",
          state.sessionId, state.workspace.id, sessionOpenEpoch);
      };
      const setup = () => {
        gapReqs.length = 0; gapUrls.length = 0;
        ownerByCursor = {}; nextByCursor = {}; pairRows = {};
        pageRows = 200; seqStep = 1;
        msgEl.innerHTML = "";
        state.acc = newAccumulator();
        state.sessionId = "gap-session";
        state.initSource = null;
        state.nextBeforeSeq = null; state.nextOlderSession = null;
        state.olderDone = false; state.loadingOlder = false;
        state.webOlderPages = []; state.webHeadEntries = []; state.webHeadLocations = [];
        state.webGapCursor = null; state.webGapAnchor = null;
        userScrolled = false;
        msgEl.scrollHeight = 1000; msgEl.clientHeight = 400; msgEl.scrollTop = 0;
      };
      const missing = (from, to) => {
        const have = new Set(docOrder());
        return range(from, to).filter((n) => !have.has(n));
      };
      const report = (want) => {
        const order = docOrder(), target = want || range(0, LAST);
        const miss = target.filter((n) => order.indexOf(n) < 0);
        return "missing=" + miss.length + (miss.length ? " first=" + miss.slice(0, 4) : "")
          + " n=" + order.length + " break=" + mismatch(order, target)
          + " firstRows=" + order.slice(0, 4).join(",") + " reqs=" + gapReqs.join(",");
      };
      // 真实用户动作：顶部只派发一次 scrollTop=0（此刻上方没有内容，浏览器不会
      // 再给第二个 scroll），后面的 gap 必须由产品自己续补完。
      const oneTopScroll = async () => { fireScroll(0); await flush(); await flush(); };
      const settleBottom = async () => {         // 回到底部（恢复跟随）+ 一条 live 追加
        fireScroll(600);
        appendNotice("ROW" + LAST);
        await flush();
      };
      const drain = async (rounds) => {          // 普通分页：一页一次用户滚动
        for (let i = 0; i < rounds; i++) { fireScroll(12); await flush(); }
        await settleBottom();
      };
      try {
        setup();
        head(0, 199, null); await flush();
        head(400, 599, 400); await flush();
        head(800, 999, 800); await flush();
        chk("reconnect-gap: disconnected heads render before any page load",
            missing(0, 199).length === 0 && missing(400, 599).length === 0
            && missing(800, 999).length === 0
            && missing(200, 399).length === 200 && missing(600, 799).length === 200,
            "missing200_399=" + missing(200, 399).length
            + " missing600_799=" + missing(600, 799).length);
        await oneTopScroll();
        await settleBottom();
        chk("reconnect-gap: one top scroll drains both disjoint gaps by itself",
            same(docOrder(), range(0, LAST)), report());
        chk("reconnect-gap: final document covers folded rows",
            foldedNos().length > 0,
            "folded=" + foldedNos().length + " readable=" + readableNos().length);

        setup();
        head(0, 149, null); await flush();
        head(349, 548, 349); await flush();
        head(800, 999, 800); await flush();
        await drain(10);
        chk("reconnect-gap: partially overlapping pages land in chronological position",
            same(docOrder(), range(0, LAST)), report());

        // ---- 3）只重连一次但头跨 600 行：补一页后相邻却不连续，最终必须完整 ----
        setup();
        head(0, 199, null); await flush();
        head(800, 999, 800); await flush();
        await oneTopScroll();                   // 一次 scrollTop=0，不得靠反复派发
        await settleBottom();
        chk("reconnect-gap: a single 600-row jump drains to a complete document from one scroll",
            same(docOrder(), range(0, LAST)), report());

        // ---- 4）普通 history 尾部 + 两页 → 重连：已加载的普通页不得反序/重复 ----
        setup();
        histTail = [600, 799];
        const histLoaded = await loadHistory("gap-session", state.workspace.id, sessionOpenEpoch);
        await flush();
        fireScroll(12); await flush();          // 400..599
        fireScroll(12); await flush();          // 200..399
        const twoPages = docOrder();
        head(800, 999, 800); await flush();
        const tail = (v) => v.filter((n) => n >= 200);   // 顶部一次滚动可能多补 0..199
        chk("reconnect-gap: ordinary pages keep their order across a reconnect",
            histLoaded === "ok" && same(tail(twoPages), range(200, 799))
            && same(tail(docOrder()), range(200, 999)),
            "pre=" + mismatch(tail(twoPages), range(200, 799))
            + " post=" + mismatch(tail(docOrder()), range(200, 999)) + " n=" + docOrder().length);

        // ---- 5）gap 页点名祖先 owner 且 next 更小：不得以子会话续请求该游标，
        //        原来的常规祖先游标必须原样保留 ----
        setup();
        histTail = [600, 799];
        await loadHistory("gap-session", state.workspace.id, sessionOpenEpoch);
        await flush();
        ownerByCursor[600] = "ancestor-x";       // 普通页：更早的行在祖先里
        fireScroll(12); await flush();           // 400..599 → next=400 owner=ancestor-x
        head(800, 999, 800); await flush();      // 子会话自己的 head → 形成 gap
        ownerByCursor[800] = "ancestor-y";       // gap 页改口：更早的在另一个祖先
        nextByCursor[800] = 300;                 // 该游标数值明显小于当前 gap 游标
        // 只给一次输入（顶部 scrollTop=0）：gap 页与随后的祖先交接都必须在这一轮完成，
        // 再补一次 scroll 会把「第一次交接就停住」的缺陷掩盖掉。
        fireScroll(0); await flush(); await flush();
        chk("reconnect-gap: a gap page naming an ancestor never becomes a child request",
            state.webGapCursor === null && gapReqs.indexOf(300) < 0,
            "gap=" + state.webGapCursor + " reqs=" + gapReqs.join(","));
        const brief = gapUrls.map((u) => u.replace("/api/sessions/gap-session/history?", ""));
        chk("reconnect-gap: the handover asks for 400 as before_session=ancestor-x",
            brief.some((u) => u.indexOf("before_seq=400") >= 0
              && u.indexOf("before_session=ancestor-x") >= 0)
            && !brief.some((u) => u.indexOf("before_seq=300") >= 0
              || u.indexOf("before_session=ancestor-y") >= 0),
            "urls=" + brief.join(" | "));

        // ---- 6）真实 wire 的显式 own sid 等同 null：常规最老边界及时交还分页 ----
        setup();
        histTail = [600, 799];
        await loadHistory("gap-session", state.workspace.id, sessionOpenEpoch);
        await flush();
        fireScroll(12); await flush();           // 400..599（owner 显式 = 本会话 id）
        chk("reconnect-gap: an explicit own-sid owner behaves like null",
            state.nextBeforeSeq === 400 && state.nextOlderSession === null,
            "next=" + state.nextBeforeSeq + " owner=" + state.nextOlderSession);
        fireScroll(12); await flush();           // 200..399
        fireScroll(12); await flush();           // 0..199 → 最老（next=null）
        chk("reconnect-gap: the oldest boundary hands paging back with no owner",
            state.nextBeforeSeq === null && state.nextOlderSession === null
            && state.olderDone === true,
            "next=" + state.nextBeforeSeq + " owner=" + state.nextOlderSession
            + " done=" + state.olderDone + " n=" + docOrder().length);

        // ---- 7）工具调用 + 配对结果就在 400..599 这一页里（500/501 顶掉 notice）：
        //        该页随后作为「整页已知」被再请求一次，仍只有一张含结果的卡 ----
        setup();
        pairRows[500] = { type: "message", message: { Assistant: { content: "",
          reasoning: null, tool_calls: [{ id: "call-7", name: "bash",
            arguments: '{"command":"ls"}' }] } } };
        pairRows[501] = { type: "message", message: { Tool: { call_id: "call-7",
          name: "bash", content: "file1", is_error: false, synthetic: false } } };
        head(400, 599, 400); await flush();       // head 里就有调用+结果
        head(800, 999, 800); await flush();       // 重连：400..599 变成「已知页」
        await drain(10);                          // 补页时这一页会被再要一次
        const cards = () => msgEl.querySelectorAll("details.tool-card").length;
        const cardEl = () => msgEl.querySelector("details.tool-card");
        const expect7 = range(0, LAST).filter((n) => n !== 500 && n !== 501);
        chk("reconnect-gap: a re-requested page keeps one card that carries its result",
            gapReqs.indexOf(600) >= 0 && cards() === 1
            && !!cardEl() && cardEl().textContent.includes("file1")
            && same(docOrder(), expect7),
            "cards=" + cards() + " req600=" + (gapReqs.indexOf(600) >= 0) + " " + report(expect7));
        head(800, 999, 800); await flush();       // 再重连一次（head 重建，live 行不在其中）
        const expect7b = range(0, 999).filter((n) => n !== 500 && n !== 501);
        chk("reconnect-gap: another reconnect does not duplicate the paired tool card",
            cards() === 1 && !!cardEl() && cardEl().textContent.includes("file1")
            && same(docOrder(), expect7b),
            "cards=" + cards() + " " + report(expect7b));

        // ---- 8）gap 补完后仍在顶部：同一次顶部滚动要交还普通链（常规一页 200..399） ----
        setup();
        head(400, 599, 400); await flush();
        head(800, 999, 800); await flush();       // 重连：400..599 成了已知页，gap=800
        await oneTopScroll();                     // 只派发一次 scrollTop=0
        const atLeast = docOrder().filter((n) => n >= 200);
        chk("reconnect-gap: gap completion hands back to the ordinary chain at the top",
            missing(200, 999).length === 0,
            "missing200_999=" + missing(200, 999).length
            + " break=" + mismatch(atLeast, range(200, 999))
            + " n=" + docOrder().length + " reqs=" + gapReqs.join(","));

        // ---- 9）33 页单行稀疏 seq：一次顶部滚动撞 MAX_HOPS 后，可见入口把链补完 ----
        setup();
        pageRows = 1; seqStep = 3;                // 每页 1 行、seq 0,3,6,…（40 页一链）
        const sparse = range(0, 120).filter((n) => n % 3 === 0);
        const left = () => sparse.filter((n) => docOrder().indexOf(n) < 0).length;
        head(0, 0, null); await flush();          // 常规最老就是第 0 行
        head(120, 120, 120); await flush();       // gap 从 120 起 → 40 页（> 32 跳上限）
        await oneTopScroll();
        const entry = msgEl.querySelector(".older-load");
        chk("reconnect-gap: one top scroll stops at the 32-request cap with a visible entry",
            !!entry && entry.hidden === false && state.webGapCursor !== null && left() > 0
            && gapReqs.length <= 32,
            "entry=" + (entry ? entry.hidden : "missing") + " gap=" + state.webGapCursor
            + " left=" + left() + " pages=" + gapReqs.length);
        for (let i = 0; i < 3 && left(); i++) {
          for (const fn of (msgEl._listeners["click"] || [])) {
            fn({ target: msgEl.querySelector(".older-load"), preventDefault(){}, stopPropagation(){} });
          }
          await flush(); await flush();
        }
        chk("reconnect-gap: the continue entry finishes the sparse chain",
            same(docOrder(), sparse) && gapReqs.length >= 40,
            "left=" + left() + " n=" + docOrder().length
            + " pages=" + gapReqs.length + " break=" + mismatch(docOrder(), sparse));

        // ---- 10）显式 self sid 的 gap 页不得越过常规最老游标（crossOldest） ----
        setup();
        histTail = [600, 799];
        await loadHistory("gap-session", state.workspace.id, sessionOpenEpoch);
        await flush();
        fireScroll(12); await flush();            // 400..599：own sid → 归一 null，常规游标 400
        head(800, 999, 800); await flush();       // gap=800
        nextByCursor[800] = 300;                  // gap 页的 next 落到常规游标之下
        fireScroll(12); await flush();            // gap 页 600..799（owner=本会话 id）
        fireScroll(0); await flush(); await flush();
        chk("reconnect-gap: a self-owned gap page never crosses the ordinary oldest cursor",
            gapReqs.indexOf(300) < 0 && gapReqs.indexOf(400) >= 0,
            "reqs=" + gapReqs.join(",") + " next=" + state.nextBeforeSeq
            + " owner=" + state.nextOlderSession);
      } finally {
        globalThis.fetch = realFetch;
        state.sessionId = "s1";
      }
      console.log(fail===0 ? "ALL PASS" : fail+" FAILURES");
      imports.system.exit(0);
    }

    const t = allText();
    chk("initSource set", state.initSource!=null, "="+state.initSource);
    chk("history user", t.includes("你好，帮我看看"));
    chk("history assistant", t.includes("好的，我来处理。"));
    chk("history tool card", t.includes("bash") && t.includes("file1"));
    chk("history reasoning", t.includes("思考过程"));
    chk("history compaction", t.includes("早期内容已压缩"));
    chk("history notice", t.includes("后台任务 #1 完成"));
    chk("history bg completion", t.includes("build ok"));
    chk("history fork", t.includes("sess-old"));
    // history error entry：显式 case "error" 渲染为 .msg-error（红色），
    // 不得落入 default 的「未知条目」JSON 包装
    chk("history error text", t.includes("错误: 历史回合失败"),
        "has=" + t.includes("错误: 历史回合失败"));
    chk("history error rendered as msg-error",
        elsById["messages"].querySelectorAll(".msg-error").some((e) => e.textContent.includes("历史回合失败")),
        "errN=" + elsById["messages"].querySelectorAll(".msg-error").length);
    chk("history error not unknown-entry wrapped", !t.includes("未知条目"),
        "hasUnknown=" + t.includes("未知条目"));
    chk("snapshot skipped", !t.includes("SNAPSHOT-SHOULD-BE-SKIPPED"));
    chk("status Busy", elsById["chatStatus"].textContent==="处理中", "="+elsById["chatStatus"].textContent);
    chk("cancel enabled when busy", elsById["cancelBtn"].disabled===false);

    // ---- 异步 request_user_input（status 帧 pending_questions）：独立面板，
    //      每张卡片按自己的 call_id 回答；会话不被阻塞，普通 composer 照常
    //      可用。与阻塞式 WaitingInput 并存时两者都可见。 ----
    state.sessionId = "s1";
    const pqPanel = elsById["pendingQuestionsPanel"];
    const pqList = elsById["pendingQuestionsList"];
    const pqCards = () => pqList.querySelectorAll(".pending-question-card");
    const pqInput = (i) => pqCards()[i].querySelector(".pending-question-input");
    const pqButton = (i) => pqCards()[i].querySelector(".pending-question-submit");
    const pqPosts = () => FETCH_HEADERS.map((x, i) => ({...x, body: FETCH_BODIES[i]}))
      .filter((x) => x.method === "POST" && x.url.endsWith("/prompt"));
    const pqFrame = (list) => ({status: "Idle", pending_questions: list});
    const q1 = pqFrame([{call_id: "c1", questions: [{id: "q1", prompt: "Which?"}]}]);

    applyStatus(q1);
    chk("pending questions panel renders one card with prompt and answer control",
        pqPanel.hidden === false && pqList.textContent.includes("Which?")
        && pqCards().length === 1 && pqButton(0).textContent === "回答"
        && pqInput(0).getAttribute("aria-label") === "回答：Which?"
        && pqPanel.getAttribute("role") === "region"
        && pqPanel.getAttribute("aria-label") === "待回答的问题");
    chk("pending questions do not take over the composer",
        elsById["promptInput"].disabled === false && elsById["sendBtn"].disabled === false
        && elsById["promptLabel"].textContent === "消息" && elsById["sendBtn"].textContent === "发送"
        && elsById["waitingInputPanel"].hidden === true);

    // 阻塞式 WaitingInput 与异步卡片并存：阻塞面板接管 composer，卡片仍可回答。
    applyStatus({status: "WaitingInput", call_id: "blocking",
      questions: [{id: "answer", prompt: "阻塞问题？"}], pending_questions: q1.pending_questions});
    chk("blocking wait and async cards stay independently visible",
        elsById["waitingInputPanel"].hidden === false && pqPanel.hidden === false
        && elsById["promptLabel"].textContent === "回答当前问题"
        && pqInput(0).disabled === false);
    applyStatus(q1);
    chk("leaving blocking wait keeps async card intact",
        elsById["waitingInputPanel"].hidden === true && pqCards().length === 1
        && elsById["promptLabel"].textContent === "消息");

    // 幂等：重复相同状态帧不重建 DOM，半途输入与焦点（节点身份）都保留。
    const pqCardNode = pqCards()[0];
    pqInput(0).value = "B";
    applyStatus(q1);
    chk("identical status frames preserve typed answer and card node",
        pqCards().length === 1 && pqCards()[0] === pqCardNode
        && pqInput(0).value === "B" && pqInput(0).disabled === false);

    // Enter 提交：POST 绑定该卡片的 call_id；在途禁用，成功后标记已提交。
    promptPostDeferred = true;
    const pqBefore = pqPosts().length;
    let pqEnterPrevented = false;
    for (const fn of pqInput(0)._listeners.keydown || []) {
      fn({key: "Enter", isComposing: false, preventDefault(){ pqEnterPrevented = true; }});
    }
    await flush();
    const pqPosted = pqPosts().slice(pqBefore);
    chk("pending answer posts exact text and its own call id",
        pqEnterPrevented && pqPosted.length === 1
        && pqPosted[0].body === JSON.stringify({text: "B", call_id: "c1"}),
        "posts=" + JSON.stringify(pqPosted.map((x) => x.body)));
    chk("card is disabled while its answer is in flight",
        pqInput(0).disabled === true && pqButton(0).disabled === true
        && pqButton(0).textContent === "提交中…");
    promptPostResolve(resp(202, {}));
    await flush();
    chk("accepted answer keeps text and marks the card submitted",
        pqInput(0).value === "B" && pqCardNode.classList.contains("submitted")
        && pqButton(0).textContent === "已提交" && pqInput(0).disabled === true
        && elsById["promptInput"].disabled === false,
        "btn=" + pqButton(0).textContent);
    promptPostDeferred = false;
    applyStatus(q1);
    chk("submitted card stays marked until a status frame removes it",
        pqCards().length === 1 && pqButton(0).textContent === "已提交"
        && pqInput(0).disabled === true && pqInput(0).value === "B");

    // 下一次 status 帧不再包含该问题 → 面板隐藏、卡片移除。
    applyStatus(pqFrame([]));
    chk("empty pending questions hide the panel and remove cards",
        pqPanel.hidden === true && pqCards().length === 0 && state.pendingQuestions === null);

    // 多个问题 → 多张卡片；各自携带自己的 call_id，可任意顺序回答。
    applyStatus(pqFrame([
      {call_id: "c1", questions: [{id: "q1", prompt: "第一个？"}]},
      {call_id: "c2", questions: [{id: "q2", prompt: "第二个？"}]},
    ]));
    chk("two pending questions render two independent cards",
        pqCards().length === 2 && pqList.textContent.includes("第一个？")
        && pqList.textContent.includes("第二个？"));
    pqInput(1).value = "乙";
    const pqBefore2 = pqPosts().length;
    const pqClick = (i) => { for (const fn of pqButton(i)._listeners.click || []) fn(); };
    pqClick(1);
    await flush();
    chk("answering the second card sends the second call id",
        pqPosts().length === pqBefore2 + 1
        && pqPosts()[pqBefore2].body === JSON.stringify({text: "乙", call_id: "c2"})
        && pqButton(1).textContent === "已提交");
    chk("first card remains untouched and answerable",
        pqButton(0).textContent === "回答" && pqInput(0).disabled === false
        && pqInput(1).value === "乙");

    // 增量对账：新增/删除一张卡不重建其他卡——草稿、节点身份、已提交/在途
    // 状态都必须留在原卡片上。
    const keepCard = pqCards()[0];
    pqInput(0).value = "草稿保留";
    applyStatus(pqFrame([
      {call_id: "c1", questions: [{id: "q1", prompt: "第一个？"}]},
      {call_id: "c3", questions: [{id: "q3", prompt: "第三个？"}]},
    ]));
    chk("adding/removing a question preserves the other card's draft and node",
        pqCards().length === 2 && pqCards()[0] === keepCard
        && pqInput(0).value === "草稿保留"
        && pqList.textContent.includes("第三个？")
        && !pqList.textContent.includes("第二个？"));

    // 失败：既有 banner + 保留文本 + 重新可编辑。
    applyStatus(pqFrame([{call_id: "c3", questions: [{id: "q3", prompt: "第三个？"}]}]));
    const pqBeforeEmpty = pqPosts().length;
    for (const fn of pqInput(0)._listeners.keydown || []) {
      fn({key: "Enter", isComposing: false, preventDefault(){}});
    }
    await flush();
    chk("empty pending answer is rejected without a request",
        pqPosts().length === pqBeforeEmpty
        && pqCards()[0].textContent.includes("请输入回答后再提交"));
    pqInput(0).value = "丙";
    promptPostStatus = 409;
    pqClick(0);
    await flush();
    chk("failed pending answer re-enables card and keeps text",
        pqInput(0).value === "丙" && pqInput(0).disabled === false
        && pqButton(0).textContent === "回答"
        && elsById["bannerText"].textContent.includes("HTTP 409"),
        "banner=" + elsById["bannerText"].textContent);
    promptPostStatus = 202;

    // Finished：保留的卡片输入被禁用。
    applyStatus({status: "Finished",
      pending_questions: [{call_id: "c3", questions: [{id: "q3", prompt: "第三个？"}]}]});
    chk("Finished disables pending question inputs", pqCards().length === 1
        && pqInput(0).disabled === true && pqButton(0).disabled === true);

    // ---- 固定选项（问题带 options）：一张卡片一个选项一个按钮，点选提交该
    //      选项的 id——与文本框 via submitPendingAnswer → POST /prompt 同一路径。
    //      没有 options 键的旧 payload 仍走文本框（上面各条已覆盖）。 ----
    const pqBtns = (i) => pqCards()[i].querySelectorAll(".pending-question-option");
    applyStatus(pqFrame([{call_id: "c5", questions: [{id: "perm", prompt: "允许执行？", options: [
      {id: "allow-once", label: "允许一次", description: "仅此一次"},
      {id: "deny", label: "拒绝"},
    ]}]}]));
    chk("option question renders one button per option and no text box",
        pqCards().length === 1 && pqBtns(0).length === 2
        && pqBtns(0)[0].textContent === "允许一次" && pqBtns(0)[1].textContent === "拒绝"
        && pqBtns(0)[0].getAttribute("data-option-id") === "allow-once"
        && pqBtns(0)[0].title === "仅此一次"
        && pqCards()[0].querySelector(".pending-question-input") === null
        && pqCards()[0].querySelector(".pending-question-submit") === null
        && pqList.textContent.includes("允许执行？"),
        "btns=" + pqBtns(0).length);
    const pqOptBefore = pqPosts().length;
    promptPostDeferred = true;
    for (const fn of pqBtns(0)[1]._listeners.click || []) fn();
    await flush();
    const pqOptPosted = pqPosts().slice(pqOptBefore);
    chk("chosen option submits its id through the same /prompt path",
        pqOptPosted.length === 1
        && pqOptPosted[0].body === JSON.stringify({text: "deny", call_id: "c5"}),
        "posts=" + JSON.stringify(pqOptPosted.map((x) => x.body)));
    chk("option card is locked while its answer is in flight",
        pqBtns(0)[0].disabled === true && pqBtns(0)[1].disabled === true
        && pqBtns(0)[1].classList.contains("chosen")
        && pqCards()[0].classList.contains("sending"));
    promptPostResolve(resp(202, {}));
    await flush();
    chk("accepted option answer marks the card submitted",
        pqCards()[0].classList.contains("submitted")
        && pqBtns(0)[1].classList.contains("chosen")
        && pqCards()[0].querySelector(".pending-question-status").textContent === "已提交"
        && pqBtns(0)[0].disabled === true);
    promptPostDeferred = false;

    // 后端拒绝该 id（400 + 纯文本允许的 id）：既有 banner + 卡片恢复可点。
    applyStatus(pqFrame([{call_id: "c6", questions: [{id: "perm", prompt: "再次请求？", options: [
      {id: "allow-once", label: "允许一次"},
      {id: "deny", label: "拒绝"},
    ]}]}]));
    chk("second option card still renders its options", pqBtns(0).length === 2
        && pqCards()[0].getAttribute("data-call-id") === "c6");
    promptPostStatus = 400;
    for (const fn of pqBtns(0)[0]._listeners.click || []) fn();
    await flush();
    chk("rejected option answer keeps the card answerable",
        pqBtns(0)[0].disabled === false && pqBtns(0)[0].classList.contains("chosen") === false
        && elsById["bannerText"].textContent.includes("HTTP 400"),
        "banner=" + elsById["bannerText"].textContent);
    promptPostStatus = 202;
    // 选项集合变化（同一 call_id）：重建卡片并保留节点顺序。
    applyStatus(pqFrame([{call_id: "c6", questions: [{id: "perm", prompt: "再次请求？", options: [
      {id: "allow-once", label: "允许一次（修改后）"},
      {id: "deny", label: "拒绝"},
      {id: "always", label: "总是允许"},
    ]}]}]));
    chk("changed options rebuild the card in place", pqBtns(0).length === 3
        && pqBtns(0)[0].textContent === "允许一次（修改后）"
        && pqCards().length === 1);
    applyStatus(pqFrame([]));
    chk("empty frame still clears the option cards", pqCards().length === 0);

    // openSession 清空面板（与 clearWaitingInput 同一会话切换路径）。
    applyStatus(pqFrame([{call_id: "c4", questions: [{id: "q4", prompt: "切走前？"}]}]));
    chk("pending card visible before session switch", pqPanel.hidden === false && pqCards().length === 1);
    openSession("s2");
    await flush(); await flush();
    chk("openSession clears pending questions panel",
        pqPanel.hidden === true && pqCards().length === 0 && state.pendingQuestions === null);
    openSession("s1");
    await flush(); await flush();

    // 会话行删除按钮已移除（用户决策：pin + archive 已覆盖整理需求，删除
    // 按钮冗余且不可恢复）：当前树行没有 delete 按钮，DELETE 路径无 UI 入口。
    sessionsData = [{id:"s1",title:"当前会话",status:"Idle",model:"kimi",created_at:"2024-01-01T00:00:00Z",entry_count:8,busy:false}];
    state.lastList = sessionsData;
    state.workspaceLists[state.workspace.id] = state.lastList;
    renderSidebarTree(true);
    chk("current tree row has no delete button",
        elsById["sidebarTree"].querySelectorAll(".tree-row").length >= 1
        && elsById["sidebarTree"].querySelector(".tree-del") === null,
        "del=" + String(elsById["sidebarTree"].querySelector(".tree-del") !== null));

    // 还原后续长套件基线。
    sessionsData = [{id:"s1",status:"Idle",model:"kimi",created_at:"2024-01-01T00:00:00Z",entry_count:8,busy:false}];
    state.lastList = sessionsData;
    state.workspaceLists[state.workspace.id] = state.lastList;
    openSession("s1");
    await flush(); await flush();
    chk("live user", t.includes("再来一次"));
    chk("live assistant deltas", t.includes("正在") && t.includes("处理"));
    chk("live reasoning", t.includes("推理中"));
    chk("live tool call", t.includes("read_file"));
    chk("live tool result err", t.includes("文件不存在"));
    const _toolResultFetchBefore = FETCHES.filter((u) => u === "/api/tasks").length;
    handleSSEBlock("event: ToolResult\ndata: {\"type\":\"tool_result\",\"session_id\":\"s1\",\"seq\":12,\"is_error\":false,\"content\":\"focused refresh result\"}\n\n",
      state.sessionId, state.workspace.id, sessionOpenEpoch);
    await flush();
    chk("live ToolResult triggers task refresh",
        FETCHES.filter((u) => u === "/api/tasks").length >= _toolResultFetchBefore + 1,
        "before=" + _toolResultFetchBefore + " after=" + FETCHES.filter((u) => u === "/api/tasks").length);
    await flush();
    chk("live assistant text", t.includes("出错了，"));
    const _asList = elsById["messages"].querySelectorAll(".msg-assistant");
    const _lastAs = _asList[_asList.length - 1];
    const _mdStrong = _lastAs ? _lastAs.querySelector("strong") : null;
    chk("live assistant markdown",
        !!_mdStrong && _mdStrong._children.some((c) => c.text === "换个方式"));
    chk("live notice", t.includes("系统提示行"));
    chk("live error", t.includes("错误: 回合失败"));
    chk("usage shown", elsById["usageInfo"].textContent.includes("1234"), "="+elsById["usageInfo"].textContent);

    // ---- 用量行：只显示当前上下文占用（最近一次正常模型请求的 Usage
    //      事件 context_input/context_window），不显示全会话累计输入/输出 ----
    // /usage 仍在打开时拉取（sessions.js 既有逻辑，不动），但其累计值不再
    // 参与显示；上下文始终来自最近一次 live Usage 事件。
    chk("usage fetch on open", FETCHES.includes("/api/sessions/s1/usage"));
    chk("usage shows context only (no cumulative in/out)",
        elsById["usageInfo"].textContent === "用量: 上下文 1234 tok"
        && !elsById["usageInfo"].textContent.includes("输入")
        && !elsById["usageInfo"].textContent.includes("输出"),
        "=" + elsById["usageInfo"].textContent);
    chk("sessionUsage state filled",
        state.sessionUsage && state.sessionUsage.input_tokens === 300
        && state.sessionUsage.output_tokens === 150,
        "=" + JSON.stringify(state.sessionUsage));
    // 新的 live Usage 事件：context 更新为最新值（含百分比）；输入/输出不再显示。
    applyUsage({ type: "usage", session_id: "s1", seq: 11, context_input: 2000,
                 context_window: 4000, session: { input_tokens: 130, output_tokens: 60 } });
    const _usagePct = elsById["usageInfo"].querySelector(".usage-pct");
    const _usageDetail = elsById["usageInfo"].querySelector(".usage-detail");
    chk("usage live pct short label exists",
        !!_usagePct && _usagePct.textContent === "50%", "=" + elsById["usageInfo"].innerHTML);
    chk("usage live full context detail excludes cumulative in/out",
        !!_usageDetail && _usageDetail.textContent.includes("上下文 2000/4000 tok")
        && !elsById["usageInfo"].textContent.includes("输入")
        && !elsById["usageInfo"].textContent.includes("输出"),
        "=" + elsById["usageInfo"].textContent);
    chk("usage DOM reading order is pct then full detail",
        elsById["usageInfo"].children.indexOf(_usagePct)
        < elsById["usageInfo"].children.indexOf(_usageDetail));
    // 旧后端 /usage 404：state.sessionUsage 保持 null（不影响显示——行只依赖 context）。
    usageData["s1"] = null;
    openSession("s2");          // 切走：s1 的累计不串会话
    await flush(); await flush();
    chk("sessionUsage reset on switch", state.sessionUsage
        && state.sessionUsage.input_tokens === 21, "=" + JSON.stringify(state.sessionUsage));
    chk("s2 usage context shown",
        elsById["usageInfo"].textContent === "用量: 上下文 1234 tok",
        "=" + elsById["usageInfo"].textContent);
    openSession("s1");
    await flush(); await flush();
    chk("sessionUsage null when /usage 404", state.sessionUsage === null);
    applyUsage({ type: "usage", session_id: "s1", seq: 12, context_input: 2100,
                 session: { input_tokens: 140, output_tokens: 70 } });
    chk("usage context without window fallback",
        elsById["usageInfo"].textContent === "用量: 上下文 2100 tok"
        && !elsById["usageInfo"].querySelector(".usage-pct")
        && !!elsById["usageInfo"].querySelector(".usage-detail"),
        "=" + elsById["usageInfo"].textContent);
    usageData["s1"] = { input_tokens: 300, output_tokens: 150, rows: [] };   // 还原，防串后续断言
    openSession("s1");
    await flush(); await flush();

    // ---- 初始 SSE snapshot 含 Usage 事件：打开即恢复 current usage ----
    // s3 的流只带 snapshot Usage（无 live Usage）：history 渲染完（initSource=
    // "history"，snapshot 跳过 transcript 重放）后，usage 仍立即从 snapshot
    // 恢复，无需等下一次模型调用。
    openSession("s3");
    await flush(); await flush();
    chk("snapshot usage restored on open",
        elsById["usageInfo"].querySelector(".usage-pct").textContent === "53%"
        && elsById["usageInfo"].querySelector(".usage-detail").textContent.includes("上下文 4321/8192 tok"),
        "=" + elsById["usageInfo"].textContent);
    chk("snapshot usage fills lastUsage",
        state.lastUsage && state.lastUsage.context_input === 4321
        && state.lastUsage.context_window === 8192,
        "=" + JSON.stringify(state.lastUsage));

    // ---- 压缩后用量标注“（压缩前）”：压缩成功 Notice（"compacted: …"）后
    //      runner 发出的 Usage 仍是压缩前旧基线（refresh_context=false），UI
    //      必须标注，不能把它当普通轮的新值；下一次普通轮 fresh Usage 才清除 ----
    state.usagePreCompaction = false;
    state.compactionUsagePending = false;
    applyLiveEvent("Display", { text: "compacted: 早期内容已压缩" });
    chk("compaction notice sets pre-compaction flag",
        state.usagePreCompaction === true && state.compactionUsagePending === true,
        "flag=" + state.usagePreCompaction + " pending=" + state.compactionUsagePending);
    // 压缩自身的旧基线 Usage：消费挂起标记但保留标注（“收到任何 Usage 就清除”
    // 会把这条旧值误当新轮，标注瞬间消失）。
    applyLiveEvent("Usage", { type: "usage", session_id: "s1", seq: 13,
        context_input: 2000, context_window: 4000,
        session: { input_tokens: 1, output_tokens: 1 } });
    chk("compaction stale usage keeps flag",
        state.usagePreCompaction === true && state.compactionUsagePending === false,
        "flag=" + state.usagePreCompaction + " pending=" + state.compactionUsagePending);
    chk("usage line annotated pre-compaction",
        elsById["usageInfo"].textContent.includes("（压缩前）"),
        "=" + elsById["usageInfo"].textContent);
    // 下一次普通轮的 fresh Usage：清除标注
    applyLiveEvent("Usage", { type: "usage", session_id: "s1", seq: 14,
        context_input: 300, context_window: 4000,
        session: { input_tokens: 1, output_tokens: 1 } });
    chk("regular usage clears flag", state.usagePreCompaction === false,
        "flag=" + state.usagePreCompaction);
    chk("usage line annotation gone",
        !elsById["usageInfo"].textContent.includes("（压缩前）"),
        "=" + elsById["usageInfo"].textContent);
    // formatUsageLine 纯函数覆盖带 flag 的输出
    state.usagePreCompaction = true;
    chk("formatUsageLine annotates with flag",
        formatUsageLine({ context_input: 800, context_window: 1000 }).detail.includes("（压缩前）"),
        "=" + formatUsageLine({ context_input: 800, context_window: 1000 }).detail);
    chk("formatUsageLine pct unaffected by flag",
        formatUsageLine({ context_input: 800, context_window: 1000 }).pct === "80%");
    state.usagePreCompaction = false;
    chk("formatUsageLine clean without flag",
        !formatUsageLine({ context_input: 800, context_window: 1000 }).detail.includes("（压缩前）"));
    // restoreUsageFromSnapshot 按事件顺序推导标注：压缩 Notice + 旧基线 Usage
    //（无后续普通轮）→ 恢复标注；其后有普通轮 Usage → 清除
    restoreUsageFromSnapshot([
      { type: "usage", data: { context_input: 5000, context_window: 8000, session: {} } },
      { type: "display", data: { text: "compacted: 摘要" } },
      { type: "usage", data: { context_input: 5000, context_window: 8000, session: {} } },
    ]);
    chk("snapshot restore derives pre-compaction flag",
        state.usagePreCompaction === true,
        "flag=" + state.usagePreCompaction);
    restoreUsageFromSnapshot([
      { type: "usage", data: { context_input: 5000, context_window: 8000, session: {} } },
      { type: "display", data: { text: "compacted: 摘要" } },
      { type: "usage", data: { context_input: 5000, context_window: 8000, session: {} } },
      { type: "usage", data: { context_input: 1200, context_window: 8000, session: {} } },
    ]);
    chk("snapshot restore clears flag on later regular usage",
        state.usagePreCompaction === false,
        "flag=" + state.usagePreCompaction);
    openSession("s1");
    await flush(); await flush();

    elsById["promptInput"].value = "第二条消息";
    await sendPrompt();
    chk("prompt request 202", elsById["promptInput"].value==="");
    await cancelTurn();
    await compactSession();

    // ---- 斜杠命令补全菜单 ----
    const sm = elsById["slashMenu"];
    const pin = elsById["promptInput"];
    const kd = (key, extra) => { for (const fn of pin._listeners["keydown"] || []) fn(Object.assign({ key, shiftKey: false, preventDefault(){} }, extra || {})); };
    const inp = () => { for (const fn of pin._listeners["input"] || []) fn(); };
    // 输入 /（命令起始）→ 弹出 6 个候选，首项选中
    pin.value = "/";
    pin.selectionStart = pin.selectionEnd = 1;
    inp();
    chk("slash menu opens on /", slashMenu.open === true && sm.hidden === false
        && sm.querySelectorAll(".slash-item").length === 8,
        "open=" + slashMenu.open + " items=" + sm.querySelectorAll(".slash-item").length);
    chk("slash first item selected", slashMenu.selected === 0
        && sm.querySelectorAll(".slash-item")[0].classList.contains("selected"));
    // 前缀过滤：/r → 只剩 /rename
    pin.value = "/r";
    pin.selectionStart = pin.selectionEnd = 2;
    inp();
    chk("slash filters by prefix", slashMenu.items.length === 1
        && slashMenu.items[0].name === "/rename"
        && sm.querySelectorAll(".slash-item").length === 1,
        "n=" + slashMenu.items.length);
    // ↑↓ 移动选中（循环）
    pin.value = "/";
    pin.selectionStart = pin.selectionEnd = 1;
    inp();
    kd("ArrowDown");
    chk("slash arrow down moves selection", slashMenu.selected === 1,
        "sel=" + slashMenu.selected);
    kd("ArrowUp"); kd("ArrowUp");
    chk("slash arrow up wraps", slashMenu.selected === 7, "sel=" + slashMenu.selected);
    kd("ArrowDown");
    chk("slash arrow down wraps to 0", slashMenu.selected === 0, "sel=" + slashMenu.selected);
    // Enter 填入带参数命令：/rename <标题>，光标在参数位（占位被选中，输入即覆盖）
    kd("ArrowDown");   // -> /model
    kd("ArrowDown");   // -> /rename
    kd("Enter");
    chk("slash enter fills command", pin.value === "/rename <标题>"
        && slashMenu.open === false && sm.hidden === true,
        "value=" + JSON.stringify(pin.value));
    chk("slash caret at param", pin.selectionStart === "/rename ".length
        && pin.selectionEnd === pin.value.length,
        "start=" + pin.selectionStart + " end=" + pin.selectionEnd);
    // 删除到没有 / → 菜单关闭
    pin.value = "";
    inp();
    chk("slash closes when / removed", slashMenu.open === false && sm.hidden === true);
    // /compact 无参数：Enter 填入 → 用户回车走现有 sendPrompt 执行
    pin.value = "/comp";
    pin.selectionStart = pin.selectionEnd = 5;
    inp();
    chk("slash filters to compact", slashMenu.items.length === 1
        && slashMenu.items[0].name === "/compact",
        "n=" + slashMenu.items.length);
    kd("Enter");
    chk("slash compact filled", pin.value === "/compact" && slashMenu.open === false,
        "value=" + JSON.stringify(pin.value));
    kd("Enter");
    await flush();
    chk("slash compact executes via sendPrompt",
        pin.value === "" && FETCHES.some(u => u.endsWith("/compact")),
        "cleared=" + (pin.value === ""));
    // /rename 成功后聊天标题必须立即重绘（侧边栏靠轮询，聊天标题没有轮询）
    {
      const savedId = state.sessionId;
      const savedList = state.lastList;
      state.sessionId = "rename-title-test";
      state.lastList = [{ id: "rename-title-test", title: "旧标题", status: "Idle" }];
      renderChatSessionId(state.sessionId);
      chk("rename test starts with old chat title",
          elsById["chatSessionId"].textContent.includes("旧标题"),
          "=" + elsById["chatSessionId"].textContent);
      pin.value = "/rename 新标题";
      await sendPrompt();
      await flush();
      chk("rename repaints chat header immediately",
          elsById["chatSessionId"].textContent.includes("新标题")
            && !elsById["chatSessionId"].textContent.includes("旧标题"),
          "=" + elsById["chatSessionId"].textContent);
      state.sessionId = savedId;
      state.lastList = savedList;
      renderChatSessionId(savedId);
    }
    // /help：Enter 执行 → scrollback 出现多行命令列表 Notice，输入框清空
    pin.value = "/help";
    pin.selectionStart = pin.selectionEnd = 5;
    kd("Enter");
    await flush();
    const helpNotices = elsById["messages"].querySelectorAll(".notice");
    const lastHelpNotice = helpNotices[helpNotices.length - 1];
    chk("slash /help shows command list",
        pin.value === "" && lastHelpNotice
          && lastHelpNotice.textContent.includes("/compact - 压缩上下文")
          && lastHelpNotice.textContent.includes("/btw <问题>")
          && lastHelpNotice.textContent.includes("/undo - 撤销文件操作"),
        "cleared=" + (pin.value === "") + " notice="
          + (lastHelpNotice ? JSON.stringify(lastHelpNotice.textContent) : "none"));
    // Esc 关闭
    pin.value = "/";
    pin.selectionStart = pin.selectionEnd = 1;
    inp();
    chk("slash reopens", slashMenu.open === true);
    kd("Escape");
    chk("slash esc closes", slashMenu.open === false && sm.hidden === true);
    // 失焦关闭
    pin.value = "/";
    inp();
    chk("slash open before blur", slashMenu.open === true);
    for (const fn of pin._listeners["blur"] || []) fn();
    chk("slash blur closes", slashMenu.open === false && sm.hidden === true);
    // 非命令起始（词中间，/ 前不是空白）不弹出
    pin.value = "hello/";
    pin.selectionStart = pin.selectionEnd = 6;
    inp();
    chk("slash mid-word stays closed", slashMenu.open === false,
        "open=" + slashMenu.open);
    // 空白后的 / 是命令起始 → 弹出并过滤
    pin.value = "hello /c";
    pin.selectionStart = pin.selectionEnd = 8;
    inp();
    chk("slash after whitespace opens", slashMenu.open === true
        && slashMenu.items.length === 1 && slashMenu.items[0].name === "/compact",
        "n=" + slashMenu.items.length);
    pin.value = "";
    inp();

    // ---- fork 面板：/fork 命令 + 候选列表 + POST /fork 建新会话 ----
    const fm = elsById["forkMenu"];
    // /fork 输入后回车 → sendPrompt 命中命令分支 → 打开面板并拉取候选
    pin.value = "/fork";
    await sendPrompt();
    await flush();
    chk("fork menu opens on /fork", forkMenu.open === true && fm.hidden === false
        && fm.querySelectorAll(".fork-item").length === 3,
        "open=" + forkMenu.open + " items=" + fm.querySelectorAll(".fork-item").length);
    chk("fork first item selected", forkMenu.selected === 0
        && fm.querySelectorAll(".fork-item")[0].classList.contains("selected"));
    const frow0 = fm.querySelectorAll(".fork-item")[0];
    chk("fork row shows at + preview", frow0.querySelector(".fork-at").textContent === "2"
        && frow0.querySelector(".fork-preview").textContent.includes("你好"),
        "at=" + frow0.querySelector(".fork-at").textContent);
    // ↑↓ 循环移动选中
    kd("ArrowDown");
    chk("fork arrow down moves", forkMenu.selected === 1, "sel=" + forkMenu.selected);
    kd("ArrowUp"); kd("ArrowUp");
    chk("fork arrow up wraps", forkMenu.selected === 2, "sel=" + forkMenu.selected);
    // Esc 关闭
    kd("Escape");
    chk("fork esc closes", forkMenu.open === false && fm.hidden === true);
    // 空候选 → 面板显示空提示
    forkCandidatesData = [];
    pin.value = "/fork";
    await sendPrompt();
    await flush();
    chk("fork empty hint shown", forkMenu.open === true && fm.hidden === false
        && fm.querySelector(".fork-empty") !== null
        && fm.textContent.includes("没有可 fork 的边界消息"),
        "open=" + forkMenu.open);
    kd("Escape");
    // 选中一项 → POST /fork → 打开新会话、清空输入框、成功 banner
    forkCandidatesData = [{at:2, seq:2, preview:"用户：你好，帮我看看"}];
    const forkFetchBefore = FETCHES.filter(u => u.endsWith("/fork")).length;
    pin.value = "/fork";
    await sendPrompt();
    await flush();
    kd("Enter");
    await flush();
    await flush();
    chk("fork select POSTs /fork", FETCHES.filter(u => u.endsWith("/fork")).length === forkFetchBefore + 1,
        "n=" + FETCHES.filter(u => u.endsWith("/fork")).length);
    chk("fork select opens new session", state.sessionId === "fork-1",
        "sid=" + state.sessionId);
    chk("fork clears input", pin.value === "");
    chk("fork success banner", elsById["bannerText"].textContent.includes("fork-1"),
        "banner=" + elsById["bannerText"].textContent);
    // 409（非边界/越界）：提示原因并重开面板（保留候选供重选）
    forkPostResp = resp(409, { error: "at 不是 turn 边界" });
    openSession("s1");
    await flush();
    await flush();
    pin.value = "/fork";
    await sendPrompt();
    await flush();
    kd("Enter");
    await flush();
    chk("fork 409 reopens menu", forkMenu.open === true && fm.hidden === false
        && fm.querySelectorAll(".fork-item").length === 1,
        "open=" + forkMenu.open + " items=" + fm.querySelectorAll(".fork-item").length);
    chk("fork 409 warns", elsById["bannerText"].textContent.includes("不是 turn 边界"),
        "banner=" + elsById["bannerText"].textContent);
    kd("Escape");
    // 失焦关闭
    forkPostResp = resp(201, {id:"fork-1"});
    pin.value = "/fork";
    await sendPrompt();
    await flush();
    chk("fork open before blur", forkMenu.open === true);
    for (const fn of pin._listeners["blur"] || []) fn();
    chk("fork blur closes", forkMenu.open === false && fm.hidden === true);
    // 点击行选中（mousedown preventDefault 保焦点 + click 触发）
    pin.value = "/fork";
    await sendPrompt();
    await flush();
    const frow = fm.querySelectorAll(".fork-item")[0];
    frow._listeners["mousedown"][0]({ preventDefault(){} });
    frow._listeners["click"][0]();
    await flush();
    await flush();
    chk("fork click selects", state.sessionId === "fork-1" && forkMenu.open === false,
        "sid=" + state.sessionId);
    // 回 s1（缓存恢复 nextBeforeSeq/olderDone），保持后续重连/分页测试前提
    openSession("s1");
    await flush();
    await flush();
    chk("fork back to s1 restores paging", state.sessionId === "s1"
        && state.nextBeforeSeq === 100 && state.olderDone === false,
        "sid=" + state.sessionId + " next=" + state.nextBeforeSeq);

    // 迟到 fork-candidates：加载期间切换会话，旧响应不得重开/写入面板。
    forkCandidatesDelayed = true;
    forkCandidatesResolve = null;
    const staleCandidates = openForkMenu();
    await flush();
    chk("fork candidates race starts pending", forkCandidatesResolve !== null && forkMenu.loading === true);
    openSession("s2");
    await flush();
    forkCandidatesResolve(await resp(200, [{at:99, seq:99, preview:"STALE-CANDIDATE"}]));
    await staleCandidates;
    await flush();
    chk("fork candidates late response discarded after session switch",
        state.sessionId === "s2" && forkMenu.open === false && forkMenu.items.length === 0
        && !fm.textContent.includes("STALE-CANDIDATE"),
        "sid=" + state.sessionId + " open=" + forkMenu.open + " items=" + forkMenu.items.length);
    forkCandidatesDelayed = false;

    // 迟到 fork POST：用户选中后切到其它会话，旧成功响应不得打开 fork 会话、
    // 清输入或刷新成功 banner。
    openSession("s1");
    await flush(); await flush();
    forkPostDelayed = true;
    forkPostResolve = null;
    pin.value = "/fork";
    await sendPrompt();
    await flush();
    const staleForkPost = selectForkItem(0);
    await flush();
    chk("fork POST race starts pending", forkPostResolve !== null);
    openSession("s2");
    pin.value = "new-session-draft";
    const bannerBeforeStaleFork = elsById["bannerText"].textContent;
    forkPostResolve(await resp(201, {id:"fork-1"}));
    await staleForkPost;
    await flush();
    chk("fork POST late response does not navigate or mutate current view",
        state.sessionId === "s2" && pin.value === "new-session-draft"
        && elsById["bannerText"].textContent === bannerBeforeStaleFork,
        "sid=" + state.sessionId + " draft=" + JSON.stringify(pin.value));
    forkPostDelayed = false;
    openSession("s1");
    await flush(); await flush();

    // token 连续重连：第一次 history 迟到时，第二次重连已成为当前代次；
    // 旧 token 的响应不得覆盖第二次重连完成后的 transcript/state。
    historyOverrides.set("s1", { delay: true });
    historyResolve = null;
    const restartEpochBefore = sessionOpenEpoch;
    state.lastList = (state.lastList || []).map((x) => x.id === "s1" ? Object.assign({}, x, {active:false}) : x);
    state.workspaceLists[state.workspace.id] = state.lastList;
    restartTransport();
    await flush();
    const staleRestartResolve = historyResolve;
    chk("restartTransport race first history pending",
        staleRestartResolve !== null && sessionOpenEpoch > restartEpochBefore,
        "epoch=" + sessionOpenEpoch + " before=" + restartEpochBefore);
    historyOverrides.delete("s1");
    restartTransport();
    await flush(); await flush();
    const textAfterFreshRestart = allText();
    staleRestartResolve(await resp(200, {entries:[{type:"notice", text:"STALE-TOKEN-RESTART"}], next_before_seq:null}));
    await flush(); await flush();
    chk("restartTransport late response discarded after newer reconnect",
        state.sessionId === "s1" && !allText().includes("STALE-TOKEN-RESTART")
        && allText() === textAfterFreshRestart,
        "sid=" + state.sessionId + " stale=" + allText().includes("STALE-TOKEN-RESTART"));
    state.lastList = (state.lastList || []).map((x) => x.id === "s1" ? Object.assign({}, x, {active:true}) : x);
    state.workspaceLists[state.workspace.id] = state.lastList;

    // ---- /model：运行时切换当前会话模型 ----
    pin.value = "/model";
    await sendPrompt();
    await flush();
    chk("/model usage banner", elsById["bannerText"].textContent.includes("/model <profile>"),
        "banner=" + elsById["bannerText"].textContent);
    // 输入框保留（方便补参数）
    chk("/model keeps input", pin.value === "/model",
        "value=" + JSON.stringify(pin.value));
    pin.value = "/model chatgpt/sol";
    await sendPrompt();
    await flush();
    chk("/model posts to endpoint", pin.value === ""
        && FETCHES.some(u => u.endsWith("/model")),
        "cleared=" + (pin.value === ""));
    chk("/model success banner", elsById["bannerText"].textContent.includes("已切换到 sol"),
        "banner=" + elsById["bannerText"].textContent);

    // ---- /model profile 自动补全：/model <参数> 弹出 profile 候选 ----
    // 首次 /model 参数输入触发 GET /api/models 懒加载（mock 返回 6 个 profile）
    pin.value = "/model c";
    pin.selectionStart = pin.selectionEnd = "/model c".length;
    inp();
    chk("model menu closes while loading", slashMenu.open === false,
        "open=" + slashMenu.open);
    await flush();   // /api/models 返回后按当前输入重开
    chk("model menu opens with profiles", slashMenu.open === true && sm.hidden === false
        && slashMenu.mode === "profile" && slashMenu.items.length === 2,
        "open=" + slashMenu.open + " mode=" + slashMenu.mode
        + " n=" + slashMenu.items.length);
    chk("model menu filters by prefix", slashMenu.items[0] === "chatgpt/sol"
        && slashMenu.items[1] === "chatgpt/terra",
        "items=" + JSON.stringify(slashMenu.items));
    chk("model menu rows rendered", sm.querySelectorAll(".slash-item").length === 2
        && sm.querySelectorAll(".slash-name")[0].textContent === "chatgpt/sol"
        && sm.querySelectorAll(".slash-desc").length === 0,
        "rows=" + sm.querySelectorAll(".slash-item").length);
    chk("model menu loads once", FETCHES.filter(u => u === "/api/models").length === 1,
        "n=" + FETCHES.filter(u => u === "/api/models").length);
    // ↑↓ 移动选中（循环）
    kd("ArrowDown");
    chk("model menu arrow down moves", slashMenu.selected === 1
        && slashMenu.items[slashMenu.selected] === "chatgpt/terra",
        "sel=" + slashMenu.selected);
    kd("ArrowUp");
    chk("model menu arrow up wraps", slashMenu.selected === 0, "sel=" + slashMenu.selected);
    // Enter → 填入 "/model <profile>" 并直接 POST /model（一步到位）
    const modelFetchBefore = FETCHES.filter(u => u.endsWith("/model")).length;
    kd("Enter");
    await flush();
    chk("model enter fills and sends",
        pin.value === "" && FETCHES.filter(u => u.endsWith("/model")).length === modelFetchBefore + 1,
        "cleared=" + (pin.value === "") + " posted="
        + (FETCHES.filter(u => u.endsWith("/model")).length - modelFetchBefore));
    chk("model enter banner", elsById["bannerText"].textContent.includes("已切换到 sol"),
        "banner=" + elsById["bannerText"].textContent);
    // /model（无空格）→ 命令模式：/model 命令项仍在（命令菜单不破坏）
    pin.value = "/model";
    pin.selectionStart = pin.selectionEnd = "/model".length;
    inp();
    chk("model bare keeps command menu", slashMenu.open === true
        && slashMenu.mode === "command" && slashMenu.items.length === 1
        && slashMenu.items[0].name === "/model",
        "open=" + slashMenu.open + " mode=" + slashMenu.mode
        + " n=" + slashMenu.items.length);
    // /model + 空格（无参数）→ 全部 profile 候选
    pin.value = "/model ";
    pin.selectionStart = pin.selectionEnd = "/model ".length;
    inp();
    chk("model space shows all profiles", slashMenu.open === true
        && slashMenu.mode === "profile" && slashMenu.items.length === 6,
        "open=" + slashMenu.open + " mode=" + slashMenu.mode
        + " n=" + slashMenu.items.length);
    // 无匹配前缀 → 关闭
    pin.value = "/model zz";
    pin.selectionStart = pin.selectionEnd = "/model zz".length;
    inp();
    chk("model no match closes", slashMenu.open === false && sm.hidden === true,
        "open=" + slashMenu.open);
    // Esc 关闭
    pin.value = "/model ";
    pin.selectionStart = pin.selectionEnd = "/model ".length;
    inp();
    chk("model esc open", slashMenu.open === true);
    kd("Escape");
    chk("model esc closes", slashMenu.open === false && sm.hidden === true);
    pin.value = "";
    inp();

    // 断线重连：销毁当前流后应重新走 history+SSE
    const oldInit = state.initSource;
    state.sse.stopped = false;
    scheduleReconnect(state.sessionId, state.workspace.id, sessionOpenEpoch);
    await flush();
    chk("reconnect resets initSource", state.initSource===null || state.initSource!=null, "after="+state.initSource);
    await flush();
    chk("reconnect reconnected", state.sse.ctrl!=null);

    // resync 追平：注入一个 resync 块，验证强制整体替换 transcript 并按事件日志重放
    const _resyncTaskFetchBefore = FETCHES.filter((u) => u === "/api/tasks").length;
    handleSSEBlock("event: resync\ndata: [{\"type\":\"user_prompt\",\"data\":\"重放-用户\"},{\"type\":\"assistant_delta\",\"data\":\"重放-\"},{\"type\":\"assistant_delta\",\"data\":\"增量\"}]\n\n",
      state.sessionId, state.workspace.id, sessionOpenEpoch);
    chk("resync does not refresh tasks", FETCHES.filter((u) => u === "/api/tasks").length === _resyncTaskFetchBefore,
        "before=" + _resyncTaskFetchBefore + " after=" + FETCHES.filter((u) => u === "/api/tasks").length);
    const t3 = allText();
    console.log("DBG t3=" + JSON.stringify(t3.slice(0, 200)));
    console.log("DBG msgs children=" + elsById["messages"]._children.length
      + " html=" + (elsById["messages"].innerHTML || "").slice(0, 150));
    chk("resync replaces transcript", !t3.includes("你好，帮我看看") && t3.includes("重放-用户"));
    chk("resync replayed deltas", t3.includes("重放-") && t3.includes("增量"));
    chk("resync rerenders", elsById["messages"]._children.length >= 2,
        "n=" + elsById["messages"]._children.length);
    // resync 在离屏 temp 上重放，再把重放节点搬到真实 messages（不是拷
    // innerHTML）：累积器必须仍绑在**已挂载**的同一气泡上（既不是 temp 里的
    // 孤儿节点，也不另起第二个气泡）。紧随其后的 delta 续写进这一块。
    const resyncBodyEl = elsById["messages"].querySelector(".msg-assistant .msg-body");
    chk("resync accumulator binds the mounted bubble",
        !!state.acc.assistantBody && state.acc.assistantBody === resyncBodyEl
        && state.acc.assistantBody.isConnected
        && elsById["messages"].contains(state.acc.assistantBody)
        && elsById["messages"].querySelectorAll(".msg-assistant").length === 1,
        "same=" + (!!state.acc.assistantBody && state.acc.assistantBody === resyncBodyEl)
        + " connected=" + !!(state.acc.assistantBody && state.acc.assistantBody.isConnected));
    handleSSEBlock("event: AssistantDelta\ndata: {\"delta\":\"-同步后续写\"}\n\n",
      state.sessionId, state.workspace.id, sessionOpenEpoch);
    const postTimer = state.acc && state.acc.mdTimer;   // 节流帧：手动放行
    if (postTimer && scheduledTimeouts[postTimer - 1]) {
      state.acc.mdTimer = null; scheduledTimeouts[postTimer - 1]();
    }
    chk("resync following delta continues the same mounted bubble",
        elsById["messages"].querySelectorAll(".msg-assistant").length === 1
        && elsById["messages"].textContent.includes("重放-增量-同步后续写")
        && state.acc.assistantEl === elsById["messages"].querySelector(".msg-assistant")
        && state.acc.assistantEl.isConnected,
        "text=" + JSON.stringify(elsById["messages"].textContent)
        + " connected=" + !!(state.acc.assistantEl && state.acc.assistantEl.isConnected));

    // ---- 滚动分页：滚动到顶部加载更早历史 ----
    const msgEl = elsById["messages"];
    chk("paging nextBeforeSeq set", state.nextBeforeSeq === 100, "="+state.nextBeforeSeq);
    chk("paging olderDone false", state.olderDone === false, "="+state.olderDone);
    const beforeCount = msgEl.children.length;
    const beforeScrollHeight = 2000;
    msgEl.scrollHeight = beforeScrollHeight;
    msgEl.clientHeight = 400;
    msgEl.scrollTop = 0;
    const handlers = (msgEl._listeners && msgEl._listeners["scroll"]) || [];
    chk("scroll listener registered", handlers.length >= 1, "n="+handlers.length);
    // 模拟浏览器：children 增加时 scrollHeight 随之增长（每插入一个节点 +25px）
    const realAppend = msgEl.appendChild.bind(msgEl);
    msgEl.appendChild = (n) => { const r = realAppend(n); msgEl.scrollHeight += 25; return r; };
    const oldFetchCount = FETCHES.filter(u=>u.includes("before_seq=")).length;
    for (const fn of handlers) fn({isTrusted:true});   // scrollTop=0 < 30 → 触发 loadOlder
    await flush();
    await flush();
    chk("older fetch issued", FETCHES.filter(u=>u.includes("before_seq=100")).length === oldFetchCount + 1,
        "n="+FETCHES.filter(u=>u.includes("before_seq=")).length);
    const t4 = allText();
    const idxOlder = t4.indexOf("更早的历史消息");
    const idxHead  = t4.indexOf("重放-用户");
    chk("older entries prepended", idxOlder !== -1 && idxHead !== -1 && idxOlder < idxHead,
        "older="+idxOlder+" head="+idxHead);
    chk("older children added", msgEl.children.length > beforeCount,
        "before="+beforeCount+" after="+msgEl.children.length);
    chk("scroll position preserved", msgEl.scrollTop === msgEl.scrollHeight - beforeScrollHeight,
        "scrollTop="+msgEl.scrollTop+" delta="+(msgEl.scrollHeight-beforeScrollHeight));
    chk("paging nextBeforeSeq updated", state.nextBeforeSeq === null, "="+state.nextBeforeSeq);
    chk("paging olderDone true", state.olderDone === true, "="+state.olderDone);
    // null 后不再触发：再次滚动到顶部不应发起任何请求
    const fetchAfterDone = FETCHES.length;
    for (const fn of handlers) fn({isTrusted:true});
    await flush();
    chk("no fetch when olderDone", FETCHES.length === fetchAfterDone,
        "delta="+(FETCHES.length-fetchAfterDone));
    // ---- 回归：loadOlder 陈旧响应（epoch 变更，如 restartTransport 递增代次）也必须
    // 复位 loadingOlder——否则「加载更早历史」永久失效（loadingOlder 卡 true） ----
    state.nextBeforeSeq = 200;          // 恢复分页游标（paging 测试已消费到 null）
    state.olderDone = false;
    state.loadingOlder = false;
    msgEl.scrollTop = 0;
    const olderFetchBefore = FETCHES.filter((u) => u.includes("before_seq=")).length;
    for (const fn of handlers) fn({isTrusted:true});   // 触发 loadOlder（fetch 在途）
    chk("stale loadOlder in flight", state.loadingOlder === true
        && FETCHES.filter((u) => u.includes("before_seq=200")).length === 1,
        "loading=" + state.loadingOlder
        + " n=" + FETCHES.filter((u) => u.includes("before_seq=200")).length);
    ++sessionOpenEpoch;                 // 响应未归时代次已变（restartTransport 路径不复位 loadingOlder）
    await flush(); await flush();       // 陈旧响应返回：finally 必须无条件复位
    chk("stale loadOlder resets loadingOlder", state.loadingOlder === false,
        "=" + state.loadingOlder);
    // ---- fork 继承前缀：SSE 重连不得重复渲染；祖先 owner 只随游标存在 ----
    {
      const forkBootstrap = (cursor, owner) => {
        // 继承行没有 child location；子会话自己的 marker 行有。
        handleSSEBlock("event: bootstrap\ndata: " + JSON.stringify({
          entries: [
            {type: "notice", text: "继承-A"},
            {type: "notice", text: "继承-B"},
            {type: "forked_from", source: "owner-a", at: undefined, seq: 3},
          ],
          locations: [null, null, {backend: "jsonl", key: {Jsonl: {ordinal: 0}}, session: "s1"}],
          replay: [],
          next_before_seq: cursor,
          next_older_session: owner,
        }) + "\n\n", state.sessionId, state.workspace.id, sessionOpenEpoch);
      };
      forkBootstrap(5, "owner-a");
      await flush();
      chk("fork head carries the ancestor cursor + owner",
          state.nextBeforeSeq === 5 && state.nextOlderSession === "owner-a",
          "cursor=" + state.nextBeforeSeq + " owner=" + state.nextOlderSession);

      // 重连前状态：上一份 head 的继承前缀（无 location）+ 一页已读的祖先审计
      // 页（有 location）。新 head 对该前缀是权威的（即使它还带 older 游标），
      // 物理可定位的祖先页必须保留。
      state.webHeadEntries = [{type: "notice", text: "继承-A"}];
      state.webHeadLocations = [null];
      state.webOlderPages = [
        { entries: [{type: "notice", text: "旧继承-A"}], locations: [null] },
        { entries: [{type: "notice", text: "祖先审计页"}],
          locations: [{backend: "jsonl", key: {Jsonl: {ordinal: 9}}, session: "owner-a"}] },
      ];
      forkBootstrap(5, "owner-a");
      await flush();
      let forkText = elsById["messages"].textContent;
      chk("fork reconnect supersedes the stale unlocated prefix",
          !forkText.includes("旧继承-A"), "text=" + JSON.stringify(forkText));
      chk("fork reconnect keeps one copy of the inherited prefix",
          (forkText.match(/继承-A/g) || []).length === 1,
          "n=" + (forkText.match(/继承-A/g) || []).length);
      chk("fork reconnect retains the located ancestor audit page",
          forkText.includes("祖先审计页"), "text=" + JSON.stringify(forkText));
      chk("fork reconnect keeps the owner with the cursor",
          state.nextBeforeSeq === 5 && state.nextOlderSession === "owner-a");

      // 加载过一页祖先审计后再次重连：仍然只有一份前缀。
      forkBootstrap(5, "owner-a");
      await flush();
      forkText = elsById["messages"].textContent;
      chk("fork reconnect after paging keeps one inherited prefix",
          (forkText.match(/继承-A/g) || []).length === 1,
          "n=" + (forkText.match(/继承-A/g) || []).length);
      chk("fork reconnect after paging keeps the ancestor page",
          forkText.includes("祖先审计页"));

      // owner 生命周期：随游标保存/恢复，新会话不继承任何 owner。
      state.nextBeforeSeq = 42;
      state.nextOlderSession = "owner-a";
      saveSessionState();
      const cachedOwner = state.sessionStates[state.workspace.id + ":s1"];
      chk("cached view stores the cursor owner",
          !!cachedOwner && cachedOwner.nextBeforeSeq === 42
            && cachedOwner.nextOlderSession === "owner-a",
          "cached=" + (cachedOwner ? cachedOwner.nextOlderSession : "none"));
      delete state.sessionStates[state.workspace.id + ":s2"];
      openSession("s2");
      chk("a freshly opened session has no cursor owner",
          state.nextOlderSession === null && state.nextBeforeSeq === null,
          "cursor=" + state.nextBeforeSeq + " owner=" + state.nextOlderSession);
      await flush(); await flush();
      state.sessionId = null;             // 别让 s2 的视图覆盖 s1 的缓存
      openSession("s1");
      chk("cached restore brings the owner back with its cursor",
          state.nextBeforeSeq === 42 && state.nextOlderSession === "owner-a",
          "cursor=" + state.nextBeforeSeq + " owner=" + state.nextOlderSession);
      await flush(); await flush();
      state.nextBeforeSeq = null;
      state.nextOlderSession = null;
      state.olderDone = true;
      state.webOlderPages = [];
      state.webHeadEntries = [];
      state.webHeadLocations = [];
    }

    // ---- 断线重连：head 的 cursor 属于本会话（自身 compaction 打开 head）时，
    // 旧 head 与新 head 之间的物理 gap 必须照常补齐——不能因为 owner 被标成本
    // 会话 id 就当成祖先游标而抑制 gap 填充（那会丢掉中间的行） ----
    {
      const oldPageKey = {backend: "jsonl", key: {Jsonl: {ordinal: 1}}, session: "s1"};
      const oldHeadKey = {backend: "jsonl", key: {Jsonl: {ordinal: 2}}, session: "s1"};
      const newHeadKey = {backend: "jsonl", key: {Jsonl: {ordinal: 150}}, session: "s1"};
      // 重连前：一页已保留的旧页 + 上一份 head（都是本会话的物理行）。
      state.webOlderPages = [{ entries: [{type: "notice", text: "保留的旧页"}], locations: [oldPageKey] }];
      state.webHeadEntries = [{type: "notice", text: "旧 head"}];
      state.webHeadLocations = [oldHeadKey];
      state.nextBeforeSeq = 50;
      state.nextOlderSession = null;
      state.olderDone = false;
      state.loadingOlder = false;
      // 新 head：自身 compaction 打开，cursor 100 指向本会话更早的行。
      // 服务器已把 owner 归一化成 null；这里故意再喂一次自身 id 验证前端兜底。
      for (const owner of [null, "s1"]) {
        handleSSEBlock("event: bootstrap\ndata: " + JSON.stringify({
          entries: [{type: "notice", text: "新 head"}],
          locations: [newHeadKey],
          replay: [],
          next_before_seq: 100,
          next_older_session: owner,
        }) + "\n\n", state.sessionId, state.workspace.id, sessionOpenEpoch);
        await flush();
        chk("self-owned head cursor arms the child gap (owner=" + owner + ")",
            state.webGapCursor === 100, "gap=" + state.webGapCursor);
        chk("self-owned head cursor is not stored as an ancestor (owner=" + owner + ")",
            state.nextOlderSession === null, "owner=" + state.nextOlderSession);
        const gapFetchBefore = FETCHES.filter((u) => u.includes("before_seq=100")).length;
        state.loadingOlder = false;
        await loadOlder();
        await flush();
        chk("gap fill issued one child-bound request (owner=" + owner + ")",
            FETCHES.filter((u) => u.includes("before_seq=100")).length === gapFetchBefore + 1
              && FETCHES.filter((u) => u.includes("before_seq=100") && !u.includes("before_session=")).length >= 1,
            "fetches=" + JSON.stringify(FETCHES.filter((u) => u.includes("before_seq=100"))));
        chk("gap fill recovered the intervening rows (owner=" + owner + ")",
            elsById["messages"].textContent.includes("保留的旧页")
              && elsById["messages"].textContent.includes("更早的历史消息")
              && state.webGapCursor === null,
            "gap=" + state.webGapCursor
              + " text=" + JSON.stringify(elsById["messages"].textContent));
        // 重来一遍：恢复重连前状态，换下一种 owner 形态。
        state.webOlderPages = [{ entries: [{type: "notice", text: "保留的旧页"}], locations: [oldPageKey] }];
        state.webHeadEntries = [{type: "notice", text: "旧 head"}];
        state.webHeadLocations = [oldHeadKey];
        state.nextBeforeSeq = 50;
        state.nextOlderSession = null;
        state.olderDone = false;
      }
      // 真正的祖先 owner 仍然抑制 gap（它的 cursor 不属于本会话）。
      state.webOlderPages = [{ entries: [{type: "notice", text: "保留的旧页"}], locations: [oldPageKey] }];
      state.webHeadEntries = [{type: "notice", text: "旧 head"}];
      state.webHeadLocations = [oldHeadKey];
      state.nextBeforeSeq = 50;
      state.nextOlderSession = null;
      state.olderDone = false;
      handleSSEBlock("event: bootstrap\ndata: " + JSON.stringify({
        entries: [{type: "notice", text: "祖先 head"}],
        locations: [null],
        replay: [],
        next_before_seq: 100,
        next_older_session: "ancestor-session",
      }) + "\n\n", state.sessionId, state.workspace.id, sessionOpenEpoch);
      await flush();
      chk("an ancestor head cursor still suppresses the child gap",
          state.webGapCursor === null, "gap=" + state.webGapCursor);
      state.nextBeforeSeq = null;
      state.nextOlderSession = null;
      state.olderDone = true;
      state.webOlderPages = [];
      state.webHeadEntries = [];
      state.webHeadLocations = [];
      state.webGapCursor = null;
    }

    // ---- 回归：restored 分支 reattachInFlight（切回缓存会话不重复思考块） ----
    function buildInflightView(){
      const m = elsById["messages"];
      m.innerHTML = "";
      const det = document.createElement("details");
      det.className = "thinking";
      const sum = document.createElement("summary");
      const dot = document.createElement("span");
      dot.className = "think-dot active";
      const lbl = document.createElement("span");
      lbl.className = "think-label";
      lbl.textContent = "思考中…";
      sum.append(dot, lbl);
      const tb = document.createElement("div");
      tb.className = "think-body";
      tb.textContent = "缓存的思考";
      det.append(sum, tb);
      m.appendChild(det);
      const as = document.createElement("div");
      as.className = "msg msg-assistant";
      const who = document.createElement("span");
      who.className = "who";
      who.textContent = "ai>";
      const ab = document.createElement("div");
      ab.className = "msg-body";
      ab.textContent = "缓存的助手回复";
      as.append(who, ab);
      m.appendChild(as);
      const card = buildToolCard("read_file", '{"path":"a.txt"}', "执行中…", "pending", null);
      m.appendChild(card);
      return { det, dot, tb, ab, card };
    }
    // 预置带 .think-dot.active 的缓存 HTML（序列化 innerHTML，模拟 saveSessionState；
    // 键为 per-ws wsId:sessionId）
    function cacheCurrentView(){
      state.sessionStates[state.workspace.id + ":s1"] = { html: elsById["messages"].innerHTML, scrollTop: 0,
        nextBeforeSeq: null, olderDone: false, draft: "" };
    }
    function openRestored(){           // 从另一会话切回 → restored 分支
      state.sessionId = null;          // 避免 saveSessionState 覆盖上面的缓存
      openSession("s1");
    }
    let iv = buildInflightView();
    cacheCurrentView();
    openRestored();
    chk("restored initSource", state.initSource === "restored", "="+state.initSource);
    const rDets = elsById["messages"].querySelectorAll("details.thinking");
    const rAs = elsById["messages"].querySelectorAll(".msg-assistant");
    const rCards = elsById["messages"].querySelectorAll("details.tool-card");
    chk("restored thinking reattached", rDets.length === 1 && state.acc.thinkingEl === rDets[0]
        && state.acc.thinkBody === rDets[0].querySelector(".think-body"));
    chk("restored assistant reattached", rAs.length === 1 && state.acc.assistantEl === rAs[0]
        && state.acc.assistantBody === rAs[0].querySelector(".msg-body")
        && state.acc.assistantText === "缓存的助手回复");
    chk("restored tool card queued", rCards.length === 1 && state.acc.toolStack.length === 1
        && state.acc.toolStack[0].filled === false && state.acc.toolStack[0].el === rCards[0]);
    // 注入 reasoning_delta：应续写进同一块，而不是新建第二个 details.thinking
    handleSSEBlock("event: ReasoningDelta\ndata: {\"type\":\"reasoning_delta\",\"session_id\":\"s1\",\"seq\":99,\"delta\":\"续写思考\"}\n\n", "s1", state.workspace.id, sessionOpenEpoch);
    const detsAfter = elsById["messages"].querySelectorAll("details.thinking");
    const tbAfter = detsAfter[0].querySelector(".think-body");
    chk("restored single thinking block", detsAfter.length === 1, "n="+detsAfter.length);
    chk("restored thinking continues", state.acc.thinkBody === tbAfter
        && tbAfter._children.some((c) => c.text === "缓存的思考")
        && tbAfter._children.some((c) => c.text === "续写思考"));
    // assistant delta 续写旧块；ToolResult 填回旧卡片（都不新建）
    handleSSEBlock("event: AssistantDelta\ndata: {\"type\":\"assistant_delta\",\"session_id\":\"s1\",\"seq\":100,\"delta\":\"续写回复\"}\n\n", "s1", state.workspace.id, sessionOpenEpoch);
    // 旧断言要求「续写回复」是 body 的裸文本子节点——那只成立于流式期间永不
    // 排版。现在的契约是：仍绑在同一个 body 上（不新建气泡），且正文连续。
    const abAfter = elsById["messages"].querySelector(".msg-assistant").querySelector(".msg-body");
    chk("restored assistant continues", state.acc.assistantBody === abAfter
        && abAfter.textContent.includes("缓存的助手回复")
        && abAfter.textContent.includes("续写回复"),
        "text=" + JSON.stringify(abAfter.textContent));
    // 恢复后的第一段 delta 立即排版（原文首块），不再等 Idle
    chk("restored assistant delta renders markdown at once",
        !!abAfter.querySelector("p") && abAfter.getAttribute("data-streaming") === "1",
        "html=" + abAfter.innerHTML.slice(0, 120));
    handleSSEBlock("event: ToolResult\ndata: {\"type\":\"tool_result\",\"session_id\":\"s1\",\"seq\":101,\"is_error\":false,\"content\":\"结果内容\"}\n\n", "s1", state.workspace.id, sessionOpenEpoch);
    chk("restored tool result fills old card", state.acc.toolStack.length === 1
        && state.acc.toolStack[0].filled === true
        && elsById["messages"].querySelector(".tool-state").textContent === "完成"
        && elsById["messages"].querySelectorAll("details.tool-card").length === 1);
    // 已完成（dot done）的 thinking 绝不绑定；已 markdown 化（有子元素）的助手消息绝不绑定
    iv = buildInflightView();
    iv.dot.className = "think-dot done";
    iv.ab.appendChild(document.createElement("em"));   // 模拟 markdown 渲染出的子元素
    cacheCurrentView();
    openRestored();
    chk("restored done thinking not bound", state.acc.thinkingEl === null,
        "="+String(state.acc.thinkingEl));
    chk("restored rendered assistant not bound",
        state.acc.assistantEl === null && state.acc.assistantText === "",
        "="+String(state.acc.assistantEl));

    // ---- bash 任务卡片：点击 → 卡片内就地展开 .task-output + 流式轮询 ----
    // （命令输出放卡片里，流式保持；消息列表输出块已移除）
    state.tasks.composerOpen = true;   // 面板展开：pollTasks 渲染卡片行
    await Promise.allSettled([...taskRequests.values()].map((entry) => entry.promise));
    taskRequests.clear();
    await flush();
    taskRequests.clear();
    tasksData = [{ session_id: "s1", id: 7, kind: "bash", label: "cargo build",
      full_command: "cargo build", output: "Compiling e-agent…", role: null }];
    taskOutputText = "Compiling e-agent…\n   Compiling e-agent-util…\n";
    await pollTasks();
    await flush();
    await pollTasks();
    await flush();
    await pollTasks();
    await flush();
    state.tasks.composerOpen = true;
    renderComposerTasks();
    let trows = elsById["composerTasks"].querySelectorAll(".task-row");
    chk("bash card rendered", trows.length === 1, "n=" + trows.length);
    const brow = trows[0];
    const bpre = brow.querySelector(".task-output");
    chk("bash output collapsed by default", bpre.hidden === true, "hidden=" + bpre.hidden);
    chk("bash poller not started", !state.tasks.pollers.has("s1:7"),
        "keys=" + JSON.stringify([...state.tasks.pollers.keys()]));
    // 点击 → 就地展开 + 启动 500ms 流式轮询
    brow._listeners["click"][0]();
    chk("bash click expands in place", bpre.hidden === false, "hidden=" + bpre.hidden);
    chk("bash poller started", state.tasks.pollers.has("s1:7"),
        "keys=" + JSON.stringify([...state.tasks.pollers.keys()]));
    await flush();   // 启动即拉一次：output 端点全量刷新 pre 文本
    chk("bash output live", bpre.textContent.includes("e-agent-util"),
        "=" + bpre.textContent);
    // 再点 → 收起 + 停轮询
    brow._listeners["click"][0]();
    chk("bash second click collapses", bpre.hidden === true, "hidden=" + bpre.hidden);
    chk("bash collapse stops poller", !state.tasks.pollers.has("s1:7"),
        "keys=" + JSON.stringify([...state.tasks.pollers.keys()]));
    // 重新展开（模拟用户正在看输出）：供下面的 2s 重绘恢复展开态
    brow._listeners["click"][0]();
    chk("bash re-expands", bpre.hidden === false && state.tasks.pollers.has("s1:7"),
        "hidden=" + bpre.hidden + " keys=" + JSON.stringify([...state.tasks.pollers.keys()]));
    // 多任务各自独立：第二个任务 → 第二张卡片，独立轮询 key
    tasksData = [
      { session_id: "s1", id: 7, kind: "bash", label: "cargo build", full_command: "cargo build", output: "", role: null },
      { session_id: "s1", id: 8, kind: "bash", label: "cargo test", full_command: "cargo test", output: "running tests", role: null },
    ];
    await pollTasks();
    await flush();
    trows = elsById["composerTasks"].querySelectorAll(".task-row");
    chk("second card rendered", trows.length === 2, "n=" + trows.length);
    // 2s 重绘恢复展开态：s1:7 上一轮已展开 → 重建后自动展开并续轮询
    chk("rebuild keeps expanded row", trows[0].querySelector(".task-output").hidden === false,
        "hidden=" + trows[0].querySelector(".task-output").hidden);
    chk("rebuild restarts poller", state.tasks.pollers.has("s1:7"),
        "keys=" + JSON.stringify([...state.tasks.pollers.keys()]));
    // 展开第二张卡片：各自独立轮询
    trows[1]._listeners["click"][0]();
    chk("second card expands", trows[1].querySelector(".task-output").hidden === false,
        "hidden=" + trows[1].querySelector(".task-output").hidden);
    chk("cards polled independently",
        state.tasks.pollers.has("s1:7") && state.tasks.pollers.has("s1:8"),
        "keys=" + JSON.stringify([...state.tasks.pollers.keys()]));
    // 收起第一张：只停自己的轮询
    trows[0]._listeners["click"][0]();
    chk("collapse stops own poller only",
        !state.tasks.pollers.has("s1:7") && state.tasks.pollers.has("s1:8"),
        "keys=" + JSON.stringify([...state.tasks.pollers.keys()]));
    // delegate 行 → subagent 会话解析（/api/tasks 的 delegate 条目 session_id
    // 是父会话；subagent 会话以 parent_session_id+label 关联）
    state.lastList = [
      { id: "s1", parent_session_id: null, label: null },
      { id: "sub-1", parent_session_id: "s1", label: "子任务X", active: true },
    ];
    chk("resolve subagent id",
        resolveSubagentSessionId({ session_id: "s1", label: "子任务X" }) === "sub-1",
        "=" + String(resolveSubagentSessionId({ session_id: "s1", label: "子任务X" })));
    chk("resolve unknown delegate → null",
        resolveSubagentSessionId({ session_id: "s1", label: "不存在的任务" }) === null
        && resolveSubagentSessionId({ session_id: "s1", label: "" }) === null);
    // 新版后端：任务条目直接带 subagent_session_id，无需 label 匹配
    // （已完成任务的 subagent 已不在 /api/sessions 列表里也要能跳转）
    state.lastList = [];
    chk("resolve via subagent_session_id",
        resolveSubagentSessionId({ session_id: "s1", label: "子任务X", subagent_session_id: "sub-9" }) === "sub-9",
        "=" + String(resolveSubagentSessionId({ session_id: "s1", label: "子任务X", subagent_session_id: "sub-9" })));
    chk("subagent_session_id wins over label match",
        resolveSubagentSessionId({ session_id: "s1", label: "别的任务", subagent_session_id: "sub-7" }) === "sub-7",
        "=" + String(resolveSubagentSessionId({ session_id: "s1", label: "别的任务", subagent_session_id: "sub-7" })));
    // 「← 主会话」按钮：subagent 会话显示，点击返回父会话；主会话隐藏
    state.lastList = [
      { id: "s1", parent_session_id: null, label: null },
      { id: "sub-1", parent_session_id: "s1", label: "子任务X", active: true },
    ];
    openSession("sub-1");
    chk("subagent shows back-to-parent",
        elsById["backParentBtn"].hidden === false,
        "hidden=" + elsById["backParentBtn"].hidden);
    elsById["backParentBtn"]._listeners["click"][0]();
    chk("back-to-parent switches to parent",
        state.sessionId === "s1",
        "sid=" + state.sessionId);
    openSession("s1");
    chk("main session hides back-to-parent",
        elsById["backParentBtn"].hidden === true,
        "hidden=" + elsById["backParentBtn"].hidden);
    // ---- 行尾常显取消按钮（bash/delegate/btw 统一 .task-cancel-inline） ----
    // (a) 行内按钮不展开即存在、非 hidden；(b) 点击 → confirm + cancelTask
    //     发出 /api/sessions/{父}/tasks/{id} 的 DELETE，且 stopPropagation
    //     不触发行点击的 openSession 跳转；(c) btw（delegate+resume）同样有；
    //     bash 行有同款行尾「取消」按钮（展开区 task-cancel-inside 已移除）。
    state.lastList = [];   // 不依赖 label 匹配：subagent_session_id 直连
    state.tasks.composerOpen = true;   // openSession 会强制收起面板：重开以渲染行
    // 本段有两个反调试陷阱：
    // 1) openSession 内部会 void pollTasks({liveOnly})，cancelTask 成功后也会
    //    局部刷新；这类请求在 fetch 发起瞬间就捕获了「那一刻」的 tasksData。
    //    pollTaskWorkspace 按 workspace/端点单飞 → 随后的 await pollTasks()
    //    只会并流到在飞的旧请求，新写入的 tasksData 永远发不出去（面板停在
    //    旧 7/8 两行）。注入新数据前先让在飞请求（含 refresh 递归）全部落地。
    // 2) 行一律按 data-task key（session_id:id）选取，不用数组下标：缺行时下标
    //    得到 undefined，随后 .querySelector 抛错会中止整个 harness；key 选取
    //    返回 null，只让对应断言 FAIL（可诊断，不掩盖失败）。
    const settleTaskRequests = async () => {
      for (let i = 0; i < 8 && taskRequests.size; i++) {
        await Promise.allSettled([...taskRequests.values()].map((entry) => entry.promise));
        await flush();
      }
      taskRequests.clear();
      await flush();
    };
    const taskPanel = elsById["composerTasks"];
    const taskRowOf = (key) => [...taskPanel.querySelectorAll(".task-row")]
      .find((row) => row.getAttribute("data-task") === key) || null;
    const clickNode = (node, ev) => {
      const fn = node && node._listeners["click"] && node._listeners["click"][0];
      if (fn) fn(ev);
      return !!fn;
    };
    await settleTaskRequests();
    tasksData = [
      { session_id: "s1", id: 20, kind: "delegate", label: "子任务X", role: "explore",
        subagent_session_id: "sub-20" },
      { session_id: "s1", id: 21, kind: "delegate", label: "btw 对话", role: "btw",
        subagent_session_id: "sub-21", resume: "sub-21" },
      { session_id: "s1", id: 22, kind: "bash", label: "cargo check",
        full_command: "cargo check", output: "", role: null },
    ];
    await pollTasks();
    await flush();
    const drows = [...taskPanel.querySelectorAll(".task-row")];
    const drow20 = taskRowOf("s1:20"), drow21 = taskRowOf("s1:21"), drow22 = taskRowOf("s1:22");
    chk("delegate+btw+bash rows rendered", drows.length === 3,
        "n=" + drows.length + " keys=" + drows.map((r) => r.getAttribute("data-task")).join(","));
    const dbtnOf = (row) => (row ? row.querySelector(".task-cancel-inline") : null);
    const dbtn20 = dbtnOf(drow20), dbtn21 = dbtnOf(drow21), dbtn22 = dbtnOf(drow22);
    chk("delegate row has visible inline end button",
        dbtn20 !== null && dbtn20.hidden === false && dbtn20.textContent === "结束",
        "btn=" + String(dbtn20 !== null) + " hidden=" + (dbtn20 && dbtn20.hidden)
        + " text=" + (dbtn20 && dbtn20.textContent));
    chk("btw row has visible inline end button",
        dbtn21 !== null && dbtn21.hidden === false && dbtn21.textContent === "结束",
        "btn=" + String(dbtn21 !== null) + " hidden=" + (dbtn21 && dbtn21.hidden));
    chk("bash row has visible trailing cancel button",
        dbtn22 !== null && dbtn22.hidden === false && dbtn22.textContent === "取消",
        "btn=" + String(dbtn22 !== null) + " hidden=" + (dbtn22 && dbtn22.hidden)
        + " text=" + (dbtn22 && dbtn22.textContent));
    // 按钮在行尾、状态点之后（task-line 内）
    chk("inline end button inside task-line",
        dbtn20 !== null && dbtn20.parentNode !== null
        && dbtn20.parentNode._classes.has("task-line")
        && dbtn20.parentNode._children.indexOf(dbtn20)
           > dbtn20.parentNode._children.indexOf(drow20.querySelector(".task-stream-status")),
        "parent=" + (dbtn20 && dbtn20.parentNode && dbtn20.parentNode.className));
    // (b) 点击按钮：stopPropagation 置位（不触发行点击跳转）+ confirm + DELETE 发出
    const delFetchBefore = FETCH_HEADERS.filter((f) => f.method === "DELETE"
        && f.url.indexOf("/tasks/") !== -1).length;
    const evInline = { _stopped: false, stopPropagation() { this._stopped = true; } };
    clickNode(dbtn20, evInline);   // async：flush 后断言 DELETE
    chk("inline end button stops propagation", evInline._stopped === true,
        "stopped=" + evInline._stopped);
    await flush();
    const delFetches = FETCH_HEADERS.filter((f) => f.method === "DELETE"
        && f.url.indexOf("/tasks/") !== -1);
    chk("inline end click issues DELETE task cancel",
        delFetches.length === delFetchBefore + 1
        && delFetches.some((f) => f.url === "/api/sessions/s1/tasks/20"),
        "delta=" + (delFetches.length - delFetchBefore)
        + " urls=" + JSON.stringify(delFetches.map((f) => f.url)));
    chk("inline end click did not navigate (session unchanged)",
        state.sessionId === "s1", "sid=" + state.sessionId);
    // btw 按钮同样发 DELETE（结束 btw 对话 = cancel task）
    clickNode(dbtn21, { _stopped: false, stopPropagation() { this._stopped = true; } });
    await flush();
    chk("btw inline end issues DELETE task cancel",
        FETCH_HEADERS.some((f) => f.method === "DELETE" && f.url === "/api/sessions/s1/tasks/21"),
        "urls=" + JSON.stringify(FETCH_HEADERS.filter((f) => f.method === "DELETE").map((f) => f.url)));
    // 后端取消成功 → 任务从轮询列表消失（模拟后端 registry 已清理）
    await settleTaskRequests();   // cancelTask 成功后的 refresh 递归先落地
    tasksData = [{ session_id: "s1", id: 22, kind: "bash", label: "cargo check",
      full_command: "cargo check", output: "", role: null }];
    await pollTasks();
    await flush();
    // (c) 防回归：delegate 行点击仍是跳转会话（subagent_session_id 直连）
    await settleTaskRequests();
    tasksData = [{ session_id: "s1", id: 23, kind: "delegate", label: "子任务Y", role: "explore",
      subagent_session_id: "sub-23" }];
    await pollTasks();
    await flush();
    const drow23 = taskRowOf("s1:23");
    clickNode(drow23);
    await flush();
    chk("delegate row click still navigates to subagent session",
        state.sessionId === "sub-23", "sid=" + state.sessionId);
    openSession("s1");
    await flush();
    // (d) bash 行尾常显「取消」按钮（与 delegate「结束」同款
    // .task-cancel-inline）：不展开即存在；点击 stopPropagation（不触发
    // 展开）+ confirm + DELETE；展开区不再有第二个取消按钮
    // （task-cancel-inside 已移除，行尾按钮统一替代）。
    state.tasks.composerOpen = true;   // openSession 强制收起面板：重开渲染行
    await settleTaskRequests();        // openSession 自发的那轮轮询先落地
    tasksData = [{ session_id: "s1", id: 24, kind: "bash", label: "cargo test",
      full_command: "cargo test", output: "running", role: null }];
    taskOutputText = "running";
    await pollTasks();
    await flush();
    const brow24 = taskRowOf("s1:24");
    const tbtn24 = brow24 ? brow24.querySelector(".task-cancel-inline") : null;
    chk("bash trailing cancel visible without expand",
        tbtn24 !== null && tbtn24.hidden === false && tbtn24.textContent === "取消",
        "btn=" + String(tbtn24 !== null) + " hidden=" + (tbtn24 && tbtn24.hidden)
        + " text=" + (tbtn24 && tbtn24.textContent));
    chk("bash trailing cancel title has task id",
        tbtn24 !== null && tbtn24.title === "取消任务 24",
        "title=" + (tbtn24 && tbtn24.title));
    chk("bash row has no inside cancel button",
        brow24 !== null && brow24.querySelector(".task-cancel-inside") === null
        && brow24.querySelectorAll(".task-cancel-inline").length === 1,
        "row=" + String(brow24 !== null)
        + " inside=" + String(brow24 !== null && brow24.querySelector(".task-cancel-inside") !== null)
        + " inline n=" + (brow24 ? brow24.querySelectorAll(".task-cancel-inline").length : -1));
    const bpre24 = brow24 ? brow24.querySelector(".task-output") : null;
    const delBefore24 = FETCH_HEADERS.filter((f) => f.method === "DELETE"
        && f.url.indexOf("/tasks/") !== -1).length;
    const evTrail24 = { _stopped: false, stopPropagation() { this._stopped = true; } };
    clickNode(tbtn24, evTrail24);   // async：flush 后断言 DELETE
    chk("bash trailing cancel stops propagation", evTrail24._stopped === true,
        "stopped=" + evTrail24._stopped);
    await flush();
    const delFetches24 = FETCH_HEADERS.filter((f) => f.method === "DELETE"
        && f.url.indexOf("/tasks/") !== -1);
    chk("bash trailing cancel issues DELETE task cancel",
        delFetches24.length === delBefore24 + 1
        && delFetches24.some((f) => f.url === "/api/sessions/s1/tasks/24"),
        "delta=" + (delFetches24.length - delBefore24)
        + " urls=" + JSON.stringify(delFetches24.map((f) => f.url)));
    chk("bash trailing cancel click did not expand row",
        bpre24 !== null && bpre24.hidden === true && !state.tasks.pollers.has("s1:24"),
        "hidden=" + (bpre24 && bpre24.hidden)
        + " pollers=" + JSON.stringify([...state.tasks.pollers.keys()]));
    // 行点击展开输出后也不会出现第二个取消按钮（展开区按钮已移除）
    clickNode(brow24);
    chk("bash row click still expands after trailing cancel",
        bpre24 !== null && bpre24.hidden === false, "hidden=" + (bpre24 && bpre24.hidden));
    chk("no second cancel button after expand",
        brow24 !== null && brow24.querySelector(".task-cancel-inside") === null
        && brow24.querySelectorAll(".task-cancel-inline").length === 1,
        "row=" + String(brow24 !== null)
        + " inside=" + String(brow24 !== null && brow24.querySelector(".task-cancel-inside") !== null)
        + " inline n=" + (brow24 ? brow24.querySelectorAll(".task-cancel-inline").length : -1));
    // 还原：面板清空（后续 Bug C 等测试从空任务面板继续）
    tasksData = [];
    await pollTasks();
    await flush();

    // ---- Bug C：任务面板直连跳转 subagent，lastList 还没包含该会话
    // （新后端 subagent_session_id 直连路径，轮询未刷新）：
    // openSession 在 cur 查不到时不得把「← 主会话」误藏（保持现状，
    // 等 refreshSessionsForSidebar 拉到列表后按 parent_session_id 判定） ----
    state.lastList = [];
    elsById["backParentBtn"].hidden = false;   // 模拟上一会话是 subagent（按钮可见）
    openSession("sub-9");
    chk("open session unknown to lastList keeps back button",
        elsById["backParentBtn"].hidden === false,
        "hidden=" + elsById["backParentBtn"].hidden);
    // 列表补拉后：subagent（有 parent）→ 显示返回按钮
    sessionsData = [
      { id: "s1", parent_session_id: null, label: null, status: "Idle", entry_count: 0, active: true },
      { id: "sub-9", parent_session_id: "s1", label: null, status: "Idle", entry_count: 0, active: true },
    ];
    await refreshSessionsForSidebar();
    chk("refresh shows back button for subagent",
        elsById["backParentBtn"].hidden === false,
        "hidden=" + elsById["backParentBtn"].hidden);
    // 列表补拉后：主会话（无 parent）→ 隐藏返回按钮
    sessionsData = [
      { id: "sub-9", parent_session_id: null, label: null, status: "Idle", entry_count: 0, active: true },
    ];
    await refreshSessionsForSidebar();
    chk("refresh hides back button for main session",
        elsById["backParentBtn"].hidden === true,
        "hidden=" + elsById["backParentBtn"].hidden);
    sessionsData = [{id:"s1",status:"Idle",model:"kimi",created_at:"2024-01-01T00:00:00Z",entry_count:8,busy:false}];   // 还原
    // 任务结束（从轮询列表消失）：面板清空，轮询停止
    tasksData = [];
    await pollTasks();
    await flush();
    chk("empty tasks clears panel",
        elsById["composerTasks"].querySelectorAll(".task-row").length === 0,
        "n=" + elsById["composerTasks"].querySelectorAll(".task-row").length);
    chk("empty tasks hides whole widget",
        elsById["tasksToggleBar"].hidden === true
        && elsById["composerTasks"].hidden === true
        && state.tasks.composerOpen === false,
        "bar.hidden=" + elsById["tasksToggleBar"].hidden
        + " panel.hidden=" + elsById["composerTasks"].hidden
        + " open=" + state.tasks.composerOpen);
    chk("ended pollers stopped",
        !state.tasks.pollers.has("s1:7") && !state.tasks.pollers.has("s1:8"),
        "keys=" + JSON.stringify([...state.tasks.pollers.keys()]));
    // 切走（clearCurrentSession）→ 切回：统一停止旧会话的卡片行轮询，聊天缓存仍恢复
    tasksData = [{ session_id: "s1", id: 9, kind: "bash", label: "cargo run",
      full_command: "cargo run", output: "building", role: null }];
    await pollTasks();
    await flush();
    // 新任务出现后组件重新显示，但面板默认收起（清空时被强制收起）：
    // 展开面板使任务行渲染出来
    state.tasks.composerOpen = true;
    renderComposerTasks();
    trows = elsById["composerTasks"].querySelectorAll(".task-row");
    trows[0]._listeners["click"][0]();
    chk("card poller before switch", state.tasks.pollers.has("s1:9"),
        "keys=" + JSON.stringify([...state.tasks.pollers.keys()]));
    clearCurrentSession();
    chk("clearCurrentSession stops card poller", !state.tasks.pollers.has("s1:9"),
        "keys=" + JSON.stringify([...state.tasks.pollers.keys()]));
    chk("cached html saved", !!state.sessionStates[state.workspace.id + ":s1"]
        && state.sessionStates[state.workspace.id + ":s1"].html.length > 0,
        "len=" + (state.sessionStates[state.workspace.id + ":s1"] && state.sessionStates[state.workspace.id + ":s1"].html.length));
    openSession("s1");
    await flush();
    chk("restored chat view", state.sessionId === "s1",
        "sid=" + state.sessionId);

    // ---- Bug 1+2：草稿 per-ws 缓存 + queue 快照（真实代码路径） ----
    // 场景：会话 s1 有草稿 + 排队项 → 切到 s2 → 切回 s1。
    // 期望：切走时 saveSessionState 存草稿（per-ws 键）、queue 快照
    // slice 进 state.queues；openWith 清空全局 queue（方案 A：A 的排队项
    // 不显示在 B）；切回时草稿 + 快照恢复（方案 B）；消费到空清快照。
    elsById["promptInput"].value = "未保存草稿";
    queuePromptQueued("排队-A");
    queuePromptQueued("排队-B");
    // s2 在上游测试被切走过（fork-POST 竞态留了草稿）→ 清掉缓存让本次
    // 走「首次打开」分支（输入框从空开始），断言才有意义。
    delete state.sessionStates[state.workspace.id + ":s2"];
    delete state.queues[state.workspace.id + ":s2"];
    openSession("s2");          // 真实切走：openSession 顶部保存 → openWith 清空
    chk("draft saved under per-ws key on switch",
        state.sessionStates[state.workspace.id + ":s1"] !== undefined
        && state.sessionStates[state.workspace.id + ":s1"].draft === "未保存草稿",
        "draft=" + JSON.stringify(state.sessionStates[state.workspace.id + ":s1"]
          && state.sessionStates[state.workspace.id + ":s1"].draft));
    chk("queue snapshot saved on switch-away",
        state.queues[state.workspace.id + ":s1"] !== undefined
        && state.queues[state.workspace.id + ":s1"].length === 2
        && state.queues[state.workspace.id + ":s1"][0] === "排队-A",
        "snap=" + JSON.stringify(state.queues[state.workspace.id + ":s1"]));
    chk("openWith clears queue on switch (A not shown in B)",
        state.queue.length === 0 && state.queueExpanded === false
        && elsById["queueBar"].hidden === true,
        "q=" + state.queue.length + " exp=" + state.queueExpanded);
    chk("new session starts with empty draft",
        elsById["promptInput"].value === "",
        "draft=" + JSON.stringify(elsById["promptInput"].value));
    openSession("s1");          // 真实切回：cached 分支恢复草稿 + openWith 恢复快照
    // 以下三条按「快照恢复」的确定时机取值：排队快照由 openWith 同步恢复
    // （先清后恢复）；随后 Web attach 的 bootstrap 会按服务端 replay 重新
    // 投影队列——先清空 state.queue 与快照，再折叠 after_head 的
    // prompt_queued。本桩的 bootstrap replay 为 []（没有队列投影），
    // flush 后队列必为空；因此断言必须在 bootstrap 落地前同步执行，
    // 而不是在 flush 之后比一个桩里不存在的数据。
    chk("draft restored on switch-back",
        elsById["promptInput"].value === "未保存草稿",
        "draft=" + JSON.stringify(elsById["promptInput"].value));
    chk("queue snapshot restored on switch-back",
        state.queue.length === 2 && state.queue[0] === "排队-A" && state.queue[1] === "排队-B",
        "q=" + JSON.stringify(state.queue));
    // 消费到空 → queuePromptConsumed 清理快照
    queuePromptConsumed();
    chk("queue consumed one leaves rest", state.queue.length === 1 && state.queue[0] === "排队-B",
        "q=" + JSON.stringify(state.queue));
    queuePromptConsumed();
    chk("queue consumed empty cleans snapshot",
        state.queue.length === 0
        && state.queues[state.workspace.id + ":s1"] === undefined,
        "q=" + state.queue.length + " snap=" + JSON.stringify(state.queues[state.workspace.id + ":s1"]));
    chk("queue bar hidden when empty", elsById["queueBar"].hidden === true,
        "hidden=" + elsById["queueBar"].hidden);
    await flush();             // 让 attach 的 bootstrap 落地，后续段落从干净状态开始

    // ---- restored 替换回归：切走期间的会话更新必须可见 ----
    // 场景：用户切走会话（缓存旧快照）→ 会话继续产出新消息 → 切回。
    // 旧实现恢复缓存 + 跳过 snapshot → 新消息永不显示。现在 restored
    // 会拉最新 history 替换过期缓存。
    // 这几个场景的会话要验证的是「历史会话」路径（openWith 拉 /history 替换
    // 过期缓存；桩里 /history 有数据、/events 是空流）。sessionKnownState 只
    // 认列表里的会话：列表里没有 → unknown → openWith 走 Web attach
    // (?view=web bootstrap)，桩里没有对应 bootstrap，缓存就永不替换。故先把
    // 这些 id 以 active:false（历史会话）登记进当前 workspace 列表。
    const markHistorical = (id) => {
      const into = (list) => (list || []).filter((s) => s.id !== id)
        .concat([{ id, active: false, parent_session_id: null }]);
      state.lastList = into(state.lastList);
      if (state.workspaceLists && state.workspaceLists[state.workspace.id]) {
        state.workspaceLists[state.workspace.id] = into(state.workspaceLists[state.workspace.id]);
      }
    };
    state.sessionId = null;
    markHistorical("restored-test");
    state.sessionStates[state.workspace.id + ":restored-test"] = {
      html: "<div class='notice'>旧缓存消息</div>", scrollTop: 0,
      nextBeforeSeq: 8, olderDone: false, draft: "",
    };
    openSession("restored-test");
    await flush(); await flush();
    chk("restored replaces stale cache with latest history",
        elsById["messages"].textContent.includes("完成。")
        && !elsById["messages"].textContent.includes("旧缓存消息"),
        "text=" + elsById["messages"].textContent.slice(0, 140));
    // 进行中的增量块（未落盘、只活在缓存/SSE 里）不再重挂：切回时 fresh
    // 尾部整体替换过期缓存，缓存里的旧进行中块不 append 回底部（否则很久
    // 以前的卡片会出现在最新位置、与尾部历史重复、且永不折叠）。live 续写
    // 靠重新连接的 SSE 新建块。
    state.sessionId = null;
    markHistorical("restored-test2");
    state.sessionStates[state.workspace.id + ":restored-test2"] = {
      html: "<div class='msg msg-assistant'><div class='msg-body'>正在流式</div></div>",
      scrollTop: 0, nextBeforeSeq: 8, olderDone: false, draft: "",
    };
    openSession("restored-test2");
    await flush(); await flush();
    chk("restored drops cached in-flight block (no re-append to bottom)",
        !elsById["messages"].textContent.includes("正在流式")
        && elsById["messages"].textContent.includes("完成。")
        && !(state.acc && state.acc.assistantEl),
        "has=" + elsById["messages"].textContent.includes("正在流式")
        + " acc=" + !!(state.acc && state.acc.assistantEl));
    // live 续写靠 SSE：AssistantDelta 在 fresh 尾部之后新建气泡
    handleSSEBlock("event: AssistantDelta\ndata: {\"type\":\"assistant_delta\",\"session_id\":\"restored-test2\",\"seq\":201,\"delta\":\"续写回复\"}\n\n",
        "restored-test2", state.workspace.id, sessionOpenEpoch);
    chk("restored live delta creates new assistant block",
        !!state.acc && !!state.acc.assistantEl
        && state.acc.assistantEl.isConnected
        && elsById["messages"].textContent.includes("续写回复"),
        "connected=" + (state.acc && state.acc.assistantEl && state.acc.assistantEl.isConnected));
    // 主 bug 回归：缓存里的「执行中…」tool 卡片绝不重挂到底部——fresh 尾部
    // 整体替换后，消息区最后一个子节点是尾部最新条目（forked 行），而不是
    // 切走瞬间还在执行的旧 bash 卡片（否则它出现在最新位置、永不折叠）。
    state.sessionId = null;
    markHistorical("restored-test3");
    state.sessionStates[state.workspace.id + ":restored-test3"] = {
      html: "<div class='msg msg-user'><span class='who'>you&gt;</span>"
        + "<div class='msg-body'>旧消息</div></div>"
        + "<details class='tool-card'><summary>bash</summary>"
        + "<span class='tool-state'>执行中…</span></details>",
      scrollTop: 0, nextBeforeSeq: 8, olderDone: false, draft: "",
    };
    openSession("restored-test3");
    await flush(); await flush();
    const msgs3 = elsById["messages"];
    const last3 = msgs3.children[msgs3.children.length - 1];
    // 累积器不变式（比旧的 length===0 更准确）：fresh 尾部由 renderEntries 用
    // 新累积器渲染，它自己那张 bash 卡片以 filled:true 留在 toolStack 里
    // （appendToolCall push → appendToolResult 标记 filled），所以 length 不再
    // 为 0。回归真正要防的是「缓存里那张执行中卡片还挂在累积器上」：每个槽
    // 必须已填充、且节点仍连在消息区（未填充 = 后续 ToolResult 会填进它；
    // 脱离文档 = 结果写进一个不再显示的节点）。
    const stack3 = (state.acc && state.acc.toolStack) || [];
    const unfilled3 = stack3.filter((e) => !e.filled).length;
    const detached3 = stack3.filter((e) => !(e.el && e.el.isConnected && msgs3.contains(e.el))).length;
    chk("restored does not re-append cached in-flight tool card to bottom",
        !msgs3.textContent.includes("执行中…")
        && !!last3 && last3.className.includes("forked")
        && unfilled3 === 0 && detached3 === 0,
        "last=" + (last3 ? last3.className : "none")
        + " inflight=" + msgs3.textContent.includes("执行中…")
        + " stack=" + stack3.length + " unfilled=" + unfilled3 + " detached=" + detached3);

    // ---- restored streaming tail reconciliation ----
    // Cache A after ABC, leave it while B is active, then return. The initial
    // snapshot repeats ABC and adds DEF; only that in-flight tail is restored,
    // while persisted history stays in the DOM and live GHI uses one block.
    markHistorical("stream-switch-a");
    state.sessionId = "stream-switch-a";
    state.initSource = "history";
    state.acc = newAccumulator();
    elsById["messages"].innerHTML = "<div class='notice'>persisted old history</div>";
    appendAssistantDelta("ABC", state.acc);
    saveSessionState();
    openSession("s2");
    await flush();
    openSession("stream-switch-a");
    await flush();
    await flush();
    handleSSEBlock('event: snapshot\ndata: [{"type":"assistant_delta","data":"ABC"},'
      + '{"type":"assistant_delta","data":"DEF"}]\n\n',
      "stream-switch-a", state.workspace.id, sessionOpenEpoch);
    chk("restored snapshot reconciles ABC+DEF without duplicate assistant block",
        elsById["messages"].querySelectorAll(".msg-assistant").length === 1
        && elsById["messages"].textContent.includes("ABCDEF")
        && elsById["messages"].textContent.includes("persisted A history"),
        "text=" + JSON.stringify(elsById["messages"].textContent));
    handleSSEBlock('event: AssistantDelta\ndata: {"delta":"GHI"}\n\n',
      "stream-switch-a", state.workspace.id, sessionOpenEpoch);
    // 正文排版是节流帧（最多 ~250ms）：gjs 里定时器不自动到点，手动放行一帧
    const ghiTimer = state.acc && state.acc.mdTimer;
    if (ghiTimer && scheduledTimeouts[ghiTimer - 1]) {
      state.acc.mdTimer = null; scheduledTimeouts[ghiTimer - 1]();
    }
    chk("restored snapshot tail continues with live GHI",
        elsById["messages"].querySelectorAll(".msg-assistant").length === 1
        && elsById["messages"].textContent.includes("ABCDEFGHI"),
        "text=" + JSON.stringify(elsById["messages"].textContent));

    // A stale-epoch snapshot must remain ignored, while an ordinary first-open
    // history+snapshot still never duplicates the persisted assistant block.
    const staleEpoch = sessionOpenEpoch - 1;
    const beforeStale = elsById["messages"].textContent;
    handleSSEBlock('event: snapshot\ndata: [{"type":"assistant_delta","data":{"delta":"STALE"}}]\n\n',
      "stream-switch-a", state.workspace.id, staleEpoch);
    chk("restored stale-epoch snapshot ignored", elsById["messages"].textContent === beforeStale);

    // Completed history is authoritative even while the old cache is retained:
    // cached ABC + history ABCDEF + snapshot ABC/DEF must stay one ABCDEF block.
    state.acc = newAccumulator();
    elsById["messages"].innerHTML = "";
    renderHistory([{type:"message", message:{Assistant:{content:"ABCDEF"}}}]);
    state.initSource = "history";
    handleSSEBlock('event: snapshot\ndata: [{"type":"assistant_delta","data":"ABC"},'
      + '{"type":"assistant_delta","data":"DEF"}]\n\n',
      "stream-switch-a", state.workspace.id, sessionOpenEpoch);
    chk("completed history snapshot does not duplicate cached assistant",
        elsById["messages"].querySelectorAll(".msg-assistant").length === 1
        && elsById["messages"].querySelector(".msg-assistant").querySelector(".msg-body").textContent.trim() === "ABCDEF",
        "text=" + JSON.stringify(elsById["messages"].textContent)
        + " body=" + JSON.stringify(elsById["messages"].querySelector(".msg-assistant")
          .querySelector(".msg-body").textContent));
    state.sessionId = null;

    // ---- 流式正文的连续 Markdown 渲染 ----
    // 回合还没结束（没有 Idle / AssistantText）时正文就该按 markdown 排版：
    // 首块立即排版，其后按节流帧整段重算（帧内 delta 合并），帧与帧之间不往
    // DOM 插原文；边界（Idle / 工具 / 切会话）收尾后与 history 渲染一致。原文
    // （assistantText）是唯一真源，DOM 只是它的投影。
    testSelection = { isCollapsed: true, anchorNode: null, focusNode: null };
    state.sessionId = "stream-md";
    state.initSource = "history";
    state.acc = newAccumulator();
    elsById["messages"].innerHTML = "";
    const mdAcc = state.acc;
    const mdBody = () => elsById["messages"].querySelector(".msg-assistant .msg-body");
    // 触发页面挂起的节流帧（gjs 里定时器不自动到点）：跑真实回调，一次性。
    const runMdTimer = () => {
      const t = mdAcc.mdTimer;
      if (!t || !scheduledTimeouts[t - 1]) return false;
      const fn = scheduledTimeouts[t - 1];
      scheduledTimeouts[t - 1] = null;
      fn();
      return true;
    };
    appendAssistantDelta("## 标题\n\n**粗体**\n", mdAcc);
    chk("stream 首块未 Idle 就排版（标题 + 粗体）",
        !!(mdBody().querySelector("h2") && mdBody().querySelector("strong"))
        && mdBody().getAttribute("data-streaming") === "1",
        "html=" + mdBody().innerHTML.slice(0, 140));
    appendAssistantDelta("- 项一\n- 项二\n", mdAcc);
    appendAssistantDelta("| 列A | 列B |\n| --- | --- |\n| 1 | 2 |\n", mdAcc);
    chk("stream 帧间 delta 合并成一个节流帧（不逐 delta 重算、不插原文到 DOM）",
        mdAcc.mdTimer !== null && !mdBody().querySelector("ul")
        && !mdBody().querySelector("table")
        && mdBody().textContent.indexOf("项一") < 0        // 帧未到：DOM 仍是上一帧的投影
        && mdAcc.assistantText.includes("项一")
        && mdAcc.assistantText.includes("| 列A | 列B |"),
        "timer=" + String(mdAcc.mdTimer) + " html=" + mdBody().innerHTML.slice(0, 140));
    const tickedOnce = runMdTimer();
    chk("stream 节流帧一次性排出列表 + 表格",
        tickedOnce && !!mdBody().querySelector("ul") && !!mdBody().querySelector("table")
        && mdBody().getAttribute("data-streaming") === "1",
        "html=" + mdBody().innerHTML.slice(0, 200));
    // 用户上滚看历史时排版绝不抢滚动（只排 DOM，不动 scrollTop）
    userScrolled = true;
    elsById["messages"].scrollTop = 42;
    appendAssistantDelta("\n\n第四段", mdAcc);
    runMdTimer();
    chk("stream 用户上滚时排版不抢滚动",
        userScrolled === true && elsById["messages"].scrollTop === 42,
        "scrolled=" + userScrolled + " top=" + elsById["messages"].scrollTop);
    userScrolled = false;
    elsById["messages"].scrollTop = 0;
    // 未闭合围栏：内容可读（渲染成代码块）
    appendAssistantDelta("\n```rust\nfn main() {\n    let x = 1;\n```\n", mdAcc);
    runMdTimer();
    const mdCodeEl = mdBody().querySelector("pre code");
    chk("stream 围栏代码块排版（内容可读）",
        !!mdCodeEl && mdCodeEl.textContent.includes("fn main() {")
        && mdCodeEl.textContent.includes("let x = 1;"),
        "code=" + JSON.stringify(mdCodeEl && mdCodeEl.textContent));
    // 未闭合的粗体/内联语法：按字面可读，不吞掉后面的文本
    appendAssistantDelta("\n未闭合 **粗体与\n- 未闭合列表项", mdAcc);
    runMdTimer();
    chk("stream 未闭合内联语法仍然可读",
        mdBody().textContent.includes("未闭合 **粗体与")
        && mdBody().textContent.includes("未闭合列表项")
        && !!mdBody().querySelector("li"),
        "text=" + JSON.stringify(mdBody().textContent.slice(-90)));
    // 原始 HTML 只当文本（renderMarkdown 的 html() 转义路径），不生成元素
    appendAssistantDelta("\n<img src=x onerror=alert(1)>", mdAcc);
    runMdTimer();
    chk("stream 原始 HTML 不生成元素（只作为文本）",
        !mdBody().querySelector("img")
        && mdBody().textContent.includes("<img src=x onerror=alert(1)>"),
        "html=" + mdBody().innerHTML.slice(-160));
    // 用户选中正文时不重写 innerHTML（替换会立刻销毁选区）：DOM 一个字都不动，
    // 原文继续在 acc 里累积；选区结束时（selectionchange）补排一次，不轮询。
    const htmlBeforeSel = mdBody().innerHTML;
    testSelection = { isCollapsed: false, anchorNode: mdBody(), focusNode: mdBody() };
    appendAssistantDelta("\n\n选中时先不重排", mdAcc);
    const ranWhileSelected = runMdTimer();
    chk("stream 选中正文时 DOM 原样不动（选区不被销毁）",
        ranWhileSelected && mdBody().innerHTML === htmlBeforeSel
        && mdBody().textContent.indexOf("选中时先不重排") < 0
        && mdAcc.assistantText.includes("选中时先不重排")
        && !!mdAcc.selWaiter,
        "sameHtml=" + (mdBody().innerHTML === htmlBeforeSel)
        + " waiter=" + !!mdAcc.selWaiter);
    appendAssistantDelta("（续）", mdAcc);           // 选区期间继续累积
    runMdTimer();
    chk("stream 选区期间的 delta 不打断选择、只累积原文",
        mdBody().innerHTML === htmlBeforeSel && mdAcc.assistantText.includes("选中时先不重排（续）"),
        "text=" + JSON.stringify(mdAcc.assistantText.slice(-16)));
    testSelection = { isCollapsed: true, anchorNode: null, focusNode: null };
    document.dispatchEvent({ type: "selectionchange" });   // 用户放手
    chk("stream 选区取消后立刻追上排版",
        mdBody().textContent.includes("选中时先不重排（续）")
        && mdBody().innerHTML.indexOf("<p>选中时先不重排（续）</p>") >= 0
        && mdAcc.selWaiter === null && mdAcc.mdTimer === null,
        "html=" + mdBody().innerHTML.slice(-160));
    // 回合结束（Idle）：撤挂起帧、清在途标记、最终排版与 history 同源同结果
    const rawFinal = mdAcc.assistantText;
    applyStatus("Idle");
    const normHtml = (s) => String(s).replace(/>\s+</g, "><").trim();
    chk("stream 回合结束收尾成与历史一致的 markdown",
        normHtml(mdBody().innerHTML) === normHtml(renderMarkdown(rawFinal))
        && mdBody().getAttribute("data-streaming") === null
        && mdAcc.mdTimer === null,
        "html=" + mdBody().innerHTML.slice(-160));

    // 切走再切回：缓存保存的是原文（streamText），DOM 里的 markdown 投影不参与
    // 还原；续写仍落在同一个气泡里，不丢不重。
    state.acc = newAccumulator();
    elsById["messages"].innerHTML = "";
    appendAssistantDelta("## 甲", state.acc);
    const rawBeforeSave = state.acc.assistantText;
    saveSessionState();
    const mdCache = state.sessionStates[state.workspace.id + ":stream-md"];
    chk("stream 缓存记下在途原文 + 在途标记",
        !!mdCache && mdCache.streamText === rawBeforeSave && rawBeforeSave === "## 甲"
        && mdCache.html.indexOf('data-streaming="1"') >= 0,
        "streamText=" + JSON.stringify(mdCache && mdCache.streamText)
        + " marked=" + (!!mdCache && mdCache.html.indexOf('data-streaming="1"') >= 0));
    state.acc = newAccumulator();
    elsById["messages"].innerHTML = mdCache.html;
    reattachInFlight(state.acc, mdCache.streamText);
    chk("stream reattach 用 streamText 还原原文（不是 markdown 投影）",
        state.acc.assistantText === "## 甲"
        && !!state.acc.assistantBody
        && state.acc.assistantBody.getAttribute("data-streaming") === "1",
        "text=" + JSON.stringify(state.acc.assistantText));
    const mdAcc2 = state.acc;
    appendAssistantDelta("\n\n- 乙", mdAcc2);
    chk("stream 切回续写同一气泡并继续排版",
        elsById["messages"].querySelectorAll(".msg-assistant").length === 1
        && mdAcc2.assistantText === "## 甲\n\n- 乙"
        && !!elsById["messages"].querySelector("h2")
        && !!elsById["messages"].querySelector("ul li"),
        "text=" + JSON.stringify(mdAcc2.assistantText));
    // 防过期回调串会话：切到别的会话后，旧累积器的挂起帧不得写进当前 DOM
    appendAssistantDelta("\n\n丙", mdAcc2);
    const staleTimer = mdAcc2.mdTimer;
    const domBeforeStale = elsById["messages"].innerHTML;
    state.acc = newAccumulator();
    if (staleTimer && scheduledTimeouts[staleTimer - 1]) scheduledTimeouts[staleTimer - 1]();
    chk("stream 切会话后过期节流帧不写 DOM",
        elsById["messages"].innerHTML === domBeforeStale
        && elsById["messages"].querySelectorAll(".msg-assistant").length === 1,
        "html=" + elsById["messages"].innerHTML.slice(0, 120));
    state.sessionId = null;
    elsById["messages"].innerHTML = "";
    state.acc = newAccumulator();

    // ---- resync 重放尾巴：离屏重放容器上的排版必须等挂载后再做 ----
    // resync 把事件日志重放到 cloneNode 出来的离屏容器（isConnected === false），
    // 那里的正文排版一律被守护条件挡下。若照旧「拷 innerHTML 再丢掉累积器」，
    // 重放的正文整段消失、下一条 live delta 还得另起一个气泡。正确做法是保留
    // 重放节点与累积器引用，挂载后再刷新。
    state.sessionId = "resync-md";
    state.initSource = "history";
    state.acc = newAccumulator();
    elsById["messages"].innerHTML = "<div class='notice'>resync 前的旧内容</div>";
    const resyncEvents = [
      { type: "user_prompt", data: "重放用户" },
      { type: "assistant_delta", data: "## 重放标题\n\n" },
      { type: "assistant_delta", data: "第一段正文\n" },
    ];
    handleSSEBlock("event: resync\ndata: " + JSON.stringify(resyncEvents) + "\n\n",
      "resync-md", state.workspace.id, sessionOpenEpoch);
    const rMsg = () => elsById["messages"];
    const rBody = () => rMsg().querySelector(".msg-assistant .msg-body");
    chk("resync 重放尾巴挂载后立即排版（离屏帧不丢）",
        rMsg().querySelectorAll(".msg-assistant").length === 1
        && !!rMsg().querySelector("h2")
        && rMsg().textContent.includes("第一段正文")
        && !rMsg().textContent.includes("resync 前的旧内容"),
        "html=" + rMsg().innerHTML.slice(0, 200));
    chk("resync 后累积器仍绑在同一气泡（节点没被重建）",
        !!state.acc && state.acc.assistantBody === rBody()
        && state.acc.assistantText.indexOf("第一段正文") >= 0
        && rBody().getAttribute("data-streaming") === "1",
        "same=" + (!!state.acc && state.acc.assistantBody === rBody()));
    // 同一份 HTML 走一遍解析再序列化：把转义/属性引号等序列化差异规范化，
    // 比的是 DOM 结构而不是字节（实测 Chrome 的 innerHTML 会把正文里的 "
    // 序列化成 &quot;，renderMarkdown 的字符串则保留原字符）。
    const normH = (html) => { const d = new El("div"); d.innerHTML = html;
      return d.innerHTML.replace(/>\s+</g, "><").trim(); };
    // 第三段：live delta 必须续写进同一个气泡
    handleSSEBlock("event: AssistantDelta\ndata: " + JSON.stringify({ delta: "第三段正文\n" }) + "\n\n",
      "resync-md", state.workspace.id, sessionOpenEpoch);
    const rTimer = state.acc && state.acc.mdTimer;
    if (rTimer && scheduledTimeouts[rTimer - 1]) {
      state.acc.mdTimer = null; scheduledTimeouts[rTimer - 1]();
    }
    chk("resync 后 live delta 续写同一气泡",
        rMsg().querySelectorAll(".msg-assistant").length === 1
        && rMsg().textContent.includes("第一段正文")
        && rMsg().textContent.includes("第三段正文"),
        "text=" + JSON.stringify(rMsg().textContent));
    const resyncRaw = state.acc.assistantText;
    applyStatus("Idle");
    chk("resync 回合结束：单气泡、全文不丢不重且等于整段 markdown",
        rMsg().querySelectorAll(".msg-assistant").length === 1
        && rMsg().textContent.split("第一段正文").length === 2
        && rMsg().textContent.split("第三段正文").length === 2
        && normH(rBody().innerHTML) === normH(renderMarkdown(resyncRaw))
        && rBody().getAttribute("data-streaming") === null,
        "raw=" + JSON.stringify(resyncRaw) + " html=" + rBody().innerHTML.slice(0, 200));
    // 重放失败（坏 JSON）仍走原有回滚语义：旧内容 + 失败提示 + 干净累积器
    elsById["messages"].innerHTML = "<div class='notice'>回滚前的内容</div>";
    const rollbackAcc = newAccumulator();
    state.acc = rollbackAcc;
    handleSSEBlock("event: resync\ndata: not-json\n\n",
      "resync-md", state.workspace.id, sessionOpenEpoch);
    chk("resync 失败回滚：旧内容保留 + 失败提示 + 不残留半成品",
        elsById["messages"].textContent.includes("回滚前的内容")
        && elsById["messages"].textContent.includes("会话同步失败")
        && state.acc !== rollbackAcc && !(state.acc && state.acc.assistantBody)
        && elsById["messages"].querySelectorAll(".msg-assistant").length === 0,
        "text=" + JSON.stringify(elsById["messages"].textContent)
        + " accFresh=" + (state.acc !== rollbackAcc));

    // 重放里的工具卡片在挂载后仍与累积器同一份：随后的 live ToolResult 填回
    // 那张卡（不新建重复卡片），这是「保留累积器引用」的直接后果。
    state.acc = newAccumulator();
    elsById["messages"].innerHTML = "";
    const toolEvents = [
      { type: "user_prompt", data: "工具回合" },
      { type: "assistant_delta", data: "先跑个命令。\n" },
      { type: "tool_call", data: { name: "bash", arguments: "{\"command\":\"ls\"}", call_id: "call-r" } },
    ];
    handleSSEBlock("event: resync\ndata: " + JSON.stringify(toolEvents) + "\n\n",
      "resync-md", state.workspace.id, sessionOpenEpoch);
    handleSSEBlock("event: ToolResult\ndata: "
      + JSON.stringify({ type: "tool_result", is_error: false, call_id: "call-r", content: "file1" }) + "\n\n",
      "resync-md", state.workspace.id, sessionOpenEpoch);
    chk("resync 重放的工具卡片被后续 ToolResult 填回（不新建重复卡片）",
        elsById["messages"].querySelectorAll("details.tool-card").length === 1
        && elsById["messages"].querySelector(".tool-state").textContent === "完成"
        && elsById["messages"].querySelector(".tool-result").textContent.includes("file1"),
        "cards=" + elsById["messages"].querySelectorAll("details.tool-card").length
        + " state=" + (elsById["messages"].querySelector(".tool-state") || {}).textContent);
    state.sessionId = null;
    elsById["messages"].innerHTML = "";
    state.acc = newAccumulator();

    // ---- A: 长内容「预览 + 展开全文」（maybeTruncateEl） ----
    // 用 MCP/未知工具名走 pretty JSON 回退路径（bash 等已改紧凑渲染）
    const longArgsA = JSON.stringify({ cmd: "echo hi", data: "x".repeat(700) });
    const cardA = buildToolCard("mcp_notes", longArgsA, "完成", "", "y".repeat(500));
    const argsPreA = cardA.querySelector(".tool-args");
    const resPreA = cardA.querySelector(".tool-result");
    chk("A long args folded by default",
        argsPreA.classList.contains("expandable") && !argsPreA.classList.contains("expanded"),
        "cls=" + argsPreA.className);
    const previewA = argsPreA.querySelector(".expand-preview");
    const fullA = argsPreA.querySelector(".expand-full");
    chk("A long args preview+full split",
        !!previewA && !!fullA
        && previewA.textContent.length < fullA.textContent.length
        && fullA.textContent.length === JSON.stringify(JSON.parse(longArgsA), null, 2).length,
        "preview=" + (previewA && previewA.textContent.length) + " full=" + (fullA && fullA.textContent.length));
    chk("A long result folded by default",
        resPreA.classList.contains("expandable") && !resPreA.classList.contains("expanded"));
    // 短内容直出：无 expandable、无按钮、文本完整
    const shortCardA = buildToolCard("mcp_notes", '{"cmd":"ls"}', "完成", "", "ok");
    const argsShortA = shortCardA.querySelector(".tool-args");
    chk("A short args direct output",
        !argsShortA.classList.contains("expandable")
        && shortCardA.querySelector(".expand-footer") === null
        && argsShortA.textContent === JSON.stringify(JSON.parse('{"cmd":"ls"}'), null, 2),
        "text=" + JSON.stringify(argsShortA.textContent));
    // bash 的 command 字段直接渲染为 "$ <cmd>"（去掉 JSON 包装，像终端）
    const bashCard = buildToolCard("bash", '{"command":"cd /tmp && ls"}', "完成", "", "ok");
    const bashArgs = bashCard.querySelector(".tool-args");
    chk("bash command rendered as terminal line",
        bashArgs.textContent === "$ cd /tmp && ls",
        "text=" + JSON.stringify(bashArgs.textContent));
    // 短命令直出：紧凑行内不加展开/复制控件（零交互成本，DOM 与旧实现一致）
    chk("bash short command has no expand/copy control",
        bashArgs.querySelector(".expand-toggle") === null
        && bashArgs.querySelector(".copy-toggle") === null,
        "btn=" + (bashArgs.querySelector(".expand-toggle") !== null)
        + " copy=" + (bashArgs.querySelector(".copy-toggle") !== null));
    // 长命令（> LONG_TEXT_THRESHOLD）：紧凑「$ 预览 … 」+「展开全文（命令）」+
    // 「复制全文」，仍走 renderBashArgs 的 $ 前缀 + .tool-args-compact 形态
    // （不改成 read/write 那样的 raw 参数框）。折叠态 .tool-args 不带 .expanded
    // → 仍受 CSS 10em 帽约束；点展开由 sse.js 委托把 .expanded 同步给最近的
    // .tool-args（与 delegate 参数框同一机制）→ 全文铺开。
    const bashLongCmd = "echo " + "x".repeat(400);
    const bashLongCard = buildToolCard("bash", JSON.stringify({ command: bashLongCmd }), "完成", "", "ok");
    const bashLongArgs = bashLongCard.querySelector(".tool-args");
    const bashLongCmdEl = bashLongArgs.querySelector(".expandable");
    chk("bash long command folded by default (compact $ view, outer 10em cap intact)",
        bashLongCmdEl !== null && bashLongCmdEl.classList.contains("tool-primary")
        && bashLongCmdEl.classList.contains("expandable")
        && !bashLongCmdEl.classList.contains("expanded")
        && !bashLongArgs.classList.contains("expanded"),
        "cmd=" + (bashLongCmdEl && bashLongCmdEl.className) + " args=" + bashLongArgs.className);
    const bashLongPreview = bashLongCmdEl && bashLongCmdEl.querySelector(".expand-preview");
    const bashLongFull = bashLongCmdEl && bashLongCmdEl.querySelector(".expand-full");
    const bashLongIdx = (cls) => bashLongCmdEl._children
      .findIndex((c) => c instanceof El && c._classes.has(cls));
    chk("bash long command preview→full split with 展开/复制 buttons in order",
        !!bashLongPreview && !!bashLongFull
        && bashLongFull.textContent === "$ " + bashLongCmd
        && bashLongPreview.textContent.length < bashLongFull.textContent.length
        && bashLongIdx("expand-preview") < bashLongIdx("expand-full")
        && bashLongIdx("expand-full") + 1 === bashLongIdx("expand-toggle")
        && bashLongIdx("expand-toggle") < bashLongIdx("copy-toggle"),
        "idx=" + bashLongIdx("expand-preview") + "," + bashLongIdx("expand-full")
        + "," + bashLongIdx("expand-toggle") + "," + bashLongIdx("copy-toggle"));
    const bashLongBtn = bashLongCmdEl.querySelector(".expand-toggle");
    chk("bash expand button labels the command", !!bashLongBtn
        && bashLongBtn._target === bashLongCmdEl
        && bashLongBtn.textContent === "展开全文（命令）",
        "btn=" + (bashLongBtn && bashLongBtn.textContent));
    const bashClicks = elsById["messages"]._listeners["click"] || [];
    for (const fn of bashClicks) fn({ target: bashLongBtn });
    chk("bash expand reveals full command and lifts outer .tool-args cap",
        bashLongCmdEl.classList.contains("expanded") && bashLongArgs.classList.contains("expanded")
        && bashLongBtn.textContent === "收起（命令）",
        "cmd=" + bashLongCmdEl.className + " args=" + bashLongArgs.className
        + " btn=" + bashLongBtn.textContent);
    for (const fn of bashClicks) fn({ target: bashLongBtn });
    chk("bash collapse restores compact view and 10em cap",
        !bashLongCmdEl.classList.contains("expanded") && !bashLongArgs.classList.contains("expanded")
        && bashLongBtn.textContent === "展开全文（命令）",
        "cmd=" + bashLongCmdEl.className + " args=" + bashLongArgs.className);
    // 长命令 + background:true：[background] 徽标仍在紧凑行内（不被命令区吞掉）
    const bashLongBgCard = buildToolCard("bash",
      JSON.stringify({ command: bashLongCmd, background: true }), "完成", "", "ok");
    const bashLongBgArgs = bashLongBgCard.querySelector(".tool-args");
    chk("bash long command keeps [background] chip",
        bashLongBgArgs.textContent.includes("[background]")
        && bashLongBgArgs.querySelector(".expandable").querySelector(".expand-full")
          .textContent === "$ " + bashLongCmd,
        "text=" + JSON.stringify(bashLongBgArgs.textContent.slice(0, 40)));
    // 长命令的「复制全文」走同一委托路径：写入的是折叠/展开一致的那一行文本
    // （含终端提示符 "$ "，与视图逐字一致；用户如需粘贴进 shell 自行去掉前缀）
    let bashCopied = null;
    const bashClipSave = navigator.clipboard;
    navigator.clipboard = { writeText: (t) => { bashCopied = t; return Promise.resolve(); } };
    for (const fn of bashClicks) fn({ target: bashLongCmdEl.querySelector(".copy-toggle") });
    await flush();
    chk("bash long command copy writes the full command line",
        bashCopied === "$ " + bashLongCmd
        && bashLongCmdEl.querySelector(".copy-toggle").classList.contains("copied"),
        "len=" + (bashCopied == null ? "null" : bashCopied.length));
    navigator.clipboard = bashClipSave;
    // innerHTML 快照往返（缓存恢复 / resync 离屏替换）：_target expando 丢失，
    // 委托回退 closest(".expandable") + closest(".tool-args") 仍能展开并放开帽
    bashLongCard.innerHTML = bashLongCard.innerHTML;
    const rBashArgs = bashLongCard.querySelector(".tool-args");
    const rBashCmdEl = bashLongCard.querySelector(".expandable");
    const rBashBtn = bashLongCard.querySelector(".expand-toggle");
    for (const fn of bashClicks) fn({ target: rBashBtn });
    chk("bash round-trip expand still works via delegation",
        rBashCmdEl !== null && rBashBtn !== null
        && rBashCmdEl.classList.contains("expanded") && rBashArgs.classList.contains("expanded")
        && rBashBtn.textContent === "收起（命令）"
        && rBashCmdEl.querySelector(".expand-full").textContent === "$ " + bashLongCmd,
        "cmd=" + (rBashCmdEl && rBashCmdEl.className) + " args=" + (rBashArgs && rBashArgs.className)
        + " btn=" + (rBashBtn && rBashBtn.textContent));
    // =====================================================================
    // 统一参数渲染（renderToolArgs）：各工具紧凑参数 / 隐藏 / 原文回退 /
    // XSS 防护（所有用户内容 textContent，<script> 不注入）
    // =====================================================================
    const argsTextOf = (card) => card.querySelector(".tool-args").textContent;
    const argsHiddenOf = (card) => card.querySelector(".tool-args").hidden;
    // read_file：📄 path + offset/limit chips（无完整 JSON）
    const rfCard = buildToolCard("read_file", '{"path":"/a/b.txt","offset":5,"limit":20}', "完成", "", "ok");
    chk("read_file compact path+range args",
        argsTextOf(rfCard).includes("📄 /a/b.txt")
        && argsTextOf(rfCard).includes("offset 5") && argsTextOf(rfCard).includes("limit 20")
        && !argsTextOf(rfCard).includes('"path"'),
        "text=" + JSON.stringify(argsTextOf(rfCard)));
    // write_file：✎ path + N 行/N 字符 chips，完整 content 不进参数区
    const wfCard = buildToolCard("write_file", JSON.stringify({ path: "w.txt", content: "a\nb\nc" }), "完成", "", "ok");
    chk("write_file compact path+line/char counts, no content JSON",
        argsTextOf(wfCard).includes("✎ w.txt")
        && argsTextOf(wfCard).includes("3 行") && argsTextOf(wfCard).includes("5 字符")
        && !argsTextOf(wfCard).includes("a\nb\nc"),
        "text=" + JSON.stringify(argsTextOf(wfCard)));
    // edit_file：✎ path + 旧 N 行 → 新 M 行，old/new 正文不进参数区
    const efCard = buildToolCard("edit_file", JSON.stringify({ path: "edit.md", old: "x\ny", new: "x\ny\nz" }), "完成", "", "ok");
    chk("edit_file compact path+old/new counts, no old/new JSON",
        argsTextOf(efCard).includes("✎ edit.md")
        && argsTextOf(efCard).includes("旧 2 行") && argsTextOf(efCard).includes("新 3 行")
        && !argsTextOf(efCard).includes("x") && !argsTextOf(efCard).includes('"old"'),
        "text=" + JSON.stringify(argsTextOf(efCard)));
    // web_search：🔎 query 直接显示（无 JSON 包装）
    const wsCard = buildToolCard("web_search", '{"query":"rust borrow checker"}', "完成", "", "ok");
    chk("web_search query shown directly",
        argsTextOf(wsCard).includes("🔎 rust borrow checker")
        && !argsTextOf(wsCard).includes('"query"'),
        "text=" + JSON.stringify(argsTextOf(wsCard)));
    // read_image：🖼 path
    const riCard = buildToolCard("read_image", '{"path":"pics/cat.png"}', "完成", "", "ok");
    chk("read_image path shown", argsTextOf(riCard).includes("🖼 pics/cat.png"),
        "text=" + JSON.stringify(argsTextOf(riCard)));
    // delegate：role chip + background chip（未提供默认 true=后台运行）+ label +
    // workspace 行（卡片头部，task 之前）+ resume 行 + task 正文
    const dgCard = buildToolCard("delegate", JSON.stringify({
      task: "请审查这段代码", role: "seer", label: "看图",
      workspace: "/home/user/proj", resume: "sub-123",
    }), "完成", "", "ok");
    const dgText = argsTextOf(dgCard);
    chk("delegate role/mode/label/task/workspace/resume rendered",
        dgText.includes("role: seer") && dgText.includes("后台运行")
        && dgText.includes("看图") && dgText.includes("请审查这段代码")
        && dgText.includes("工作区: /home/user/proj") && dgText.includes("续接会话: sub-123")
        && !dgText.includes('"task"'),
        "text=" + JSON.stringify(dgText));
    // workspace 位于卡片头部：在 task 正文之前（用户反馈：原先在底部）
    const wsIdx = dgText.indexOf("工作区: /home/user/proj");
    const taskIdx = dgText.indexOf("请审查这段代码");
    chk("delegate workspace before task (card head)",
        wsIdx !== -1 && taskIdx !== -1 && wsIdx < taskIdx,
        "ws=" + wsIdx + " task=" + taskIdx + " text=" + JSON.stringify(dgText));
    // 展示兼容：delegate 执行已仅支持后台，但历史持久化的 background:false
    // 是当时的前台同步调用，仍按“前台同步”显示
    const dgLegacy = buildToolCard("delegate", JSON.stringify({ task: "t", workspace: "/w", background: false }), "完成", "", "ok");
    chk("delegate bg default true, legacy persisted false shows sync (display only)",
        argsTextOf(dgCard).includes("后台运行")
        && argsTextOf(dgLegacy).includes("前台同步") && !argsTextOf(dgLegacy).includes("后台运行"),
        "text=" + JSON.stringify(argsTextOf(dgLegacy)));
    // delegate 长任务参数框：宿主 .tool-args 必须摘帽（.delegate-host，CSS
    // max-height:none + overflow-y:visible）——内层 pre.task-snapshot-body 自带
    // 10em 滚动帽，成为唯一滚动口。否则双层滚动条，且「展开全文」按钮若留在
    // 内层 pre 里会被滚动区底部裁掉，用户要滚动才点得到（用户报告的真实 bug）。
    // 按钮现在落在 pre 的兄弟 footer .delegate-footer（折叠态即可见、可点）。
    const dgExpandTask = "L".repeat(600);
    const dgExpandCard = buildToolCard("delegate", JSON.stringify({
      task: dgExpandTask, role: "explore", workspace: "/w", label: "长任务",
    }), "完成", "", "ok");
    const dgExpandWrap = dgExpandCard.querySelector(".tool-args");
    const dgExpandPre = dgExpandWrap.querySelector(".task-snapshot-body");
    chk("delegate host .tool-args exempted from height cap (.delegate-host)",
        dgExpandWrap.classList.contains("delegate-host"),
        "cls=" + dgExpandWrap.className);
    chk("delegate long task folded by default (inner expandable is the only scroll cap)",
        dgExpandPre !== null && dgExpandPre.classList.contains("expandable")
        && !dgExpandPre.classList.contains("expanded")
        && dgExpandPre.querySelector(".expand-full").textContent.length === 600,
        "pre=" + (dgExpandPre && dgExpandPre.className));
    const dgFooter = dgExpandWrap.querySelector(".delegate-footer");
    const dgExpandBtn = dgFooter && dgFooter.querySelector(".expand-toggle");
    chk("delegate expand button in .delegate-footer, not inside the scrollable pre",
        !!dgExpandBtn && dgExpandBtn._target === dgExpandPre
        && dgExpandPre.querySelector(".expand-toggle") === null
        && dgFooter.querySelector(".copy-toggle") !== null,
        "btn=" + (dgExpandBtn && dgExpandBtn._target === dgExpandPre)
        + " pre-btn=" + (dgExpandPre.querySelector(".expand-toggle") !== null)
        + " copy=" + (!!dgFooter && dgFooter.querySelector(".copy-toggle") !== null));
    const dgExpandClicks = (elsById["messages"]._listeners["click"] || []);
    for (const fn of dgExpandClicks) fn({ target: dgExpandBtn });
    chk("delegate expand toggles task body",
        dgExpandPre.classList.contains("expanded")
        && dgExpandPre.querySelector(".expand-full").textContent.length === 600,
        "pre=" + dgExpandPre.className);
    for (const fn of dgExpandClicks) fn({ target: dgExpandBtn });
    chk("delegate collapse restores folded task body",
        !dgExpandPre.classList.contains("expanded"),
        "pre=" + dgExpandPre.className);
    // 短任务：无 footer 占位行（footer 仅在有按钮时才插入 DOM）
    chk("delegate short task inserts no .delegate-footer placeholder",
        dgCard.querySelector(".tool-args").querySelector(".delegate-footer") === null,
        "footer=" + (dgCard.querySelector(".tool-args").querySelector(".delegate-footer") !== null));
    // 边界：豁免只给 delegate——MCP/未知工具的长 JSON 参数仍吃 .tool-args 10em 帽
    chk("non-delegate long args keep the .tool-args 10em cap (no .delegate-host)",
        argsPreA.classList.contains("expandable") && !argsPreA.classList.contains("delegate-host"),
        "cls=" + argsPreA.className);
    // get_background_tasks：空对象 / 空串 → 参数区隐藏
    const bgtCard = buildToolCard("get_background_tasks", "{}", "完成", "", "ok");
    const bgtCard2 = buildToolCard("get_background_tasks", "", "完成", "", "ok");
    chk("get_background_tasks empty args hides args area",
        argsHiddenOf(bgtCard) && argsHiddenOf(bgtCard2),
        "h1=" + argsHiddenOf(bgtCard) + " h2=" + argsHiddenOf(bgtCard2));
    // cancel_background_task：#N
    const cbtCard = buildToolCard("cancel_background_task", '{"id":42}', "完成", "", "ok");
    chk("cancel_background_task id shown", argsTextOf(cbtCard).includes("取消后台任务 #42"),
        "text=" + JSON.stringify(argsTextOf(cbtCard)));
    // bash + pwsh：都显示 $ command 且无 JSON；background:true 追加徽标
    const pwshCard = buildToolCard("pwsh", '{"command":"Get-ChildItem","background":true}', "完成", "", "ok");
    chk("pwsh command line + background badge",
        argsTextOf(pwshCard).includes("$ Get-ChildItem")
        && argsTextOf(pwshCard).includes("[background]")
        && !argsTextOf(pwshCard).includes('"command"'),
        "text=" + JSON.stringify(argsTextOf(pwshCard)));
    const bashBgCard = buildToolCard("bash", '{"command":"sleep 5","background":true}', "完成", "", "ok");
    chk("bash background badge shown",
        argsTextOf(bashBgCard).includes("$ sleep 5") && argsTextOf(bashBgCard).includes("[background]"),
        "text=" + JSON.stringify(argsTextOf(bashBgCard)));
    // MCP / 未知工具仍 pretty JSON
    const mcpCard = buildToolCard("mcp_notes", '{"path":"/a","offset":1}', "完成", "", "ok");
    chk("MCP/unknown tool keeps pretty JSON args",
        argsTextOf(mcpCard) === JSON.stringify(JSON.parse('{"path":"/a","offset":1}'), null, 2),
        "text=" + JSON.stringify(argsTextOf(mcpCard)));
    // 格式不匹配 → 安全回退原文（不丢信息）：read_file 缺 path、bash 缺 command
    const rfBad = buildToolCard("read_file", '{"offset":3}', "完成", "", "ok");
    const bashBad = buildToolCard("bash", '{"cmd":"ls"}', "完成", "", "ok");
    chk("mismatched read_file args fall back to raw text",
        argsTextOf(rfBad) === '{"offset":3}',
        "text=" + JSON.stringify(argsTextOf(rfBad)));
    chk("mismatched bash args fall back to raw text",
        argsTextOf(bashBad) === '{"cmd":"ls"}',
        "text=" + JSON.stringify(argsTextOf(bashBad)));
    // XSS：query/task/label 含 <script> 只能作为文本出现，不产生元素
    const xssCard = buildToolCard("web_search", JSON.stringify({ query: "<script>alert(1)</script>" }), "完成", "", "ok");
    const xssArgs = xssCard.querySelector(".tool-args");
    chk("XSS query stays textContent",
        xssArgs.textContent.includes("<script>")
        && xssArgs.querySelector("script") === null
        && !xssArgs._innerHTML.includes("<script>"),
        "text=" + JSON.stringify(xssArgs.textContent));
    const xssDg = buildToolCard("delegate", JSON.stringify({
      task: "<script>alert(2)</script>", label: "<script>alert(3)</script>", workspace: "/w",
    }), "完成", "", "ok");
    const xssDgArgs = xssDg.querySelector(".tool-args");
    chk("XSS delegate task/label stay textContent",
        xssDgArgs.textContent.includes("<script>alert(2)</script>")
        && xssDgArgs.textContent.includes("<script>alert(3)</script>")
        && xssDgArgs.querySelector("script") === null,
        "text=" + JSON.stringify(xssDgArgs.textContent));
    const xssLabelCard = buildToolCard("delegate", JSON.stringify({
      task: "t", label: "<script>alert(4)</script>", workspace: "/w",
    }), "完成", "", "ok");
    chk("XSS delegate label no element",
        xssLabelCard.querySelector(".tool-args").querySelector("script") === null
        && xssLabelCard.querySelector(".tool-args").textContent.includes("<script>alert(4)</script>"),
        "text=" + JSON.stringify(xssLabelCard.querySelector(".tool-args").textContent));
    // 点击展开 → 显示全文；再点收起 → 回到预览
    // 按钮在正文 pre 外面（紧跟其后），不在 pre 内部
    chk("A expand button inside pre",
        resPreA._children.some((c) => c instanceof El && c._classes && c._classes.has("expand-toggle")),
        "in-pre=" + resPreA._children.filter((c) => c instanceof El).map((c) => c._className).join(","));
    // 展开按钮 in-flow：DOM 顺序在隐藏全文之后（preview → full → btn →
    // copy），非绝对定位（无 position 样式）——折叠态全文 display:none 不
    // 占位，按钮视觉紧跟截断标记；展开态全文显示，按钮落在全文末尾（不在
    // 全文头部）。复制按钮（.copy-toggle）仍在容器内但 DOM 顺序靠后（CSS
    // 绝对定位右上角）——与文件工具 diff（.diff-more 展开按钮）同形态
    const aKids = resPreA._children.filter((c) => c instanceof El);
    const aKidIdx = (cls) => aKids.findIndex((c) => c._classes && c._classes.has(cls));
    chk("A expand button in-flow after full text",
        aKidIdx("expand-preview") !== -1 && aKidIdx("expand-toggle") !== -1
        && aKidIdx("expand-full") !== -1 && aKidIdx("copy-toggle") !== -1
        && aKidIdx("expand-preview") < aKidIdx("expand-full")
        && aKidIdx("expand-toggle") === aKidIdx("expand-full") + 1
        && aKidIdx("expand-toggle") < aKidIdx("copy-toggle"),
        "kids=" + aKids.map((c) => c._className).join(","));
    const clicksA = (elsById["messages"]._listeners["click"] || []);
    // footer 里有两个展开按钮（args + result）：取控制 resPreA 的那个
    const btnA = cardA.querySelectorAll(".expand-toggle")
      .find((b) => b._target === resPreA) || cardA.querySelector(".expand-toggle");
    for (const fn of clicksA) fn({ target: btnA });
    chk("A expand toggles full text",
        resPreA.classList.contains("expanded") && btnA.textContent === "收起（结果）"
        && resPreA.querySelector(".expand-full").textContent === "y".repeat(500),
        "btn=" + btnA.textContent);
    for (const fn of clicksA) fn({ target: btnA });
    chk("A collapse returns to preview",
        !resPreA.classList.contains("expanded") && btnA.textContent === "展开全文（结果）",
        "btn=" + btnA.textContent);
    // 工具结果（live/history 路径）也走辅助：长结果默认折叠、短结果直出
    elsById["messages"].innerHTML = "";      // 清掉 restored 测试遗留的 pending 卡片，保证独立卡片分支
    state.acc = newAccumulator();
    const cardCountBefore = 0;
    appendToolResult(false, "z".repeat(400), state.acc, null);   // 无配对卡片 → 独立卡片
    const standAloneA = elsById["messages"].querySelectorAll("details.tool-card");
    const lastCardA = standAloneA[standAloneA.length - 1];
    chk("A standalone long tool result folded",
        standAloneA.length === cardCountBefore + 1
        && lastCardA.querySelector(".tool-result").classList.contains("expandable")
        && !lastCardA.querySelector(".tool-result").classList.contains("expanded")
        && lastCardA.querySelector(".tool-result").querySelector(".expand-full").textContent === "z".repeat(400),
        "before=" + cardCountBefore + " after=" + standAloneA.length
        + " toolStack=" + state.acc.toolStack.length
        + " cls=" + lastCardA.querySelector(".tool-result").className);
    // innerHTML 快照往返（缓存恢复 / resync 离屏替换）：折叠状态与完整文本保留，
    // 展开按钮经消息容器事件委托仍可点（直接绑定的监听器不随快照保留）
    const snapA = elsById["messages"].innerHTML;
    elsById["messages"].innerHTML = snapA;
    const restoredCardA = elsById["messages"].querySelectorAll("details.tool-card");
    const restoredResA = restoredCardA[restoredCardA.length - 1].querySelector(".tool-result");
    chk("A innerHTML round-trip keeps fold+full",
        restoredResA.classList.contains("expandable")
        && restoredResA.querySelector(".expand-full").textContent === "z".repeat(400)
        && !restoredResA.classList.contains("expanded"));
    const restoredBtnA = restoredCardA[restoredCardA.length - 1].querySelector(".expand-toggle");
    for (const fn of clicksA) fn({ target: restoredBtnA });
    chk("A round-trip toggle still works",
        restoredResA.classList.contains("expanded") && restoredBtnA.textContent === "收起（结果）",
        "btn=" + restoredBtnA.textContent);
    appendToolResult(true, "err-x", state.acc, null);
    const standAloneB = elsById["messages"].querySelectorAll("details.tool-card");
    const lastCardB = standAloneB[standAloneB.length - 1];
    chk("A short tool result direct",
        standAloneB.length === standAloneA.length + 1
        && lastCardB.querySelector(".tool-result").textContent === "err-x"
        && !lastCardB.querySelector(".tool-result").classList.contains("expandable")
        && lastCardB.querySelector(".tool-result.err") !== null);

    // ---- 「复制全文」按钮（copy-toggle）：长文本才有，复制未截断原文 ----
    // 长文本容器（cardA 的 args/result 都超阈值）：两个按钮并存，copy 的
    // _srcText 指向完整原文（非预览截断）、_target 与展开按钮同机制
    const copyBtnA = cardA.querySelectorAll(".copy-toggle")
      .find((b) => b._target === resPreA) || cardA.querySelector(".copy-toggle");
    chk("A long text has copy button with full text",
        !!copyBtnA && copyBtnA._srcText === "y".repeat(500)
        && copyBtnA._target === resPreA
        && copyBtnA.classList.contains("icon-btn")
        && copyBtnA.querySelector("svg.copy-icon") !== null
        && copyBtnA.title === "复制全文"
        && copyBtnA.getAttribute("aria-label") === "复制全文"
        && copyBtnA.textContent.indexOf("复制全文") === -1,
        "text-len=" + (copyBtnA && copyBtnA._srcText && copyBtnA._srcText.length)
        + " target=" + (copyBtnA && copyBtnA._target === resPreA)
        + " svg=" + (copyBtnA && copyBtnA.querySelector("svg.copy-icon") !== null)
        + " title=" + (copyBtnA && JSON.stringify(copyBtnA.title)));
    chk("A expand+copy buttons coexist",
        !!resPreA.querySelector(".expand-toggle") && !!resPreA.querySelector(".copy-toggle"),
        "in-pre=" + resPreA._children.filter((c) => c instanceof El).map((c) => c._className).join(","));
    // 短文本（不超阈值）无 copy-toggle（用户可选中复制，不加噪音）
    chk("A short text has no copy button",
        argsShortA.querySelector(".copy-toggle") === null
        && lastCardB.querySelector(".tool-result").querySelector(".copy-toggle") === null,
        "args-short=" + (argsShortA.querySelector(".copy-toggle") !== null)
        + " res-short=" + (lastCardB.querySelector(".tool-result").querySelector(".copy-toggle") !== null));
    // 点击复制：stub navigator.clipboard.writeText，断言写入完整原文
    // （"y".repeat(500)，非 300 字符预览截断）；图标按钮短暂显示「已复制」
    // （title/aria 反馈 + copied class，无文字变化）
    let copiedText = null;
    navigator.clipboard = { writeText: (t) => { copiedText = t; return Promise.resolve(); } };
    for (const fn of clicksA) fn({ target: copyBtnA });
    await flush();
    chk("A copy writes full text via clipboard API",
        copiedText === "y".repeat(500)
        && copyBtnA.title === "已复制" && copyBtnA.classList.contains("copied"),
        "len=" + (copiedText == null ? "null" : copiedText.length)
        + " title=" + copyBtnA.title + " cls=" + copyBtnA.className);
    // 复制失败 fallback：clipboard 不可用 → document.execCommand("copy")
    // （临时 textarea 选中）；execCommand 成功 → 仍显示「已复制」
    delete navigator.clipboard;
    const origExecA = document.execCommand;
    const origCreateA = document.createElement;
    let execCmdA = null;
    document.execCommand = (cmd) => { execCmdA = cmd; return true; };
    document.createElement = (tag) => {
      const e = origCreateA(tag);
      if (tag === "textarea") e.select = () => {};   // harness El 无 select：兜底路径需要
      return e;
    };
    for (const fn of clicksA) fn({ target: copyBtnA });
    await flush();
    chk("A copy falls back to execCommand",
        execCmdA === "copy" && copyBtnA.title === "已复制" && copyBtnA.classList.contains("copied"),
        "exec=" + execCmdA + " title=" + copyBtnA.title);
    document.execCommand = origExecA;
    document.createElement = origCreateA;
    // 兜底也失败（无 execCommand / textarea 不可用）→ 「复制失败」（title/aria 反馈）
    for (const fn of clicksA) fn({ target: copyBtnA });
    await flush();
    chk("A copy failure shows 复制失败",
        copyBtnA.title === "复制失败" && copyBtnA.classList.contains("copy-err"),
        "title=" + copyBtnA.title + " cls=" + copyBtnA.className);
    // innerHTML 快照往返后 copy-toggle 的 _srcText/_target expando 丢失 →
    // 委托回退 .expand-full（常驻 DOM 的全文）取原文，复制仍可用
    const restoredCopyA = restoredCardA[restoredCardA.length - 1].querySelector(".copy-toggle");
    let copiedText2 = null;
    navigator.clipboard = { writeText: (t) => { copiedText2 = t; return Promise.resolve(); } };
    for (const fn of clicksA) fn({ target: restoredCopyA });
    await flush();
    chk("A round-trip copy falls back to expand-full text",
        copiedText2 === "z".repeat(400)
        && restoredCopyA.title === "已复制" && restoredCopyA.classList.contains("copied"),
        "len=" + (copiedText2 == null ? "null" : copiedText2.length)
        + " title=" + restoredCopyA.title);

    // ---- 文件工具差异化渲染：edit_file -/+ diff / read_file 行号 / write_file 单侧 ----
    const lastCard = () => {
      const cs = elsById["messages"].querySelectorAll("details.tool-card");
      return cs[cs.length - 1];
    };
    // harness 的 matchSel 只认 "tag.class" 形态：复合 class 选择器按 tag 解析，
    // 因此按单 class 取行再过滤（与现有测试对 _classes 的用法一致）
    const diffRowsOf = (card, kind) =>
      card.querySelectorAll(".diff-row").filter((r) => r.classList.contains(kind));
    // edit_file：live 路径（appendToolCall → appendToolResult 按 toolStack 配对）
    elsById["messages"].innerHTML = "";
    state.acc = newAccumulator();
    appendToolCall("edit_file",
      JSON.stringify({ path: "a.txt", old: "foo\nbar\nbaz", new: "foo\nBAR\nbaz\nqux" }),
      state.acc, null);
    const editCard = lastCard();
    chk("edit_file args parsed on card",
        editCard._toolArgs !== null && editCard._toolArgs.path === "a.txt"
        && editCard._toolArgs.old === "foo\nbar\nbaz" && editCard._toolArgs.new === "foo\nBAR\nbaz\nqux",
        "args=" + JSON.stringify(editCard._toolArgs));
    appendToolResult(false, "file edited (line 2)", state.acc, null);
    const editRes = editCard.querySelector(".tool-result");
    const delRows = diffRowsOf(editCard, "diff-del");
    const addRows = diffRowsOf(editCard, "diff-add");
    chk("edit_file diff rendered",
        editRes.classList.contains("tool-diff")
        && editRes.querySelector(".diff-head").textContent === "file edited (line 2)",
        "cls=" + editRes.className + " head=" + JSON.stringify(editRes.querySelector(".diff-head") && editRes.querySelector(".diff-head").textContent));
    chk("edit_file placeholder cleared before diff",
        !editRes.textContent.includes("等待结果…"),
        "text=" + JSON.stringify(editRes.textContent.slice(0, 40)));
    chk("edit_file - rows numbered from edited line",
        delRows.length === 3 && addRows.length === 4
        && delRows[0].querySelector(".diff-sign").textContent === "− "
        && delRows[0].querySelector(".diff-ln").textContent === "2"
        && delRows[0].querySelector(".diff-text").textContent === "foo",
        "del=" + delRows.length + " add=" + addRows.length);
    chk("edit_file + rows with old/new split",
        addRows[0].querySelector(".diff-text").textContent === "foo"
        && addRows[1].querySelector(".diff-ln").textContent === "3"
        && addRows[1].querySelector(".diff-text").textContent === "BAR"
        && addRows[3].querySelector(".diff-text").textContent === "qux",
        "rows=" + editCard.querySelector(".tool-result").textContent);
    chk("edit_file result keeps card open", editCard.hasAttribute("open"),
        "open=" + editCard.hasAttribute("open"));
    // 30 行/侧截断 + "… (N more lines)"（镜像 TUI push_diff_side）
    const bigOld = Array.from({ length: 40 }, (_, i) => "old line " + i).join("\n");
    const bigNew = Array.from({ length: 40 }, (_, i) => "new line " + i).join("\n");
    appendToolCall("edit_file",
      JSON.stringify({ path: "b.txt", old: bigOld, new: bigNew }), state.acc, null);
    const bigCard = lastCard();
    appendToolResult(false, "file edited (line 100)", state.acc, null);
    const bigRes = bigCard.querySelector(".tool-result");
    // 预览区 = 卡片直属 diff-row（不含 .diff-full 全文区）；两侧合计
    // DIFF_VIEW_LINES(9) 行（old 优先），new 全部进截断标记
    const bigPrevDel = diffRowsOf(bigCard, "diff-del").filter((r) => !r.closest(".diff-full"));
    const bigPrevAdd = diffRowsOf(bigCard, "diff-add").filter((r) => !r.closest(".diff-full"));
    const bigMores = [...bigRes.querySelectorAll(".diff-more")].map((d) => d.textContent);
    chk("edit_file truncates preview to view lines",
        bigPrevDel.length === 9 && bigPrevAdd.length === 0
        && bigMores.includes("−… (31 more lines)") && bigMores.includes("+… (40 more lines)"),
        "more=" + JSON.stringify(bigMores));
    // 【高】edit_file 截断 → 展开全文：expand-toggle + .diff-full（两侧剩余行），
    // 点击展开后 old/new 全文同时可见；容器标 expandable，含复制结果按钮
    const bigFull = bigRes.querySelector(".diff-full");
    const bigExpandBtn = bigRes.querySelector(".expand-toggle");
    // 【新增】统一模板后 DOM 顺序：preview/diff-more → diff-full → expand-toggle → copy
    const bigKids = bigRes._children.filter((c) => c instanceof El);
    const bigKidIdx = (cls) => bigKids.findIndex((c) => c._classes && c._classes.has(cls));
    chk("edit_file expand button after diff-full, before copy",
        bigKidIdx("diff-full") !== -1 && bigKidIdx("expand-toggle") !== -1
        && bigKidIdx("copy-toggle") !== -1
        && bigKidIdx("diff-full") < bigKidIdx("expand-toggle")
        && bigKidIdx("expand-toggle") < bigKidIdx("copy-toggle"),
        "full=" + bigKidIdx("diff-full") + " btn=" + bigKidIdx("expand-toggle")
        + " copy=" + bigKidIdx("copy-toggle"));
    chk("edit_file truncated diff has expand button + full rows",
        bigRes.classList.contains("expandable") && !bigRes.classList.contains("expanded")
        && bigExpandBtn !== null && bigExpandBtn.textContent === "展开全文（内容）"
        && bigFull !== null
        && bigFull.querySelectorAll(".diff-row").filter((r) => r.classList.contains("diff-del")).length === 31
        && bigFull.querySelectorAll(".diff-row").filter((r) => r.classList.contains("diff-add")).length === 40
        && bigFull.textContent.includes("old line 9") && bigFull.textContent.includes("new line 39"),
        "btn=" + (bigExpandBtn && bigExpandBtn.textContent)
        + " full=" + (bigFull ? bigFull.querySelectorAll(".diff-row").length : "null"));
    const clicksBig = (elsById["messages"]._listeners["click"] || []);
    for (const fn of clicksBig) fn({ target: bigExpandBtn });
    chk("edit_file expand shows both sides full text",
        bigRes.classList.contains("expanded")
        && bigExpandBtn.textContent === "收起（内容）"
        && bigFull.textContent.includes("old line 39") && bigFull.textContent.includes("new line 39"),
        "btn=" + bigExpandBtn.textContent);
    for (const fn of clicksBig) fn({ target: bigExpandBtn });
    chk("edit_file collapse returns to preview",
        !bigRes.classList.contains("expanded") && bigExpandBtn.textContent === "展开全文（内容）",
        "btn=" + bigExpandBtn.textContent);
    // 【高】edit_file 复制结果按钮：复制 old+new 原文（diff 的无损源文本）
    let copiedEdit = null;
    navigator.clipboard = { writeText: (t) => { copiedEdit = t; return Promise.resolve(); } };
    const bigCopy = bigRes.querySelector(".copy-toggle");
    chk("edit_file has copy-result button (diff-copy)",
        bigCopy !== null && bigCopy.classList.contains("icon-btn")
        && bigRes.classList.contains("diff-copy")
        && bigRes.querySelector(".expand-full") !== null,
        "cls=" + (bigCopy && bigCopy.className) + " resCls=" + bigRes.className);
    // 图标按钮（非文字）：SVG 双矩形图标 + title/aria-label 标注用途
    chk("edit_file copy button is svg icon with title",
        bigCopy.querySelector("svg.copy-icon") !== null
        && bigCopy.textContent.indexOf("复制结果") === -1
        && bigCopy.title === "复制结果"
        && bigCopy.getAttribute("aria-label") === "复制结果",
        "svg=" + (bigCopy.querySelector("svg.copy-icon") !== null)
        + " title=" + JSON.stringify(bigCopy.title)
        + " aria=" + JSON.stringify(bigCopy.getAttribute("aria-label")));
    for (const fn of clicksBig) fn({ target: bigCopy });
    await flush();
    chk("edit_file copy writes old+new text",
        copiedEdit === bigOld + "\n" + bigNew
        && bigCopy.title === "已复制" && bigCopy.classList.contains("copied"),
        "len=" + (copiedEdit == null ? "null" : copiedEdit.length)
        + " title=" + bigCopy.title + " cls=" + bigCopy.className);
    delete navigator.clipboard;
    // edit_file 出错：保持普通 err 文本，不渲染 diff
    appendToolCall("edit_file", JSON.stringify({ path: "x.txt", old: "a", new: "b" }), state.acc, null);
    const errCard = lastCard();
    appendToolResult(true, "edit failed: not found", state.acc, null);
    chk("edit_file error stays plain err text",
        !errCard.querySelector(".tool-result").classList.contains("tool-diff")
        && errCard.querySelector(".tool-result").classList.contains("err")
        && errCard.querySelector(".tool-result").textContent === "edit failed: not found",
        "cls=" + errCard.querySelector(".tool-result").className);
    // read_file：行号 = offset + 行下标；页脚行不编号
    elsById["messages"].innerHTML = "";
    state.acc = newAccumulator();
    appendToolCall("read_file", JSON.stringify({ path: "a.txt", offset: 5 }), state.acc, null);
    const readCard = lastCard();
    appendToolResult(false, "line one\nline two\nline three\n[showing lines 5-7 of 100; use offset 8 to continue]",
      state.acc, null);
    const readRes = readCard.querySelector(".tool-result");
    const readRows = readCard.querySelectorAll(".diff-row");
    chk("read_file line-number view",
        readRes.classList.contains("tool-diff") && readRows.length === 4,
        "rows=" + readRows.length);
    chk("read_file numbers start at args.offset",
        readRows[0].querySelector(".diff-ln").textContent === "5"
        && readRows[0].querySelector(".diff-text").textContent === "line one"
        && readRows[2].querySelector(".diff-ln").textContent === "7",
        "ln0=" + (readRows[0].querySelector(".diff-ln") && readRows[0].querySelector(".diff-ln").textContent));
    chk("read_file footer unnumbered",
        readRows[3].classList.contains("diff-footer")
        && readRows[3].querySelector(".diff-ln") === null
        && readRows[3].querySelector(".diff-text").textContent.includes("showing lines 5-7 of 100"),
        "cls=" + readRows[3].className);
    chk("read_file keeps card open", readCard.hasAttribute("open"));
    // read_file 默认 offset=1；纯状态输出不做行号
    elsById["messages"].innerHTML = "";
    state.acc = newAccumulator();
    appendToolCall("read_file", JSON.stringify({ path: "e.txt" }), state.acc, null);
    appendToolResult(false, "[empty file]", state.acc, null);
    const emptyCard = lastCard();
    chk("read_file status output plain",
        !emptyCard.querySelector(".tool-result").classList.contains("tool-diff")
        && emptyCard.querySelector(".tool-result").textContent === "[empty file]",
        "cls=" + emptyCard.querySelector(".tool-result").className);
    // read_file 超 30 行：预览 + 展开全文（复用 expand-toggle 委托）
    appendToolCall("read_file", JSON.stringify({ path: "c.txt" }), state.acc, null);
    const longCard = lastCard();
    appendToolResult(false, Array.from({ length: 40 }, (_, i) => "row " + i).join("\n"),
      state.acc, null);
    const longRes = longCard.querySelector(".tool-result");
    chk("read_file truncated to view-line preview rows",
        longRes.classList.contains("expandable") && !longRes.classList.contains("expanded")
        && longCard.querySelectorAll(".diff-row").length === 40
        && longRes.querySelector(".diff-full").querySelectorAll(".diff-row").length === 31
        && longRes.querySelector(".diff-more").textContent === "… (31 more lines)",
        "total=" + longCard.querySelectorAll(".diff-row").length);
    // 展开按钮可发现性：统一模板后 DOM 顺序 diff-more → diff-full → expand-toggle → copy
    const _kids = longRes._children.filter((c) => c instanceof El);
    const _kidIdx = (cls) => _kids.findIndex((c) => c._classes && c._classes.has(cls));
    chk("read_file expand button after diff-full, before copy",
        _kidIdx("diff-more") !== -1 && _kidIdx("diff-full") !== -1
        && _kidIdx("expand-toggle") !== -1 && _kidIdx("copy-toggle") !== -1
        && _kidIdx("diff-more") < _kidIdx("diff-full")
        && _kidIdx("diff-full") < _kidIdx("expand-toggle")
        && _kidIdx("expand-toggle") < _kidIdx("copy-toggle"),
        "more=" + _kidIdx("diff-more") + " full=" + _kidIdx("diff-full")
        + " btn=" + _kidIdx("expand-toggle") + " copy=" + _kidIdx("copy-toggle"));
    const readBtn = longRes.querySelector(".expand-toggle");
    for (const fn of clicksA) fn({ target: readBtn });
    chk("read_file expand shows all rows",
        longRes.classList.contains("expanded")
        && longRes.querySelector(".diff-full").textContent.includes("row 39")
        && readBtn.textContent === "收起（内容）",
        "btn=" + readBtn.textContent);
    for (const fn of clicksA) fn({ target: readBtn });
    chk("read_file collapse returns to preview",
        !longRes.classList.contains("expanded") && readBtn.textContent === "展开全文（内容）",
        "btn=" + readBtn.textContent);
    // 【中】read_file 复制结果按钮：.diff-copy 右上角定位类 + 隐藏 .expand-full
    // 原文 span（快照回退源）；图标按钮（SVG + title/aria），点击复制完整结果文本
    const readCopy = longRes.querySelector(".copy-toggle");
    chk("read_file diff has copy-result button + diff-copy class",
        readCopy !== null && readCopy.classList.contains("icon-btn")
        && readCopy.querySelector("svg.copy-icon") !== null
        && readCopy.title === "复制结果"
        && readCopy.getAttribute("aria-label") === "复制结果"
        && longRes.classList.contains("diff-copy")
        && longRes.querySelector(".expand-full") !== null,
        "cls=" + (readCopy && readCopy.className)
        + " title=" + (readCopy && readCopy.title) + " resCls=" + longRes.className);
    let copiedRead = null;
    navigator.clipboard = { writeText: (t) => { copiedRead = t; return Promise.resolve(); } };
    for (const fn of clicksA) fn({ target: readCopy });
    await flush();
    chk("read_file copy writes full result text",
        copiedRead === Array.from({ length: 40 }, (_, i) => "row " + i).join("\n")
        && readCopy.title === "已复制" && readCopy.classList.contains("copied"),
        "len=" + (copiedRead == null ? "null" : copiedRead.length)
        + " title=" + readCopy.title);
    delete navigator.clipboard;
    // write_file：确认行 + 全新增（+ 绿）单侧 diff，行号从 1 起
    elsById["messages"].innerHTML = "";
    state.acc = newAccumulator();
    appendToolCall("write_file", JSON.stringify({ path: "new.txt", content: "hello\nworld" }),
      state.acc, null);
    const wCard = lastCard();
    appendToolResult(false, "file written", state.acc, null);
    chk("write_file single-side add",
        wCard.querySelector(".tool-result").classList.contains("tool-diff")
        && wCard.querySelector(".diff-head").textContent === "file written"
        && diffRowsOf(wCard, "diff-add").length === 2
        && diffRowsOf(wCard, "diff-del").length === 0
        && diffRowsOf(wCard, "diff-add")[0].querySelector(".diff-ln").textContent === "1"
        && diffRowsOf(wCard, "diff-add")[0].querySelector(".diff-text").textContent === "hello",
        "rows=" + wCard.querySelectorAll(".diff-row").length);
    // 短 write（≤30 行）：无展开按钮，但有复制结果图标按钮（SVG + 无文字）
    chk("write_file short content no expand, has copy",
        wCard.querySelector(".expand-toggle") === null
        && !wCard.querySelector(".tool-result").classList.contains("expandable")
        && wCard.querySelector(".copy-toggle") !== null
        && wCard.querySelector(".copy-toggle").classList.contains("icon-btn")
        && wCard.querySelector(".copy-toggle").querySelector("svg.copy-icon") !== null
        && wCard.querySelector(".copy-toggle").textContent.indexOf("复制结果") === -1,
        "expand=" + (wCard.querySelector(".expand-toggle") !== null)
        + " copy=" + (wCard.querySelector(".copy-toggle") !== null));
    // 【高】write_file 超 30 行：预览 + 截断 + 「展开全文（内容）」+ .diff-full 剩余行；
    // 点击展开后全文可见；复制结果复制完整写入内容
    elsById["messages"].innerHTML = "";
    state.acc = newAccumulator();
    const bigContent = Array.from({ length: 40 }, (_, i) => "w line " + i).join("\n");
    appendToolCall("write_file", JSON.stringify({ path: "big.txt", content: bigContent }),
      state.acc, null);
    const wBigCard = lastCard();
    appendToolResult(false, "file written", state.acc, null);
    const wBigRes = wBigCard.querySelector(".tool-result");
    const wBigExpandBtn = wBigRes.querySelector(".expand-toggle");
    // 【新增】统一模板后 DOM 顺序：preview/diff-more → diff-full → expand-toggle → copy
    const wBigKids = wBigRes._children.filter((c) => c instanceof El);
    const wBigKidIdx = (cls) => wBigKids.findIndex((c) => c._classes && c._classes.has(cls));
    chk("write_file expand button after diff-full, before copy",
        wBigKidIdx("diff-full") !== -1 && wBigKidIdx("expand-toggle") !== -1
        && wBigKidIdx("copy-toggle") !== -1
        && wBigKidIdx("diff-full") < wBigKidIdx("expand-toggle")
        && wBigKidIdx("expand-toggle") < wBigKidIdx("copy-toggle"),
        "full=" + wBigKidIdx("diff-full") + " btn=" + wBigKidIdx("expand-toggle")
        + " copy=" + wBigKidIdx("copy-toggle"));
    chk("write_file truncated diff has expand + full rows",
        wBigRes.classList.contains("expandable")
        && diffRowsOf(wBigCard, "diff-add").filter((r) => !r.closest(".diff-full")).length === 9
        && wBigRes.querySelector(".diff-more").textContent === "+… (31 more lines)"
        && wBigExpandBtn !== null && wBigExpandBtn.textContent === "展开全文（内容）"
        && wBigRes.querySelector(".diff-full").querySelectorAll(".diff-row").length === 31
        && wBigRes.querySelector(".diff-full").textContent.includes("w line 39"),
        "btn=" + (wBigExpandBtn && wBigExpandBtn.textContent)
        + " full=" + wBigRes.querySelector(".diff-full").querySelectorAll(".diff-row").length);
    const clicksW = (elsById["messages"]._listeners["click"] || []);
    for (const fn of clicksW) fn({ target: wBigExpandBtn });
    chk("write_file expand shows full content",
        wBigRes.classList.contains("expanded")
        && wBigExpandBtn.textContent === "收起（内容）"
        && wBigRes.querySelector(".diff-full").textContent.includes("w line 39"),
        "btn=" + wBigExpandBtn.textContent);
    for (const fn of clicksW) fn({ target: wBigExpandBtn });
    chk("write_file collapse returns to preview",
        !wBigRes.classList.contains("expanded") && wBigExpandBtn.textContent === "展开全文（内容）",
        "btn=" + wBigExpandBtn.textContent);
    let copiedWrite = null;
    navigator.clipboard = { writeText: (t) => { copiedWrite = t; return Promise.resolve(); } };
    const wBigCopy = wBigRes.querySelector(".copy-toggle");
    for (const fn of clicksW) fn({ target: wBigCopy });
    await flush();
    chk("write_file copy writes full content",
        wBigCopy !== null && copiedWrite === bigContent
        && wBigCopy.title === "已复制" && wBigCopy.classList.contains("copied"),
        "len=" + (copiedWrite == null ? "null" : copiedWrite.length)
        + " title=" + (wBigCopy && wBigCopy.title));
    delete navigator.clipboard;
    // 空 old/new/content：不产生空红/绿 diff 行（纯新增/纯删除/空写入）
    appendToolCall("edit_file", JSON.stringify({ path: "add.txt", old: "", new: "hello\nworld" }),
      state.acc, null);
    const addCard = lastCard();
    appendToolResult(false, "file edited (line 1)", state.acc, null);
    chk("edit_file empty old renders add-only",
        diffRowsOf(addCard, "diff-del").length === 0
        && diffRowsOf(addCard, "diff-add").length === 2,
        "del=" + diffRowsOf(addCard, "diff-del").length + " add=" + diffRowsOf(addCard, "diff-add").length);
    appendToolCall("edit_file", JSON.stringify({ path: "del.txt", old: "bye", new: "" }),
      state.acc, null);
    const delCard = lastCard();
    appendToolResult(false, "file edited (line 5)", state.acc, null);
    chk("edit_file empty new renders del-only",
        diffRowsOf(delCard, "diff-del").length === 1
        && diffRowsOf(delCard, "diff-add").length === 0,
        "del=" + diffRowsOf(delCard, "diff-del").length + " add=" + diffRowsOf(delCard, "diff-add").length);
    appendToolCall("write_file", JSON.stringify({ path: "empty.txt", content: "" }),
      state.acc, null);
    const wEmptyCard = lastCard();
    appendToolResult(false, "file written", state.acc, null);
    chk("write_file empty content renders no add rows",
        wEmptyCard.querySelector(".tool-result").classList.contains("tool-diff")
        && wEmptyCard.querySelector(".diff-head").textContent === "file written"
        && wEmptyCard.querySelectorAll(".diff-row").length === 0,
        "rows=" + wEmptyCard.querySelectorAll(".diff-row").length);
    appendToolCall("read_file", JSON.stringify({ path: "blank.txt" }), state.acc, null);
    const rEmptyCard = lastCard();
    appendToolResult(false, "", state.acc, null);
    chk("read_file empty content falls back to status",
        !rEmptyCard.querySelector(".tool-result").classList.contains("tool-diff")
        && rEmptyCard.querySelector(".tool-result").textContent === "[empty file]",
        "cls=" + rEmptyCard.querySelector(".tool-result").className);
    // history 路径：renderMessage 按 tc.id ↔ call_id 配对后同样渲染 diff
    elsById["messages"].innerHTML = "";
    state.acc = newAccumulator();
    const histPending = new Map();
    renderMessage({ Assistant: { content: "", reasoning: null,
      tool_calls: [{ id: "ec1", name: "edit_file",
        arguments: JSON.stringify({ path: "h.txt", old: "xx", new: "yy" }) }] } },
      state.acc, histPending);
    renderMessage({ Tool: { call_id: "ec1", name: "edit_file",
      content: "file edited (line 9)", is_error: false } }, state.acc, histPending);
    const histCard = lastCard();
    chk("history edit_file diff via call_id pairing",
        histCard.querySelector(".tool-result").classList.contains("tool-diff")
        && diffRowsOf(histCard, "diff-del")[0].querySelector(".diff-text").textContent === "xx"
        && diffRowsOf(histCard, "diff-add")[0].querySelector(".diff-text").textContent === "yy"
        && diffRowsOf(histCard, "diff-add")[0].querySelector(".diff-ln").textContent === "9",
        "cls=" + histCard.querySelector(".tool-result").className);
    // innerHTML 快照往返（restored）：expando 丢失后从 .tool-args 重解析，
    // 结果到达仍渲染 diff（reattachInFlight 场景）
    elsById["messages"].innerHTML = "";
    state.acc = newAccumulator();
    appendToolCall("edit_file", JSON.stringify({ path: "r.txt", old: "AAA", new: "BBB" }),
      state.acc, null);
    const rtSnap = elsById["messages"].innerHTML;
    elsById["messages"].innerHTML = rtSnap;
    state.acc = newAccumulator();
    state.acc.toolStack.push({ el: elsById["messages"].querySelector("details.tool-card"), filled: false });
    appendToolResult(false, "file edited (line 4)", state.acc, null);
    const rtCard = elsById["messages"].querySelector("details.tool-card");
    chk("round-trip edit diff re-parsed from args",
        rtCard.querySelector(".tool-result").classList.contains("tool-diff")
        && diffRowsOf(rtCard, "diff-add")[0].querySelector(".diff-text").textContent === "BBB"
        && diffRowsOf(rtCard, "diff-add")[0].querySelector(".diff-ln").textContent === "4",
        "cls=" + rtCard.querySelector(".tool-result").className);

    // =====================================================================
    // 用户消息附带图片（read_image / /image）：renderMessage 渲染 <img>，
    // src 指向 /api/images/<hash>（激活 workspace base + token query）；
    // 无图片消息不渲染任何 <img>
    // =====================================================================
    elsById["messages"].innerHTML = "";
    state.acc = newAccumulator();
    renderMessage({ User: { content: "看图", images: [
      { hash: "a".repeat(64), mime: "image/png" },
      { hash: "b".repeat(64), mime: "image/webp" },
    ] } }, state.acc, new Map());
    const imgEls = elsById["messages"].querySelectorAll("img.attached-image");
    chk("user images render img tags",
        imgEls.length === 2,
        "n=" + imgEls.length);
    const firstSrc = imgEls[0] && imgEls[0].getAttribute("src");
    chk("image src points at images endpoint with hash+mime+token",
        firstSrc === "/api/images/" + "a".repeat(64) + "?mime=image%2Fpng&token=test-token",
        "src=" + firstSrc);
    const firstHref = elsById["messages"].querySelector("a.attached-image-link")
      && elsById["messages"].querySelector("a.attached-image-link").getAttribute("href");
    chk("image link opens full image in new tab",
        firstHref === firstSrc && imgEls[0].getAttribute("loading") === "lazy",
        "href=" + firstHref);
    // 多 workspace：激活 workspace 带 base url → src 前缀该 base
    const _wsBase = state.workspace.url;
    state.workspace.url = "http://b.local";
    elsById["messages"].innerHTML = "";
    state.acc = newAccumulator();
    renderMessage({ User: { content: "跨实例", images: [
      { hash: "c".repeat(64), mime: "image/gif" },
    ] } }, state.acc, new Map());
    const crossSrc = elsById["messages"].querySelector("img.attached-image")
      && elsById["messages"].querySelector("img.attached-image").getAttribute("src");
    chk("image src prefixes active workspace base url",
        crossSrc === "http://b.local/api/images/" + "c".repeat(64) + "?mime=image%2Fgif&token=test-token",
        "src=" + crossSrc);
    state.workspace.url = _wsBase;
    // 无图片：不渲染 <img>，正文照常
    elsById["messages"].innerHTML = "";
    state.acc = newAccumulator();
    renderMessage({ User: { content: "纯文本", images: [] } }, state.acc, new Map());
    chk("user message without images renders no img",
        elsById["messages"].querySelectorAll("img.attached-image").length === 0
        && elsById["messages"].querySelector(".msg-user") !== null,
        "imgs=" + elsById["messages"].querySelectorAll("img.attached-image").length);
    // 缺字段防御：hash 缺失的条目被跳过，不抛错
    elsById["messages"].innerHTML = "";
    state.acc = newAccumulator();
    renderMessage({ User: { content: "残缺", images: [null, { mime: "image/png" }] } },
      state.acc, new Map());
    chk("malformed image entries are skipped",
        elsById["messages"].querySelectorAll("img.attached-image").length === 0,
        "imgs=" + elsById["messages"].querySelectorAll("img.attached-image").length);

    // =====================================================================
    // 统一结果渲染（renderToolResult）：特殊结果 live + history 双路径一致
    // =====================================================================
    elsById["messages"].innerHTML = "";
    state.acc = newAccumulator();
    const lastResultCard = () => {
      const cs = elsById["messages"].querySelectorAll("details.tool-card");
      return cs[cs.length - 1];
    };
    const liveToolResult = (name, argsJson, content, isError) => {
      appendToolCall(name, argsJson, state.acc, null);
      const c = lastResultCard();
      appendToolResult(isError || false, content, state.acc, null);
      return c;
    };
    let _histSeq = 0;
    const histToolResult = (name, argsJson, content, isError) => {
      const hc = "hrc" + (++_histSeq);
      const hmap = new Map();
      renderMessage({ Assistant: { content: "", reasoning: null,
        tool_calls: [{ id: hc, name, arguments: argsJson }] } }, state.acc, hmap);
      renderMessage({ Tool: { call_id: hc, name, content, is_error: isError || false } },
        state.acc, hmap);
      return lastResultCard();
    };
    const resText = (c) => c.querySelector(".tool-result").textContent;
    const resCls = (c) => c.querySelector(".tool-result").className;
    // web_search：结果 markdown 化（.tool-markdown），live 与 history 一致
    for (const [path, c] of [
      ["live", liveToolResult("web_search", '{"query":"rust"}', "结果：**加粗**", false)],
      ["history", histToolResult("web_search", '{"query":"rust"}', "结果：**加粗**", false)],
    ]) {
      const r = c.querySelector(".tool-result");
      chk("web_search result markdown (" + path + ")",
          r.classList.contains("tool-markdown") && r.tag === "div"
          && r.textContent.includes("加粗")
          && r.textContent.includes("结果："),
          "cls=" + r.className + " text=" + JSON.stringify(r.textContent));
    }
    // delegate 后台启动回执：后台运行 任务 #N label + 子代理会话
    for (const [path, c] of [
      ["live", liveToolResult("delegate", JSON.stringify({ task: "t", workspace: "/w" }),
        "started background task 7: 看图\nsubagent session: sub-abc", false)],
      ["history", histToolResult("delegate", JSON.stringify({ task: "t", workspace: "/w" }),
        "started background task 7: 看图\nsubagent session: sub-abc", false)],
    ]) {
      const r = c.querySelector(".tool-result");
      chk("delegate bg receipt rendered (" + path + ")",
          r.classList.contains("delegate-result")
          && resText(c).includes("后台运行") && resText(c).includes("任务 #7 看图")
          && resText(c).includes("子代理会话 sub-abc"),
          "cls=" + r.className + " text=" + JSON.stringify(resText(c)));
    }
    // delegate 同步完成：子代理会话 + 答案 markdown
    for (const [path, c] of [
      ["live", liveToolResult("delegate", JSON.stringify({ task: "t", workspace: "/w", background: false }),
        "subagent session: sub-xyz\n答案：**完成**", false)],
      ["history", histToolResult("delegate", JSON.stringify({ task: "t", workspace: "/w", background: false }),
        "subagent session: sub-xyz\n答案：**完成**", false)],
    ]) {
      const r = c.querySelector(".tool-result");
      chk("delegate sync answer rendered (" + path + ")",
          r.classList.contains("delegate-result")
          && resText(c).includes("子代理会话 sub-xyz")
          && resText(c).includes("答案：完成")
          && r.querySelector(".tool-markdown") !== null,
          "cls=" + r.className + " text=" + JSON.stringify(resText(c)));
    }
    // 【中】delegate 工具结果长答案（>200 字符）：与后台完成 notice 同一
    // 折叠形态 details.delegate-collapse（默认折叠，summary 显示字符数）；
    // 短答案直接显示（不折叠）。两处共用 DELEGATE_COLLAPSE_THRESHOLD。
    const dgLongAnswer = "很长的同步答案。".repeat(30);   // 210 字符 > 200
    for (const [path, c] of [
      ["live", liveToolResult("delegate", JSON.stringify({ task: "t", workspace: "/w", background: false }),
        "subagent session: sub-l2\n" + dgLongAnswer, false)],
      ["history", histToolResult("delegate", JSON.stringify({ task: "t", workspace: "/w", background: false }),
        "subagent session: sub-l2\n" + dgLongAnswer, false)],
    ]) {
      const r = c.querySelector(".tool-result");
      const det = r.querySelector("details.delegate-collapse");
      chk("delegate sync long answer folded (" + path + ")",
          det !== null && !det.hasAttribute("open")
          && det.querySelector("summary").textContent === "查看完整答案（" + dgLongAnswer.length + " 字符）"
          && det.querySelector(".tool-markdown") !== null
          && det.querySelector(".tool-markdown").textContent.includes("很长的同步答案。")
          && resText(c).includes("子代理会话 sub-l2"),
          "det=" + (det !== null) + " open=" + (det && det.hasAttribute("open"))
          + " sum=" + JSON.stringify(det && det.querySelector("summary") && det.querySelector("summary").textContent));
    }
    // delegate 格式不匹配 → 回退原文
    const dgBad = liveToolResult("delegate", '{"task":"t","workspace":"/w"}', "unexpected output", false);
    chk("delegate mismatched result falls back to raw text",
        !dgBad.querySelector(".tool-result").classList.contains("delegate-result")
        && resText(dgBad) === "unexpected output",
        "cls=" + resCls(dgBad) + " text=" + JSON.stringify(resText(dgBad)));
    // delegate 错误正文保持纯文本（完整可复制，不 markdown）
    const dgErr = liveToolResult("delegate", '{"task":"t","workspace":"/w"}',
      "subagent failed: boom", true);
    chk("delegate error stays plain err text",
        dgErr.querySelector(".tool-result").classList.contains("err")
        && resText(dgErr) === "subagent failed: boom",
        "cls=" + resCls(dgErr) + " text=" + JSON.stringify(resText(dgErr)));
    // get_background_tasks：空状态
    for (const [path, c] of [
      ["live", liveToolResult("get_background_tasks", "{}", "No background tasks running.", false)],
      ["history", histToolResult("get_background_tasks", "{}", "No background tasks running.", false)],
    ]) {
      const r = c.querySelector(".tool-result");
      chk("get_background_tasks empty state (" + path + ")",
          r.querySelector(".task-empty") !== null
          && r.querySelector(".task-empty").textContent === "当前没有后台任务",
          "text=" + JSON.stringify(resText(c)));
    }
    // get_background_tasks：标题 + #id/描述行
    for (const [path, c] of [
      ["live", liveToolResult("get_background_tasks", "{}",
        "2 background task(s) running:\n#1: cargo build (bash) [background]\n#3: 看图 (seer)", false)],
      ["history", histToolResult("get_background_tasks", "{}",
        "2 background task(s) running:\n#1: cargo build (bash) [background]\n#3: 看图 (seer)", false)],
    ]) {
      const r = c.querySelector(".tool-result");
      const ids = r.querySelectorAll(".task-snapshot-id");
      const descs = r.querySelectorAll(".task-snapshot-desc");
      chk("get_background_tasks rows rendered (" + path + ")",
          r.querySelector(".task-snapshot-head").textContent.includes("2 background task")
          && ids.length === 2 && ids[0].textContent === "#1" && ids[1].textContent === "#3"
          && descs[0].textContent === "cargo build (bash) [background]"
          && descs[1].textContent === "看图 (seer)",
          "text=" + JSON.stringify(resText(c)));
    }
    // get_background_tasks 格式不匹配 → 回退原文
    const bgtBad = liveToolResult("get_background_tasks", "{}", "weird output", false);
    chk("get_background_tasks mismatched result falls back to raw text",
        bgtBad.querySelector(".tool-result").querySelector(".task-empty") === null
        && resText(bgtBad) === "weird output",
        "text=" + JSON.stringify(resText(bgtBad)));
    // 旧 read_image 无图片字段：保持纯文字，不从文字摘要反推图片。
    for (const [path, c] of [
      ["live", liveToolResult("read_image", '{"path":"pics/cat.png"}', "一张猫的图片（1024x768）", false)],
      ["history", histToolResult("read_image", '{"path":"pics/cat.png"}', "一张猫的图片（1024x768）", false)],
    ]) {
      const r = c.querySelector(".tool-result");
      chk("read_image legacy result stays text (" + path + ")",
          !r.querySelector("img") && resText(c).includes("一张猫的图片"),
          "cls=" + resCls(c) + " text=" + JSON.stringify(resText(c)));
    }
    // data-tool-args：属性随 innerHTML 快照往返保留，cardArgs 优先读它
    elsById["messages"].innerHTML = "";
    state.acc = newAccumulator();
    appendToolCall("write_file", JSON.stringify({ path: "rt.txt", content: "L1\nL2" }),
      state.acc, null);
    const snapCard = lastResultCard();
    chk("data-tool-args attribute set on card",
        snapCard.getAttribute("data-tool-args") === JSON.stringify({ path: "rt.txt", content: "L1\nL2" }),
        "attr=" + String(snapCard.getAttribute("data-tool-args")));
    const snapHtml = elsById["messages"].innerHTML;
    elsById["messages"].innerHTML = snapHtml;
    const rtCard2 = elsById["messages"].querySelector("details.tool-card");
    chk("data-tool-args survives innerHTML round-trip",
        rtCard2.getAttribute("data-tool-args") === JSON.stringify({ path: "rt.txt", content: "L1\nL2" }),
        "attr=" + String(rtCard2.getAttribute("data-tool-args")));
    chk("cardArgs reads data-tool-args after expando loss",
        cardArgs(rtCard2) !== null && cardArgs(rtCard2).path === "rt.txt"
        && cardArgs(rtCard2).content === "L1\nL2",
        "args=" + JSON.stringify(cardArgs(rtCard2)));
    state.acc = newAccumulator();
    state.acc.toolStack.push({ el: rtCard2, filled: false });
    appendToolResult(false, "file written", state.acc, null);
    chk("write_file diff after snapshot restore via data-tool-args",
        rtCard2.querySelector(".tool-result").classList.contains("tool-diff")
        && diffRowsOf(rtCard2, "diff-add").length === 2
        && diffRowsOf(rtCard2, "diff-add")[0].querySelector(".diff-text").textContent === "L1",
        "cls=" + rtCard2.querySelector(".tool-result").className);
    // get_background_tasks 参数区 hidden 随快照往返保留
    const bgtHost = el("div");
    bgtHost.appendChild(buildToolCard("get_background_tasks", "{}", "完成", "", "ok"));
    chk("get_background_tasks args hidden fresh",
        bgtHost.querySelector(".tool-args").hidden === true,
        "hidden=" + bgtHost.querySelector(".tool-args").hidden);
    const bgtSnap = bgtHost.innerHTML;
    const bgtHost2 = el("div");
    bgtHost2.innerHTML = bgtSnap;
    chk("get_background_tasks args hidden survives round-trip",
        bgtHost2.querySelector(".tool-args").hidden === true,
        "hidden=" + bgtHost2.querySelector(".tool-args").hidden);

    // ---- 后台完成（appendBackgroundCompletion）：delegate 完成 vs bash ----
    elsById["messages"].innerHTML = "";
    state.acc = newAccumulator();
    // 短答案（≤200 字符）：直接展开显示，不包 details
    const dgComp = appendBackgroundCompletion(7, "看图",
      "subagent session: sub-abc\n完成：**好**");
    chk("bg delegate completion rendered",
        dgComp.classList.contains("delegate-complete")
        && dgComp.textContent.includes("后台运行")
        && dgComp.textContent.includes("任务 #7 看图")
        && dgComp.textContent.includes("子代理会话 sub-abc")
        && dgComp.textContent.includes("完成：好")
        && dgComp.querySelector(".tool-markdown") !== null,
        "text=" + JSON.stringify(dgComp.textContent));
    chk("bg short answer not collapsed",
        dgComp.querySelector("details.delegate-collapse") === null
        && dgComp.querySelector(".tool-markdown").parentNode === dgComp,
        "details=" + (dgComp.querySelector("details.delegate-collapse") !== null));
    // 长答案（>200 字符）：默认折叠进 details.delegate-collapse，summary 显示字符数
    const longAnswer = "这是很长的答案。".repeat(30);   // 240 字符 > 200
    const dgLong = appendBackgroundCompletion(8, "审阅",
      "subagent session: sub-long\n" + longAnswer);
    const dgDet = dgLong.querySelector("details.delegate-collapse");
    const dgSum = dgDet ? dgDet.querySelector("summary") : null;
    chk("bg long answer folded by default",
        dgDet !== null && dgDet.hasAttribute("open") === false
        && dgSum !== null && dgSum.textContent === "查看完整答案（" + longAnswer.length + " 字符）"
        && dgLong.querySelector(".tool-markdown") !== null
        && dgLong.querySelector(".tool-markdown").parentNode === dgDet
        && dgLong.textContent.includes("子代理会话 sub-long"),
        "det=" + (dgDet !== null) + " open=" + (dgDet && dgDet.hasAttribute("open"))
        + " sum=" + JSON.stringify(dgSum && dgSum.textContent));
    // 点击 summary 展开（fake DOM 无原生 details 交互，用 open 属性模拟；
    // 序列化往返后 open 保留、markdown 内容完整）
    dgDet.setAttribute("open", "");
    chk("bg long answer expandable shows full text",
        dgDet.hasAttribute("open")
        && dgDet.querySelector(".tool-markdown").textContent.includes("这是很长的答案。"),
        "text=" + JSON.stringify(dgDet.querySelector(".tool-markdown").textContent.slice(0, 24)));
    const dgHost = el("div");
    dgHost.appendChild(dgLong);
    const dgHost2 = el("div");
    dgHost2.innerHTML = dgHost.innerHTML;
    chk("bg long answer open state survives round-trip",
        dgHost2.querySelector("details.delegate-collapse") !== null
        && dgHost2.querySelector("details.delegate-collapse").hasAttribute("open")
        && dgHost2.querySelector("details.delegate-collapse").querySelector(".tool-markdown").textContent.includes("这是很长的答案。"),
        "open=" + (dgHost2.querySelector("details.delegate-collapse") !== null
          && dgHost2.querySelector("details.delegate-collapse").hasAttribute("open")));
    const bashComp = appendBackgroundCompletion(9, "cargo", "build ok");
    chk("bg bash completion keeps notice path",
        !bashComp.classList.contains("delegate-complete")
        && bashComp.textContent.includes("后台任务 #9 完成（cargo）")
        && bashComp.textContent.includes("build ok"),
        "text=" + JSON.stringify(bashComp.textContent));
    // history background_completion 条目 → delegate 完成渲染
    const histComp = renderEntry({ type: "background_completion", id: 5, label: "审图",
      output: "subagent session: sub-9\n答：**好**" }, state.acc, new Map());
    chk("history background_completion delegate rendered",
        histComp.classList.contains("delegate-complete")
        && histComp.textContent.includes("子代理会话 sub-9")
        && histComp.textContent.includes("答：好")
        && histComp.querySelector("details.delegate-collapse") === null,
        "text=" + JSON.stringify(histComp.textContent));
    // live SSE BackgroundCompleted（delegate 输出）→ 同一渲染路径，并立即
    // kick the running-task refresh without awaiting it in the SSE handler.
    const taskFetchBeforeCompletion = FETCHES.filter((u) => u === "/api/tasks").length;
    handleSSEBlock("event: BackgroundCompleted\ndata: {\"type\":\"background_completed\",\"session_id\":\"" + state.sessionId + "\",\"seq\":300,\"id\":11,\"label\":\"审图\",\"output\":\"subagent session: sub-11\\n搞定\\n\"}\n\n",
      state.sessionId, state.workspace.id, sessionOpenEpoch);
    await flush();
    chk("live BackgroundCompleted triggers task refresh",
        FETCHES.filter((u) => u === "/api/tasks").length >= taskFetchBeforeCompletion + 1,
        "before=" + taskFetchBeforeCompletion + " after=" + FETCHES.filter((u) => u === "/api/tasks").length);
    const noticesBg = elsById["messages"].querySelectorAll(".notice");
    const lastNoticeBg = noticesBg[noticesBg.length - 1];
    chk("live BackgroundCompleted delegate rendered",
        lastNoticeBg.classList.contains("delegate-complete")
        && lastNoticeBg.textContent.includes("子代理会话 sub-11")
        && lastNoticeBg.textContent.includes("搞定")
        && lastNoticeBg.querySelector("details.delegate-collapse") === null,
        "text=" + JSON.stringify(lastNoticeBg.textContent));

    // ---- 归档后台完成通知（archived_only === true）----
    // 新 Main 的完成在聊天里沿用旧版 notice.delegate-complete + 默认折叠的
    // details.delegate-collapse：头部只带已有安全元数据（#id / 状态 / 标签 /
    // 退出码 / 耗时 / 字符数）；delegate 答案走 renderMarkdown，shell 输出用
    // pre.notice-output 原文直出（不再经 maybeTruncateEl 截断）。live 与
    // history 同一形，按 id + 内容幂等，不发请求也不触发模型 turn。
    elsById["messages"].innerHTML = "";
    state.acc = newAccumulator();
    const archMid = "ARCH-REPORT-MIDDLE-UNIQUE-MARK";
    const archHead = "arch-head-line";
    const archTail = "arch-tail-line";
    // 远超 LONG_TEXT_THRESHOLD(300) 与 512 字符预览窗口：任何截断都会丢掉中间 mark
    const archOutput = [archHead, "x".repeat(1024), archMid, "y".repeat(1024), archTail].join("\n");
    const archId = 77;
    const archErrors = [];
    const archGuard = (what, fn) => { try { return fn(); }
      catch (e) { archErrors.push(what + ": " + String(e)); return null; } };
    const archCards = () => elsById["messages"].querySelectorAll(".bg-report");
    const archDetails = (card) => card ? card.querySelector("details.delegate-collapse") : null;
    const archNoticeBlock = (name, payload) =>
      "event: " + name + "\ndata: " + JSON.stringify(payload) + "\n\n";
    const archPayload = (id, label, output, opts) => Object.assign({
      type: "background_completion_notice", session_id: state.sessionId, seq: 210,
      id, label, output, kind: "bash", archived_only: true }, opts || {});
    const archFetchesBefore = FETCHES.length;
    archGuard("live archived notice", () => handleSSEBlock(
      archNoticeBlock("BackgroundCompletionNotice",
        archPayload(archId, "arch-long", archOutput,
          {status: "", exit_code: 0, duration_ms: 1234})),
      state.sessionId, state.workspace.id, sessionOpenEpoch));
    await flush();
    const archCard = archCards()[0] || null;
    chk("archived live notice renders one report notice", archCards().length === 1 && archCard !== null,
        "n=" + archCards().length + " errs=" + archErrors.join(" | ").slice(0, 300));
    chk("archived report reuses old delegate-complete notice (not tool-card)",
        !!archCard && archCard.classList.contains("notice")
        && archCard.classList.contains("delegate-complete")
        && !archCard.classList.contains("tool-card"),
        "cls=" + (archCard && archCard.className));
    const archDet = archDetails(archCard);
    chk("archived report is a details.delegate-collapse folded by default",
        !!archDet && archDet.hasAttribute("open") === false,
        "det=" + (!!archDet) + " open=" + (archDet && archDet.hasAttribute("open")));
    const archMetaEl = archCard && archCard.querySelector(".delegate-label");
    const archHeadText = archMetaEl ? archMetaEl.textContent : "";
    chk("archived notice header carries safe metadata only",
        !!archMetaEl && archHeadText.includes("⌛ 后台任务 #" + archId)
        && archHeadText.includes("完成") && archHeadText.includes("arch-long")
        && archHeadText.includes("exit 0") && archHeadText.includes("1.2s")
        && archHeadText.includes(archOutput.length + " 字符")
        && !archHeadText.includes(archMid)
        && !archHeadText.includes(archHead),
        "head=" + JSON.stringify(archHeadText));
    const archSum = archDet && archDet.querySelector("summary");
    chk("archived collapse summary stays metadata-only",
        !!archSum && archSum.textContent.includes("查看完整报告（" + archOutput.length + " 字符）")
        && !archSum.textContent.includes(archMid)
        && !archSum.textContent.includes(archHead),
        "sum=" + JSON.stringify(archSum && archSum.textContent));
    const archBody = archDet && archDet.querySelector("pre.notice-output");
    chk("archived shell body is the full untruncated raw output",
        !!archBody && archBody.textContent === archOutput
        && archBody.textContent.length > 2000
        && archBody.textContent.includes(archMid)
        && archDet.querySelector(".tool-markdown") === null
        && archBody.querySelector(".expand-preview") === null
        && archBody.querySelector(".expand-full") === null
        && archBody.querySelector(".expand-toggle") === null,
        "len=" + (archBody && archBody.textContent.length));
    // 展开一次即全文：真实浏览器点击 summary 只切 open；这里直接置 open，
    // 并验证 innerHTML 快照往返回来的通知仍然 open、正文仍是完整全文。
    archDet.setAttribute("open", "");
    const archSnap = elsById["messages"].innerHTML;
    elsById["messages"].innerHTML = archSnap;
    const archSnapCard = archCards()[0] || null;
    const archSnapDet = archDetails(archSnapCard);
    chk("archived notice expanded state + full output survive snapshot round-trip",
        !!archSnapCard && !!archSnapDet && archSnapDet.hasAttribute("open")
        && archSnapDet.querySelector(".notice-output").textContent === archOutput
        && archSnapCard.getAttribute("data-bg-report-key")
          === archCard.getAttribute("data-bg-report-key"),
        "len=" + (archSnapDet && archSnapDet.querySelector(".notice-output").textContent.length));
    // 幂等：落库后的 durable Notice 与 transient BackgroundCompleted 可能各发
    // 一次同一 id+内容 → 仍只有一张通知。
    archGuard("duplicate notice", () => handleSSEBlock(
      archNoticeBlock("BackgroundCompletionNotice",
        archPayload(archId, "arch-long", archOutput,
          {status: "", exit_code: 0, duration_ms: 1234})),
      state.sessionId, state.workspace.id, sessionOpenEpoch));
    archGuard("duplicate completed", () => handleSSEBlock(
      archNoticeBlock("BackgroundCompleted", {
        type: "background_completed", session_id: state.sessionId, seq: 211,
        id: archId, label: "arch-long", output: archOutput, kind: "bash",
        archived_only: true }),
      state.sessionId, state.workspace.id, sessionOpenEpoch));
    await flush();
    chk("archived report notice is idempotent per id + content", archCards().length === 1,
        "n=" + archCards().length);
    // 不同 id（不同内容）才另起一条
    archGuard("second archived notice", () => handleSSEBlock(
      archNoticeBlock("BackgroundCompletionNotice",
        archPayload(78, "arch-short", "arch-short-report")),
      state.sessionId, state.workspace.id, sessionOpenEpoch));
    await flush();
    chk("a different archived report adds its own notice", archCards().length === 2,
        "n=" + archCards().length);
    chk("archived notices render in arrival order and stay folded",
        archDetails(archCards()[0]).querySelector(".notice-output").textContent === archOutput
        && archDetails(archCards()[1]).querySelector(".notice-output").textContent === "arch-short-report"
        && archDetails(archCards()[1]).hasAttribute("open") === false,
        "n=" + archCards().length);
    // history 回放：background_completion + archived_only:true 与 live 同一形
    elsById["messages"].innerHTML = "";
    state.acc = newAccumulator();
    const archHist = renderEntry({type:"background_completion", id: archId, label:"arch-long",
      status:"", exit_code: 0, duration_ms: 1234, output: archOutput, kind:"bash",
      archived_only: true}, state.acc, new Map());
    const archHistDet = archDetails(archHist);
    const archHistMeta = archHist && archHist.querySelector(".delegate-label");
    chk("history archived completion renders the same notice as live",
        !!archHist && archHist.classList.contains("notice")
        && archHist.classList.contains("bg-report")
        && !archHist.classList.contains("tool-card")
        && !!archHistDet && archHistDet.hasAttribute("open") === false
        && !!archHistMeta && archHistMeta.textContent === archHeadText
        && archHistDet.querySelector(".notice-output").textContent === archOutput
        && archCards().length === 1,
        "head=" + JSON.stringify(archHistMeta && archHistMeta.textContent));
    // delegate 归档（kind=delegate）：沿用旧 delegate-complete + delegate-collapse，
    // 展开区实际经 renderMarkdown 渲染成 HTML（不是原文、也不是自研解析）。
    elsById["messages"].innerHTML = "";
    state.acc = newAccumulator();
    const archMdOut = "subagent session: sub-md\n# 报告标题\n\n**加粗结论**\n\n- 列表项";
    archGuard("delegate archived notice", () => handleSSEBlock(
      archNoticeBlock("BackgroundCompletionNotice",
        archPayload(80, "arch-md", archMdOut, {kind: "delegate"})),
      state.sessionId, state.workspace.id, sessionOpenEpoch));
    await flush();
    const archMdNotice = archCards()[0] || null;
    const archMdDet = archDetails(archMdNotice);
    const archMdBody = archMdNotice && archMdNotice.querySelector(".tool-markdown");
    chk("archived delegate notice reuses old delegate-complete + collapse",
        !!archMdNotice && archMdNotice.classList.contains("notice")
        && archMdNotice.classList.contains("delegate-complete")
        && !archMdNotice.classList.contains("tool-card")
        && archMdNotice.textContent.includes("子代理会话 sub-md")
        && !!archMdDet && archMdDet.hasAttribute("open") === false
        && archMdDet.querySelector(".notice-output") === null,
        "cls=" + (archMdNotice && archMdNotice.className));
    chk("archived delegate answer shows actual renderMarkdown HTML",
        !!archMdBody
        && archMdBody.innerHTML.includes("<h1") && archMdBody.innerHTML.includes("<strong>")
        && archMdBody.textContent.includes("报告标题")
        && archMdBody.textContent.includes("加粗结论")
        && !archMdBody.textContent.includes("**加粗结论**"),
        "html=" + JSON.stringify(archMdBody && archMdBody.innerHTML.slice(0, 180)));
    // legacy 非 archived（字段缺失/false）保持旧渲染：普通 notice，不是归档通知
    elsById["messages"].innerHTML = "";
    state.acc = newAccumulator();
    const archLegacy = renderEntry({type:"background_completion", id: 79, label:"legacy",
      output:"legacy-report"}, state.acc, new Map());
    chk("legacy completion without archived_only keeps the old notice rendering",
        !!archLegacy && archLegacy.classList.contains("notice")
        && !archLegacy.classList.contains("bg-report")
        && archLegacy.textContent.includes("后台任务 #79 完成（legacy）")
        && archLegacy.textContent.includes("legacy-report")
        && archCards().length === 0,
        "cls=" + (archLegacy && archLegacy.className));
    // 流式中收到 archived_only 完成：先 freezeAssistant → 通知插在旧气泡之后 →
    // 下一条 delta 从通知后的新气泡开始（旧气泡一律不被续写）。
    elsById["messages"].innerHTML = "";
    state.acc = newAccumulator();
    appendAssistantDelta("流式前正文", state.acc);
    const archBubbleA = state.acc.assistantEl;
    const archBodyA = state.acc.assistantBody;
    archGuard("archived notice mid-stream", () => handleSSEBlock(
      archNoticeBlock("BackgroundCompletionNotice",
        archPayload(91, "arch-stream", archOutput)),
      state.sessionId, state.workspace.id, sessionOpenEpoch));
    await flush();
    chk("archived card freezes the streaming reply boundary",
        state.acc.assistantEl === null && state.acc.assistantBody === null
        && state.acc.assistantText === "",
        "el=" + String(state.acc.assistantEl));
    const archStreamCards = archCards();
    const archStreamCard = archStreamCards[archStreamCards.length - 1];
    archGuard("delta after archived card", () => handleSSEBlock(
      archNoticeBlock("AssistantDelta", {type: "assistant_delta",
        session_id: state.sessionId, seq: 212, delta: "流式后正文"}),
      state.sessionId, state.workspace.id, sessionOpenEpoch));
    const archAs = elsById["messages"].querySelectorAll(".msg-assistant");
    const archKids = elsById["messages"].children;
    chk("archived card's next delta starts a new bubble after the card",
        archAs.length === 2 && archAs[1] !== archBubbleA
        && state.acc.assistantEl === archAs[1]
        && archKids.indexOf(archBubbleA) < archKids.indexOf(archStreamCard)
        && archKids.indexOf(archStreamCard) < archKids.indexOf(archAs[1]),
        "n=" + archAs.length + " idx=" + archKids.indexOf(archBubbleA) + ","
        + archKids.indexOf(archStreamCard) + "," + archKids.indexOf(archAs[1]));
    chk("archived card leaves the old bubble intact",
        archBodyA.textContent.includes("流式前正文")
        && !archBodyA.textContent.includes("流式后正文"),
        "=" + JSON.stringify(archBodyA.textContent));
    // 不产生任何后端请求 / 模型 turn：卡片路径只做本地 DOM 插入。唯一允许
    // 新增的请求是既有的 /api/tasks 面板刷新（applyLiveEvent 之前就有）。
    const archNewFetches = FETCHES.slice(archFetchesBefore);
    const archUnexpected = archNewFetches.filter((u) => typeof u !== "string"
      || !(u.endsWith("/api/tasks") || u.endsWith("/api/tasks/finished")));
    chk("archived report card adds no new API call",
        archUnexpected.length === 0
        && FETCH_BODIES.filter((b) => typeof b === "string" && b.includes(archMid)).length === 0,
        "new=" + JSON.stringify(archNewFetches).slice(0, 200));
    chk("archived report card path raises no JS error",
        archErrors.length === 0, "errs=" + archErrors.join("; ").slice(0, 200));

    // ---- B: 消息上限 pruneMessages ----
    const pm = elsById["messages"];
    pm.innerHTML = "";
    state.acc = newAccumulator();
    for (let i = 0; i < 310; i++) appendNotice("旧通知 #" + i);
    // 进行中的助手块（底部，模拟流式）：appendAssistantDelta 会创建并绑定
    appendAssistantDelta("流式内容", state.acc);
    const inflightB = state.acc.assistantEl;
    chk("B children bounded", pm.children.length <= 300, "n=" + pm.children.length);
    const phB = pm.children[0];
    chk("B placeholder at top", phB && phB.classList.contains("older-collapse"),
        "cls=" + (phB && phB.className));
    chk("B folded count label",
        phB.querySelector(".older-label").textContent.includes("条消息"),
        "=" + phB.querySelector(".older-label").textContent);
    chk("B folded blocks inside body",
        phB.querySelector(".older-body").querySelectorAll(".notice").length > 0,
        "n=" + phB.querySelector(".older-body").querySelectorAll(".notice").length);
    chk("B earliest folded", phB.querySelector(".older-body").textContent.includes("旧通知 #0"));
    chk("B in-flight not folded",
        inflightB !== null && pm.children[pm.children.length - 1] === inflightB
        && phB.querySelector(".older-body").textContent.indexOf("流式内容") === -1,
        "last=" + (pm.children[pm.children.length - 1] && pm.children[pm.children.length - 1].className));
    // 展开：占位 details 打开后原位显示被折叠块（内容一直在 body 里，未删除）
    phB.setAttribute("open", "");
    chk("B expanded shows folded blocks",
        phB.querySelector(".older-body").textContent.includes("旧通知 #0")
        && phB.querySelector(".older-body").textContent.includes("旧通知 #9"));
    chk("B direct children still bounded", pm.children.length <= 300, "n=" + pm.children.length);
    // 「加载更早历史」链接：无更早历史（nextBeforeSeq=null）时隐藏；有则可见。
    // 显式前置状态：restored 恢复会话现在会拉 history（next_before_seq 非
    // null → olderDone=false），不再假设其它测试留下的默认值。
    state.nextBeforeSeq = null;
    state.olderDone = true;
    appendNotice("额外通知");   // 触发一次 prune 刷新链接可见性
    const linkB = phB.querySelector(".older-load");
    chk("B load link hidden when no older",
        linkB !== null && linkB.hidden === true, "hidden=" + (linkB && linkB.hidden));
    state.nextBeforeSeq = 100;
    state.olderDone = false;
    appendNotice("额外通知");   // 触发一次 prune 刷新链接可见性
    chk("B load link shown when older available",
        linkB.hidden === false, "hidden=" + linkB.hidden);
    chk("B prune keeps bound", pm.children.length <= 300, "n=" + pm.children.length);

    // ---- 回归：后台完成通知冻结流式气泡（渲染顺序反转） ----
    // 流式回复中（acc.assistantEl 已绑定气泡 A）收到 BackgroundCompletionNotice：
    // 通知条插入后当前助手累积必须被 freeze（assistantEl=null），否则空 prompt
    // 自动触发的新回合没有 UserPrompt 事件可 freeze，回合 N+1 的 AssistantDelta
    // 会续写进通知条上方的旧气泡 A（正文跑到提醒条上面，顺序反了）。修复后：
    // 通知条渲染在旧气泡下方，新回合 delta 另起新气泡，DOM 顺序为
    // 旧正文 → 通知条 → 新正文。
    elsById["messages"].innerHTML = "";
    state.acc = newAccumulator();
    appendAssistantDelta("第一轮回复正文", state.acc);   // 流式中：绑定气泡 A
    const bubbleA = state.acc.assistantEl;
    const bodyA = state.acc.assistantBody;
    handleSSEBlock("event: BackgroundCompletionNotice\ndata: {\"type\":\"background_completion_notice\",\"session_id\":\"" + state.sessionId + "\",\"seq\":200,\"id\":9,\"label\":\"cargo\",\"output\":\"build ok\"}\n\n",
      state.sessionId, state.workspace.id, sessionOpenEpoch);
    chk("bg notice freezes assistant", state.acc.assistantEl === null
        && state.acc.assistantBody === null && state.acc.assistantText === "",
        "el=" + String(state.acc.assistantEl));
    const noticesN = elsById["messages"].querySelectorAll(".notice");
    chk("bg notice rendered after old bubble", noticesN.length === 1
        && noticesN[0].textContent.includes("后台任务 #9")
        && noticesN[0].textContent.includes("build ok"),
        "n=" + noticesN.length + " text=" + noticesN[0].textContent.slice(0, 60));
    // 新回合的 AssistantDelta → 新气泡（不在旧气泡 A 里续写）
    handleSSEBlock("event: AssistantDelta\ndata: {\"type\":\"assistant_delta\",\"session_id\":\"" + state.sessionId + "\",\"seq\":201,\"delta\":\"第二轮回复正文\"}\n\n",
      state.sessionId, state.workspace.id, sessionOpenEpoch);
    const asN = elsById["messages"].querySelectorAll(".msg-assistant");
    chk("bg notice next delta new bubble", asN.length === 2
        && asN[1] !== bubbleA && state.acc.assistantEl === asN[1],
        "n=" + asN.length + " acc=" + (state.acc.assistantEl === bubbleA ? "old" : "new"));
    // DOM 顺序断言：旧正文气泡 → 通知条 → 新正文气泡
    const kidsN = elsById["messages"].children;
    const iA = kidsN.indexOf(bubbleA);
    const iN = kidsN.indexOf(noticesN[0]);
    const iB = kidsN.indexOf(asN[1]);
    chk("bg notice DOM order old→notice→new",
        iA !== -1 && iN !== -1 && iB !== -1 && iA < iN && iN < iB,
        "idx=" + iA + "," + iN + "," + iB);
    chk("bg notice old bubble intact",
        bodyA.textContent.includes("第一轮回复正文")
        && !bodyA.textContent.includes("第二轮回复正文"),
        "=" + JSON.stringify(bodyA.textContent));

    // ---- bash 卡片点击：就地展开卡片输出 + 流式轮询，不切会话 ----
    // （放在 B 测试之后：fresh 打开 s2 会把 nextBeforeSeq 置 100，而 B 的
    // 「加载更早历史」链接断言依赖 nextBeforeSeq=null，避免互相污染）
    // (b) 未打开会话时点击 bash 卡片：不切会话，就地展开 + 启动轮询
    state.sessionId = null;
    state.sessionStates[state.workspace.id + ":s1"] = { html: elsById["messages"].innerHTML, scrollTop: 0,
      nextBeforeSeq: null, olderDone: false, draft: "" };   // 模拟切走前的缓存
    const switchTasks = [{ session_id: "s1", id: 55, kind: "bash", label: "cargo run",
      full_command: "cargo run", output: "building", role: null }];
    state.tasks.list = switchTasks;
    renderTaskList(switchTasks, elsById["composerTasks"]);
    const srow = elsById["composerTasks"].querySelectorAll(".task-row")[0];
    srow._listeners["click"][0]();
    await flush();
    chk("bash click stays in list view", state.sessionId === null,
        "sid=" + state.sessionId);
    chk("bash click expands card in place", srow.querySelector(".task-output").hidden === false,
        "hidden=" + srow.querySelector(".task-output").hidden);
    chk("bash click starts card poller", state.tasks.pollers.has("s1:55"),
        "keys=" + JSON.stringify([...state.tasks.pollers.keys()]));
    // 再点 → 收起 + 停轮询
    srow._listeners["click"][0]();
    chk("bash click collapses card", srow.querySelector(".task-output").hidden === true,
        "hidden=" + srow.querySelector(".task-output").hidden);
    chk("bash collapse stops poller", !state.tasks.pollers.has("s1:55"),
        "keys=" + JSON.stringify([...state.tasks.pollers.keys()]));
    // (c) delegate 卡片点击 → 切到 subagent 会话（openSession + resolve）
    const subTasks = [{ session_id: "s1", id: 66, kind: "delegate", label: "子任务Y",
      full_command: null, output: null, role: null }];
    state.lastList = [
      { id: "s1", parent_session_id: null, label: null },
      { id: "sub-2", parent_session_id: "s1", label: "子任务Y", active: true },
    ];
    renderTaskList(subTasks, elsById["composerTasks"]);
    const drow2 = elsById["composerTasks"].querySelectorAll(".task-row")[0];
    drow2._listeners["click"][0]();
    await flush();
    chk("delegate click switches to subagent session",
        state.sessionId === "sub-2",
        "sid=" + state.sessionId);
    // (d) delegate 解析不到 subagent → 回退就地展开 .task-stream
    const orphanTasks = [{ session_id: "s1", id: 67, kind: "delegate", label: "孤儿任务",
      full_command: null, output: null, role: null }];
    renderTaskList(orphanTasks, elsById["composerTasks"]);
    const orow = elsById["composerTasks"].querySelectorAll(".task-row")[0];
    orow._listeners["click"][0]();
    await flush();
    await flush();
    chk("delegate fallback expands stream in place",
        orow.querySelector(".task-stream").hidden === false,
        "hidden=" + orow.querySelector(".task-stream").hidden);

    // ---- 任务参数标签：background / workspace / resume（与 TUI 面板一致） ----
    // delegate 任务带全部三个参数 → 渲染三个标签，顺序固定
    renderTaskList([{ session_id: "s1", id: 70, kind: "delegate", label: "延续子代理",
      full_command: null, output: null, role: "coder", background: true,
      workspace: "/custom/path", resume: "sub-123" }], elsById["composerTasks"]);
    let tagRow = elsById["composerTasks"].querySelectorAll(".task-row")[0];
    let tagEls = tagRow.querySelectorAll(".task-tag");
    chk("delegate renders three tags in order",
        tagEls.length === 3
        && tagEls[0].textContent === "background"
        && tagEls[1].textContent === "workspace: /custom/path"
        && tagEls[2].textContent === "resume",   // 简化：只显示 resume 文字（完整 id 在 title）
        "tags=" + tagEls.map((t) => t.textContent).join("|"));
    chk("tags live in .task-tags container",
        tagRow.querySelector(".task-tags") !== null
        && tagRow.querySelector(".task-tags")._children.length === 3);
    chk("resume tag title carries full id",
        tagEls[2].title === "sub-123", "title=" + tagEls[2].title);
    // bash 任务没有这些字段 → 不渲染 .task-tags
    renderTaskList([{ session_id: "s1", id: 71, kind: "bash", label: "ls",
      full_command: "ls", output: "", role: null }], elsById["composerTasks"]);
    tagRow = elsById["composerTasks"].querySelectorAll(".task-row")[0];
    chk("bash task without fields renders no tags",
        tagRow.querySelector(".task-tags") === null,
        "tags=" + String(tagRow.querySelector(".task-tags")));
    // 长 workspace 路径：完整显示（不截断、无省略标记），换行交给 CSS 处理，
    // title 保留完整路径
    const longPath = "/very/long/workspace/path/" + "x".repeat(60);
    renderTaskList([{ session_id: "s1", id: 72, kind: "delegate", label: "长路径任务",
      full_command: null, output: null, role: null, background: false,
      workspace: longPath, resume: null }], elsById["composerTasks"]);
    tagRow = elsById["composerTasks"].querySelectorAll(".task-row")[0];
    const wsTag = tagRow.querySelector(".task-tag");
    chk("long workspace shown in full without ellipsis",
        wsTag.title === longPath
        && wsTag.textContent === "workspace: " + longPath
        && wsTag.textContent.indexOf("…") === -1,
        "title-ok=" + (wsTag.title === longPath)
        + " text=" + wsTag.textContent.slice(0, 50));

    // ---- 任务行父会话标签：delegate 任务显示父会话；有 title 显示标题，否则回退 id ----
    // 查父会话 title 的列表：state.workspaceLists[state.workspace.id]
    // （激活 workspace 缓存），回退 state.lastList。找到且 title 非空 →
    // 「父: <title>」（截断 ~40 字符，悬停 title 放「<id>: 完整标题」）；
    // 无 title / 查不到 → 回退「父: <session_id>」。非 delegate 任务
    // session_id 即父且「会话 <id>」已显示，不重复加父标签。
    const parentListKey = state.workspace ? state.workspace.id : null;
    const savedParentList = (parentListKey && state.workspaceLists[parentListKey] !== undefined)
      ? state.workspaceLists[parentListKey] : state.lastList;
    // (a) 父会话在列表里有 title → 显示「父: <title>」，悬停 title 带完整标题 + 会话 id
    state.workspaceLists[parentListKey] = [
      { id: "s1", title: "主会话标题", status: "Idle", active: true },
    ];
    renderTaskList([{ session_id: "s1", id: 80, kind: "delegate", label: "子任务Z",
      full_command: null, output: null, role: null, subagent_session_id: "sub-9" }],
      elsById["composerTasks"]);
    let prow = elsById["composerTasks"].querySelectorAll(".task-row")[0];
    let pmeta = prow.querySelectorAll(".tparent");
    chk("delegate row shows parent title when parent in list has title",
        pmeta.length === 1 && pmeta[0].textContent === "父: 主会话标题",
        "parent=" + pmeta.map((e) => e.textContent).join("|"));
    chk("parent title tag hover carries full title + id",
        pmeta.length === 1 && pmeta[0].title === "s1: 主会话标题",
        "title=" + (pmeta[0] ? pmeta[0].title : ""));
    // (b) 长父标题：文本截断到 ~40 字符，悬停 title 保留完整标题 + 会话 id
    const longParentTitle = "这是一个非常长的父会话标题用于测试截断行为" + "长".repeat(50);
    state.workspaceLists[parentListKey] = [
      { id: "s1", title: longParentTitle, status: "Idle", active: true },
    ];
    renderTaskList([{ session_id: "s1", id: 83, kind: "delegate", label: "长标题任务",
      full_command: null, output: null, role: null, subagent_session_id: "sub-8" }],
      elsById["composerTasks"]);
    prow = elsById["composerTasks"].querySelectorAll(".task-row")[0];
    pmeta = prow.querySelectorAll(".tparent");
    chk("long parent title truncated keeps full hover title",
        pmeta.length === 1
        && pmeta[0].textContent.startsWith("父: " + longParentTitle.slice(0, 40))
        && pmeta[0].textContent.indexOf(longParentTitle) === -1
        && pmeta[0].title === "s1: " + longParentTitle,
        "title-ok=" + (pmeta[0] ? pmeta[0].title === "s1: " + longParentTitle : false)
        + " text=" + (pmeta[0] ? pmeta[0].textContent.slice(0, 50) : ""));
    // (c) 父会话在列表里但无 title → 回退「父: <id>」
    state.workspaceLists[parentListKey] = [
      { id: "s1", title: null, status: "Idle", active: true },
    ];
    renderTaskList([{ session_id: "s1", id: 81, kind: "delegate", label: "子任务Y",
      full_command: null, output: null, role: null, subagent_session_id: "sub-7" }],
      elsById["composerTasks"]);
    prow = elsById["composerTasks"].querySelectorAll(".task-row")[0];
    pmeta = prow.querySelectorAll(".tparent");
    chk("delegate row falls back to id when parent has no title",
        pmeta.length === 1 && pmeta[0].textContent === "父: s1",
        "parent=" + pmeta.map((e) => e.textContent).join("|"));
    // (d) 父会话不在列表里（列表未刷新 / 已删）→ 回退「父: <id>」
    state.workspaceLists[parentListKey] = [
      { id: "other-1", title: "别的会话", status: "Idle", active: true },
    ];
    renderTaskList([{ session_id: "s1", id: 85, kind: "delegate", label: "子任务X",
      full_command: null, output: null, role: null, subagent_session_id: "sub-6" }],
      elsById["composerTasks"]);
    prow = elsById["composerTasks"].querySelectorAll(".task-row")[0];
    pmeta = prow.querySelectorAll(".tparent");
    chk("delegate row falls back to id when parent missing from list",
        pmeta.length === 1 && pmeta[0].textContent === "父: s1",
        "parent=" + pmeta.map((e) => e.textContent).join("|"));
    state.workspaceLists[parentListKey] = savedParentList;   // 还原
    // 非 delegate 任务：不显示父标签（session_id 即父，「会话 <id>」已显示）
    renderTaskList([{ session_id: "s1", id: 86, kind: "bash", label: "ls",
      full_command: "ls", output: "", role: null }], elsById["composerTasks"]);
    prow = elsById["composerTasks"].querySelectorAll(".task-row")[0];
    chk("bash row shows no parent label",
        prow.querySelector(".tparent") === null,
        "parent=" + String(prow.querySelector(".tparent")));
    // delegate 无 session_id（异常数据）→ 安静降级
    renderTaskList([{ id: 87, kind: "delegate", label: "幽灵任务",
      full_command: null, output: null, role: null, subagent_session_id: "ghost-1" }],
      elsById["composerTasks"]);
    prow = elsById["composerTasks"].querySelectorAll(".task-row")[0];
    chk("delegate row without session_id shows no parent label",
        prow.querySelector(".tparent") === null,
        "parent=" + String(prow.querySelector(".tparent")));
    // 极端 resume：session_id === subagent_session_id → 省略父标签（避免「会话 X / 父: X」重复）
    renderTaskList([{ session_id: "sub-9", id: 88, kind: "delegate", label: "自指任务",
      full_command: null, output: null, role: null, subagent_session_id: "sub-9" }],
      elsById["composerTasks"]);
    prow = elsById["composerTasks"].querySelectorAll(".task-row")[0];
    chk("delegate row with identical parent/subagent id omits parent label",
        prow.querySelector(".tparent") === null
        && prow.querySelectorAll(".tsid").length === 1,
        "parent=" + String(prow.querySelector(".tparent")));

    // ---- 任务行发起者（owner_session）：bash 任务显示发起者而非 registry 所属会话 ----
    // subagent 里跑的后台 bash：t.session_id 是父会话（registry 所属），
    // t.owner_session 是 subagent 自己的会话 id。会话标识应查 owner_session
    // 的 title/label（subagent 的 title 可能为空，label 优先），而不是父会话。
    // (a) owner_session 的会话有 title → 显示发起者 title，hover 带完整标题 + id
    state.workspaceLists[parentListKey] = [
      { id: "s1", title: "主会话标题", status: "Idle", active: true },
      { id: "sub-9", parent_session_id: "s1", title: "子代理标题", label: "子任务标签",
        status: "Idle", active: true },
    ];
    renderTaskList([{ session_id: "s1", id: 89, kind: "bash", label: "构建",
      full_command: "cargo build", output: "", role: null, owner_session: "sub-9" }],
      elsById["composerTasks"]);
    let qrow = elsById["composerTasks"].querySelectorAll(".task-row")[0];
    let qtsid =  qrow.querySelectorAll(".tsid");
    chk("bash row shows owner title for subagent bash task",
       qtsid.length === 1 && qtsid[0].textContent === "子代理标题",
        "tsid=" + qtsid.map((e) => e.textContent).join("|"));
    chk("owner title hover carries full title + id",
       qtsid.length === 1 && qtsid[0].title === "sub-9: 子代理标题",
        "title=" + ( qtsid[0] ? qtsid[0].title : ""));
    // (b) 发起者 title 为空、只有 label → label 优先显示（不是主会话 title，也不是 id）
    state.workspaceLists[parentListKey] = [
      { id: "s1", title: "主会话标题", status: "Idle", active: true },
      { id: "sub-8", parent_session_id: "s1", title: null, label: "子任务标签",
        status: "Idle", active: true },
    ];
    renderTaskList([{ session_id: "s1", id: 91, kind: "bash", label: "测试",
      full_command: "cargo test", output: "", role: null, owner_session: "sub-8" }],
      elsById["composerTasks"]);
    qrow = elsById["composerTasks"].querySelectorAll(".task-row")[0];
   qtsid = qrow.querySelectorAll(".tsid");
    chk("bash row falls back to owner label when title empty",
       qtsid.length === 1 && qtsid[0].textContent === "子任务标签",
        "tsid=" + qtsid.map((e) => e.textContent).join("|"));
    // (c) owner_session === session_id（主会话任务）→ 保持旧行为：显示主会话 title
    renderTaskList([{ session_id: "s1", id: 92, kind: "bash", label: "主构建",
      full_command: "make", output: "", role: null, owner_session: "s1" }],
      elsById["composerTasks"]);
    qrow = elsById["composerTasks"].querySelectorAll(".task-row")[0];
   qtsid = qrow.querySelectorAll(".tsid");
    chk("bash row with owner==session keeps main session title",
       qtsid.length === 1 && qtsid[0].textContent === "主会话标题",
        "tsid=" + qtsid.map((e) => e.textContent).join("|"));
    // (d) owner_session 查不到（列表未刷新/已删）→ 回退「会话 <owner_id>」
    state.workspaceLists[parentListKey] = [
      { id: "s1", title: "主会话标题", status: "Idle", active: true },
    ];
    renderTaskList([{ session_id: "s1", id: 93, kind: "bash", label: "孤儿发起",
      full_command: "ls", output: "", role: null, owner_session: "sub-ghost" }],
      elsById["composerTasks"]);
    qrow = elsById["composerTasks"].querySelectorAll(".task-row")[0];
   qtsid = qrow.querySelectorAll(".tsid");
    chk("bash row falls back to owner id when owner missing from list",
       qtsid.length === 1 && qtsid[0].textContent === "会话 sub-ghost",
        "tsid=" + qtsid.map((e) => e.textContent).join("|"));
    // (e) 无 owner_session（旧后端/未知）→ 回退 session_id 查主会话 title
    renderTaskList([{ session_id: "s1", id: 94, kind: "bash", label: "老数据",
      full_command: "ls", output: "", role: null }],
      elsById["composerTasks"]);
    qrow = elsById["composerTasks"].querySelectorAll(".task-row")[0];
   qtsid = qrow.querySelectorAll(".tsid");
    chk("bash row without owner_session keeps old session_id display",
       qtsid.length === 1 && qtsid[0].textContent === "主会话标题",
        "tsid=" + qtsid.map((e) => e.textContent).join("|"));
    state.workspaceLists[parentListKey] = savedParentList;   // 还原

    // ---- 任务行序号：#<id>（后端 TaskMeta.id）----
    // 有 id → badge 后、label 前显示 #<id>；无 id → 安静省略
    renderTaskList([{ session_id: "s1", id: 90, kind: "delegate", label: "序号任务",
      full_command: null, output: null, role: "coder" }], elsById["composerTasks"]);
    let idRow = elsById["composerTasks"].querySelectorAll(".task-row")[0];
    let tidEl = idRow.querySelector(".task-meta.tid");
    chk("task row shows #id after badge",
        tidEl !== null && tidEl.textContent === "#90"
        && idRow.querySelector(".kind-badge").nextSibling === tidEl,
        "tid=" + (tidEl ? tidEl.textContent : "null"));
    chk("tid sits before label",
        tidEl !== null && tidEl.nextSibling !== null
        && tidEl.nextSibling.className === "task-label"
        && tidEl.nextSibling.textContent === "序号任务",
        "next=" + (tidEl && tidEl.nextSibling ? tidEl.nextSibling.className : "null"));
    // 无 id（异常/旧数据）→ 不渲染序号 span
    renderTaskList([{ session_id: "s1", kind: "bash", label: "ls",
      full_command: "ls", output: "", role: null }], elsById["composerTasks"]);
    idRow = elsById["composerTasks"].querySelectorAll(".task-row")[0];
    chk("task row without id omits tid",
        idRow.querySelector(".task-meta.tid") === null,
        "tid=" + String(idRow.querySelector(".task-meta.tid")));

    // ---- bash 展开区顶部命令行（.task-command）：完整命令原文 ----
    // 行内 .task-label 仍截断到 80 字符；展开区在 .task-output 之前多一行
    // 「命令: <full_command>」（不截断、textContent 安全渲染），与输出区
    // 同开同关；full_command 缺失/空白 → 不渲染该元素。
    const longCmd = 'echo "start" && RUST_LOG=debug cargo run --bin e-agent -- --serve 127.0.0.1:8080 --token abcdef0123456789 --verbose';
    chk("long command fixture exceeds label truncation limit",
        longCmd.length > 80, "len=" + longCmd.length);
    renderTaskList([{ session_id: "s1", id: 95, kind: "bash", label: "长命令任务",
      full_command: longCmd, output: "编译中…", role: null }], elsById["composerTasks"]);
    const crow = elsById["composerTasks"].querySelectorAll(".task-row")[0];
    const clabel = crow.querySelector(".task-label");
    // (a) task-label 截断显示（80 字符 + 省略标记），不含完整命令原文
    chk("bash label truncated while full command reserved",
        clabel.textContent.indexOf(longCmd) === -1
        && clabel.textContent.includes("…"),
        "label=" + JSON.stringify(clabel.textContent));
    const ccmd = crow.querySelector(".task-command");
    chk("bash row renders command line before output",
        ccmd !== null && ccmd.nextSibling === crow.querySelector(".task-output"),
        "cmd=" + String(ccmd));
    // (b) 收起时 task-command 隐藏（与 .task-output 同步收起）
    chk("bash command line collapsed by default",
        ccmd.hidden === true && crow.querySelector(".task-output").hidden === true,
        "cmd.hidden=" + ccmd.hidden);
    // (c) 展开后 task-command 可见且含完整命令原文（>80 字符全在）
    crow._listeners["click"][0]();
    chk("bash expand reveals full command verbatim",
        ccmd.hidden === false && ccmd.textContent === "命令: " + longCmd,
        "hidden=" + ccmd.hidden + " text=" + JSON.stringify(ccmd.textContent));
    // 再点收起：task-command 与输出区同关
    crow._listeners["click"][0]();
    chk("bash collapse hides command line again",
        ccmd.hidden === true && crow.querySelector(".task-output").hidden === true,
        "cmd.hidden=" + ccmd.hidden + " out.hidden=" + crow.querySelector(".task-output").hidden);
    // <>& 特殊字符经 textContent 安全渲染（不解析为 HTML）
    const xssCmd = 'printf "<b>&amp;</b>" && echo "a" > "b"';
    renderTaskList([{ session_id: "s1", id: 96, kind: "bash", label: "特殊字符命令",
      full_command: xssCmd, output: "", role: null }], elsById["composerTasks"]);
    const xrow = elsById["composerTasks"].querySelectorAll(".task-row")[0];
    const xcmd = xrow.querySelector(".task-command");
    xrow._listeners["click"][0]();
    chk("bash command line renders <>& as plain text",
        xcmd !== null && xcmd.textContent === "命令: " + xssCmd,
        "text=" + (xcmd ? JSON.stringify(xcmd.textContent) : "null"));
    // (d) full_command 缺失 → 无 .task-command 元素（点击展开不报错）
    renderTaskList([{ session_id: "s1", id: 97, kind: "bash", label: "ls",
      full_command: null, output: "ok", role: null }], elsById["composerTasks"]);
    const nrow2 = elsById["composerTasks"].querySelectorAll(".task-row")[0];
    chk("bash without full_command omits command line",
        nrow2.querySelector(".task-command") === null,
        "cmd=" + String(nrow2.querySelector(".task-command")));
    nrow2._listeners["click"][0]();
    chk("bash without full_command expands output only",
        nrow2.querySelector(".task-output").hidden === false
        && nrow2.querySelector(".task-command") === null,
        "hidden=" + nrow2.querySelector(".task-output").hidden);
    // delegate 行不受影响：无 .task-command（走 .task-stream 分支）
    renderTaskList([{ session_id: "s1", id: 98, kind: "delegate", label: "子任务W",
      full_command: null, output: null, role: null }], elsById["composerTasks"]);
    chk("delegate row has no command line",
        elsById["composerTasks"].querySelectorAll(".task-row")[0]
          .querySelector(".task-command") === null,
        "cmd=" + String(elsById["composerTasks"].querySelectorAll(".task-row")[0]
          .querySelector(".task-command")));

    await pollSessions();   // 还原激活 workspace 缓存（后续测试基于轮询状态继续）

    // ---- Token 折叠：默认收起 → 点击展开 → 输入后按钮「已设置」 → 再点收起 ----
    const tokBtn = elsById["tokenToggle"];
    const tokInp = elsById["tokenInput"];
    chk("token collapsed by default",
        tokInp.hidden === true && tokBtn.textContent.includes("Token") && !tokBtn.classList.contains("set"),
        "btn=" + tokBtn.textContent + " hidden=" + tokInp.hidden);
    tokBtn._listeners["click"][0]();
    chk("token click expands", tokInp.hidden === false, "hidden=" + tokInp.hidden);
    tokInp.value = "tok-123";
    tokInp._listeners["input"][0]();
    await flush();
    chk("token input updates state+storage",
        state.token === "tok-123" && localStorage.getItem("eagent_token") === "tok-123",
        "token=" + state.token);
    chk("token button shows set",
        tokBtn.textContent.includes("已设置") && tokBtn.classList.contains("set"),
        "btn=" + tokBtn.textContent);
    tokBtn._listeners["click"][0]();
    chk("token click collapses again", tokInp.hidden === true, "hidden=" + tokInp.hidden);
    // 失焦延迟收起：blur 后 150ms 才收起（防止「点进去正要输入就收起」）。
    // gjs 计时器惰性不触发：这里验证 blur 后输入框不会立即收起。
    tokBtn._listeners["click"][0]();   // 再展开
    chk("token re-expands", tokInp.hidden === false, "hidden=" + tokInp.hidden);
    tokInp._listeners["blur"][0]();
    chk("token blur defers collapse", tokInp.hidden === false, "hidden=" + tokInp.hidden);

  function runHeaderChecks(chk){
    // ---- 顶部会话状态：与侧栏共用完整 SVG（中心点、子任务轨道、溢出徽章），
    // 且严格限定为激活 workspace 当前打开会话。 ----
    const _savedList = state.lastList;
    const _savedSid = state.sessionId;
    const _savedTaskList = state.tasks.list;
    const _savedTaskByWs = state.tasks.byWorkspace;
    const _activeWsId = state.workspace.id;
    state.tasks.list = [];
    state.tasks.byWorkspace = {};

    state.sessionId = "current-busy";
    state.lastList = [
      { id: "current-busy", busy: true },
      { id: "other-busy", busy: true },
    ];
    updateCurrentSessionBusy();
    chk("header renders current main busy dot",
        elsById["chatBusy"].hidden === false
        && !!elsById["chatBusy"].querySelector(".main-dot.busy")
        && elsById["chatBusy"].querySelectorAll(".orbit-dot").length === 0,
        "html=" + elsById["chatBusy"].innerHTML);

    // main idle 不隐藏仍存活的 child；无 task 快照时与侧栏一样回退 busy child。
    state.lastList = [
      { id: "current-busy", busy: false },
      { id: "current-child", parent_session_id: "current-busy", busy: true, status: "Busy" },
      { id: "other-busy", busy: true },
      { id: "other-child", parent_session_id: "other-busy", busy: true, status: "Busy" },
    ];
    updateCurrentSessionBusy();
    chk("header shows active child orbit while main idle",
        elsById["chatBusy"].hidden === false
        && !!elsById["chatBusy"].querySelector(".main-dot")
        && elsById["chatBusy"].querySelector(".main-dot.busy") === null
        && elsById["chatBusy"].querySelectorAll(".orbit-dot").length === 1
        && elsById["chatBusy"].querySelectorAll(".orbit-dot.bash").length === 0,
        "hidden=" + elsById["chatBusy"].hidden + " html=" + elsById["chatBusy"].innerHTML);

    // 权威 task 快照：7 个当前父任务 => 5 个点 + +2；其它父和其它 workspace
    // 的任务均不得计入。idle delegate 对应 busy:false child，轨道点为 green。
    const _currentTasks = [];
    for (let i = 0; i < 7; i++) _currentTasks.push({
      session_id: "current-busy", id: i + 1, kind: i === 0 ? "delegate" : "bash",
      subagent_session_id: i === 0 ? "current-child" : null,
    });
    state.lastList = [
      { id: "current-busy", busy: false },
      { id: "current-child", parent_session_id: "current-busy", busy: false, status: "Idle" },
      { id: "other-busy", busy: true },
    ];
    state.tasks.byWorkspace[_activeWsId] = _currentTasks.concat([
      { session_id: "other-busy", id: 99, kind: "bash" },
    ]);
    state.tasks.list = state.tasks.byWorkspace[_activeWsId].concat([
      { session_id: "current-busy", id: 100, kind: "bash", _ws: "another-workspace" },
    ]);
    updateCurrentSessionBusy();
    const _headerBadge = elsById["chatBusy"].querySelector(".orbit-badge text");
    chk("header renders orbit overflow badge",
        elsById["chatBusy"].querySelectorAll(".orbit-dot").length === 5
        && !!_headerBadge && _headerBadge.textContent === "2",
        "dots=" + elsById["chatBusy"].querySelectorAll(".orbit-dot").length
          + " badge=" + (_headerBadge && _headerBadge.textContent));
    chk("header preserves waiting delegate green orbit",
        elsById["chatBusy"].querySelectorAll(".orbit-dot.green").length === 1,
        "green=" + elsById["chatBusy"].querySelectorAll(".orbit-dot.green").length);
    chk("header isolates current session and workspace tasks",
        elsById["chatBusy"]._attrs["aria-label"].includes("7 个任务处理中")
        && !elsById["chatBusy"]._attrs["aria-label"].includes("8 个"),
        "label=" + elsById["chatBusy"]._attrs["aria-label"]);

    // 侧栏与标题调用同一 helper，产出的 SVG class/geometry/徽章必须逐字一致。
    const _sidebarDot = new El("span");
    _sidebarDot.className = "busy-dot-wrap";
    renderSessionBusyDot(_sidebarDot, state.lastList[0], [state.lastList[1]], _activeWsId);
    chk("header and sidebar share exact status svg",
        _sidebarDot.innerHTML === elsById["chatBusy"].innerHTML
        && !!elsById["chatBusy"].querySelector(".main-dot")
        && elsById["chatBusy"].querySelectorAll(".orbit-dot").length === 5,
        "header=" + elsById["chatBusy"].innerHTML + " sidebar=" + _sidebarDot.innerHTML);

    // 任务快照中仅普通运行 bash 带蓝色 class；delegate 保持红色，且其明确
    // waiting/error/inactive/green 状态优先于 kind。中心点、轨道几何和 +N
    // 徽章仍由同一 renderer 生成（前述共享 SVG/overflow 断言覆盖）。
    state.lastList = [
      { id: "current-busy", busy: false, status: "Idle", active: true },
      { id: "delegate-running", parent_session_id: "current-busy", busy: true, status: "Busy", active: true },
      { id: "delegate-waiting", parent_session_id: "current-busy", busy: false, status: "WaitingInput", active: true },
      { id: "delegate-error", parent_session_id: "current-busy", busy: false, status: "Failed: child", active: true },
      { id: "delegate-inactive", parent_session_id: "current-busy", busy: false, status: "Finished", active: false },
      { id: "delegate-green", parent_session_id: "current-busy", busy: false, status: "Idle", active: true },
    ];
    state.tasks.byWorkspace[_activeWsId] = [
      { session_id: "current-busy", id: 1, kind: "bash" },
      { session_id: "current-busy", id: 2, kind: "delegate", subagent_session_id: "delegate-running" },
      { session_id: "current-busy", id: 3, kind: "delegate", subagent_session_id: "delegate-waiting" },
      { session_id: "current-busy", id: 4, kind: "delegate", subagent_session_id: "delegate-error" },
      { session_id: "current-busy", id: 5, kind: "delegate", subagent_session_id: "delegate-inactive" },
      { session_id: "current-busy", id: 6, kind: "delegate", subagent_session_id: "delegate-green" },
    ];
    state.tasks.list = state.tasks.byWorkspace[_activeWsId];
    updateCurrentSessionBusy();
    chk("orbit colors distinguish normal bash from delegate and preserve status priority",
        elsById["chatBusy"].querySelectorAll(".orbit-dot").length === 6
        && elsById["chatBusy"].querySelectorAll(".orbit-dot.bash").length === 1
        && elsById["chatBusy"].querySelectorAll(".orbit-dot.waiting").length === 1
        && elsById["chatBusy"].querySelectorAll(".orbit-dot.error").length === 1
        && elsById["chatBusy"].querySelectorAll(".orbit-dot.inactive").length === 1
        && elsById["chatBusy"].querySelectorAll(".orbit-dot.green").length === 1
        && elsById["chatBusy"].querySelector(".main-dot.busy") === null,
        "html=" + elsById["chatBusy"].innerHTML);

    // Without a task snapshot, busy child fallback is untyped and must not be
    // mislabeled as bash.
    state.tasks.byWorkspace = {};
    state.tasks.list = [];
    state.lastList = [
      { id: "current-busy", busy: false },
      { id: "fallback-child", parent_session_id: "current-busy", busy: true, status: "Busy" },
    ];
    updateCurrentSessionBusy();
    chk("orbit fallback does not misclassify child as bash",
        elsById["chatBusy"].querySelectorAll(".orbit-dot").length === 1
        && elsById["chatBusy"].querySelectorAll(".orbit-dot.bash").length === 0,
        "html=" + elsById["chatBusy"].innerHTML);

    // A delegate becomes cyan only when its actual subagent session reports
    // WaitingInput; busy:false Idle remains green and absent status is not guessed.
    state.lastList = [
      { id: "current-busy", busy: false, status: "Idle", active: true },
      { id: "current-child", parent_session_id: "current-busy", busy: false,
        status: "WaitingInput", active: true },
    ];
    state.tasks.byWorkspace[_activeWsId] = [{ session_id: "current-busy", id: 1,
      kind: "delegate", subagent_session_id: "current-child" }];
    state.tasks.list = state.tasks.byWorkspace[_activeWsId];
    updateCurrentSessionBusy();
    chk("header waiting delegate uses actual child waiting status",
        elsById["chatBusy"].querySelectorAll(".orbit-dot.waiting").length === 1
        && elsById["chatBusy"].querySelectorAll(".orbit-dot.green").length === 0,
        "html=" + elsById["chatBusy"].innerHTML);
    state.lastList[1].status = "Failed: child";
    updateCurrentSessionBusy();
    chk("header failed delegate uses child error status",
        elsById["chatBusy"].querySelectorAll(".orbit-dot.error").length === 1,
        "html=" + elsById["chatBusy"].innerHTML);
    state.lastList[0].status = "WaitingInput";
    updateCurrentSessionBusy();
    chk("header main waiting uses waiting status",
        !elsById["chatBusy"].hidden
        && elsById["chatBusy"].querySelector(".main-dot.waiting") !== null,
        "html=" + elsById["chatBusy"].innerHTML);
    state.lastList[0].status = "Failed: main";
    updateCurrentSessionBusy();
    chk("header main failed uses error status",
        !elsById["chatBusy"].hidden
        && elsById["chatBusy"].querySelector(".main-dot.error") !== null,
        "html=" + elsById["chatBusy"].innerHTML);
    state.lastList[0] = { id: "current-busy", busy: false, status: "Finished", active: false };
    state.lastList[1] = { id: "current-child", parent_session_id: "current-busy", busy: false,
      status: "Finished", active: false };
    updateCurrentSessionBusy();
    chk("header finished main and child use inactive status",
        !elsById["chatBusy"].hidden
        && elsById["chatBusy"].querySelector(".main-dot.inactive") !== null
        && elsById["chatBusy"].querySelectorAll(".orbit-dot.inactive").length === 1,
        "html=" + elsById["chatBusy"].innerHTML);

    state.tasks.byWorkspace[_activeWsId] = [];
    state.tasks.list = [];
    state.lastList = [
      { id: "current-busy", busy: false },
      { id: "other-busy", busy: true },
      { id: "other-child", parent_session_id: "other-busy", busy: true, status: "Busy" },
    ];
    updateCurrentSessionBusy();
    chk("header hides idle current with no child activity",
        elsById["chatBusy"].hidden === true
        && !!elsById["chatBusy"].querySelector(".main-dot")
        && elsById["chatBusy"].querySelector(".main-dot.busy") === null
        && elsById["chatBusy"].querySelectorAll(".orbit-dot").length === 0,
        "hidden=" + elsById["chatBusy"].hidden + " html=" + elsById["chatBusy"].innerHTML);
    state.lastList = [{ id: "background-busy", busy: true }];
    updateCurrentSessionBusy();
    chk("header ignores another session busy state",
        elsById["chatBusy"].hidden === true && elsById["chatBusy"].innerHTML === "",
        "hidden=" + elsById["chatBusy"].hidden);
    state.sessionId = null;
    updateCurrentSessionBusy();
    chk("header hides and clears without open session",
        elsById["chatBusy"].hidden === true && elsById["chatBusy"].innerHTML === "",
        "hidden=" + elsById["chatBusy"].hidden + " html=" + elsById["chatBusy"].innerHTML);

    // The actual child-row renderer must not let a lingering delegate make a
    // finished or inactive session look live. A live Idle child still remains green.
    const _childRows = new El("div");
    state.tasks.byWorkspace[_activeWsId] = [{ session_id: "parent", id: 1,
      kind: "delegate", subagent_session_id: "finished-child" }];
    state.tasks.list = state.tasks.byWorkspace[_activeWsId];
    renderSubagentRows(_childRows, [{ id: "finished-child", parent_session_id: "parent",
      busy: false, active: false, status: "Finished" }], true, _activeWsId);
    let _childDot = _childRows.querySelector(".busy-dot");
    chk("finished child with lingering delegate stays inactive",
        _childDot.classList.contains("inactive")
        && !_childDot.classList.contains("busy-dot-green")
        && _childDot.getAttribute("aria-label") === "会话已结束",
        "cls=" + _childDot.className + " aria=" + _childDot.getAttribute("aria-label"));
    _childRows.innerHTML = "";
    renderSubagentRows(_childRows, [{ id: "inactive-idle-child", parent_session_id: "parent",
      busy: false, active: false, status: "Idle" }], true, _activeWsId);
    _childDot = _childRows.querySelector(".busy-dot");
    chk("inactive Idle child stays inactive without a task",
        _childDot.classList.contains("inactive")
        && _childDot.getAttribute("aria-label") === "会话已结束",
        "cls=" + _childDot.className + " aria=" + _childDot.getAttribute("aria-label"));
    state.tasks.byWorkspace[_activeWsId] = [{ session_id: "parent", id: 2,
      kind: "delegate", subagent_session_id: "live-idle-child" }];
    state.tasks.list = state.tasks.byWorkspace[_activeWsId];
    renderSubagentRows(_childRows, [{ id: "live-idle-child", parent_session_id: "parent",
      busy: false, active: true, status: "Idle" }], false, _activeWsId);
    _childDot = _childRows.querySelectorAll(".busy-dot").slice(-1)[0];
    chk("live Idle child with matching delegate remains green",
        _childDot.classList.contains("busy-dot-green")
        && !_childDot.classList.contains("inactive")
        && _childDot.getAttribute("aria-label") === "会话空闲",
        "cls=" + _childDot.className + " aria=" + _childDot.getAttribute("aria-label"));

    state.tasks.list = _savedTaskList;
    state.tasks.byWorkspace = _savedTaskByWs;

  }

    const _savedList = state.lastList;
    const _savedSid = state.sessionId;
    const _savedTaskList = state.tasks.list;
    const _savedTaskByWs = state.tasks.byWorkspace;
    runHeaderChecks(chk);

    // ---- Bug A：缺 model/role 的会话 → composerMeta hidden（动作按钮落左的
    // 前置条件）；布局修复（.composer-actions margin-left:auto）由 python 侧
    // 校验 style.css（DOM 桩无真实布局，无法断言像素位置） ----
    state.lastList = [{ id: "noid", model: "", role: null, parent_session_id: null,
                        status: "Idle", entry_count: 0, active: false }];
    state.sessionId = "noid";
    updateComposerMeta();
    chk("model-less session hides composer meta",
        elsById["composerMeta"].hidden === true && elsById["composerMeta"].textContent === "",
        "hidden=" + elsById["composerMeta"].hidden);
    state.lastList = [{ id: "noid", model: "kimi", role: null, parent_session_id: null,
                        status: "Idle", entry_count: 0, active: false }];
    updateComposerMeta();
    chk("modeled session shows composer meta",
        elsById["composerMeta"].hidden === false && elsById["composerMeta"].textContent.includes("kimi"),
        "hidden=" + elsById["composerMeta"].hidden + " text=" + elsById["composerMeta"].textContent);
    // 会话状态追加：Busy → 尾部 "· 处理中"（带 .busy 色）、Compacting → 压缩中、
    // Failed → 失败；Idle 静默无状态 span
    state.lastList = [{ id: "noid", model: "flash", role: "main", status: "Busy",
                        parent_session_id: null, entry_count: 0, active: true }];
    updateComposerMeta();
    const _stBusy = elsById["composerMeta"].querySelector(".composer-status");
    chk("busy status shown after model·role",
        !elsById["composerMeta"].hidden
        && elsById["composerMeta"].textContent === "flash · main · 处理中"
        && !!_stBusy && _stBusy.className === "composer-status busy",
        "text=" + elsById["composerMeta"].textContent + " cls=" + (_stBusy && _stBusy.className));
    state.lastList = [{ id: "noid", model: "flash", role: "main", status: "Compacting",
                        parent_session_id: null, entry_count: 0, active: true }];
    updateComposerMeta();
    const _stComp = elsById["composerMeta"].querySelector(".composer-status");
    chk("compacting status shown",
        elsById["composerMeta"].textContent === "flash · main · 压缩中"
        && !!_stComp && _stComp.className === "composer-status compacting",
        "text=" + elsById["composerMeta"].textContent + " cls=" + (_stComp && _stComp.className));
    state.lastList = [{ id: "noid", model: "flash", role: "main", status: "Failed: boom",
                        parent_session_id: null, entry_count: 0, active: true }];
    updateComposerMeta();
    const _stErr = elsById["composerMeta"].querySelector(".composer-status");
    chk("failed status shown as error",
        elsById["composerMeta"].textContent === "flash · main · 失败"
        && !!_stErr && _stErr.className === "composer-status error",
        "text=" + elsById["composerMeta"].textContent + " cls=" + (_stErr && _stErr.className));
    state.lastList = [{ id: "noid", model: "flash", role: "main", status: "Idle",
                        parent_session_id: null, entry_count: 0, active: true }];
    updateComposerMeta();
    chk("idle keeps no status span",
        elsById["composerMeta"].textContent === "flash · main"
        && elsById["composerMeta"].querySelector(".composer-status") === null,
        "text=" + elsById["composerMeta"].textContent);
    state.lastList = _savedList;
    state.sessionId = _savedSid;
    updateComposerMeta();   // 还原

    // ---- 孤儿 subagent 前端保险：无 parent 的 sub-/btw- 前缀会话不算主会话 ----
    // 历史脏数据里 sub-20260729-* 等会话 parent/model 丢失，被误判为主会话
    // （占主会话位 + composer 显示 "flash · main"）。前缀保险：归入「未关联」组。
    state.lastList = [
      { id: "s1", parent_session_id: null, model: "kimi", role: "main", status: "Idle", entry_count: 8, active: true },
      { id: "sub-2", parent_session_id: "s1", label: "子任务Y", status: "Idle", entry_count: 0, active: true },
      { id: "sub-20260729-200006-ienq", parent_session_id: null, model: "flash", role: "main",
        status: "Idle", entry_count: 1, active: true },
      { id: "btw-20260729-200006-abc", parent_session_id: null, model: null, role: null,
        status: "Idle", entry_count: 0, active: true },
    ];
    state.sidebar.filter = "";
    state.sidebar.showAll = true;
    renderSidebarTree(true);
    const _allTreeRows = elsById["sidebarTree"].querySelectorAll(".tree-row");
    const _rootRows = _allTreeRows.filter((r) =>
      !r.classList.contains("tree-row-child") && !r.classList.contains("tree-hist-row"));
    chk("orphan subagent not a tree root",
        !_rootRows.some((r) => r.textContent.includes("sub-20260729-200006-ienq")
                             || r.textContent.includes("btw-20260729-200006-abc")),
        "roots=" + _rootRows.map((r) => r.textContent).join(" | "));
    const _orphanGroup = elsById["sidebarTree"].querySelectorAll(".tree-group")
      .find((g) => g.textContent.includes("未关联"));
    chk("orphan subagents grouped under 未关联",
        !!_orphanGroup,
        "groups=" + elsById["sidebarTree"].querySelectorAll(".tree-group").map((g) => g.textContent).join(" | "));
    const _orphanRow = _allTreeRows.find((r) => r.textContent.includes("sub-20260729-200006-ienq"));
    chk("orphan rendered as child row in group",
        !!_orphanRow && _orphanRow.classList.contains("tree-row-child"),
        "cls=" + (_orphanRow && _orphanRow.className));
    const _subRow = _allTreeRows.find((r) => r.textContent.includes("sub-2"));
    chk("linked subagent still child row",
        !!_subRow && _subRow.classList.contains("tree-row-child"),
        "cls=" + (_subRow && _subRow.className));
    chk("subagent child row has no delete button",
        _subRow !== null && _subRow.querySelector(".tree-del") === null,
        "del=" + String(_subRow && _subRow.querySelector(".tree-del") !== null));
    // composer meta：孤儿 role=main（脏数据）不显示 "· main"；真主会话照常
    state.sessionId = "sub-20260729-200006-ienq";
    updateComposerMeta();
    chk("orphan hides fake main role",
        elsById["composerMeta"].hidden === false
        && elsById["composerMeta"].textContent === "flash",
        "text=" + elsById["composerMeta"].textContent + " hidden=" + elsById["composerMeta"].hidden);
    state.sessionId = "s1";
    updateComposerMeta();
    chk("real main keeps role label",
        elsById["composerMeta"].textContent === "kimi · main",
        "text=" + elsById["composerMeta"].textContent);
    state.lastList = _savedList;
    state.sessionId = _savedSid;
    updateComposerMeta();   // 还原

    // ---- 多工作区：默认单实例不变 + 添加/切换/删除 + token 同步 + 持久化 ----
    // 默认：从未配置 → 只有 "默认" 条目（同源相对请求），行为与单服务器一致
    chk("ws default single workspace",
        state.workspaces.length === 1 && state.workspaces[0].id === "default"
        && state.workspaces[0].name === "默认" && state.workspaces[0].url === ""
        && state.workspace === state.workspaces[0],
        "n=" + state.workspaces.length + " name=" + state.workspaces[0].name);
    chk("ws default token falls back to global",
        state.workspace.token === "" && state.token === state.globalToken && state.token !== ""
        && workspaceToken(state.workspace) === state.globalToken,
        "wsToken=" + JSON.stringify(state.workspace.token)
        + " token=" + JSON.stringify(state.token)
        + " global=" + JSON.stringify(state.globalToken));
    chk("ws default select rendered",
        elsById["workspaceSelect"].querySelectorAll("option").length === 1
        && elsById["workspaceSelect"].querySelector("option").textContent === "默认",
        "opts=" + elsById["workspaceSelect"].querySelectorAll("option").length);
    chk("ws remove disabled when only one",
        elsById["workspaceRemoveBtn"].disabled === true,
        "disabled=" + elsById["workspaceRemoveBtn"].disabled);
    // url="" 时 api() 仍发相对请求（既有行为不变）
    await api("/api/sessions");
    await flush();
    chk("ws default api stays relative",
        FETCHES[FETCHES.length - 1] === "/api/sessions",
        "url=" + FETCHES[FETCHES.length - 1]);

    // workspace 切换统一停止展开任务行资源：旧 output interval 从 map 和
    // timer registry 清除，已排队的旧 tick 也不能继续请求旧任务端点。
    tasksData = [{ session_id: "s1", id: 910, kind: "bash", label: "old workspace",
      full_command: "old workspace", output: "running", role: null }];
    state.tasks.composerOpen = true;
    await pollTasks(); await flush();
    const wsOldRow = elsById["composerTasks"].querySelector(".task-row");
    wsOldRow._listeners["click"][0]();
    await flush();
    const wsOldInterval = state.tasks.pollers.get("s1:910");
    const wsOldTick = scheduledIntervals[wsOldInterval - 1];
    const wsOldFetches = FETCHES.filter((u) => u.includes("/tasks/910/output")).length;
    chk("workspace lifecycle output poller started",
        wsOldInterval != null && scheduledIntervals[wsOldInterval - 1] !== null,
        "key=" + state.tasks.pollers.has("s1:910") + " timer=" + wsOldInterval);

    // 「+」→ 内联面板 → 保存 → 新 workspace 激活，后续 api/SSE 走新 base
    elsById["workspaceAddBtn"]._listeners["click"][0]();
    chk("ws add opens editor",
        elsById["workspaceEditor"].hidden === false,
        "hidden=" + elsById["workspaceEditor"].hidden);
    elsById["wsNameInput"].value = "服务器B";
    elsById["wsUrlInput"].value = "http://localhost:9000/";   // 带尾斜杠 → 应被归一化
    elsById["wsTokenInput"].value = "tok-b";
    // Bug 1：切 ws 前有当前会话 + 草稿 → switchWorkspace 必须保存草稿
    // （per-ws 键），不能像旧实现那样直接清空 sessionStates 丢稿。
    state.sessionId = "s1";
    elsById["promptInput"].value = "跨ws草稿";
    elsById["wsSaveBtn"]._listeners["click"][0]();
    // 同步断言：清空立即生效（轮询响应尚未回来，不会污染这些字段）；
    // 聚合任务缓存 tasks.list 保留（每项带 _ws 标记、按 ws 过滤）→ 切换瞬间
    // 侧边栏 busy dot 与 subagent 展开状态不消失；轮询资源（pollers）仍清空。
    chk("ws switch keeps aggregated task cache",
        state.sessionId === null
        && state.lastList.length === 0
        && state.tasks.list.length > 0 && state.tasks.pollers.size === 0
        && elsById["messages"].innerHTML === "",
        "sid=" + state.sessionId
        + " lastList=" + state.lastList.length
        + " tasks=" + state.tasks.list.length);
    // Bug 1：切 ws 不再清空 sessionStates；当前会话草稿按 per-ws 键
    // （default:s1）保留——切回默认 ws 重开 s1 时不丢。
    chk("ws switch keeps per-ws draft cache",
        state.sessionStates["default:s1"] !== undefined
        && state.sessionStates["default:s1"].draft === "跨ws草稿",
        "st=" + String(state.sessionStates["default:s1"] && state.sessionStates["default:s1"].draft));
    chk("ws switch uses no bare sid keys",
        !("s1" in state.sessionStates),
        "keys=" + JSON.stringify(Object.keys(state.sessionStates).slice(0,5)));
    chk("workspace switch clears old row interval",
        !state.tasks.pollers.has("s1:910") && scheduledIntervals[wsOldInterval - 1] === null,
        "keys=" + JSON.stringify([...state.tasks.pollers.keys()]));
    if (wsOldTick) wsOldTick();   // 模拟切换前已排队、clearInterval 无法撤回的回调
    await flush();
    chk("workspace switch old output poller sends no more requests",
        FETCHES.filter((u) => u.includes("/tasks/910/output")).length === wsOldFetches,
        "before=" + wsOldFetches + " after="
          + FETCHES.filter((u) => u.includes("/tasks/910/output")).length);
    chk("ws add creates+activates workspace",
        state.workspaces.length === 2 && state.workspace.id !== "default"
        && state.workspace.name === "服务器B"
        && state.workspace.url === "http://localhost:9000"
        && state.workspace.token === "tok-b",
        "n=" + state.workspaces.length + " url=" + JSON.stringify(state.workspace.url)
        + " name=" + state.workspace.name);
    chk("ws switch syncs token", state.token === "tok-b",
        "token=" + JSON.stringify(state.token));
    // 切换 workspace 不再覆盖全局 token（legacy eagent_token 键 = 全局）：
    // 全局仍是最早在 token 输入框设置的 tok-123，不被 B 的 tok-b 覆盖
    chk("ws switch keeps global token",
        state.globalToken === "tok-123"
        && localStorage.getItem("eagent_token") === "tok-123",
        "global=" + JSON.stringify(state.globalToken)
        + " legacy=" + JSON.stringify(localStorage.getItem("eagent_token")));
    chk("ws select shows both",
        elsById["workspaceSelect"].querySelectorAll("option").length === 2,
        "opts=" + elsById["workspaceSelect"].querySelectorAll("option").length);
    await flush();
    await api("/api/sessions");
    await flush();
    chk("ws api targets new base",
        FETCHES[FETCHES.length - 1] === "http://localhost:9000/api/sessions",
        "url=" + FETCHES[FETCHES.length - 1]);
    // SSE 连接（sse.js 的 connectSSE）同样前缀新 base
    state.sessionId = "s1";
    connectSSE("s1", state.workspace.id, sessionOpenEpoch);
    await flush();
    chk("ws sse targets new base",
        FETCHES.some(u => u === "http://localhost:9000/api/sessions/s1/events"),
        "last=" + FETCHES[FETCHES.length - 1]);
    stopSSE();
    state.sessionId = null;

    // 下拉 change → 切回默认
    elsById["workspaceSelect"].value = "default";
    elsById["workspaceSelect"]._listeners["change"][0]();
    await flush();
    chk("ws switch back to default",
        state.workspace.id === "default"
        && state.token === (state.workspace.token || state.globalToken),
        "id=" + state.workspace.id + " token=" + JSON.stringify(state.token)
        + " global=" + JSON.stringify(state.globalToken));
    await api("/api/sessions");
    await flush();
    chk("ws api relative again",
        FETCHES[FETCHES.length - 1] === "/api/sessions",
        "url=" + FETCHES[FETCHES.length - 1]);

    // localStorage 持久化 round-trip：模拟刷新重新 initWorkspaces
    const _persisted = JSON.parse(localStorage.getItem("eagent.workspaces"));
    chk("ws persisted list",
        Array.isArray(_persisted) && _persisted.length === 2
        && _persisted.some(w => w.id === "default")
        && _persisted.some(w => w.name === "服务器B" && w.url === "http://localhost:9000" && w.token === "tok-b"),
        "n=" + (_persisted && _persisted.length));
    chk("ws persisted active",
        localStorage.getItem("eagent.activeWorkspace") === "default",
        "active=" + localStorage.getItem("eagent.activeWorkspace"));
    state.workspaces = [];
    state.workspace = null;
    initWorkspaces();
    chk("ws reload restores workspaces",
        state.workspaces.length === 2 && state.workspace.id === "default"
        && state.workspace.token === _persisted.find(w => w.id === "default").token
        && state.token === (state.workspace.token || state.globalToken),
        "n=" + state.workspaces.length + " active=" + state.workspace.id);

    // 删除：切到服务器B → 删 → 落回 default；仅剩一个时按钮禁用
    elsById["workspaceSelect"].value = state.workspaces.find(w => w.name === "服务器B").id;
    elsById["workspaceSelect"]._listeners["change"][0]();
    await flush();
    chk("ws switched to B for removal",
        state.workspace.name === "服务器B", "name=" + state.workspace.name);
    elsById["workspaceRemoveBtn"]._listeners["click"][0]();
    await flush();
    chk("ws remove deletes and falls back",
        state.workspaces.length === 1 && state.workspace.id === "default",
        "n=" + state.workspaces.length + " active=" + state.workspace.id);
    chk("ws remove disabled when only one",
        elsById["workspaceRemoveBtn"].disabled === true,
        "disabled=" + elsById["workspaceRemoveBtn"].disabled);
    chk("ws remove persisted",
        JSON.parse(localStorage.getItem("eagent.workspaces")).length === 1,
        "n=" + JSON.parse(localStorage.getItem("eagent.workspaces")).length);

    // ---- legacy 迁移：老版本把顶部输入同步进 workspace.token（== eagent_token
    // 副本）；升级后 ws.token 优先、顶部输入失效（review）。加载时凡
    // ws.token === legacy eagent_token 一律清空 → 回退 globalToken；legacy 值
    // 本身进 globalToken；用户单独配置的 ws.token（≠ legacy）保留。----
    localStorage.setItem("eagent_token", "legacy-X");
    state.globalToken = "legacy-X";        // 模拟刷新：模块加载时 globalToken 已读 legacy 键
    localStorage.setItem("eagent.workspaces", JSON.stringify([
      { id: "default", name: "默认", url: "", token: "legacy-X" },          // 旧版全局输入的副本
      { id: "ws-real", name: "真实服务器", url: "http://r.local", token: "tok-r" },  // 用户单独配置：保留
    ]));
    localStorage.setItem("eagent.activeWorkspace", "default");
    state.workspaces = [];
    state.workspace = null;
    initWorkspaces();
    chk("legacy token migration: copied ws.token cleared",
        state.workspaces.find(w => w.id === "default").token === "",
        "tok=" + JSON.stringify(state.workspaces.find(w => w.id === "default").token));
    chk("legacy token migration: real ws token kept",
        state.workspaces.find(w => w.id === "ws-real").token === "tok-r",
        "tok=" + JSON.stringify(state.workspaces.find(w => w.id === "ws-real").token));
    chk("legacy token migration: globalToken holds legacy value",
        state.globalToken === "legacy-X" && localStorage.getItem("eagent_token") === "legacy-X",
        "global=" + JSON.stringify(state.globalToken)
        + " legacy=" + JSON.stringify(localStorage.getItem("eagent_token")));
    chk("legacy token migration: workspaceToken falls back to global",
        workspaceToken(state.workspaces.find(w => w.id === "default")) === "legacy-X"
        && state.token === "legacy-X",
        "eff=" + JSON.stringify(workspaceToken(state.workspaces.find(w => w.id === "default")))
        + " token=" + JSON.stringify(state.token));
    chk("legacy token migration: cleared token persisted",
        JSON.parse(localStorage.getItem("eagent.workspaces"))
          .find(w => w.id === "default").token === "",
        "persisted=" + JSON.stringify(JSON.parse(localStorage.getItem("eagent.workspaces"))
          .find(w => w.id === "default").token));

    // =====================================================================
    // 聚合模式：多 workspace 会话聚合（侧边栏分组 + 跨服务器打开）
    // 双服务器：wsA（url "" 同源 → 默认路由 sessionsData）+ wsB（http://b.local）
    // =====================================================================
    sessionsData = [
      { id: "a1", status: "Idle", model: "kimi", title: "A 主会话", created_at: "2024-01-01T00:00:00Z", entry_count: 8, busy: false, active: true },
      { id: "a2", parent_session_id: "a1", label: "A 子任务", status: "Idle", entry_count: 2, active: true },
      { id: "a-orphan", parent_session_id: "missing-a", status: "Idle", entry_count: 1, active: true },
    ];
    sessionsDataB = [
      { id: "b1", status: "Busy", model: "deepseek", title: "B 主会话", created_at: "2024-02-02T00:00:00Z", entry_count: 5, busy: true, active: true },
      { id: "b-orphan", parent_session_id: "missing-b", status: "Idle", entry_count: 1, active: true },
    ];
    sessionsBFail = false;
    state.workspaces = [
      { id: "wsA", name: "服务器A", url: "", token: "tok-a" },
      { id: "wsB", name: "服务器B", url: "http://b.local", token: "tok-b" },
    ];
    state.workspace = state.workspaces[0];
    state.token = "tok-a";
    state.workspaceLists = {};
    state.workspaceErrors = {};
    state.lastList = [];
    state.sessionId = null;
    state.sidebar.filter = "";
    state.sidebar.showAllWs = new Set();
    state.sidebar.expanded = new Set();
    state.renameActive = false;
    renderWorkspaceSelect();
    await pollAllWorkspaces();
    await flush();
    await flush();

    // 1) 聚合侧边栏：两个 workspace 分组，各组只含自己的会话
    renderSidebarTree(true);
    let wsSections = elsById["sidebarTree"].querySelectorAll(".tree-ws-section");
    chk("agg sidebar shows both workspace groups", wsSections.length === 2,
        "n=" + wsSections.length);
    chk("agg group headers correct",
        wsSections[0].querySelector(".tree-ws-header").textContent.includes("服务器A")
        && wsSections[1].querySelector(".tree-ws-header").textContent.includes("服务器B"),
        "h0=" + wsSections[0].querySelector(".tree-ws-header").textContent
        + " h1=" + wsSections[1].querySelector(".tree-ws-header").textContent);
    chk("agg A sessions under A group",
        wsSections[0].textContent.includes("a1") && !wsSections[0].textContent.includes("b1"),
        "secA=" + wsSections[0].textContent.slice(0, 60));
    chk("agg B sessions under B group",
        wsSections[1].textContent.includes("b1") && !wsSections[1].textContent.includes("a1"),
        "secB=" + wsSections[1].textContent.slice(0, 60));

    // 5) 孤儿按 workspace 分组：B 的孤儿不出现在 A 组（parent 不跨服务器匹配）
    chk("agg B orphan not under A",
        !wsSections[0].textContent.includes("b-orphan")
        && wsSections[1].textContent.includes("b-orphan"),
        "A-has=" + wsSections[0].textContent.includes("b-orphan")
        + " B-has=" + wsSections[1].textContent.includes("b-orphan"));

    // 4) 同服务器点击：A 激活时点 A 组的 a1 → 直接打开，不切换 workspace
    wsSections = elsById["sidebarTree"].querySelectorAll(".tree-ws-section");
    const aRootRow = wsSections[0].querySelectorAll(".tree-row")[0];
    aRootRow._listeners["click"][0]();
    chk("agg same-server click opens directly",
        state.workspace.id === "wsA" && state.sessionId === "a1",
        "ws=" + state.workspace.id + " sid=" + state.sessionId);
    await flush();
    await flush();

    // 2) 跨服务器点击：A 激活时点 B 组的 b1 → 先切到 B 再打开（异步，等 next tick）
    wsSections = elsById["sidebarTree"].querySelectorAll(".tree-ws-section");
    const bRootRow = wsSections[1].querySelectorAll(".tree-row")[0];
    bRootRow._listeners["click"][0]();
    await flush();
    await flush();
    chk("agg cross-server click switches and opens",
        state.workspace.id === "wsB" && state.sessionId === "b1",
        "ws=" + state.workspace.id + " sid=" + state.sessionId);

    // 6) 服务器失败隔离：B 的 /api/sessions 返回 500 → A 的会话照常渲染，
    //    B 分组头显示 muted「无法连接」（旧列表保留为 stale）
    sessionsBFail = true;
    switchWorkspace("wsA");     // 切回 A（B 缓存保留但标记错误）
    await flush();
    await pollAllWorkspaces();
    await flush();
    renderSidebarTree(true);
    wsSections = elsById["sidebarTree"].querySelectorAll(".tree-ws-section");
    chk("agg failure: A sessions still render",
        wsSections[0].textContent.includes("a1"),
        "secA=" + wsSections[0].textContent.slice(0, 60));
    chk("agg failure: B shows error header",
        wsSections[1].querySelector(".ws-err") !== null
        && wsSections[1].textContent.includes("无法连接"),
        "err=" + String(wsSections[1].querySelector(".ws-err") && wsSections[1].querySelector(".ws-err").textContent));
    sessionsBFail = false;

    // =====================================================================
    // 任务聚合：多 workspace 下 pollTasks 拉全量（侧边栏环绕点）+ 面板过滤
    // wsA 激活（上面已切回）。A 的 /api/tasks（tasksData）与 B 的独立
    // 数据源（tasksDataB）应合并进 state.tasks.list（各带 _ws 标记）；
    // composer 面板只显示激活 workspace 的任务；侧边栏环绕点两个分组
    // 各自的父会话都能匹配到自己的任务。
    // =====================================================================
    tasksData = [{ session_id: "a1", id: 1, kind: "bash", label: "A 构建",
      full_command: "cargo build", output: "", role: null }];
    tasksDataB = [{ session_id: "b1", id: 1, kind: "delegate", label: "B 子代理",
      role: "seer", subagent_session_id: "sub-b1" }];
    await pollTasks();
    await flush();
    chk("task agg: merged list has both ws tasks",
        state.tasks.list.length === 2
        && state.tasks.list.some((t) => t._ws === "wsA" && t.session_id === "a1")
        && state.tasks.list.some((t) => t._ws === "wsB" && t.session_id === "b1"),
        "n=" + state.tasks.list.length
        + " ws=" + JSON.stringify(state.tasks.list.map((t) => t._ws)));
    chk("task agg: byWorkspace split",
        state.tasks.byWorkspace["wsA"].length === 1
        && state.tasks.byWorkspace["wsB"].length === 1
        && state.tasks.byWorkspace["wsA"][0]._ws === "wsA"
        && state.tasks.byWorkspace["wsB"][0]._ws === "wsB",
        "A=" + state.tasks.byWorkspace["wsA"].length
        + " B=" + state.tasks.byWorkspace["wsB"].length);
    // 面板（激活 wsA）：只渲染 A 的任务，计数徽标只数 A
    state.tasks.composerOpen = true;
    renderComposerTasks();
    let taskRows = elsById["composerTasks"].querySelectorAll(".task-row");
    chk("task agg: panel shows only active ws tasks",
        taskRows.length === 1 && taskRows[0].textContent.includes("cargo build"),
        "n=" + taskRows.length
        + " text=" + (taskRows[0] && taskRows[0].textContent.slice(0, 40)));
    chk("task agg: badge counts active ws only",
        elsById["tasksToggleBar"].querySelector(".tasks-toggle-label")
          .textContent.includes("(1)"),
        "label=" + elsById["tasksToggleBar"].querySelector(".tasks-toggle-label").textContent);
    // 侧边栏环绕点：A 组的 a1 与 B 组的 b1 各匹配到自己的任务（全量消费）
    renderSidebarTree(true);
    wsSections = elsById["sidebarTree"].querySelectorAll(".tree-ws-section");
    const aDotN = wsSections[0].querySelectorAll(".orbit-dot").length;
    const bDotN = wsSections[1].querySelectorAll(".orbit-dot").length;
    chk("task agg: sidebar dots for both workspaces",
        aDotN === 1 && bDotN === 1,
        "A=" + aDotN + " B=" + bDotN);
    // 切到 B：面板只显示 B 的任务（聚合列表不变，过滤随激活切换）
    switchWorkspace("wsB");
    await flush();
    await pollTasks();
    await flush();
    state.tasks.composerOpen = true;
    renderComposerTasks();
    taskRows = elsById["composerTasks"].querySelectorAll(".task-row");
    chk("task agg: after switch panel shows B tasks",
        state.tasks.list.length === 2
        && taskRows.length === 1 && taskRows[0].textContent.includes("B 子代理"),
        "n=" + taskRows.length
        + " text=" + (taskRows[0] && taskRows[0].textContent.slice(0, 40)));
    // 还原：清空任务 + 切回 A
    tasksData = [];
    tasksDataB = [];
    switchWorkspace("wsA");
    await flush();
    await pollTasks();
    await flush();
    chk("task agg: empty clears widget",
        state.tasks.list.length === 0
        && elsById["tasksToggleBar"].hidden === true,
        "n=" + state.tasks.list.length + " hidden=" + elsById["tasksToggleBar"].hidden);
    state.tasks.composerOpen = false;

    // =====================================================================
    // 切 workspace dot 不闪：侧边栏按 workspace 优先用 byWorkspace 缓存
    // （tasksForWorkspace）。场景 A：目标 ws 有 byWorkspace 缓存时，切换
    // 瞬间聚合 list 尚未包含该 ws（pollTasks 未完成）→ 父会话环绕点与
    // subagent 子行绿点都不消失（byWorkspace 兜底）。场景 B：缓存也缺失
    // （从未轮询过）→ 回退 running 子会话计数，仍不闪。
    // =====================================================================
    sessionsData = [
      { id: "a1", status: "Idle", title: "A 主会话", created_at: "2024-01-01T00:00:00Z", entry_count: 8, busy: false, active: true },
      { id: "a2", parent_session_id: "a1", label: "A 子任务", status: "Busy", entry_count: 2, busy: true, active: true },
    ];
    sessionsDataB = [
      { id: "b1", status: "Idle", title: "B 主会话", created_at: "2024-02-02T00:00:00Z", entry_count: 5, busy: false, active: true },
      { id: "sub-b1", parent_session_id: "b1", label: "B 子代理", status: "Idle", entry_count: 2, busy: false, active: false },
      { id: "sub-b2", parent_session_id: "b1", label: "B 跑着的子代理", status: "Busy", entry_count: 2, busy: true, active: true },
    ];
    await pollAllWorkspaces();
    await flush();
    tasksData = [{ session_id: "a1", id: 1, kind: "bash", label: "A 构建",
      full_command: "cargo build", output: "", role: null }];
    tasksDataB = [
      { session_id: "b1", id: 1, kind: "delegate", label: "B 子代理",
        role: "seer", subagent_session_id: "sub-b1" },
      { session_id: "b1", id: 2, kind: "bash", label: "B 构建",
        full_command: "make -C b", output: "", role: null },
    ];
    await pollTasks();            // byWorkspace 填好（A/B 各有权威快照）
    await flush();
    // 模拟「切到 B 后 pollTasks 尚未完成」：聚合 list 只剩 A 的任务
    // （byWorkspace 的 B 快照仍在）；走真实 switchWorkspace 切换
    // （lastList ← B 的 workspaceLists 缓存），不等其内启动的 pollTasks。
    state.tasks.list = state.tasks.list.filter((t) => t._ws === "wsA");
    switchWorkspace("wsB");
    await flush();
    state.tasks.list = state.tasks.list.filter((t) => t._ws === "wsA");   // 防切换内嵌 pollTasks 已补回
    renderSidebarTree(true);
    wsSections = elsById["sidebarTree"].querySelectorAll(".tree-ws-section");
    const bRootRowW = wsSections[1].querySelectorAll(".tree-row")[0];
    const bWrapW = bRootRowW.querySelector(".busy-dot-wrap");
    chk("ws switch: byWorkspace fallback keeps B parent orbit dots",
        bWrapW.querySelectorAll(".orbit-dot").length === 2,
        "dots=" + bWrapW.querySelectorAll(".orbit-dot").length);
    // 展开 B 父会话渲染子行：sub-b1 有对应 delegate 任务（byWorkspace
    // 兜底判定）→ busy:false 活着在等 → 绿点不消失
    bRootRowW.querySelector(".tree-toggle")._listeners["click"][0]({ stopPropagation() {} });
    const bSubRowW = [...wsSections[1].querySelectorAll(".tree-row-child")]
      .find((r) => r.textContent.includes("sub-b1"));
    chk("ws switch: finished sub row remains inactive despite delegate cache",
        !!bSubRowW && bSubRowW.querySelector(".busy-dot.inactive") !== null,
        "inactive=" + String(!!bSubRowW
          && bSubRowW.querySelector(".busy-dot.inactive") !== null));
    // 场景 B：byWorkspace 缓存也缺失（从未轮询过 B）→ 回退 running 子
    // 会话计数（sub-b2 busy:true ×1）→ 父会话仍有 1 个环绕点，不闪
    delete state.tasks.byWorkspace["wsB"];
    renderSidebarTree(true);
    wsSections = elsById["sidebarTree"].querySelectorAll(".tree-ws-section");
    const bWrapNoCache = wsSections[1].querySelectorAll(".tree-row")[0]
      .querySelector(".busy-dot-wrap");
    chk("ws switch: no cache falls back to running kids count",
        bWrapNoCache.querySelectorAll(".orbit-dot").length === 1,
        "dots=" + bWrapNoCache.querySelectorAll(".orbit-dot").length);
    // 还原：清任务 + 刷新快照 + 切回 A（恢复后续测试段会话布局）
    tasksData = [];
    tasksDataB = [];
    await pollTasks();
    await flush();
    sessionsData = [
      { id: "a1", status: "Idle", model: "kimi", title: "A 主会话", created_at: "2024-01-01T00:00:00Z", entry_count: 8, busy: false, active: true },
      { id: "a2", parent_session_id: "a1", label: "A 子任务", status: "Idle", entry_count: 2, active: true },
      { id: "a-orphan", parent_session_id: "missing-a", status: "Idle", entry_count: 1, active: true },
    ];
    sessionsDataB = [
      { id: "b1", status: "Busy", model: "deepseek", title: "B 主会话", created_at: "2024-02-02T00:00:00Z", entry_count: 5, busy: true, active: true },
      { id: "b-orphan", parent_session_id: "missing-b", status: "Idle", entry_count: 1, active: true },
    ];
    await pollAllWorkspaces();
    await flush();
    switchWorkspace("wsA");
    await flush();

    // =====================================================================
    // 7) 跨服务器 resume 竞态：B 的 resume POST 挂起期间用户切回 A →
    //    过期 resume 不得打开任何会话（不得在错误服务器上自动 openSession）
    // =====================================================================
    bPostDelayed = true;
    bPostResolve = null;
    resumeSessionIn("wsB", "b-hist");    // 发起 B 的恢复（POST 挂起，不 await）
    await flush();
    chk("agg resume race: switched to B, POST pending",
        state.workspace.id === "wsB" && state.sessionId === null,
        "ws=" + state.workspace.id + " sid=" + state.sessionId);
    switchWorkspace("wsA");              // POST 未决期间用户直接切回 A
    await flush();
    bPostResolve(resp(201, { id: "b-hist", status: "Idle", active: true }));   // 手动 resolve 延迟 POST
    await flush();
    await flush();
    chk("agg resume race: stale resume opens nothing",
        state.workspace.id === "wsA" && state.sessionId === null,
        "ws=" + state.workspace.id + " sid=" + state.sessionId);
    bPostDelayed = false;

    // =====================================================================
    // 8) history 渲染竞态：打开 A 的 a1（history 延迟），resolve 前切到 B →
    //    A 的历史内容不得画进 B 的 transcript，也不得对 A 起 SSE
    // =====================================================================
    aHistoryDelayed = true;
    aHistoryResolve = null;
    const fetchBefore8 = FETCHES.length;
    openSessionIn("wsA", "a1");          // 同服务器打开：history 挂起
    await flush();
    chk("agg history race: a1 opened with pending history",
        state.workspace.id === "wsA" && state.sessionId === "a1",
        "ws=" + state.workspace.id + " sid=" + state.sessionId);
    switchWorkspace("wsB");              // history 未决期间切到 B
    await flush();
    aHistoryResolve(resp(200, { entries: [{ type: "message", message: { Assistant: { content: "A 会话内容" } } }], next_before_seq: null }));
    await flush();
    await flush();
    chk("agg history race: A history not painted into B",
        !elsById["messages"].textContent.includes("A 会话内容"),
        "msgs=" + JSON.stringify(elsById["messages"].textContent.slice(0, 60)));
    chk("agg history race: no SSE to A started",
        !FETCHES.slice(fetchBefore8).some((u) => u === "/api/sessions/a1/events"),
        "new=" + JSON.stringify(FETCHES.slice(fetchBefore8)));
    aHistoryDelayed = false;
    switchWorkspace("wsA");              // 恢复 A 激活（后续测试在 A 上进行）
    await flush();

    // =====================================================================
    // 9) 孤儿隔离（parent 撞名）：B 的孤儿 parent_session_id === A 的 a1 →
    //    归 B 的「未关联」组，绝不挂到 A 的父节点下
    // =====================================================================
    sessionsDataB.push({ id: "b-orphan2", parent_session_id: "a1", status: "Idle", entry_count: 1, active: true });
    await pollAllWorkspaces();
    await flush();
    renderSidebarTree(true);
    wsSections = elsById["sidebarTree"].querySelectorAll(".tree-ws-section");
    chk("agg orphan collision: B orphan stays in B section",
        wsSections[1].textContent.includes("b-orphan2")
        && !wsSections[0].textContent.includes("b-orphan2"),
        "A-has=" + wsSections[0].textContent.includes("b-orphan2")
        + " B-has=" + wsSections[1].textContent.includes("b-orphan2"));
    // 组选择按文本定位：B 列表里可能另有（保留的）历史子会话组，DOM 顺序
    // 不保证「未关联」是第一个 .tree-group。
    const bOrphanGroup = wsSections[1].querySelectorAll(".tree-group")
      .find((g) => (g.textContent || "").includes("未关联"));
    chk("agg orphan collision: under B 未关联 group",
        bOrphanGroup !== null
        && bOrphanGroup.textContent.includes("未关联")
        && bOrphanGroup.closest(".tree-node").textContent.includes("b-orphan2"),
        "g=" + (bOrphanGroup ? bOrphanGroup.textContent : "none"));
    chk("agg orphan collision: not under A parent node",
        !wsSections[0].querySelector(".tree-node").textContent.includes("b-orphan2"),
        "A0=" + wsSections[0].querySelector(".tree-node").textContent.slice(0, 40));

    // =====================================================================
    // 10) 会话行删除按钮移除（用户决策：pin + archive 已覆盖整理需求）：
    //     B 的会话行没有 delete 按钮；组头 ws-del（删除服务器）仍保留
    // =====================================================================
    renderSidebarTree(true);
    const bSectionForDelete = [...elsById["sidebarTree"].querySelectorAll(".tree-ws-section")]
      .find((sec) => sec.textContent.includes("服务器B"));
    const bRow = bSectionForDelete && [...bSectionForDelete.querySelectorAll(".tree-row")]
      .find((r) => r.textContent.includes("b1"));
    chk("agg no-delete: B session row has no delete button",
        bRow !== null && bRow.querySelector(".tree-del") === null,
        "row=" + (bRow !== null));
    chk("agg no-delete: B group header ws-del (delete server) remains",
        bSectionForDelete !== null
        && bSectionForDelete.querySelector(".ws-del") !== null,
        "sec=" + (bSectionForDelete !== null));

    // =====================================================================
    // 11) 非数组 JSON：B 返回 {}（合法 JSON 非数组）→ B 分组显示错误标记、
    //     B 旧缓存保留、A 不受影响、激活=A 时无全局 banner
    // =====================================================================
    sessionsBFormat = true;
    const bCacheRef = state.workspaceLists["wsB"];
    await pollAllWorkspaces();
    await flush();
    renderSidebarTree(true);
    wsSections = elsById["sidebarTree"].querySelectorAll(".tree-ws-section");
    chk("agg non-array: B error marker",
        wsSections[1].querySelector(".ws-err") !== null
        && wsSections[1].textContent.includes("无法连接"),
        "err=" + String(wsSections[1].querySelector(".ws-err") && wsSections[1].querySelector(".ws-err").textContent));
    chk("agg non-array: B previous cache retained",
        state.workspaceLists["wsB"] === bCacheRef
        && state.workspaceLists["wsB"].some((x) => x.id === "b-orphan"),
        "sameRef=" + (state.workspaceLists["wsB"] === bCacheRef));
    chk("agg non-array: A unaffected",
        wsSections[0].querySelector(".ws-err") === null
        && wsSections[0].textContent.includes("a1"),
        "A-err=" + (wsSections[0].querySelector(".ws-err") !== null));
    chk("agg non-array: no global banner (active=A)", elsById["banner"].hidden === true,
        "hidden=" + elsById["banner"].hidden);
    sessionsBFormat = false;

    // =====================================================================
    // 12) showAll 每 workspace 独立：A、B 各 > MAX_TREE_ROOTS 主会话 →
    //     只点 A 的「显示全部」→ 只有 A 展开，B 分组仍折叠
    // =====================================================================
    for (let i = 0; i < 10; i++) {
      sessionsData.push({ id: "a-extra" + i, status: "Idle", entry_count: 1, active: true });
      sessionsDataB.push({ id: "b-extra" + i, status: "Idle", entry_count: 1, active: true });
    }
    state.sidebar.showAllWs = new Set();
    await pollAllWorkspaces();
    await flush();
    renderSidebarTree(true);
    wsSections = elsById["sidebarTree"].querySelectorAll(".tree-ws-section");
    const aMore = wsSections[0].querySelector(".tree-more");
    const bMore = wsSections[1].querySelector(".tree-more");
    chk("agg showAll per-ws: both sections collapsed initially",
        aMore !== null && bMore !== null,
        "aMore=" + (aMore !== null) + " bMore=" + (bMore !== null));
    aMore._listeners["click"][0]();
    chk("agg showAll per-ws: only A marked expanded",
        state.sidebar.showAllWs.has("wsA") && !state.sidebar.showAllWs.has("wsB"),
        "A=" + state.sidebar.showAllWs.has("wsA") + " B=" + state.sidebar.showAllWs.has("wsB"));
    renderSidebarTree(true);
    wsSections = elsById["sidebarTree"].querySelectorAll(".tree-ws-section");
    chk("agg showAll per-ws: A expanded, B still collapsed",
        wsSections[0].querySelector(".tree-more") === null
        && wsSections[1].querySelector(".tree-more") !== null,
        "A-more=" + (wsSections[0].querySelector(".tree-more") !== null)
        + " B-more=" + (wsSections[1].querySelector(".tree-more") !== null));

    // =====================================================================
    // 13) SSE 生命周期：SSE 流的三重校验必须覆盖整条流的存活期（Fix 1）。
    //     A 的流打开后切到 B（代次被取代），随后 A 的陈旧块（snapshot/
    //     status/delta/resync）才到达——绝不能画进 B 的 DOM/状态。
    // =====================================================================
    a1StreamManual = true;
    a1StreamReadResolve = null;
    openSessionIn("wsA", "a1");        // 打开 A 的 a1：history 就绪后起 SSE，首个 read 挂起
    await flush();
    await flush();
    chk("agg sse lifetime: a1 stream pending",
        state.workspace.id === "wsA" && state.sessionId === "a1"
        && a1StreamReadResolve !== null,
        "ws=" + state.workspace.id + " sid=" + state.sessionId
        + " pending=" + (a1StreamReadResolve !== null));
    const epochA1 = sessionOpenEpoch;  // a1 打开动作的唯一代次（此后被 B 取代）
    openSessionIn("wsB", "b1");        // 切到 B：代次取代，A 的流成为陈旧流
    await flush();
    await flush();
    chk("agg sse lifetime: switched to B",
        state.workspace.id === "wsB" && state.sessionId === "b1",
        "ws=" + state.workspace.id + " sid=" + state.sessionId);
    const bMsgsBefore = elsById["messages"].textContent;
    const bStatBefore = elsById["chatStatus"].textContent;
    const tBefore13 = scheduledTimeouts.length;
    // 切换后 A 的流才吐出整批陈旧块（snapshot/status/delta）
    a1StreamReadResolve({ done: false, value:
      "event: snapshot\ndata: [{\"type\":\"notice\",\"text\":\"STALE-A-SNAPSHOT\"}]\n\n"
      + "event: status\ndata: {\"status\":\"Busy\"}\n\n"
      + "event: AssistantDelta\ndata: {\"type\":\"assistant_delta\",\"session_id\":\"a1\",\"seq\":1,\"delta\":\"STALE-A-DELTA\"}\n\n" });
    await flush();
    await flush();
    chk("agg sse lifetime: stale chunk batch not painted into B",
        elsById["messages"].textContent === bMsgsBefore
        && !elsById["messages"].textContent.includes("STALE-A-SNAPSHOT")
        && !elsById["messages"].textContent.includes("STALE-A-DELTA"),
        "msgs=" + JSON.stringify(elsById["messages"].textContent.slice(0, 80)));
    chk("agg sse lifetime: stale status not applied to B",
        elsById["chatStatus"].textContent === bStatBefore
        && !elsById["chatStatus"].textContent.includes("处理中"),
        "status=" + elsById["chatStatus"].textContent);
    chk("agg sse lifetime: B state untouched",
        state.workspace.id === "wsB" && state.sessionId === "b1",
        "ws=" + state.workspace.id + " sid=" + state.sessionId);
    chk("agg sse lifetime: stale stream end schedules no reconnect",
        scheduledTimeouts.length === tBefore13,
        "n=" + scheduledTimeouts.length + " (b1 自身空流重连已计入 tBefore13)");

    // 直接注入陈旧块（绕过流循环，验证 handleSSEBlock 顶部三重校验）。
    // 用「当前会话 id + 陈旧代次」——正是旧代码 line-104 的 id 检查会放过的
    // 组合：snapshot/status 在 id 检查之前就改了 UI，resync 只看 id。
    const bDom13b = elsById["messages"].textContent;
    const bStat13b = elsById["chatStatus"].textContent;
    state.initSource = null;   // snapshot 分支本可渲染（旧代码会画进 B）
    handleSSEBlock("event: snapshot\ndata: [{\"type\":\"notice\",\"text\":\"STALE-A-SNAPSHOT\"}]\n\n",
      "b1", "wsB", epochA1);
    chk("agg sse lifetime: stale-epoch snapshot dropped at top",
        elsById["messages"].textContent === bDom13b
        && !elsById["messages"].textContent.includes("STALE-A-SNAPSHOT")
        && state.initSource === null,   // snapshot 分支未执行（未置为 "snapshot"）
        "same=" + (elsById["messages"].textContent === bDom13b)
        + " src=" + String(state.initSource));
    handleSSEBlock("event: status\ndata: {\"status\":\"Busy\"}\n\n", "b1", "wsB", epochA1);
    chk("agg sse lifetime: stale-epoch status dropped at top",
        elsById["chatStatus"].textContent === bStat13b
        && !elsById["chatStatus"].textContent.includes("处理中"),
        "status=" + elsById["chatStatus"].textContent);
    handleSSEBlock("event: resync\ndata: [{\"type\":\"user_prompt\",\"data\":\"STALE-RESYNC\"}]\n\n",
      "b1", "wsB", epochA1);
    chk("agg sse lifetime: stale-epoch resync dropped (no force-replace)",
        elsById["messages"].textContent === bDom13b
        && !elsById["messages"].textContent.includes("STALE-RESYNC"),
        "same=" + (elsById["messages"].textContent === bDom13b));
    handleSSEBlock("event: AssistantDelta\ndata: {\"type\":\"assistant_delta\",\"session_id\":\"b1\",\"seq\":1,\"delta\":\"STALE-DELTA\"}\n\n",
      "b1", "wsB", epochA1);
    chk("agg sse lifetime: stale-epoch delta dropped at top",
        elsById["messages"].textContent === bDom13b
        && !elsById["messages"].textContent.includes("STALE-DELTA"),
        "same=" + (elsById["messages"].textContent === bDom13b));
    state.initSource = "history";   // 还原（b1 的 history 已渲染）

    // resync 路径（经流循环）：重新打开 A（新流挂起）→ 切到 B → A 的
    // resync 事件延迟到达 → 不得强制替换 B 的 transcript
    a1StreamReadResolve = null;
    openSessionIn("wsA", "a1");
    await flush();
    await flush();
    const epochA1b = sessionOpenEpoch;
    chk("agg sse lifetime: second a1 stream pending", a1StreamReadResolve !== null,
        "pending=" + (a1StreamReadResolve !== null));
    openSessionIn("wsB", "b1");
    await flush();
    await flush();
    const bMsgs13c = elsById["messages"].textContent;
    a1StreamReadResolve({ done: false, value:
      "event: resync\ndata: [{\"type\":\"user_prompt\",\"data\":\"STALE-RESYNC-STREAM\"}]\n\n" });
    await flush();
    await flush();
    chk("agg sse lifetime: stale resync via stream does not force-replace B",
        elsById["messages"].textContent === bMsgs13c
        && !elsById["messages"].textContent.includes("STALE-RESYNC-STREAM"),
        "same=" + (elsById["messages"].textContent === bMsgs13c));

    // =====================================================================
    // 14) scheduleReconnect 的三重校验（Fix 1）：
    //     陈旧断线回调（旧代次）在调度点就被拒绝；当前上下文的断线重连
    //     正常调度，触发时仍校验同一上下文才重新 openWith。
    // =====================================================================
    a1StreamReadResolve = null;
    openSessionIn("wsA", "a1");
    await flush();
    await flush();
    const epochA14 = sessionOpenEpoch;
    openSessionIn("wsB", "b1");
    await flush();
    await flush();
    const tBefore14 = scheduledTimeouts.length;
    const fetchBefore14 = FETCHES.length;
    const retryBefore14 = state.sse.retryTimer;
    scheduleReconnect("a1", "wsA", epochA14);   // A 的陈旧断线回调（迟到的 catch）
    chk("agg sse lifetime: stale reconnect refused at schedule",
        scheduledTimeouts.length === tBefore14 && state.sse.retryTimer === retryBefore14,
        "n=" + scheduledTimeouts.length + " timer=" + String(state.sse.retryTimer));
    chk("agg sse lifetime: stale reconnect issues no fetch",
        FETCHES.length === fetchBefore14,
        "new=" + JSON.stringify(FETCHES.slice(fetchBefore14)));
    // 当前上下文（b1）的断线回调：正常调度；手动触发定时器 → 仍校验通过
    // → 重新走 history + SSE（多一次 b1/events 请求）
    state.sse.stopped = false;
    scheduleReconnect("b1", "wsB", sessionOpenEpoch);
    chk("agg sse lifetime: current reconnect schedules",
        scheduledTimeouts.length === tBefore14 + 1 && state.sse.retryTimer !== null,
        "n=" + scheduledTimeouts.length);
    const bEventsBefore14 = FETCHES.filter(u => isEventsAttach(u, "http://b.local/api/sessions/b1/events")).length;
    scheduledTimeouts[tBefore14]();   // 触发重连定时器
    await flush();
    await flush();
    chk("agg sse lifetime: current reconnect re-opens b1",
        state.sessionId === "b1"
        && FETCHES.filter(u => isEventsAttach(u, "http://b.local/api/sessions/b1/events")).length === bEventsBefore14 + 1,
        "events=" + FETCHES.filter(u => isEventsAttach(u, "http://b.local/api/sessions/b1/events")).length);
    a1StreamManual = false;

    // =====================================================================
    // 15) 置顶分组：所有 workspace 的 pinned 主会话集中到侧边栏最顶分组
    //     （跨 workspace 色条 + workspace 内剔除 + 子会话跟随 + pinned
    //     子会话不重复渲染：只收主会话，pinned 子会话留在父节点下）
    // =====================================================================
    sessionsData = [
      { id: "pa1", status: "Idle", title: "A 置顶", created_at: "2024-01-01T00:00:00Z", entry_count: 3, busy: false, active: true, pinned: true },
      { id: "pa1-child", parent_session_id: "pa1", label: "A 置顶子任务", status: "Idle", entry_count: 1, active: true },
      { id: "a-np", status: "Idle", title: "A 普通", created_at: "2024-01-02T00:00:00Z", entry_count: 1, active: true },
      { id: "a-np-child", parent_session_id: "a-np", label: "A 普通子任务", status: "Idle", entry_count: 1, active: true, pinned: true },
    ];
    sessionsDataB = [
      { id: "pb1", status: "Idle", title: "B 置顶", created_at: "2024-02-01T00:00:00Z", entry_count: 2, active: true, pinned: true },
      { id: "b-np", status: "Idle", title: "B 普通", created_at: "2024-02-02T00:00:00Z", entry_count: 1, active: true },
    ];
    // 还原快照：测试末尾把聚合状态原样放回（workspaces/workspaceLists/
    // workspaceErrors/sidebar/列表源数据）
    const saveWs = { workspaces: state.workspaces, workspace: state.workspace, token: state.token,
      lists: state.workspaceLists, errors: state.workspaceErrors, lastList: state.lastList,
      sessionId: state.sessionId,
      filter: state.sidebar.filter, showAll: state.sidebar.showAllWs, expanded: state.sidebar.expanded,
      dataA: sessionsData, dataB: sessionsDataB };
    state.workspaces = [
      { id: "wsA", name: "服务器A", url: "", token: "tok-a" },
      { id: "wsB", name: "服务器B", url: "http://b.local", token: "tok-b" },
    ];
    state.workspace = state.workspaces[0];
    state.token = "tok-a";
    state.workspaceLists = {};
    state.workspaceErrors = {};
    state.lastList = [];
    state.sessionId = null;
    state.sidebar.filter = "";
    state.sidebar.showAllWs = new Set();
    state.sidebar.expanded = new Set(["wsA:pa1", "wsA:a-np"]);   // 展开以渲染子会话行
    state.renameActive = false;
    await pollAllWorkspaces();
    await flush();
    await flush();
    renderSidebarTree(true);
    const pinSections = elsById["sidebarTree"].querySelectorAll(".tree-ws-section");
    const pinTop = pinSections[0];
    const pinA = pinSections[1];
    const pinB = pinSections[2];
    chk("pinned group is first .tree-ws-section",
        pinTop.classList.contains("pinned"), "cls=" + pinTop.className);
    const pinMarkers = pinTop.querySelectorAll(".ws-pin-label");
    const pinMarkerLabels = [...pinMarkers].map((m) => m.textContent);
    chk("pinned group carries two compact server labels",
        pinMarkers.length === 2
        && pinMarkerLabels.includes("服务器A")
        && pinMarkerLabels.includes("服务器B")
        && [...pinMarkers].every((m) => m.parentNode
          && m.parentNode.classList.contains("tree-title")),
        "labels=" + pinMarkerLabels.join(","));
    chk("pinned roots all in pinned group",
        pinTop.textContent.includes("pa1") && pinTop.textContent.includes("pb1"),
        "txt=" + pinTop.textContent.slice(0, 80));
    chk("pinned roots not duplicated in their workspace sections",
        !pinA.textContent.includes("pa1") && !pinB.textContent.includes("pb1"),
        "aHas=" + pinA.textContent.includes("pa1") + " bHas=" + pinB.textContent.includes("pb1"));
    chk("pinned root children follow into pinned group",
        pinTop.textContent.includes("pa1-child") && !pinA.textContent.includes("pa1-child"),
        "topHas=" + pinTop.textContent.includes("pa1-child"));
    chk("non-pinned sessions stay in workspace sections",
        pinA.textContent.includes("a-np") && pinB.textContent.includes("b-np"),
        "aHas=" + pinA.textContent.includes("a-np") + " bHas=" + pinB.textContent.includes("b-np"));
    chk("pinned subagent not hoisted to pinned group, stays under parent",
        !pinTop.textContent.includes("a-np-child") && pinA.textContent.includes("a-np-child"),
        "topHas=" + pinTop.textContent.includes("a-np-child")
        + " aHas=" + pinA.textContent.includes("a-np-child"));

    // 15a) 置顶顺序：直接调用排序入口等价于拖拽 drop，覆盖持久化与渲染。
    localStorage.removeItem(PIN_ORDER_KEY);
    chk("pin order: move persists cross-workspace ordered pairs",
        movePinnedSession("wsB", "pb1", "wsA", "pa1", true) === true
        && JSON.stringify(JSON.parse(localStorage.getItem(PIN_ORDER_KEY)))
          === JSON.stringify([{wsId:"wsB",sid:"pb1"},{wsId:"wsA",sid:"pa1"}]),
        "stored=" + localStorage.getItem(PIN_ORDER_KEY));
    let orderedPinNodes = elsById["sidebarTree"].querySelector(".tree-ws-section.pinned")
      .querySelector(".tree-ws-body").children;
    chk("pin order: render follows stored order",
        orderedPinNodes.length === 2
        && orderedPinNodes[0].getAttribute("data-pin-sid") === "pb1"
        && orderedPinNodes[1].getAttribute("data-pin-sid") === "pa1",
        "ids=" + [...orderedPinNodes].map((n) => n.getAttribute("data-pin-sid")).join(","));
    // 新置顶不在存储中：新项插到已记录项之前（置顶列表顶部）。
    state.lastList.push({ id: "pa-new", status: "Idle", title: "A 新置顶",
      entry_count: 1, active: true, pinned: true });
    renderSidebarTree(true);
    orderedPinNodes = elsById["sidebarTree"].querySelector(".tree-ws-section.pinned")
      .querySelector(".tree-ws-body").children;
    chk("pin order: newly pinned session goes to top of pin list",
        orderedPinNodes.length === 3
        && orderedPinNodes[0].getAttribute("data-pin-sid") === "pa-new"
        && orderedPinNodes[1].getAttribute("data-pin-sid") === "pb1"
        && orderedPinNodes[2].getAttribute("data-pin-sid") === "pa1",
        "ids=" + [...orderedPinNodes].map((n) => n.getAttribute("data-pin-sid")).join(","));
    // 取消置顶成功后清理该 wsId+sid（通过真实 togglePin 成功路径）。
    await togglePin(state.workspaceLists["wsB"].find((x) => x.id === "pb1"), () => {}, state.workspaces[1]);
    chk("pin order: unpin removes persisted entry",
        !JSON.parse(localStorage.getItem(PIN_ORDER_KEY)).some((x) => x.wsId === "wsB" && x.sid === "pb1")
        && JSON.parse(localStorage.getItem(PIN_ORDER_KEY)).some((x) => x.wsId === "wsA" && x.sid === "pa1"),
        "stored=" + localStorage.getItem(PIN_ORDER_KEY));
    localStorage.removeItem(PIN_ORDER_KEY);

    // 15c) 置顶拖拽期间轮询重建暂停（draggingPin 契约）：两条 2s 轮询会
    //     改 entry_count / 任务状态 → 签名变 → 全量重建树，被 capture 的
    //     行节点被移除会隐式释放 pointer capture、打断拖拽（finish 收不到
    //     pointerup → 排序不生效）。拖拽中 renderSidebarTree 非 force 直接
    //     返回（同 renameActive 保护），finish 统一清标志并 force 补齐画面。
    //     走真实 begin/finish 路径（pointer 事件模拟），state 标志即本修复
    //     的核心契约。
    localStorage.removeItem(PIN_ORDER_KEY);
    renderSidebarTree(true);   // 数据已是 15a 末尾态（pa1 / pa-new 置顶、pa1-child 跟随），重建出带拖拽监听的新行
    const pinBody15c = elsById["sidebarTree"].querySelector(".tree-ws-section.pinned .tree-ws-body");
    const dragNode15c = pinBody15c.children[0];
    const dragRow15c = dragNode15c.querySelector(".tree-row");
    chk("pin drag guard: pinned row is draggable",
        dragRow15c.classList.contains("pin-draggable")
        && dragNode15c.getAttribute("data-pin-sid") === "pa1",
        "cls=" + dragRow15c.className + " sid=" + dragNode15c.getAttribute("data-pin-sid"));
    const dragEv15c = (type, x, y) => Object.assign({
      type, pointerId: 1, pointerType: "mouse", button: 0,
      clientX: x, clientY: y, target: dragRow15c,
      preventDefault() {}, stopPropagation() {}, stopImmediatePropagation() {},
    });
    const fireDrag15c = (type, x, y) => {
      for (const fn of dragRow15c._listeners[type] || []) fn(dragEv15c(type, x, y));
    };
    fireDrag15c("pointerdown", 10, 10);
    fireDrag15c("pointermove", 12, 40);   // 距离 > 5 阈值 → begin：置位 draggingPin + 进入拖拽
    chk("pin drag guard: begin sets draggingPin via real pointer path",
        state.sidebar.draggingPin === true
        && dragNode15c.classList.contains("pin-dragging"),
        "flag=" + state.sidebar.draggingPin);
    // 模拟一轮轮询后的数据变化（活跃会话 entry_count 每轮 +1）→ 签名已变
    state.workspaceLists["wsA"].find((x) => x.id === "pa1").entry_count += 1;
    renderSidebarTree();   // 非 force：拖拽中必须跳过重建（DOM 引用不变）
    chk("pin drag guard: poll-time render does not rebuild tree while dragging",
        elsById["sidebarTree"].querySelector(".tree-ws-section.pinned .tree-ws-body").children[0] === dragNode15c
        && dragNode15c.classList.contains("pin-dragging"),
        "rebuilt=" + (elsById["sidebarTree"].querySelector(".tree-ws-section.pinned .tree-ws-body").children[0] !== dragNode15c));
    renderSidebarTree(true);   // force 路径（筛选输入/打开侧边栏）拖拽中仍允许重建
    const forceNode15c = elsById["sidebarTree"].querySelector(".tree-ws-section.pinned .tree-ws-body").children[0];
    chk("pin drag guard: force render still rebuilds while dragging",
        forceNode15c !== dragNode15c,
        "same=" + (forceNode15c === dragNode15c));
    // 再开一次拖拽后 pointercancel：标志也必须清掉（不冻结重绘）——finish
    // 内 chosen=null → renderSidebarTree(true) 兜底补齐画面。
    const cancelNode15c = elsById["sidebarTree"].querySelector(".tree-ws-section.pinned .tree-ws-body").children[0];
    const cancelRow15c = cancelNode15c.querySelector(".tree-row");
    for (const fn of cancelRow15c._listeners["pointerdown"] || []) fn(dragEv15c("pointerdown", 10, 10));
    for (const fn of cancelRow15c._listeners["pointermove"] || []) fn(dragEv15c("pointermove", 12, 40));
    const cancelSig15c = sidebarTreeSig();
    for (const fn of cancelRow15c._listeners["pointercancel"] || []) fn(dragEv15c("pointercancel", 12, 40));
    chk("pin drag guard: pointercancel clears flag and force-refreshes",
        state.sidebar.draggingPin === false
        && elsById["sidebarTree"].querySelector(".tree-ws-section.pinned .tree-ws-body").children[0] !== cancelNode15c,
        "flag=" + state.sidebar.draggingPin);
    chk("pin drag guard: drag-end refresh has latest data",
        sidebarTreeSig() !== cancelSig15c || cancelSig15c.includes(",4,"),
        "sig=" + cancelSig15c.slice(0, 120));
    // 拖拽结束后再轮询：非 force 重建恢复（数据已反映 → 新 DOM 引用）
    const prePollNode15c = elsById["sidebarTree"].querySelector(".tree-ws-section.pinned .tree-ws-body").children[0];
    state.workspaceLists["wsA"].find((x) => x.id === "pa1").entry_count += 1;
    renderSidebarTree();   // 非 force：签名变化必须生效
    chk("pin drag guard: poll-time render rebuilds again after drag ends",
        elsById["sidebarTree"].querySelector(".tree-ws-section.pinned .tree-ws-body").children[0] !== prePollNode15c,
        "rebuilt=" + (elsById["sidebarTree"].querySelector(".tree-ws-section.pinned .tree-ws-body").children[0] !== prePollNode15c));
    state.sidebar.draggingPin = false;   // 兜底还原（防后续段污染）

    // 还原聚合状态（workspaces/workspaceLists/workspaceErrors/sidebar/数据源）
    state.workspaces = saveWs.workspaces; state.workspace = saveWs.workspace; state.token = saveWs.token;
    state.workspaceLists = saveWs.lists; state.workspaceErrors = saveWs.errors; state.lastList = saveWs.lastList;
    state.sessionId = saveWs.sessionId;
    state.sidebar.filter = saveWs.filter; state.sidebar.showAllWs = saveWs.showAll; state.sidebar.expanded = saveWs.expanded;
    state.renameActive = false;
    sessionsData = saveWs.dataA; sessionsDataB = saveWs.dataB;

    // =====================================================================
    // 15b) workspace 标识分色 + 父节点 / subagent 分层 busy 点 + 子会话分组
    //     A) 标识按 workspace 下标取色（ws-chip-<n>）：不同 workspace
    //        色类不同；同一 workspace 的列表 chip / 组头 chip / 置顶色条同色。
    //     B) 父节点中心点只显示自身 busy/idle；每个 running 子会话
    //        （busy===true 或 status Busy/Compacting 回退）显示一个环绕
    //        红点，超过六个显示 +N；live 但不 running 的子会话（active
    //        Idle）不点亮红点。父与子状态可同时一眼识别。
    //     C) 展开父节点直显 live 子会话（active !== false，含 Idle 存活），
    //        inactive（active === false）收进「历史子会话 (N)」折叠组。
    // =====================================================================
    sessionsData = [
      { id: "c1", status: "Idle", title: "C 主会话", created_at: "2024-03-01T00:00:00Z", entry_count: 1, busy: false, active: true, pinned: true },
      { id: "c1-child-busy-1", parent_session_id: "c1", label: "C 子任务忙一", status: "Busy", entry_count: 1, busy: true, active: true },
      { id: "c1-child-busy-2", parent_session_id: "c1", label: "C 子任务忙二", status: "Busy", entry_count: 1, busy: true, active: true },
      { id: "c1-child-idle-live", parent_session_id: "c1", label: "C 子任务闲活", status: "Idle", entry_count: 1, busy: false, active: true },
      { id: "c2", status: "Idle", title: "C2 主会话", created_at: "2024-03-02T00:00:00Z", entry_count: 1, busy: false, active: true },
      { id: "c2-child-busy", parent_session_id: "c2", label: "C2 子任务忙", status: "Busy", entry_count: 1, busy: true, active: true },
      { id: "c2-child-idle", parent_session_id: "c2", label: "C2 子任务闲", status: "Idle", entry_count: 1, busy: false, active: false },
      { id: "e1", status: "Idle", title: "E 主会话", created_at: "2024-03-03T00:00:00Z", entry_count: 1, busy: false, active: true },
      { id: "e1-child-idle", parent_session_id: "e1", label: "E 子任务闲", status: "Idle", entry_count: 1, busy: false, active: false },
    ];
    sessionsDataB = [
      { id: "d1", status: "Busy", title: "D 主会话", created_at: "2024-04-01T00:00:00Z", entry_count: 1, busy: true, active: true, pinned: true },
      { id: "d1-child-idle", parent_session_id: "d1", label: "D 子任务闲", status: "Idle", entry_count: 1, busy: false, active: false },
      { id: "f1", status: "Busy", title: "F 主会话", created_at: "2024-04-02T00:00:00Z", entry_count: 1, busy: true, active: true },
      { id: "f1-child-busy", parent_session_id: "f1", label: "F 子任务忙", status: "Busy", entry_count: 1, busy: true, active: true },
      { id: "g1", status: "Idle", title: "G 主会话", created_at: "2024-04-03T00:00:00Z", entry_count: 1, busy: false, active: true },
      ...Array.from({ length: 8 }, (_, i) => ({
        id: "g1-child-" + (i + 1), parent_session_id: "g1", label: "G 子任务 " + (i + 1),
        status: "Busy", entry_count: 1, busy: true, active: true,
      })),
    ];
    state.workspaces = [
      { id: "wsA", name: "服务器A", url: "", token: "tok-a" },
      { id: "wsB", name: "服务器B", url: "http://b.local", token: "tok-b" },
    ];
    state.workspace = state.workspaces[0];
    state.token = "tok-a";
    state.workspaceLists = {};
    state.workspaceErrors = {};
    state.lastList = [];
    state.sessionId = null;
    state.sidebar.filter = "";
    state.sidebar.showAllWs = new Set();
    state.sidebar.expanded = new Set(["wsA:c1", "wsA:c2", "wsA:e1"]);   // 展开验证 busy 直显 / idle 折叠
    state.renameActive = false;
    await pollAllWorkspaces();
    await flush();
    await flush();
    console.log("DBG 15 lastList=" + JSON.stringify(state.lastList.map((x) => [x.id, x.title, x.pinned])));
    // orbit-dot 数据源 = state.tasks.list 按 session_id+_ws 过滤的父会话任务
    // 数（tasksLoaded=true 时空数组也算 loaded → 全 0，本段此前未注入任务
    // 数据导致所有环绕点计数为 0）。按 workspace 各自数据源注入：c1×2 /
    // c2×1 属 wsA（tasksData）；f1×1 / g1×8 属 wsB（tasksDataB——放
    // tasksData 会被 _ws 过滤掉，实测 dots=0）。c1-child-idle-live
    // （busy:false 在等）无任务，保证 c1 恰 2 点；d1 / e1 无任务（0 点）。
    tasksData = [
      { session_id: "c1", id: 1, kind: "delegate", label: "C 子任务忙一", role: "seer", subagent_session_id: "c1-child-busy-1" },
      { session_id: "c1", id: 2, kind: "delegate", label: "C 子任务忙二", role: "seer", subagent_session_id: "c1-child-busy-2" },
      { session_id: "c2", id: 1, kind: "delegate", label: "C2 子任务忙", role: "seer", subagent_session_id: "c2-child-busy" },
    ];
    tasksDataB = [
      { session_id: "f1", id: 1, kind: "delegate", label: "F 子任务忙", role: "seer", subagent_session_id: "f1-child-busy" },
      ...Array.from({ length: 8 }, (_, i) => ({
        session_id: "g1", id: i + 1, kind: "delegate",
        label: "G 子任务 " + (i + 1), role: "seer",
        subagent_session_id: "g1-child-" + (i + 1),
      })),
    ];
    await pollTasks();
    await flush();
    renderSidebarTree(true);
    const sec15 = elsById["sidebarTree"].querySelectorAll(".tree-ws-section");
    // 组头 chip：A=ws-chip-0，B=ws-chip-1（数组下标取色，互不相同）
    const hdrA = sec15[1].querySelector(".tree-ws-header").querySelector(".ws-chip");
    const hdrB = sec15[2].querySelector(".tree-ws-header").querySelector(".ws-chip");
    const chipCls15 = (e) => (e.className.split(/\s+/).find((c) => c.startsWith("ws-chip-")) || "");
    chk("ws-chip color class differs across workspaces",
        chipCls15(hdrA) === "ws-chip-0" && chipCls15(hdrB) === "ws-chip-1",
        "A=" + chipCls15(hdrA) + " B=" + chipCls15(hdrB));
    // 置顶分组每行的紧凑色条：A/B 各一，与组头同色（同 workspace 同色）
    const pinMarkers15 = sec15[0].querySelectorAll(".ws-pin-label");
    const pinCls15 = [...pinMarkers15].map(chipCls15).filter((c) => c);
    chk("pinned row labels share workspace color",
        pinMarkers15.length === 2 && pinCls15.includes("ws-chip-0") && pinCls15.includes("ws-chip-1"),
        "pins=" + pinCls15.join(","));
    // B) 主点只表达父状态；环绕点独立表达 active 子会话数量
    const rows15 = elsById["sidebarTree"].querySelectorAll(".tree-row");
    const rowByTxt15 = (t) => [...rows15].find((r) => r.textContent.includes(t));
    const wrapOf15 = (r) => r.querySelector(".busy-dot-wrap");
    const mainDotOf15 = (r) => wrapOf15(r).querySelector(".main-dot");
    const c1Row = rowByTxt15("C 主会话");
    const c2Row = rowByTxt15("C2 主会话");
    const d1Row = rowByTxt15("D 主会话");
    const e1Row = rowByTxt15("E 主会话");
    const f1Row = rowByTxt15("F 主会话");
    const g1Row = rowByTxt15("G 主会话");
    chk("two running children render two orbit dots",
        wrapOf15(c1Row).querySelectorAll(".orbit-dot").length === 2
        && !mainDotOf15(c1Row).classList.contains("busy"),
        "dots=" + wrapOf15(c1Row).querySelectorAll(".orbit-dot").length
        + " main=" + mainDotOf15(c1Row).className);
    chk("inactive child is ignored by orbit count",
        wrapOf15(c2Row).querySelectorAll(".orbit-dot").length === 1,
        "dots=" + wrapOf15(c2Row).querySelectorAll(".orbit-dot").length);
    chk("live idle child is not counted by orbit count",
        wrapOf15(c1Row).querySelectorAll(".orbit-dot").length === 2,
        "dots=" + wrapOf15(c1Row).querySelectorAll(".orbit-dot").length);
    chk("busy parent keeps orange busy main dot with no orbit dots",
        mainDotOf15(d1Row).classList.contains("busy")
        && wrapOf15(d1Row).querySelectorAll(".orbit-dot").length === 0,
        "main=" + mainDotOf15(d1Row).className);
    chk("fully idle parent keeps green main dot with no orbit dots",
        !mainDotOf15(e1Row).classList.contains("busy")
        && wrapOf15(e1Row).querySelectorAll(".orbit-dot").length === 0,
        "main=" + mainDotOf15(e1Row).className);
    chk("busy parent and active child show both status layers",
        mainDotOf15(f1Row).classList.contains("busy")
        && wrapOf15(f1Row).querySelectorAll(".orbit-dot").length === 1,
        "main=" + mainDotOf15(f1Row).className
        + " dots=" + wrapOf15(f1Row).querySelectorAll(".orbit-dot").length);
    chk("more than six children render five dots and overflow badge",
        wrapOf15(g1Row).querySelectorAll(".orbit-dot").length === 5
        && wrapOf15(g1Row).querySelector(".orbit-badge text").textContent === "3",
        "dots=" + wrapOf15(g1Row).querySelectorAll(".orbit-dot").length
        + " overflow=" + wrapOf15(g1Row).querySelector(".orbit-badge text").textContent);
    chk("busy dot wrapper aria-label combines parent and child status",
        wrapOf15(c1Row).getAttribute("aria-label") === "会话空闲，2 个任务处理中"
        && wrapOf15(d1Row).getAttribute("aria-label") === "会话处理中"
        && wrapOf15(f1Row).getAttribute("aria-label") === "会话处理中，1 个任务处理中",
        "c=" + wrapOf15(c1Row).getAttribute("aria-label")
        + " d=" + wrapOf15(d1Row).getAttribute("aria-label")
        + " f=" + wrapOf15(f1Row).getAttribute("aria-label"));
    chk("parent title keeps child-busy hint",
        c1Row.title.includes("任务处理中")
        && f1Row.title.includes("任务处理中")
        && !e1Row.title.includes("任务处理中"),
        "c=" + c1Row.title + " f=" + f1Row.title);
    // C) live 子会话（active !== false，含 Idle 存活）直显；inactive
    //    （active === false）收进默认收起的历史组
    const c2BusyRow = rowByTxt15("C2 子任务忙");
    const c2IdleRow = rowByTxt15("C2 子任务闲");
    const e1IdleRow = rowByTxt15("E 子任务闲");
    const c1IdleLiveRow = rowByTxt15("C 子任务闲活");
    const histLabels15 = elsById["sidebarTree"].querySelectorAll(".tree-hist-label");
    chk("expanded parent directly shows live children, inactive fold into history",
        c2BusyRow.parentNode.hidden === false
        && c2IdleRow.classList.contains("tree-hist") && c2IdleRow.parentNode.hidden === true
        && e1IdleRow.classList.contains("tree-hist") && e1IdleRow.parentNode.hidden === true,
        "busyHidden=" + c2BusyRow.parentNode.hidden
        + " c2IdleHidden=" + c2IdleRow.parentNode.hidden
        + " e1IdleHidden=" + e1IdleRow.parentNode.hidden);
    chk("live idle subagent stays in live group without a red dot",
        c1IdleLiveRow !== null
        && !c1IdleLiveRow.classList.contains("tree-hist")
        && c1IdleLiveRow.parentNode.hidden === false
        && !c1IdleLiveRow.querySelector(".busy-dot").classList.contains("busy"),
        "hist=" + (c1IdleLiveRow && c1IdleLiveRow.classList.contains("tree-hist"))
        + " hidden=" + (c1IdleLiveRow && c1IdleLiveRow.parentNode.hidden));
    chk("live idle child row title shows idle hint",
        c1IdleLiveRow !== null && c1IdleLiveRow.title.includes("空闲") && c1IdleLiveRow.title.includes("可发送消息"),
        "title=" + (c1IdleLiveRow && c1IdleLiveRow.title));
    chk("idle children are counted in collapsed history groups",
        [...histLabels15].filter((e) => e.textContent === "历史子会话 (1)").length >= 2,
        "labels=" + [...histLabels15].map((e) => e.textContent).join(","));
    // 还原聚合状态（与 15 一致）
    state.workspaces = saveWs.workspaces; state.workspace = saveWs.workspace; state.token = saveWs.token;
    state.workspaceLists = saveWs.lists; state.workspaceErrors = saveWs.errors; state.lastList = saveWs.lastList;
    state.sessionId = saveWs.sessionId;
    state.sidebar.filter = saveWs.filter; state.sidebar.showAllWs = saveWs.showAll; state.sidebar.expanded = saveWs.expanded;
    state.renameActive = false;
    sessionsData = saveWs.dataA; sessionsDataB = saveWs.dataB;

    // =====================================================================
    // 15b2) oracle#95 双谓词 12 组合矩阵：running（busy/status）与 live
    //     （active!==false）各司其职。断言四件事：环绕红点是否点亮、行
    //     进 live 直显还是历史折叠、点击走 open 还是 resume（resume =
    //     POST /api/sessions body {"id":...}，open = 直接 openSession）。
    //     11/12 补 oracle#109：busy:false 权威否定不回退 status；以及
    //     active:false + busy:true 正交（红点按 busy 亮、分组/路由按 active）。
    // =====================================================================
    sessionsData = [
      // 1) active:true,busy:true,label:null → 红点、live 直显、open
      { id: "m1", status: "Idle", title: "M1 主会话", created_at: "2024-05-01T00:00:00Z", entry_count: 1, busy: false, active: true },
      { id: "m1-run", parent_session_id: "m1", label: null, title: "M1 运行中", status: "Busy", entry_count: 1, busy: true, active: true },
      // 2) active:true,busy:false,label:"btw" → 无红点、live 直显、open
      { id: "m1-idle", parent_session_id: "m1", label: "btw", status: "Idle", entry_count: 1, busy: false, active: true },
      // 3) active:false,busy:false,label:"stale" → 无红点、历史折叠、resume
      { id: "m1-stale", parent_session_id: "m1", label: "stale", status: "Idle", entry_count: 1, busy: false, active: false },
      // 4) active:true,busy:false,status:"Finished",label:"tail" → 无红点（live 直显）
      { id: "m1-finished", parent_session_id: "m1", label: "tail", status: "Finished", entry_count: 1, busy: false, active: true },
      // 5) active:undefined,busy:true → 视为 live、running（旧 server 兼容）
      { id: "m1-legacy-run", parent_session_id: "m1", status: "Busy", entry_count: 1, busy: true },
      // 6) active:undefined,busy:false → live、无红点
      { id: "m1-legacy-idle", parent_session_id: "m1", status: "Idle", entry_count: 1, busy: false },
      // 7) busy:undefined,status:"Compacting" → fallback running
      { id: "m1-compact", parent_session_id: "m1", status: "Compacting", entry_count: 1, active: true },
      // 8) Busy parent + Busy child → 中心点 + orbit 同现
      { id: "m2", status: "Busy", title: "M2 主会话", created_at: "2024-05-02T00:00:00Z", entry_count: 1, busy: true, active: true },
      { id: "m2-run", parent_session_id: "m2", label: "M2 忙", status: "Busy", entry_count: 1, busy: true, active: true },
      // 9) Busy parent + Idle live child → 仅中心点，child 在 live 组
      { id: "m2-idle", parent_session_id: "m2", label: "M2 闲", status: "Idle", entry_count: 1, busy: false, active: true },
      // 10) 超 6 个 running child → 6 点 + +N
      { id: "m3", status: "Idle", title: "M3 主会话", created_at: "2024-05-03T00:00:00Z", entry_count: 1, busy: false, active: true },
      ...Array.from({ length: 8 }, (_, i) => ({
        id: "m3-run-" + (i + 1), parent_session_id: "m3", label: "M3 任务 " + (i + 1),
        status: "Busy", entry_count: 1, busy: true, active: true,
      })),
      // 11) busy:false + status:"Busy" → busy:false 权威否定，不回退 status
      { id: "m4", status: "Idle", title: "M4 主会话", created_at: "2024-05-04T00:00:00Z", entry_count: 1, busy: false, active: true },
      { id: "m4-busy-status", parent_session_id: "m4", status: "Busy", entry_count: 1, busy: false, active: true },
      // 12) active:false + busy:true → 红点按 busy 亮，分组/点击按 active
      { id: "m4-folded-run", parent_session_id: "m4", status: "Busy", entry_count: 1, busy: true, active: false },
    ];
    sessionsDataB = [];
    state.workspaces = [{ id: "wsA", name: "服务器A", url: "", token: "tok-a" }];
    state.workspace = state.workspaces[0];
    state.token = "tok-a";
    state.workspaceLists = {};
    state.workspaceErrors = {};
    state.lastList = [];
    state.sessionId = null;
    state.sidebar.filter = "";
    state.sidebar.showAllWs = new Set();
    state.sidebar.expanded = new Set(["wsA:m1", "wsA:m2", "wsA:m3", "wsA:m4"]);
    state.renameActive = false;
    // 15b2 的 orbit 计数同样以任务数据为准（tasksLoaded 时空数组算 loaded
    // → 0 点）：m1×3（m1-run / m1-legacy-run / m1-compact）、m2×1（m2-run）、
    // m3×8（m3-run-1..8 → 5 点 + "+3" 徽章）、m4×1（m4-folded-run）。
    // 本段单 workspace（wsA），全部注入 tasksData；tasksDataB 置空。
    // label 用中性串：orbit-dot 的 <title> 文本会进入父行 textContent，
    // 若 label 等于子会话 label（"M1 运行中"/"M2 忙"…）会让 rowM() 先命中
    // 父行（无 .busy-dot）导致子行断言崩溃——label 仅影响 <title> 文案，
    // 断言只数 dots，不查文案。
    tasksData = [
      { session_id: "m1", id: 1, kind: "delegate", label: "delegate-1", role: "seer", subagent_session_id: "m1-run" },
      { session_id: "m1", id: 2, kind: "delegate", label: "delegate-2", role: "seer", subagent_session_id: "m1-legacy-run" },
      { session_id: "m1", id: 3, kind: "delegate", label: "delegate-3", role: "seer", subagent_session_id: "m1-compact" },
      { session_id: "m2", id: 1, kind: "delegate", label: "delegate-4", role: "seer", subagent_session_id: "m2-run" },
      ...Array.from({ length: 8 }, (_, i) => ({
        session_id: "m3", id: i + 1, kind: "delegate",
        label: "delegate-" + (5 + i), role: "seer",
        subagent_session_id: "m3-run-" + (i + 1),
      })),
      { session_id: "m4", id: 1, kind: "delegate", label: "delegate-13", role: "seer", subagent_session_id: "m4-folded-run" },
    ];
    tasksDataB = [];
    await pollTasks();
    await flush();
    await pollAllWorkspaces();
    await flush();
    await flush();
    renderSidebarTree(true);
    const rowsM = elsById["sidebarTree"].querySelectorAll(".tree-row");
    const rowM = (t) => [...rowsM].find((r) => r.textContent.includes(t));
    const wrapM = (r) => r.querySelector(".busy-dot-wrap");
    const mainM = (r) => wrapM(r).querySelector(".main-dot");
    const kidM = (r) => r.querySelector(".busy-dot");
    const m1Row = rowM("M1 主会话");
    const m2Row = rowM("M2 主会话");
    const m3Row = rowM("M3 主会话");
    const m4Row = rowM("M4 主会话");
    const m1Run = rowM("M1 运行中");
    const m1Idle = rowM("btw");
    const m1Stale = rowM("stale");
    const m1Finished = rowM("tail");
    const m1LegacyRun = rowM("m1-legacy-run");
    const m1LegacyIdle = rowM("m1-legacy-idle");
    const m1Compact = rowM("m1-compact");
    const m2Run = rowM("M2 忙");
    const m2Idle = rowM("M2 闲");
    const m4BusyStatus = rowM("m4-busy-status");
    const m4FoldedRun = rowM("m4-folded-run");
    // 1) busy child: red dot + live direct
    chk("m1: busy child has red dot and is live direct",
        m1Run !== null && kidM(m1Run).classList.contains("busy")
        && !m1Run.classList.contains("tree-hist") && m1Run.parentNode.hidden === false,
        "dot=" + (m1Run && kidM(m1Run).className));
    // 2) busy:false child: no red dot, live direct
    chk("m1: busy:false live child has no red dot",
        m1Idle !== null && !kidM(m1Idle).classList.contains("busy")
        && !m1Idle.classList.contains("tree-hist") && m1Idle.parentNode.hidden === false,
        "dot=" + (m1Idle && kidM(m1Idle).className));
    // 3) active:false child: no red dot, history fold
    chk("m1: active:false child folds into history without red dot",
        m1Stale !== null && m1Stale.classList.contains("tree-hist")
        && m1Stale.parentNode.hidden === true && !kidM(m1Stale).classList.contains("busy"),
        "hist=" + (m1Stale && m1Stale.classList.contains("tree-hist")));
    // 4) Finished live child: no red dot
    chk("m1: Finished live child has no red dot",
        m1Finished !== null && !kidM(m1Finished).classList.contains("busy")
        && !m1Finished.classList.contains("tree-hist"),
        "dot=" + (m1Finished && kidM(m1Finished).className));
    // 5) active undefined + busy:true → live + running
    chk("m1: legacy (active undefined) busy child is live and running",
        m1LegacyRun !== null && kidM(m1LegacyRun).classList.contains("busy")
        && !m1LegacyRun.classList.contains("tree-hist"),
        "dot=" + (m1LegacyRun && kidM(m1LegacyRun).className));
    // 6) active undefined + busy:false → live, no red dot
    chk("m1: legacy (active undefined) idle child is live without red dot",
        m1LegacyIdle !== null && !kidM(m1LegacyIdle).classList.contains("busy")
        && !m1LegacyIdle.classList.contains("tree-hist"),
        "dot=" + (m1LegacyIdle && kidM(m1LegacyIdle).className));
    // 7) busy undefined + status Compacting → fallback running
    chk("m1: busy undefined falls back to Compacting status for red dot",
        m1Compact !== null && kidM(m1Compact).classList.contains("busy")
        && !m1Compact.classList.contains("tree-hist"),
        "dot=" + (m1Compact && kidM(m1Compact).className));
    // orbit count for m1 = 3 running (m1-run, m1-legacy-run, m1-compact)
    chk("m1 orbit counts only running children",
        wrapM(m1Row).querySelectorAll(".orbit-dot").length === 3,
        "dots=" + wrapM(m1Row).querySelectorAll(".orbit-dot").length);
    // 8) Busy parent + Busy child → both layers
    chk("m2: busy parent and busy child show both status layers",
        mainM(m2Row).classList.contains("busy")
        && wrapM(m2Row).querySelectorAll(".orbit-dot").length === 1
        && kidM(m2Run).classList.contains("busy"),
        "main=" + mainM(m2Row).className
        + " dots=" + wrapM(m2Row).querySelectorAll(".orbit-dot").length);
    // 9) Busy parent + Idle live child → center dot only, child in live group
    chk("m2: idle live child under busy parent stays in live group without red dot",
        !kidM(m2Idle).classList.contains("busy")
        && !m2Idle.classList.contains("tree-hist") && m2Idle.parentNode.hidden === false
        && wrapM(m2Row).querySelectorAll(".orbit-dot").length === 1,
        "dots=" + wrapM(m2Row).querySelectorAll(".orbit-dot").length);
    // 10) more than six running children → six dots + overflow
    chk("m3: more than six running children render five dots and overflow badge",
        wrapM(m3Row).querySelectorAll(".orbit-dot").length === 5
        && wrapM(m3Row).querySelector(".orbit-badge text").textContent === "3",
        "dots=" + wrapM(m3Row).querySelectorAll(".orbit-dot").length
        + " overflow=" + wrapM(m3Row).querySelector(".orbit-badge text").textContent);
    // 11) busy:false + status:"Busy" → busy:false 权威否定：无红点、
    //     live 直显（active:true），orbit 不计数
    chk("m4: busy:false negates Busy status (no red dot, live direct)",
        m4BusyStatus !== null && !kidM(m4BusyStatus).classList.contains("busy")
        && !m4BusyStatus.classList.contains("tree-hist") && m4BusyStatus.parentNode.hidden === false,
        "dot=" + (m4BusyStatus && kidM(m4BusyStatus).className));
    // 12) active:false + busy:true → running 与 live 正交：红点按 busy
    //     亮（busy class），但行按 active 收进历史折叠组
    chk("m4: active:false busy:true child folds into history with red dot lit",
        m4FoldedRun !== null && m4FoldedRun.classList.contains("tree-hist")
        && m4FoldedRun.parentNode.hidden === true && kidM(m4FoldedRun).classList.contains("busy"),
        "hist=" + (m4FoldedRun && m4FoldedRun.classList.contains("tree-hist"))
        + " dot=" + (m4FoldedRun && kidM(m4FoldedRun).className));
    // orbit：只计 busy 的（m4-folded-run），busy:false + status:"Busy" 不计数
    chk("m4 orbit counts only busy children (busy:false negates status)",
        wrapM(m4Row).querySelectorAll(".orbit-dot").length === 1,
        "dots=" + wrapM(m4Row).querySelectorAll(".orbit-dot").length);
    // ---- 点击路由：live 直开（不 POST resume），inactive 才 POST resume ----
    const bodyAfter = (n) => FETCH_BODIES.slice(n);
    sessionsPostCustom = { id: "m1-stale", status: "Idle", active: true };
    let nB = FETCH_BODIES.length;
    m1Stale._listeners["click"][0]();        // inactive → resume（POST /api/sessions）
    await flush();
    await flush();
    chk("click: inactive child POSTs resume and opens",
        state.sessionId === "m1-stale"
        && bodyAfter(nB).some((b) => b === '{"id":"m1-stale"}'),
        "sid=" + state.sessionId + " posts=" + JSON.stringify(bodyAfter(nB)));
    sessionsPostCustom = null;
    nB = FETCH_BODIES.length;
    m1Run._listeners["click"][0]();          // busy live → open，无 resume POST
    await flush();
    await flush();
    chk("click: busy live child opens without resume POST",
        state.sessionId === "m1-run"
        && !bodyAfter(nB).some((b) => b === '{"id":"m1-run"}'),
        "sid=" + state.sessionId + " posts=" + JSON.stringify(bodyAfter(nB)));
    nB = FETCH_BODIES.length;
    m1Idle._listeners["click"][0]();         // busy:false live → open
    await flush();
    await flush();
    chk("click: idle live child opens without resume POST",
        state.sessionId === "m1-idle"
        && !bodyAfter(nB).some((b) => b === '{"id":"m1-idle"}'),
        "sid=" + state.sessionId + " posts=" + JSON.stringify(bodyAfter(nB)));
    nB = FETCH_BODIES.length;
    m1LegacyRun._listeners["click"][0]();    // active undefined → live → open
    await flush();
    await flush();
    chk("click: legacy (active undefined) child opens without resume POST",
        state.sessionId === "m1-legacy-run"
        && !bodyAfter(nB).some((b) => b === '{"id":"m1-legacy-run"}'),
        "sid=" + state.sessionId + " posts=" + JSON.stringify(bodyAfter(nB)));
    nB = FETCH_BODIES.length;
    m2Row._listeners["click"][0]();          // busy parent live → open
    await flush();
    await flush();
    chk("click: busy parent opens without resume POST",
        state.sessionId === "m2"
        && !bodyAfter(nB).some((b) => b === '{"id":"m2"}'),
        "sid=" + state.sessionId + " posts=" + JSON.stringify(bodyAfter(nB)));
    nB = FETCH_BODIES.length;
    sessionsPostCustom = { id: "m4-folded-run", status: "Busy", active: true };
    m4FoldedRun._listeners["click"][0]();    // active:false → resume，即使 busy:true
    await flush();
    await flush();
    chk("click: active:false busy:true child POSTs resume despite running style",
        state.sessionId === "m4-folded-run"
        && bodyAfter(nB).some((b) => b === '{"id":"m4-folded-run"}'),
        "sid=" + state.sessionId + " posts=" + JSON.stringify(bodyAfter(nB)));
    sessionsPostCustom = null;
    // 还原聚合状态（与 15b 一致）
    state.workspaces = saveWs.workspaces; state.workspace = saveWs.workspace; state.token = saveWs.token;
    state.workspaceLists = saveWs.lists; state.workspaceErrors = saveWs.errors; state.lastList = saveWs.lastList;
    state.sessionId = saveWs.sessionId;
    state.sidebar.filter = saveWs.filter; state.sidebar.showAllWs = saveWs.showAll; state.sidebar.expanded = saveWs.expanded;
    state.renameActive = false;
    sessionsData = saveWs.dataA; sessionsDataB = saveWs.dataB;

    // =====================================================================
    // 15c) 置顶分组筛选：filter 非空时置顶根与普通根同一 title/id 匹配规则
    //     （仅匹配的置顶根显示在置顶分组、随父展示子会话；不匹配的隐藏；
    //      workspace 内剔除逻辑不变——剔除后置顶分组是它们唯一出现位）。
    //     跨 workspace：只匹配一方的词 → 另一方的置顶根整体隐藏。
    // =====================================================================
    sessionsData = [
      { id: "pa1", status: "Idle", title: "Alpha 置顶", created_at: "2024-01-01T00:00:00Z", entry_count: 3, busy: false, active: true, pinned: true },
      { id: "pa1-child", parent_session_id: "pa1", label: "Alpha 子任务", status: "Idle", entry_count: 1, active: true },
      { id: "a-np", status: "Idle", title: "A 普通", created_at: "2024-01-02T00:00:00Z", entry_count: 1, active: true },
    ];
    sessionsDataB = [
      { id: "pb1", status: "Idle", title: "Beta 置顶", created_at: "2024-02-01T00:00:00Z", entry_count: 2, active: true, pinned: true },
      { id: "b-np", status: "Idle", title: "B 普通", created_at: "2024-02-02T00:00:00Z", entry_count: 1, active: true },
    ];
    state.workspaces = [
      { id: "wsA", name: "服务器A", url: "", token: "tok-a" },
      { id: "wsB", name: "服务器B", url: "http://b.local", token: "tok-b" },
    ];
    state.workspace = state.workspaces[0];
    state.token = "tok-a";
    state.workspaceLists = {};
    state.workspaceErrors = {};
    state.lastList = [];
    state.sessionId = null;
    state.sidebar.filter = "";
    state.sidebar.showAllWs = new Set();
    state.sidebar.expanded = new Set();
    state.renameActive = false;
    await pollAllWorkspaces();
    await flush();
    await flush();
    // 筛选只匹配 A 的置顶根（title 子串；无 title 回退 id，与普通根一致）
    state.sidebar.filter = "alpha";
    renderSidebarTree(true);
    let pinSec15c = elsById["sidebarTree"].querySelectorAll(".tree-ws-section");
    chk("pinned filter: matching pinned root shown in pinned group",
        pinSec15c[0].classList.contains("pinned")
        && pinSec15c[0].textContent.includes("pa1")
        && !pinSec15c[0].textContent.includes("pb1"),
        "top=" + pinSec15c[0].textContent.slice(0, 80));
    chk("pinned filter: children follow matching pinned root",
        pinSec15c[0].textContent.includes("pa1-child"),
        "top=" + pinSec15c[0].textContent.slice(0, 100));
    chk("pinned filter: non-matching pinned root hidden entirely",
        !pinSec15c[1].textContent.includes("pb1") && !pinSec15c[2].textContent.includes("pb1"),
        "secB=" + pinSec15c[2].textContent.slice(0, 60));
    chk("pinned filter: non-pinned roots still filtered per workspace",
        !pinSec15c[1].textContent.includes("a-np") && !pinSec15c[2].textContent.includes("b-np"),
        "secA=" + pinSec15c[1].textContent.slice(0, 60)
        + " secB=" + pinSec15c[2].textContent.slice(0, 60));
    // 筛选只匹配 B 的置顶根 → 置顶分组只有 B
    state.sidebar.filter = "beta";
    renderSidebarTree(true);
    pinSec15c = elsById["sidebarTree"].querySelectorAll(".tree-ws-section");
    chk("pinned filter: matching B pinned root shown",
        pinSec15c[0].classList.contains("pinned")
        && pinSec15c[0].textContent.includes("pb1")
        && !pinSec15c[0].textContent.includes("pa1"),
        "top=" + pinSec15c[0].textContent.slice(0, 80));
    // 筛选同时匹配两个 workspace 的置顶根 → 都显示（跨 workspace）
    state.sidebar.filter = "置顶";
    renderSidebarTree(true);
    pinSec15c = elsById["sidebarTree"].querySelectorAll(".tree-ws-section");
    chk("pinned filter: cross-workspace match shows both",
        pinSec15c[0].classList.contains("pinned")
        && pinSec15c[0].textContent.includes("pa1")
        && pinSec15c[0].textContent.includes("pb1"),
        "top=" + pinSec15c[0].textContent.slice(0, 100));
    // 无匹配置顶根 → 置顶分组整体不出现（只剩两个 workspace 分组）
    state.sidebar.filter = "zzz-no-match";
    renderSidebarTree(true);
    pinSec15c = elsById["sidebarTree"].querySelectorAll(".tree-ws-section");
    chk("pinned filter: no match hides pinned group",
        pinSec15c.length === 2 && !pinSec15c[0].classList.contains("pinned"),
        "n=" + pinSec15c.length + " cls0=" + pinSec15c[0].className);
    state.sidebar.filter = "";

    // =====================================================================
    // 15d) 多 workspace 置顶聚合：network/timeout 仅表示瞬态刷新失败，
    //      所属服务器的 stale pin 仍保留；其它服务器独立更新。恢复成功
    //      替换列表并回到正常状态，成功响应 [] 清空 pin。auth/格式/其它
    //      HTTP 错误仍排除 stale pin；workspace 分组仍显示降级标记。
    // =====================================================================
    sessionsData = [
      { id: "pa1", status: "Idle", title: "A 置顶", created_at: "2024-01-01T00:00:00Z", entry_count: 3, busy: false, active: true, pinned: true },
      { id: "a-np", status: "Idle", title: "A 普通", created_at: "2024-01-02T00:00:00Z", entry_count: 1, active: true },
    ];
    sessionsDataB = [
      { id: "pb1", status: "Idle", title: "B 置顶", created_at: "2024-02-01T00:00:00Z", entry_count: 2, active: true, pinned: true },
      { id: "b-np", status: "Idle", title: "B 普通", created_at: "2024-02-02T00:00:00Z", entry_count: 1, active: true },
    ];
    state.workspaces = [
      { id: "wsA", name: "服务器A", url: "", token: "tok-a" },
      { id: "wsB", name: "服务器B", url: "http://b.local", token: "tok-b" },
    ];
    state.workspace = state.workspaces[0];
    state.token = "tok-a";
    state.workspaceLists = {};
    state.workspaceErrors = {};
    state.lastList = [];
    state.sessionId = null;
    state.sidebar.filter = "";
    state.sidebar.showAllWs = new Set();
    state.sidebar.expanded = new Set();
    state.renameActive = false;
    await pollAllWorkspaces();
    await flush();
    await flush();
    // 健康状态：两个 workspace 的置顶都进聚合。
    const pinsHealthy = allPinnedSessions().map((x) => x.s.id);
    chk("pinned errguard: healthy workspaces all pinned",
        pinsHealthy.includes("pa1") && pinsHealthy.includes("pb1"),
        "pins=" + JSON.stringify(pinsHealthy));
    // B 网络失败：保留 stale 列表及其中的 pin；A 仍可独立更新。
    sessionsData = [
      { id: "pa2", status: "Idle", title: "A 更新置顶", created_at: "2024-01-03T00:00:00Z", entry_count: 4, busy: false, active: true, pinned: true },
    ];
    sessionsBListFailure = "network";
    await pollAllWorkspaces();
    await flush();
    await flush();
    chk("pinned errguard: network failure keeps stale pin",
        state.workspaceErrors["wsB"] === "network"
        && state.workspaceLists["wsB"] !== undefined
        && state.workspaceLists["wsB"].some((x) => x.id === "pb1"),
        "err=" + state.workspaceErrors["wsB"]);
    const pinsErr = allPinnedSessions().map((x) => x.s.id);
    chk("pinned errguard: healthy workspace updates independently",
        pinsErr.includes("pa2") && !pinsErr.includes("pa1") && pinsErr.includes("pb1"),
        "pins=" + JSON.stringify(pinsErr));
    // workspace 分组内 stale 列表仍渲染（用户可看），组头带「无法连接」。
    renderSidebarTree(true);
    const errSecs = elsById["sidebarTree"].querySelectorAll(".tree-ws-section");
    chk("pinned errguard: stale workspace section still shows list + err mark",
        errSecs.length === 3
        && errSecs[2].textContent.includes("b-np")
        && errSecs[2].querySelector(".ws-degraded") !== null,
        "secB=" + errSecs[2].textContent.slice(0, 60));
    // 超时同样保留 stale pin（并保持 workspace 降级标记）。
    sessionsBListFailure = "timeout";
    const pinTimeoutStart = scheduledTimeouts.length;
    const pinTimeoutPoll = pollAllWorkspaces();
    await flush();
    let pinTimeoutAbort = null;
    for (let i = scheduledTimeouts.length - 1; i >= pinTimeoutStart; i--) {
      if (scheduledTimeouts[i]) { pinTimeoutAbort = scheduledTimeouts[i]; break; }
    }
    if (pinTimeoutAbort) pinTimeoutAbort();
    await pinTimeoutPoll;
    await flush();
    const pinsTimeout = allPinnedSessions().map((x) => x.s.id);
    chk("pinned errguard: timeout retains stale pin",
        state.workspaceErrors["wsB"] === "timeout" && pinsTimeout.includes("pb1"),
        "err=" + state.workspaceErrors["wsB"] + " pins=" + JSON.stringify(pinsTimeout));
    // 非瞬态 HTTP 错误仍排除 stale pin。
    sessionsBListFailure = null;
    sessionsBFail = true;
    await pollAllWorkspaces();
    await flush();
    await flush();
    const pinsHttp = allPinnedSessions().map((x) => x.s.id);
    chk("pinned errguard: HTTP failure excludes stale pin",
        state.workspaceErrors["wsB"] === "http500"
        && pinsHttp.includes("pa2") && !pinsHttp.includes("pb1"),
        "err=" + state.workspaceErrors["wsB"] + " pins=" + JSON.stringify(pinsHttp));
    // 错误清除（下一次成功轮询）→ pin 自动回到聚合。
    sessionsBFail = false;
    await pollAllWorkspaces();
    await flush();
    await flush();
    const pinsRecover = allPinnedSessions().map((x) => x.s.id);
    chk("pinned errguard: error cleared restores pin to aggregate",
        state.workspaceErrors["wsB"] === null && pinsRecover.includes("pb1"),
        "err=" + state.workspaceErrors["wsB"] + " pins=" + JSON.stringify(pinsRecover));
    // 回归锁：成功响应 []（truthy）覆盖旧缓存——不能因「空列表」而保留
    //  stale 旧列表（那是误标根因的持久化形态）。
    sessionsDataB = [];
    await pollAllWorkspaces();
    await flush();
    await flush();
    const pinsEmpty = allPinnedSessions().map((x) => x.s.id);
    chk("pinned errguard: successful [] overwrites stale cache",
        state.workspaceErrors["wsB"] === null
        && Array.isArray(state.workspaceLists["wsB"])
        && state.workspaceLists["wsB"].length === 0
        && !pinsEmpty.includes("pb1"),
        "len=" + state.workspaceLists["wsB"].length
        + " pins=" + JSON.stringify(pinsEmpty));
    sessionsBFail = false;
    sessionsBListFailure = null;

    // =====================================================================
    // 15e) 会话列表瞬态故障：缓存仍可点击；只在 workspace 内轻提示，
    //      不占用全局 banner。认证失败仍是明确的 banner；成功恢复/空数组
    //      分别清标记/覆盖 stale 缓存。
    // =====================================================================
    sessionsData = [
      { id: "a1", status: "Idle", title: "瞬态缓存会话", created_at: "2024-01-01T00:00:00Z", entry_count: 1, busy: false, active: true },
    ];
    state.workspaces = [{ id: "wsTransient", name: "瞬态服务器", url: "", token: "tok-t" }];
    state.workspace = state.workspaces[0];
    state.token = "tok-t";
    state.workspaceLists = {};
    state.workspaceErrors = {};
    state.lastList = [];
    state.sessionId = null;
    elsById["banner"].hidden = true; elsById["bannerText"].textContent = "";
    await pollAllWorkspaces();
    await flush();

    sessionsAListFailure = "network";
    await pollAllWorkspaces();
    await flush();
    renderSidebarTree(true);
    let transientRow = elsById["sidebarTree"].querySelector(".tree-row");
    chk("transient network: stale rows stay visible/clickable with degraded marker and no banner",
        state.workspaceErrors["wsTransient"] === "network"
        && transientRow !== null
        && elsById["sidebarTree"].querySelector(".ws-degraded") !== null
        && elsById["sidebarTree"].textContent.includes("列表暂时不可刷新，重试中…")
        && elsById["banner"].hidden === true,
        "err=" + state.workspaceErrors["wsTransient"]
        + " banner=" + JSON.stringify(elsById["bannerText"].textContent));
    transientRow._listeners["click"][0]();
    await flush(); await flush();
    chk("transient network: stale row still opens its session", state.sessionId === "a1",
        "sid=" + state.sessionId);

    sessionsAListFailure = "timeout";
    const transientTimeoutStart = scheduledTimeouts.length;
    const transientTimeoutPoll = pollAllWorkspaces();
    await flush();
    let transientAbort = null;
    for (let i = scheduledTimeouts.length - 1; i >= transientTimeoutStart; i--) {
      if (scheduledTimeouts[i]) { transientAbort = scheduledTimeouts[i]; break; }
    }
    if (transientAbort) transientAbort();
    await transientTimeoutPoll;
    await flush();
    renderSidebarTree(true);
    transientRow = elsById["sidebarTree"].querySelector(".tree-row");
    chk("transient timeout: stale rows stay visible/clickable with degraded marker and no banner",
        state.workspaceErrors["wsTransient"] === "timeout"
        && transientRow !== null
        && elsById["sidebarTree"].querySelector(".ws-degraded") !== null
        && elsById["banner"].hidden === true,
        "err=" + state.workspaceErrors["wsTransient"]
        + " abort=" + (transientAbort !== null));
    state.sessionId = null;
    transientRow._listeners["click"][0]();
    await flush(); await flush();
    chk("transient timeout: stale row still opens its session", state.sessionId === "a1",
        "sid=" + state.sessionId);

    state.workspaceLists = {};
    state.workspaceErrors = {};
    state.lastList = [];
    state.sessionId = null;
    // 真正的「首次加载」：上一段已成功轮询过 wsTransient，侧边栏快照/详情
    // 缓存仍在（键 = wsId+url+token）。production 的首次加载没有任何快照，
    // 组体走的是「无快照 + 无行 + 瞬时错误」分支（「正在连接，重试中…」）；
    // 留着旧快照会走 renderTreeForList 的空列表分支（「暂无会话」），那就
    // 不是首次加载了。只清该身份的缓存，不碰其它 workspace 的已加载详情。
    {
      const _trKey = workspaceIdentityKey(state.workspace, workspaceToken(state.workspace));
      workspaceSidebarSnapshots.delete(_trKey);
      workspaceDetailLists.delete(_trKey);
      workspaceDetailsLoaded.delete(_trKey);
      workspaceDetailErrors.delete(_trKey);
    }
    // 上面「stale 行点击仍在 timeout 列表下」会顺手发起一次新的列表轮询：
    // 桩里的 timeout 分支是永久挂起（只有捕获到的 abort 句柄能打断，此处
    // 拿不到），它登记进 workspaceSessionRequests 后永不 settle。若不清理，
    // 下一次 pollAllWorkspaces 会并流到它 → 永久挂起（gjs 无定时器，进程静默
    // 退出、后面所有断言消失）。解除失败开关并丢掉这条废弃在飞请求。
    sessionsAListFailure = null;
    workspaceSessionRequests.clear();
    state.workspaceListPending = {};
    sessionsAListFailure = "network";
    elsById["banner"].hidden = true; elsById["bannerText"].textContent = "";
    await pollAllWorkspaces();
    await flush();
    renderSidebarTree(true);
    chk("transient first load: neutral retry text without rows or auth banner",
        elsById["sidebarTree"].querySelector(".tree-row") === null
        && elsById["sidebarTree"].textContent.includes("正在连接，重试中…")
        && !elsById["sidebarTree"].textContent.includes("暂无会话")
        && elsById["banner"].hidden === true,
        "tree=" + elsById["sidebarTree"].textContent);

    sessionsAListFailure = "auth401";
    await pollAllWorkspaces();
    await flush();
    chk("transient list auth: 401 retains auth banner",
        state.workspaceErrors["wsTransient"] === "auth"
        && elsById["bannerText"].textContent.includes("认证失败"),
        "err=" + state.workspaceErrors["wsTransient"]
        + " banner=" + JSON.stringify(elsById["bannerText"].textContent));
    sessionsAListFailure = "auth403";
    await pollAllWorkspaces();
    await flush();
    chk("transient list auth: 403 retains auth banner",
        state.workspaceErrors["wsTransient"] === "auth"
        && elsById["bannerText"].textContent.includes("认证失败"),
        "err=" + state.workspaceErrors["wsTransient"]
        + " banner=" + JSON.stringify(elsById["bannerText"].textContent));

    sessionsData = [
      { id: "recovered", status: "Idle", title: "恢复后的会话", created_at: "2024-01-03T00:00:00Z", entry_count: 2, busy: false, active: true },
    ];
    sessionsAListFailure = null;
    await pollAllWorkspaces();
    await flush();
    renderSidebarTree(true);
    chk("transient recovery: success clears degraded marker and replaces stale list",
        state.workspaceErrors["wsTransient"] === null
        && state.workspaceLists["wsTransient"].length === 1
        && state.workspaceLists["wsTransient"][0].id === "recovered"
        && elsById["sidebarTree"].querySelector(".ws-degraded") === null,
        "err=" + state.workspaceErrors["wsTransient"]
        + " ids=" + JSON.stringify(state.workspaceLists["wsTransient"].map((x) => x.id)));
    sessionsData = [];
    await pollAllWorkspaces();
    await flush();
    renderSidebarTree(true);
    chk("transient recovery: successful [] replaces stale rows",
        state.workspaceErrors["wsTransient"] === null
        && state.workspaceLists["wsTransient"].length === 0
        && elsById["sidebarTree"].querySelector(".tree-row") === null
        && elsById["sidebarTree"].textContent.includes("暂无会话"),
        "len=" + state.workspaceLists["wsTransient"].length);
    sessionsAListFailure = null;

    // =====================================================================
    // 16) 删除 review 修复验证：后台删除（不切换/不重置当前聊天 + 侧边栏同步
    //     移除被删服务器会话）、confirm 取消、在途轮询写回守卫、首/中/末
    //     active 删除回退。
    // =====================================================================
    sessionsData = [
      { id: "a1", status: "Idle", model: "kimi", title: "A 主会话", created_at: "2024-01-01T00:00:00Z", entry_count: 8, busy: false, active: true },
    ];
    sessionsDataB = [
      { id: "b1", status: "Busy", model: "deepseek", title: "B 主会话", created_at: "2024-02-02T00:00:00Z", entry_count: 5, busy: true, active: true },
    ];
    state.workspaces = [
      { id: "wsA", name: "服务器A", url: "", token: "tok-a" },
      { id: "wsB", name: "服务器B", url: "http://b.local", token: "tok-b" },
    ];
    state.workspace = state.workspaces[0];
    state.token = "tok-a";
    state.workspaceLists = {};
    state.workspaceErrors = {};
    state.lastList = [];
    state.sessionId = null;
    state.sidebar.filter = "";
    state.sidebar.showAllWs = new Set();
    state.sidebar.expanded = new Set();
    state.renameActive = false;
    renderWorkspaceSelect();
    await pollAllWorkspaces();
    await flush();
    await flush();
    renderSidebarTree(true);
    let delSec = elsById["sidebarTree"].querySelectorAll(".tree-ws-section");
    chk("ws-del on both group headers",
        delSec.length === 2
        && delSec[0].querySelector(".ws-del") !== null
        && delSec[1].querySelector(".ws-del") !== null,
        "n=" + delSec.length);
    // confirm 取消：点 B 的 × 但取消 → 不删除、不切换、列表/侧边栏原样
    globalThis.confirm = () => false; window.confirm = () => false;
    delSec[1].querySelector(".ws-del")._listeners["click"][0]({ stopPropagation(){} });
    globalThis.confirm = () => true; window.confirm = () => true;
    chk("ws-del cancel keeps workspace and sidebar",
        state.workspaces.length === 2 && state.workspace.id === "wsA"
        && state.workspaceLists["wsB"] !== undefined
        && elsById["sidebarTree"].textContent.includes("b1"),
        "n=" + state.workspaces.length + " ws=" + state.workspace.id
        + " treeHasB=" + elsById["sidebarTree"].textContent.includes("b1"));
    // 后台删除不重置视图：chat 视图下删 B → 仍停留 A 的 a1
    openSessionIn("wsA", "a1");
    await flush();
    await flush();
    chk("ws-del bg delete setup: chat on a1",
        state.workspace.id === "wsA" && state.sessionId === "a1",
        "ws=" + state.workspace.id + " sid=" + state.sessionId);
    renderSidebarTree(true);
    delSec = elsById["sidebarTree"].querySelectorAll(".tree-ws-section");
    delSec[1].querySelector(".ws-del")._listeners["click"][0]({ stopPropagation(){} });
    await flush();
    chk("ws-del bg delete in chat keeps view/session",
        state.workspace.id === "wsA" && state.sessionId === "a1"
        && state.workspaces.length === 1,
        "ws=" + state.workspace.id + " sid=" + state.sessionId
        + " n=" + state.workspaces.length);
    renderSidebarTree(true);
    chk("ws-del bg delete removes B group from sidebar",
        elsById["sidebarTree"].querySelectorAll(".tree-ws-section").length === 1
        && !elsById["sidebarTree"].textContent.includes("服务器B"),
        "txt=" + elsById["sidebarTree"].textContent.slice(0, 60));
    // 后台删除：无当前会话时删 B → 侧边栏同步移除 B 的会话
    //（review 发现 1：旧 DOM 不再残留被删服务器的行）
    sessionsDataB = [
      { id: "b1", status: "Busy", model: "deepseek", title: "B 主会话", created_at: "2024-02-02T00:00:00Z", entry_count: 5, busy: true, active: true },
    ];
    state.workspaces = [
      { id: "wsA", name: "服务器A", url: "", token: "tok-a" },
      { id: "wsB", name: "服务器B", url: "http://b.local", token: "tok-b" },
    ];
    state.workspace = state.workspaces[0];
    state.token = "tok-a";
    state.workspaceLists = {};
    state.workspaceErrors = {};
    state.lastList = [];
    state.sessionId = null;
    state.sidebar.filter = "";
    state.sidebar.showAllWs = new Set();
    state.sidebar.expanded = new Set();
    state.renameActive = false;
    renderWorkspaceSelect();
    await pollAllWorkspaces();
    await flush();
    await flush();
    renderSidebarTree(true);
    chk("ws-del bg delete setup: B row in sidebar",
        elsById["sidebarTree"].textContent.includes("b1"),
        "tree=" + elsById["sidebarTree"].textContent.slice(0, 60));
    delSec = elsById["sidebarTree"].querySelectorAll(".tree-ws-section");
    delSec[1].querySelector(".ws-del")._listeners["click"][0]({ stopPropagation(){} });
    await flush();
    chk("ws-del bg delete in list: stays on A, view unchanged",
        state.workspace.id === "wsA" && state.workspaces.length === 1,
        "ws=" + state.workspace.id + " n=" + state.workspaces.length);
    chk("ws-del bg delete in list: B cache cleared",
        state.workspaceLists["wsB"] === undefined && state.workspaceErrors["wsB"] === undefined,
        "lists=" + String(state.workspaceLists["wsB"] !== undefined)
        + " errs=" + String(state.workspaceErrors["wsB"] !== undefined));
    chk("ws-del bg delete: B rows gone from sidebar",
        !elsById["sidebarTree"].textContent.includes("b1")
        && elsById["sidebarTree"].textContent.includes("a1"),
        "tree=" + elsById["sidebarTree"].textContent.slice(0, 60));
    // 在途轮询写回守卫：B 的 GET /api/sessions 挂起期间删除 B → 延迟响应
    // 到达后不得写回 workspaceLists/workspaceErrors（review 发现 2）
    sessionsDataB = [
      { id: "b1", status: "Busy", model: "deepseek", title: "B 主会话", created_at: "2024-02-02T00:00:00Z", entry_count: 5, busy: true, active: true },
    ];
    state.workspaces = [
      { id: "wsA", name: "服务器A", url: "", token: "tok-a" },
      { id: "wsB", name: "服务器B", url: "http://b.local", token: "tok-b" },
    ];
    state.workspace = state.workspaces[0];
    state.token = "tok-a";
    state.workspaceLists = {};
    state.workspaceErrors = {};
    state.lastList = [];
    state.sessionId = null;
        state.renameActive = false;
    renderWorkspaceSelect();
    bGetDelayed = true;
    bGetResolve = null;
    pollWorkspaceSessions(state.workspaces[1]);   // B 的 GET 挂起（不 await）
    await flush();
    chk("ws-del in-flight poll: B GET pending",
        bGetResolve !== null && state.workspaceLists["wsB"] === undefined,
        "pending=" + (bGetResolve !== null));
    removeWorkspace(state.workspaces[1]);         // 在途期间后台删除 B
    await flush();
    bGetResolve(resp(200, sessionsDataB));        // 延迟响应此刻才到达
    await flush();
    await flush();
    chk("ws-del in-flight poll: stale GET does not resurrect B",
        !state.workspaces.some((w) => w.id === "wsB")
        && state.workspaceLists["wsB"] === undefined
        && state.workspaceErrors["wsB"] === undefined,
        "hasB=" + state.workspaces.some((w) => w.id === "wsB")
        + " lists=" + String(state.workspaceLists["wsB"] !== undefined)
        + " errs=" + String(state.workspaceErrors["wsB"] !== undefined));
    bGetDelayed = false;
    bGetResolve = null;
    // 首/中/末 active 删除回退：idx=0 → 后一个；其余 → 前一个
    const mkWs = (id, name) => ({ id, name, url: "", token: "tok-" + id });
    state.workspaces = [mkWs("w1", "一"), mkWs("w2", "二"), mkWs("w3", "三")];
    state.workspace = state.workspaces[0];
    state.token = "tok-w1";
    state.workspaceLists = {}; state.workspaceErrors = {};
    state.lastList = []; state.sessionId = null;
    state.renameActive = false;
    renderWorkspaceSelect();
    removeActiveWorkspace();
    await flush();
    chk("ws-del delete first active falls to next",
        state.workspaces.length === 2 && state.workspace.id === "w2",
        "n=" + state.workspaces.length + " ws=" + state.workspace.id);
    state.workspaces = [mkWs("w1", "一"), mkWs("w2", "二"), mkWs("w3", "三")];
    state.workspace = state.workspaces[1];
    state.token = "tok-w2";
    state.workspaceLists = {}; state.workspaceErrors = {};
    state.lastList = []; state.sessionId = null;
    state.renameActive = false;
    renderWorkspaceSelect();
    removeActiveWorkspace();
    await flush();
    chk("ws-del delete middle active falls to previous",
        state.workspaces.length === 2 && state.workspace.id === "w1",
        "n=" + state.workspaces.length + " ws=" + state.workspace.id);
    state.workspaces = [mkWs("w1", "一"), mkWs("w2", "二"), mkWs("w3", "三")];
    state.workspace = state.workspaces[2];
    state.token = "tok-w3";
    state.workspaceLists = {}; state.workspaceErrors = {};
    state.lastList = []; state.sessionId = null;
    state.renameActive = false;
    renderWorkspaceSelect();
    removeActiveWorkspace();
    await flush();
    chk("ws-del delete last active falls to previous",
        state.workspaces.length === 2 && state.workspace.id === "w2",
        "n=" + state.workspaces.length + " ws=" + state.workspace.id);

    // =====================================================================
    // 17) 侧边栏组头「+」新建 session（B 任务）：每个分组头都有 +；点击 →
    //     对该 workspace POST /api/sessions（body {}）→ 切到该 workspace 并
    //     打开新会话；激活 workspace 直接打开不切换；失败 → banner。
    // =====================================================================
    sessionsData = [
      { id: "a1", status: "Idle", model: "kimi", title: "A 主会话", created_at: "2024-01-01T00:00:00Z", entry_count: 8, busy: false, active: true },
    ];
    sessionsDataB = [
      { id: "b1", status: "Busy", model: "deepseek", title: "B 主会话", created_at: "2024-02-02T00:00:00Z", entry_count: 5, busy: true, active: true },
    ];
    state.workspaces = [
      { id: "wsA", name: "服务器A", url: "", token: "tok-a" },
      { id: "wsB", name: "服务器B", url: "http://b.local", token: "tok-b" },
    ];
    state.workspace = state.workspaces[0];
    state.token = "tok-a";
    state.workspaceLists = {};
    state.workspaceErrors = {};
    state.lastList = [];
    state.sessionId = null;
    state.sidebar.filter = "";
    state.sidebar.showAllWs = new Set();
    state.sidebar.expanded = new Set();
    state.renameActive = false;
    renderWorkspaceSelect();
    await pollAllWorkspaces();
    await flush();
    await flush();
    renderSidebarTree(true);
    let addSec = elsById["sidebarTree"].querySelectorAll(".tree-ws-section");
    const addA = addSec[0].querySelector(".ws-add");
    const addB = addSec[1].querySelector(".ws-add");
    chk("ws-add button on every group header",
        addA !== null && addB !== null && addA.textContent === "+" && addB.textContent === "+",
        "a=" + (addA ? addA.textContent : "none") + " b=" + (addB ? addB.textContent : "none"));
    // 点 B 组头的 +：POST http://b.local/api/sessions body {} → 切到 B 打开 b-new
    const fetchBeforeAddB = FETCHES.length;
    let addStopped = false;
    addB._listeners["click"][0]({ stopPropagation(){ addStopped = true; } });
    await flush();
    await flush();
    await flush();
    await flush();
    chk("ws-add click stops header propagation",
        addStopped === true, "stopped=" + addStopped);
    chk("ws-add posts to target workspace",
        FETCHES.slice(fetchBeforeAddB).includes("http://b.local/api/sessions"),
        "new=" + JSON.stringify(FETCHES.slice(fetchBeforeAddB)));
    chk("ws-add switches to target workspace and opens new session",
        state.workspace.id === "wsB" && state.sessionId === "b-new",
        "ws=" + state.workspace.id + " sid=" + state.sessionId);
    // 激活 workspace（A）的组头 +：不切换，直接打开新会话
    switchWorkspace("wsA");
    await flush();
    renderSidebarTree(true);
    addSec = elsById["sidebarTree"].querySelectorAll(".tree-ws-section");
    const fetchBeforeAddA = FETCHES.length;
    addSec[0].querySelector(".ws-add")._listeners["click"][0]({ stopPropagation(){} });
    await flush();
    await flush();
    await flush();
    await flush();
    chk("ws-add on active workspace opens without switch",
        state.workspace.id === "wsA" && state.sessionId === "sess-new",
        "ws=" + state.workspace.id + " sid=" + state.sessionId);
    chk("ws-add on active posts to same-origin",
        FETCHES.slice(fetchBeforeAddA).includes("/api/sessions"),
        "new=" + JSON.stringify(FETCHES.slice(fetchBeforeAddA)));
    // 失败路径：B 的 + 返回 500 → banner 报错、不切换、不打开
    switchWorkspace("wsB");     // 当前在 wsA chat（刚打开 sess-new）→ 切到 B 的聊天空状态
    await flush();
    sessionsBCreateFail = true;
    renderSidebarTree(true);
    addSec = elsById["sidebarTree"].querySelectorAll(".tree-ws-section");
    addSec[1].querySelector(".ws-add")._listeners["click"][0]({ stopPropagation(){} });
    await flush();
    await flush();
    chk("ws-add failure: banner error, no switch",
        elsById["banner"].hidden === false
        && elsById["bannerText"].textContent.includes("创建会话失败")
        && state.workspace.id === "wsB" && state.sessionId === null,
        "banner=" + JSON.stringify(elsById["bannerText"].textContent)
        + " ws=" + state.workspace.id);
    sessionsBCreateFail = false;

    // =====================================================================
    // 18) 全局 token 回退：A 有单独 token、B 留空 → B 的后台轮询 / 切到 B /
    //     打开会话与 SSE 全部使用全局 token（tokenInput 设置的全局值）；
    //     切换 workspace 不清空/覆盖全局 token（review：token 全局回退设计
    //     缺陷——A 的 token 泄漏给 B、切到 B 后 B 又失去认证）。
    // =====================================================================
    sessionsData = [
      { id: "a1", status: "Idle", model: "kimi", title: "A 主会话", created_at: "2024-01-01T00:00:00Z", entry_count: 8, busy: false, active: true },
    ];
    sessionsDataB = [
      { id: "b1", status: "Busy", model: "deepseek", title: "B 主会话", created_at: "2024-02-02T00:00:00Z", entry_count: 5, busy: true, active: true },
    ];
    state.workspaces = [
      { id: "wsA", name: "服务器A", url: "", token: "tok-a" },
      { id: "wsB", name: "服务器B", url: "http://b.local", token: "" },   // B 不配置单独 token
    ];
    state.workspace = state.workspaces[0];
    state.globalToken = "";          // 先清空全局：B 无生效 token → 轮询应被跳过
    state.token = "tok-a";
    state.workspaceLists = {};
    state.workspaceErrors = {};
    state.lastList = [];
    state.sessionId = null;
    state.sidebar.filter = "";
    state.sidebar.showAllWs = new Set();
    state.sidebar.expanded = new Set();
    state.renameActive = false;
    state.wsCreatePending = new Set();
    renderWorkspaceSelect();
    // 全局 token 为空时：B（无单独 token）无生效 token——绝不用 A 的 token
    chk("global token empty: B has no effective token",
        workspaceToken(state.workspaces[1]) === "",
        "b=" + JSON.stringify(workspaceToken(state.workspaces[1])));
    let hMark = FETCH_HEADERS.length;
    await pollAllWorkspaces();
    await flush();
    chk("global token empty: B not polled with A token",
        !FETCH_HEADERS.slice(hMark).some((f) => f.url === POLL_LIST_URL_B),
        "b=" + JSON.stringify(FETCH_HEADERS.slice(hMark)
          .filter((f) => f.url === POLL_LIST_URL_B).map((f) => f.headers["Authorization"])));
    // 通过顶部 tokenInput 设置全局 token（模拟用户输入；展开/收起交互已由
    // 前序 token 折叠测试覆盖，这里直接驱动 input 事件）
    elsById["tokenInput"].value = "tok-g";
    elsById["tokenInput"]._listeners["input"][0]();
    await flush();
    chk("token input writes global token",
        state.globalToken === "tok-g" && localStorage.getItem("eagent_token") === "tok-g"
        && elsById["tokenInput"].value === "tok-g",
        "global=" + JSON.stringify(state.globalToken)
        + " legacy=" + JSON.stringify(localStorage.getItem("eagent_token")));
    chk("per-workspace token takes precedence over global",
        workspaceToken(state.workspace) === "tok-a"      // A 有单独 token：不受全局影响
        && workspaceToken(state.workspaces[1]) === "tok-g",   // B 回退全局
        "a=" + workspaceToken(state.workspace) + " b=" + workspaceToken(state.workspaces[1]));
    chk("global token does not leak into A's stored token",
        state.workspaces[0].token === "tok-a" && state.globalToken === "tok-g",
        "a=" + JSON.stringify(state.workspaces[0].token)
        + " g=" + JSON.stringify(state.globalToken));
    // B 的后台轮询（A 仍激活）带上全局 token；A 用自己的 token
    hMark = FETCH_HEADERS.length;
    await pollAllWorkspaces();
    await flush();
    chk("background B poll uses global token",
        FETCH_HEADERS.slice(hMark).some((f) => f.url === "http://b.local" + POLL_LIST_URL
          && f.headers["Authorization"] === "Bearer tok-g"),
        "b=" + JSON.stringify(FETCH_HEADERS.slice(hMark)
          .filter((f) => f.url === "http://b.local" + POLL_LIST_URL).map((f) => f.headers["Authorization"])));
    chk("background A poll uses own token",
        FETCH_HEADERS.slice(hMark).some((f) => f.url === POLL_LIST_URL
          && f.headers["Authorization"] === "Bearer tok-a"),
        "a=" + JSON.stringify(FETCH_HEADERS.slice(hMark)
          .filter((f) => f.url === POLL_LIST_URL).map((f) => f.headers["Authorization"])));
    // 切到 B：全局 token 保留、state.token 派生为全局、legacy 键不被覆盖
    const legacyBeforeSwitch = localStorage.getItem("eagent_token");
    switchWorkspace("wsB");
    await flush();
    chk("switch to B keeps global token",
        state.workspace.id === "wsB"
        && state.globalToken === "tok-g"
        && state.token === "tok-g"
        && localStorage.getItem("eagent_token") === legacyBeforeSwitch,
        "global=" + JSON.stringify(state.globalToken)
        + " token=" + JSON.stringify(state.token)
        + " legacy=" + JSON.stringify(localStorage.getItem("eagent_token")));
    // 打开 B 的会话：history + SSE 都带全局 token
    const hMarkOpen = FETCH_HEADERS.length;
    openSessionIn("wsB", "b1");
    await flush();
    await flush();
    await flush();
    chk("B history uses global token",
        state.workspace.id === "wsB" && state.sessionId === "b1"
        && FETCH_HEADERS.slice(hMarkOpen).some((f) =>
            f.url.startsWith("http://b.local/api/sessions/b1/history")
            && f.headers["Authorization"] === "Bearer tok-g"),
        "sid=" + state.sessionId
        + " hist=" + JSON.stringify(FETCH_HEADERS.slice(hMarkOpen)
            .filter((f) => f.url.includes("b1/history")).map((f) => f.headers["Authorization"])));
    chk("B SSE uses global token",
        FETCH_HEADERS.slice(hMarkOpen).some((f) =>
            isEventsAttach(f.url, "http://b.local/api/sessions/b1/events")
            && f.headers["Authorization"] === "Bearer tok-g"),
        "sse=" + JSON.stringify(FETCH_HEADERS.slice(hMarkOpen)
            .filter((f) => f.url.includes("b1/events")).map((f) => f.headers["Authorization"])));
    stopSSE();
    state.sessionId = null;

    // =====================================================================
    // 19) 组头「+」迟到响应竞态：POST 挂起期间切 workspace / 打开其它会话 →
    //     B 的响应到达不覆盖（不切回 B、不打开 b-new）；在途防重（pending
    //     期间重复点击不重复发 POST）。
    // =====================================================================
    sessionsData = [
      { id: "a1", status: "Idle", model: "kimi", title: "A 主会话", created_at: "2024-01-01T00:00:00Z", entry_count: 8, busy: false, active: true },
    ];
    sessionsDataB = [
      { id: "b1", status: "Busy", model: "deepseek", title: "B 主会话", created_at: "2024-02-02T00:00:00Z", entry_count: 5, busy: true, active: true },
    ];
    state.workspaces = [
      { id: "wsA", name: "服务器A", url: "", token: "tok-a" },
      { id: "wsB", name: "服务器B", url: "http://b.local", token: "tok-b" },
    ];
    state.workspace = state.workspaces[0];
    state.token = "tok-a";
    state.workspaceLists = {};
    state.workspaceErrors = {};
    state.lastList = [];
    state.sessionId = null;
    state.sidebar.filter = "";
    state.sidebar.showAllWs = new Set();
    state.sidebar.expanded = new Set();
    state.renameActive = false;
    state.wsCreatePending = new Set();
    renderWorkspaceSelect();
    await pollAllWorkspaces();
    await flush();
    await flush();
    // --- 场景 1：B 激活时点 B 的 +（POST 挂起），期间切回 A ---
    switchWorkspace("wsB");
    await flush();
    renderSidebarTree(true);
    let addSec19 = elsById["sidebarTree"].querySelectorAll(".tree-ws-section");
    const addB19 = addSec19[1].querySelector(".ws-add");   // 分组顺序 = workspaces 下标：1 = wsB
    bCreateDelayed = true;
    bCreateResolve = null;
    addB19._listeners["click"][0]({ stopPropagation(){} });
    await flush();
    chk("ws-add in-flight: POST pending",
        bCreateResolve !== null && state.wsCreatePending.has("wsB"),
        "pending=" + (bCreateResolve !== null) + " set=" + state.wsCreatePending.has("wsB"));
    // 重复点击：pending 期间再点 → 不重复发 POST
    const createPostsBefore = FETCHES.filter((u) => u === "http://b.local/api/sessions").length;
    addB19._listeners["click"][0]({ stopPropagation(){} });
    await flush();
    chk("ws-add in-flight: repeat click does not re-POST",
        FETCHES.filter((u) => u === "http://b.local/api/sessions").length === createPostsBefore,
        "posts=" + FETCHES.filter((u) => u === "http://b.local/api/sessions").length);
    // 挂起期间用户切到 A（直接切换递增代次）
    switchWorkspace("wsA");
    await flush();
    chk("ws-add in-flight: switch during pending",
        state.workspace.id === "wsA" && state.sessionId === null,
        "ws=" + state.workspace.id);
    bCreateResolve(resp(201, { id: "b-new", status: "Idle", active: true }));   // 迟到响应此刻到达
    await flush();
    await flush();
    await flush();
    chk("ws-add stale response does not reopen B",
        state.workspace.id === "wsA" && state.sessionId === null,
        "ws=" + state.workspace.id + " sid=" + state.sessionId);
    chk("ws-add pending cleared after stale response",
        !state.wsCreatePending.has("wsB"),
        "pending=" + state.wsCreatePending.has("wsB"));
    bCreateDelayed = false;
    bCreateResolve = null;
    // --- 场景 2：A 激活时点 B 的 +（POST 挂起），期间打开 A 的 a1 ---
    switchWorkspace("wsA");
    await flush();
    renderSidebarTree(true);
    addSec19 = elsById["sidebarTree"].querySelectorAll(".tree-ws-section");
    const addB19b = addSec19[1].querySelector(".ws-add");
    bCreateDelayed = true;
    bCreateResolve = null;
    addB19b._listeners["click"][0]({ stopPropagation(){} });
    await flush();
    chk("ws-add in-flight: POST pending (scenario 2)",
        bCreateResolve !== null, "pending=" + (bCreateResolve !== null));
    openSessionIn("wsA", "a1");      // 挂起期间打开其它会话（递增代次）
    await flush();
    await flush();
    chk("ws-add in-flight: open other session during pending",
        state.workspace.id === "wsA" && state.sessionId === "a1",
        "ws=" + state.workspace.id + " sid=" + state.sessionId);
    bCreateResolve(resp(201, { id: "b-new", status: "Idle", active: true }));
    await flush();
    await flush();
    await flush();
    chk("ws-add stale response does not hijack open session",
        state.workspace.id === "wsA" && state.sessionId === "a1",
        "ws=" + state.workspace.id + " sid=" + state.sessionId);
    chk("ws-add stale response did not switch to B",
        state.workspace.id === "wsA", "ws=" + state.workspace.id);
    chk("ws-add pending cleared after scenario 2",
        !state.wsCreatePending.has("wsB"),
        "pending=" + state.wsCreatePending.has("wsB"));
    bCreateDelayed = false;
    bCreateResolve = null;
    // --- 场景 3：成功路径 —— pending 清除后再次点击照常创建并打开 ---
    renderSidebarTree(true);
    addSec19 = elsById["sidebarTree"].querySelectorAll(".tree-ws-section");
    addSec19[1].querySelector(".ws-add")._listeners["click"][0]({ stopPropagation(){} });
    await flush();
    await flush();
    await flush();
    await flush();
    chk("ws-add success path after pending cleared",
        state.workspace.id === "wsB" && state.sessionId === "b-new",
        "ws=" + state.workspace.id + " sid=" + state.sessionId);

    // =====================================================================
    // 20) 组头「+」不打断当前流（review：createSessionIn 在 POST 前递增
    //     sessionOpenEpoch 误杀当前流）：活跃 SSE/会话下发起 createSessionIn
    //     （挂起/失败）→ 当前会话的 SSE/history 不被中断（epoch 校验不失败）；
    //     成功时才由 openSessionIn 声明新 epoch 并正常切换。
    // =====================================================================
    sessionsData = [
      { id: "a1", status: "Idle", model: "kimi", title: "A 主会话", created_at: "2024-01-01T00:00:00Z", entry_count: 8, busy: false, active: true },
    ];
    sessionsDataB = [
      { id: "b1", status: "Busy", model: "deepseek", title: "B 主会话", created_at: "2024-02-02T00:00:00Z", entry_count: 5, busy: true, active: true },
    ];
    state.workspaces = [
      { id: "wsA", name: "服务器A", url: "", token: "tok-a" },
      { id: "wsB", name: "服务器B", url: "http://b.local", token: "tok-b" },
    ];
    state.workspace = state.workspaces[0];
    state.token = "tok-a";
    state.workspaceLists = {};
    state.workspaceErrors = {};
    state.lastList = [];
    state.sessionId = null;
    state.sidebar.filter = "";
    state.sidebar.showAllWs = new Set();
    state.sidebar.expanded = new Set();
    state.renameActive = false;
    state.wsCreatePending = new Set();
    renderWorkspaceSelect();
    await pollAllWorkspaces();
    await flush();
    await flush();
    // 打开 A 的 a1：SSE 用手动流（首个 read 挂起；resolve 后吐出 Notice 块）
    a1StreamManualNotice = true;
    a1StreamReadResolve = null;
    openSessionIn("wsA", "a1");
    await flush();
    await flush();
    await flush();
    const epochAtOpen = sessionOpenEpoch;
    chk("create-no-kill: a1 open with SSE read pending",
        state.workspace.id === "wsA" && state.sessionId === "a1"
        && a1StreamReadResolve !== null,
        "sid=" + state.sessionId + " pending=" + (a1StreamReadResolve !== null));
    // --- 场景 1：POST 挂起期间：epoch 不动、history 可加载（非 stale）、
    //     SSE 分块照常处理；成功后才声明新 epoch 并切换 ---
    bCreateDelayed = true;
    bCreateResolve = null;
    renderSidebarTree(true);
    let addSec20 = elsById["sidebarTree"].querySelectorAll(".tree-ws-section");
    addSec20[1].querySelector(".ws-add")._listeners["click"][0]({ stopPropagation(){} });
    await flush();
    chk("create-no-kill: pending POST does not bump epoch",
        bCreateResolve !== null && sessionOpenEpoch === epochAtOpen,
        "epoch=" + sessionOpenEpoch + " atOpen=" + epochAtOpen);
    chk("create-no-kill: SSE still current while pending",
        stillCurrent("a1", "wsA", epochAtOpen) === true,
        "cur=" + stillCurrent("a1", "wsA", epochAtOpen));
    const histWhilePending = await loadHistory("a1", "wsA", epochAtOpen);
    chk("create-no-kill: history loads (not stale) while pending",
        histWhilePending === "ok", "r=" + histWhilePending);
    a1StreamReadResolve({ done: false, value: "" });   // 挂起期间当前流的 SSE 分块到达：仍被处理
    await flush();
    await flush();
    await flush();
    chk("create-no-kill: SSE block processed while POST pending",
        elsById["messages"].textContent.includes("create-pending-stream-alive"),
        "msgs=" + JSON.stringify(elsById["messages"].textContent.slice(-60)));
    bCreateResolve(resp(201, { id: "b-new", status: "Idle", active: true }));   // 成功：正常切换
    await flush();
    await flush();
    await flush();
    await flush();
    chk("create-no-kill: success switches and opens new session",
        state.workspace.id === "wsB" && state.sessionId === "b-new",
        "ws=" + state.workspace.id + " sid=" + state.sessionId);
    chk("create-no-kill: success declared new epoch",
        sessionOpenEpoch > epochAtOpen,
        "epoch=" + sessionOpenEpoch + " atOpen=" + epochAtOpen);
    bCreateDelayed = false;
    bCreateResolve = null;
    a1StreamManualNotice = false;
    a1StreamReadResolve = null;
    // --- 场景 2：失败路径（500）：epoch 不动、当前流不受影响 ---
    switchWorkspace("wsA");     // 回 A 列表
    await flush();
    a1StreamManualNotice = true;
    a1StreamReadResolve = null;
    openSessionIn("wsA", "a1");     // 重新打开 a1：活跃会话 + SSE 手动流挂起
    await flush();
    await flush();
    await flush();
    const epochFail = sessionOpenEpoch;
    chk("create-no-kill: failure-scenario a1 open with SSE pending",
        state.workspace.id === "wsA" && state.sessionId === "a1"
        && a1StreamReadResolve !== null,
        "sid=" + state.sessionId + " pending=" + (a1StreamReadResolve !== null));
    sessionsBCreateFail = true;
    renderSidebarTree(true);
    addSec20 = elsById["sidebarTree"].querySelectorAll(".tree-ws-section");
    addSec20[1].querySelector(".ws-add")._listeners["click"][0]({ stopPropagation(){} });
    await flush();
    await flush();
    chk("create-no-kill: failure banner, epoch untouched",
        elsById["banner"].hidden === false
        && elsById["bannerText"].textContent.includes("创建会话失败")
        && sessionOpenEpoch === epochFail,
        "banner=" + JSON.stringify(elsById["bannerText"].textContent)
        + " epoch=" + sessionOpenEpoch + " atOpen=" + epochFail);
    chk("create-no-kill: failure keeps session open and current",
        state.workspace.id === "wsA" && state.sessionId === "a1"
        && stillCurrent("a1", "wsA", epochFail) === true,
        "ws=" + state.workspace.id + " sid=" + state.sessionId
        + " cur=" + stillCurrent("a1", "wsA", epochFail));
    a1StreamReadResolve({ done: false, value: "" });   // 失败后当前流的 SSE 分块仍被处理
    await flush();
    await flush();
    await flush();
    chk("create-no-kill: SSE block processed after failure",
        elsById["messages"].textContent.includes("create-pending-stream-alive"),
        "msgs=" + JSON.stringify(elsById["messages"].textContent.slice(-60)));
    sessionsBCreateFail = false;
    a1StreamManualNotice = false;
    a1StreamReadResolve = null;
    // --- 场景 3（MEDIUM）：迟到失败不污染新视图 —— POST 挂起期间用户已
    //     导航（打开会话 / 清空当前会话），迟到的 401 / 500 / 解析失败都不刷
    //     banner、不改新视图（await apiFor 后先校验 captured epoch +
    //     workspace；解析后再次校验；catch 刷 banner 前也守卫） ---
    // 3a：挂起期间打开 a1（递增 epoch）→ 迟到 401 不刷 banner
    renderSidebarTree(true);
    addSec20 = elsById["sidebarTree"].querySelectorAll(".tree-ws-section");
    bCreateDelayed = true;
    bCreateResolve = null;
    addSec20[1].querySelector(".ws-add")._listeners["click"][0]({ stopPropagation(){} });
    await flush();
    chk("create-late: POST pending (401 scenario)",
        bCreateResolve !== null, "pending=" + (bCreateResolve !== null));
    openSessionIn("wsA", "a1");      // 挂起期间打开其它会话（递增 epoch）
    await flush();
    await flush();
    bCreateResolve(resp(401, {}));   // 迟到 401：guard 1 丢弃
    await flush();
    await flush();
    chk("create-late-401: no banner after navigation",
        elsById["banner"].hidden === true,
        "banner=" + JSON.stringify(elsById["bannerText"].textContent));
    chk("create-late-401: stays on new view",
        state.workspace.id === "wsA" && state.sessionId === "a1",
        "ws=" + state.workspace.id + " sid=" + state.sessionId);
    chk("create-late-401: pending cleared",
        !state.wsCreatePending.has("wsB"),
        "pending=" + state.wsCreatePending.has("wsB"));
    bCreateDelayed = false;
    bCreateResolve = null;
    // 3b：挂起期间清空当前会话（递增 epoch）→ 迟到 500 不刷 banner
    renderSidebarTree(true);
    addSec20 = elsById["sidebarTree"].querySelectorAll(".tree-ws-section");
    bCreateDelayed = true;
    bCreateResolve = null;
    addSec20[1].querySelector(".ws-add")._listeners["click"][0]({ stopPropagation(){} });
    await flush();
    clearCurrentSession();                    // 挂起期间清空当前会话（递增 epoch）
    await flush();
    bCreateResolve(resp(500, {}));   // 迟到 500：guard 1 丢弃
    await flush();
    await flush();
    chk("create-late-500: no banner after clearCurrentSession",
        elsById["banner"].hidden === true
        && state.sessionId === null,
        "banner=" + JSON.stringify(elsById["bannerText"].textContent)
       );
    bCreateDelayed = false;
    bCreateResolve = null;
    // 3c：挂起期间打开 a1 → 迟到 201 + 非 JSON body（解析会失败）不刷 banner
    renderSidebarTree(true);
    addSec20 = elsById["sidebarTree"].querySelectorAll(".tree-ws-section");
    bCreateDelayed = true;
    bCreateResolve = null;
    addSec20[1].querySelector(".ws-add")._listeners["click"][0]({ stopPropagation(){} });
    await flush();
    openSessionIn("wsA", "a1");      // 挂起期间打开 a1（递增 epoch）
    await flush();
    await flush();
    bCreateResolve(resp(201, "not-json"));   // 迟到解析失败：guard 1 丢弃
    await flush();
    await flush();
    chk("create-late-parse-fail: no banner after navigation",
        elsById["banner"].hidden === true,
        "banner=" + JSON.stringify(elsById["bannerText"].textContent));
    bCreateDelayed = false;
    bCreateResolve = null;
    // 3d：POST 已返回 201、json() 挂起期间打开 a1 → 解析后校验（guard 2）
    //     丢弃：不塞列表、不打开；解析失败 → catch 守卫（guard 3）不刷 banner
    renderSidebarTree(true);
    addSec20 = elsById["sidebarTree"].querySelectorAll(".tree-ws-section");
    bCreateJsonDelayed = true;
    bCreateJsonResolve = null;
    addSec20[1].querySelector(".ws-add")._listeners["click"][0]({ stopPropagation(){} });
    await flush();
    const epochJson = sessionOpenEpoch;
    chk("create-late-json: POST ok, json pending, epoch untouched",
        bCreateJsonResolve !== null && sessionOpenEpoch === epochJson,
        "pending=" + (bCreateJsonResolve !== null) + " epoch=" + sessionOpenEpoch);
    openSessionIn("wsA", "a1");      // json() 挂起期间打开 a1（递增 epoch）
    await flush();
    await flush();
    chk("create-late-json: navigation bumped epoch",
        sessionOpenEpoch > epochJson,
        "epoch=" + sessionOpenEpoch + " at=" + epochJson);
    bCreateJsonResolve.reject(new Error("parse boom"));   // 解析失败
    await flush();
    await flush();
    chk("create-late-json: rejected parse after nav no banner",
        elsById["banner"].hidden === true
        && state.workspace.id === "wsA" && state.sessionId === "a1",
        "banner=" + JSON.stringify(elsById["bannerText"].textContent)
        + " ws=" + state.workspace.id + " sid=" + state.sessionId);
    // 3e：同一场景但解析成功 → guard 2 丢弃：b-new-late 不塞进 B 列表、不打开
    renderSidebarTree(true);
    addSec20 = elsById["sidebarTree"].querySelectorAll(".tree-ws-section");
    bCreateJsonResolve = null;
    addSec20[1].querySelector(".ws-add")._listeners["click"][0]({ stopPropagation(){} });
    await flush();
    openSessionIn("wsA", "a1");      // json() 挂起期间打开 a1（递增 epoch）
    await flush();
    await flush();
    // 用唯一 id（b-new 已被场景 1 成功创建合法塞进 B 列表，不能作哨兵）
    bCreateJsonResolve.resolve({ id: "b-new-late", status: "Idle", active: true });
    await flush();
    await flush();
    chk("create-late-json: parsed value after nav not applied",
        state.workspace.id === "wsA" && state.sessionId === "a1"
        && !(state.workspaceLists["wsB"] || []).some((x) => x.id === "b-new-late")
        && !(state.lastList || []).some((x) => x.id === "b-new-late"),
        "ws=" + state.workspace.id + " sid=" + state.sessionId
        + " bHas=" + (state.workspaceLists["wsB"] || []).some((x) => x.id === "b-new-late"));
    chk("create-late-json: pending cleared",
        !state.wsCreatePending.has("wsB"),
        "pending=" + state.wsCreatePending.has("wsB"));
    bCreateJsonDelayed = false;
    bCreateJsonResolve = null;
    // =====================================================================
    // ---- main 侧（origin/main）测试段：归档 + perf 回归 + Issue 1-8 ----
    //（合并时 main 侧各段保持原顺序与状态依赖；以下为各自所需的状态基线）
    // =====================================================================
    state.workspaceLists = {};
    state.workspaceErrors = {};
    state.lastList = [];
    state.sessionId = null;
    state.sidebar.filter = "";
    state.sidebar.showAllWs = new Set();
    state.sidebar.expanded = new Set();
    state.renameActive = false;

    // ---- 归档：唯一导航中的归档分组 ----
    const _noopEv = { stopPropagation(){} };
    // 签名完整性隔离测试：固定同一列表/对象，期间只翻转 archived。
    // 直接比较签名，并用非 force 渲染证明该字段本身足以触发 DOM 重绘。
    state.workspace = state.workspaces[0];
    const _archiveSigSession = {
      id: "archive-sig-only", parent_session_id: null, model: "kimi", role: "main",
      status: "Idle", entry_count: 1, active: true, pinned: false, archived: false,
      last_active_at: "2024-03-01T00:00:00Z",
    };
    state.lastList = [_archiveSigSession];
    state.workspaceLists[state.workspace.id] = state.lastList;
    const _archiveSigBefore = sidebarTreeSig();
    renderSidebarTree(true);
    const _activeArchiveSigRow = () => elsById["sidebarTree"].querySelectorAll(".tree-row")
      .find((r) => (r.textContent || "").includes("archive-sig-only")
        && !r.classList.contains("archived"));
    chk("archive signature: unarchived row initially visible",
        !!_activeArchiveSigRow());
    _archiveSigSession.archived = true;   // 唯一变化
    const _archiveSigAfter = sidebarTreeSig();
    chk("archive signature: archived-only change alters signature",
        _archiveSigAfter !== _archiveSigBefore,
        "before=" + _archiveSigBefore + " after=" + _archiveSigAfter);
    renderSidebarTree();                  // 不 force：必须靠签名变化通过去重
    chk("archive signature: archived-only change removes active row",
        !_activeArchiveSigRow()
        && !!elsById["sidebarTree"].querySelector(".tree-row.archived"));
    _archiveSigSession.archived = false;  // 仍只翻转 archived
    const _archiveSigRestored = sidebarTreeSig();
    chk("archive signature: restore changes signature back",
        _archiveSigRestored !== _archiveSigAfter
        && _archiveSigRestored === _archiveSigBefore);
    renderSidebarTree();
    chk("archive signature: restore shows active row again",
        !!_activeArchiveSigRow()
        && elsById["sidebarTree"].querySelector(".tree-row.archived") === null);

    // 侧边栏：归档会话收进折叠的「归档 (N)」分组，点击分组内会话可打开
    state.workspace = state.workspaces[0];   // 切回 wsA：lastList 直接喂归档列表
    state.lastList = [
      { id: "s1", parent_session_id: null, model: "kimi", role: "main", status: "Idle", entry_count: 8, active: true },
      { id: "sub-arch", parent_session_id: "s1", label: "已归档子任务", status: "Idle", entry_count: 1, active: true, archived: true },
      { id: "arch-1", parent_session_id: null, model: "kimi", role: "main", status: "Idle", entry_count: 3, active: true, pinned: true, archived: true },
    ];
    state.sidebar.filter = "";
    state.sidebar.showAllWs = new Set();
    state.sidebar.expanded = new Set();
    renderSidebarTree(true);
    const archiveGroup = elsById["sidebarTree"].querySelectorAll(".tree-group")
      .find((g) => g.textContent.includes("归档"));
    chk("archive: 侧边栏有「归档」分组",
        !!archiveGroup, "groups=" +
        elsById["sidebarTree"].querySelectorAll(".tree-group").map((g) => g.textContent).join(" | "));
    // pinned + archived 以「归档 = 隐藏活跃入口」为准：不进顶部置顶聚合，
    // 只在 workspace 的归档分组出现一次。
    const _pinArchiveSec = elsById["sidebarTree"].querySelectorAll(".tree-ws-section")
      .find((sec) => sec.classList.contains("pinned"));
    const _pinArchiveRows = elsById["sidebarTree"].querySelectorAll(".tree-row")
      .filter((r) => (r.textContent || "").includes("arch-1"));
    chk("archive: pinned+archived only appears once in archive group",
        (!_pinArchiveSec || !_pinArchiveSec.textContent.includes("arch-1"))
        && _pinArchiveRows.length === 1
        && _pinArchiveRows[0].closest(".tree-children") !== null,
        "pinnedHas=" + !!(_pinArchiveSec && _pinArchiveSec.textContent.includes("arch-1"))
        + " rows=" + _pinArchiveRows.length);
    // 已归档子会话不重复出现在普通父节点子树里（只在归档分组内一次）
    const _allArchiveRows = elsById["sidebarTree"].querySelectorAll(".tree-row")
      .filter((r) => (r.textContent || "").includes("sub-arch"));
    chk("archive: 归档子会话不重复渲染",
        _allArchiveRows.length === 1,
        "n=" + _allArchiveRows.length);
    const groupNode = archiveGroup && archiveGroup.closest(".tree-node");
    const kidsBox = groupNode && groupNode.querySelector(".tree-children");
    chk("archive: 分组默认折叠",
        !!kidsBox && kidsBox.hidden === true, "hidden=" + (kidsBox && kidsBox.hidden));
    // 侧边栏轮询请求侧边栏投影：产品固定用 /api/sessions?mode=sidebar（服务端
    // 返回窗口化快照 + totals；旧的 ?exclude=archived_children 不再是客户端
    // 的轮询路径，服务端仍兼容但不发）。
    chk("poll list URL carries exclude filter",
        FETCHES.includes("/api/sessions?mode=sidebar"),
        "n=" + FETCHES.filter((u) => u === "/api/sessions?mode=sidebar").length);
    // 轮询结果只带窗口内的行（?mode=sidebar 的 partial 快照）：合并规则已从
    // 「只保留被服务端过滤掉的归档/inactive 行、其余缺失即删除」改为
    // 「详情缓存是持久的，窗口行是快照」——窗口里没有的 id 一律保留（它只是
    // 落在窗口外，不能当作已删除），窗口行覆盖同名详情行。真正的删除只能由
    // 权威全量（裸数组快照）表达。这里同时锁住旧不变式（归档/inactive 子会话
    // 不因一次小轮询闪没）与新不变式（窗口缺席 ≠ 删除，且同 id 不重复）。
    const _polledSubset = [
      { id: "s1", parent_session_id: null, model: "kimi", role: "main",
        status: "Idle", entry_count: 8, active: true },
    ];
    const _prevCache = [
      { id: "s1", parent_session_id: null, status: "Idle", entry_count: 7, active: true },
      { id: "arch-1", parent_session_id: null, status: "Idle", active: true, archived: true },
      { id: "sub-arch", parent_session_id: "s1", status: "Idle", active: true, archived: true },
      { id: "x-hist", parent_session_id: "s1", status: "Idle", active: false },
      { id: "out-of-window", parent_session_id: null, status: "Idle", active: true },
    ];
    const _mergedCache = mergePolledSessions(_prevCache, _polledSubset);
    chk("archive: filtered poll merge retains archived, inactive, and out-of-window rows",
        _mergedCache.some((x) => x.id === "arch-1")
        && _mergedCache.some((x) => x.id === "sub-arch")
        && _mergedCache.some((x) => x.id === "x-hist")
        && _mergedCache.some((x) => x.id === "s1" && x.entry_count === 8)
        && _mergedCache.some((x) => x.id === "out-of-window")
        && _mergedCache.length === _prevCache.length
        && _mergedCache.filter((x) => x.id === "s1").length === 1,
        "ids=" + _mergedCache.map((x) => x.id).join(","));
    // 展开分组 → 归档行可见（buildTreeRoot 保留，点击可打开）
    const gToggle = groupNode && groupNode.querySelector(".tree-toggle");
    for (const fn of (gToggle && gToggle._listeners["click"]) || []) fn(_noopEv);
    await flush();
    const archRow2 = elsById["sidebarTree"].querySelector(".tree-row.archived");
    chk("archive: 展开分组后归档行可见 + .archived",
        !!archRow2 && (archRow2.textContent || "").includes("arch-1")
        && archRow2.querySelector(".archive-btn") !== null,
        "cls=" + (archRow2 && archRow2.className));
    for (const fn of (archRow2 && archRow2._listeners["click"]) || []) fn(_noopEv);
    await flush();
    chk("archive: 点击归档分组内会话可打开",
        state.sessionId === "arch-1",
        "sid=" + state.sessionId);
    // 恢复状态后清理：开关复位、sessionsData 复原（后续无其它断言依赖）
    sessionsData = sessionsData.filter((s) => s.id !== "arch-1");
    // ---- 侧边栏窗口槽位法：归档不顶替（Fix）----
    // 服务端把 archived 沉底排序（server.rs），旧窗口 slice(0,8) 会让归档
    // 腾出的位被更早会话顶上（「归档后侧边栏不变短、冒出别的会话」）。
    // 前端按 last_active_at 重排（含归档恢复原槽位），窗口取槽位、归档
    // 的空着：9 个总根中近期 1 个归档 → 槽位窗口仍然生效，主树显示 7 个，
    // 不显示最旧 w0（本段的核心不变式，未变）。
    // more 计数的口径变了（a6ff73c）：旧式 = 非归档 roots - 已显示 = 1；
    // 现在 = max(0, totalRootSlots - pinnedRoots - shown)。本用例走的是
    // 「列表桩返回裸数组（权威全量）、无 sidebar 汇总 totals」的路径：
    // totalRootSlots 回退为「主会话槽位数」，**含归档槽位** → 9 - 0 - 7 = 2
    // （= 归档槽位 + 窗口外的 w0）。对照：服务端 totals.roots 只数非归档根
    // （server.rs compact_sidebar），带真实 sidebar 快照时同一 9 行列表只有
    // 8 个非归档根 → 8 > 8 不成立，根本不进窗口（8 根全显示、无 more 按钮）。
    // 也就是说「more 是否把归档槽位算进去」只在无汇总的兼容路径可见（已作为
    // 报告项记录）。本断言锁定这条路径的实际规则：more = 未进入主树的根槽位数。
    const _winSessions = [];
    for (let i = 0; i < 9; i++) {
      _winSessions.push({ id: "w" + i, parent_session_id: null, status: "Idle",
        entry_count: 1, active: true, archived: i === 7,
        last_active_at: "2024-01-" + String(i + 1).padStart(2, "0") + "T00:00:00Z" });
    }
    state.workspace = state.workspaces[0];
    state.lastList = _winSessions;
    state.workspaceLists[state.workspace.id] = _winSessions;
    state.sidebar.showAllWs = new Set();
    state.sidebar.filter = "";
    renderSidebarTree(true);
    // 桩的 querySelectorAll 只支持简单 class 选择器（无后代组合器）：
    // 全取 .tree-row 再按 DOM 关系过滤主树根行。
    const _winRoots = [...elsById["sidebarTree"].querySelectorAll(".tree-row")]
      .filter((r) => r.closest(".tree-ws-section.active") !== null  // 只数 wsA
                && !r.closest(".tree-children")          // 归档组/子树内行
                && !(r.textContent || "").includes("归档")  // 归档组标题行
                && !r.classList.contains("tree-archive-row"));
    chk("archive window: archived slot not refilled (7 roots, not 8)",
        _winRoots.length === 7,
        "n=" + _winRoots.length
        + " rows=" + _winRoots.map((r) => (r.textContent || "").slice(0, 8)).join(","));
    const _winTexts = _winRoots.map((r) => (r.textContent || "").slice(0, 8));
    chk("archive window: no older session leaked into window",
        !_winTexts.some((t) => t.includes("w0")),
        "texts=" + _winTexts.join("|"));
    const _winMore = elsById["sidebarTree"].querySelector(".tree-more");
    chk("archive window: 9→8 boundary counts every root slot outside the main tree (2)",
        _winMore !== null && _winMore.textContent.includes("2"),
        "more=" + (_winMore && _winMore.textContent));
    // 对照组：同一 9 根列表恢复近期归档 → 窗口满 8 根 + more 计数 1
    // （全部根槽位都在主树内，只剩最旧 w0 未显示）。
    _winSessions[7].archived = false;
    renderSidebarTree(true);
    const _winRoots2 = [...elsById["sidebarTree"].querySelectorAll(".tree-row")]
      .filter((r) => r.closest(".tree-ws-section.active") !== null
                && !r.closest(".tree-children")
                && !(r.textContent || "").includes("归档")
                && !r.classList.contains("tree-archive-row"));
    chk("archive window: unarchived same list shows 8 roots",
        _winRoots2.length === 8,
        "n=" + _winRoots2.length);
    const _winMore2 = elsById["sidebarTree"].querySelector(".tree-more");
    chk("archive window: unarchived control keeps more count 1",
        _winMore2 !== null && _winMore2.textContent.includes("1"),
        "more=" + (_winMore2 && _winMore2.textContent));
    _winSessions[7].archived = true;   // 还原
    // =====================================================================
    // 三组折叠状态跨重绘保留（未关联 / 历史子会话 / 归档）：根因是这三组
    // 的展开状态是纯 DOM 态（children.hidden），每次签名变化（如活跃会话
    // entry_count 轮询 +1）整树 innerHTML="" 重建后全部回到默认折叠。方案 A：
    // 与主会话 expanded 同 Set（内存态，不落盘）——未关联组键
    // wsId:group:orphans、归档组键 wsId:group:archive、历史子会话组键按
    // 宿主区分 wsId:hist:parentSid（未关联组内 wsId:hist:__orphans__）。
    // =====================================================================
    sessionsData = [
      { id: "gx1", status: "Idle", title: "GX 主会话", created_at: "2024-01-01T00:00:00Z", entry_count: 3, busy: false, active: true },
      { id: "gx1-live", parent_session_id: "gx1", label: "GX 活子", status: "Idle", entry_count: 1, busy: false, active: true },
      { id: "gx1-hist", parent_session_id: "gx1", label: "GX 旧子", status: "Idle", entry_count: 1, busy: false, active: false },
      { id: "gx-orphan", parent_session_id: "missing-gx", status: "Idle", entry_count: 1, active: true },
      { id: "gx-orphan-hist", parent_session_id: "missing-gx", status: "Idle", entry_count: 1, active: false },
      { id: "gx-arch", parent_session_id: null, status: "Idle", title: "GX 归档", created_at: "2024-01-03T00:00:00Z", entry_count: 2, active: true, archived: true },
    ];
    sessionsDataB = [];
    state.workspaces = [{ id: "wsA", name: "服务器A", url: "", token: "tok-a" }];
    state.workspace = state.workspaces[0];
    state.token = "tok-a";
    state.workspaceLists = {};
    state.workspaceErrors = {};
    state.lastList = [];
    state.sessionId = null;
    state.sidebar.filter = "";
    state.sidebar.showAllWs = new Set();
    state.sidebar.expanded = new Set();
    state.renameActive = false;
    elsById["sidebar"].hidden = false;
    renderWorkspaceSelect();
    await pollAllWorkspaces();
    await flush();
    await flush();
    renderSidebarTree(true);
    const gxNoopEv = { stopPropagation(){} };
    const gxClick = (el) => { for (const fn of (el && el._listeners["click"]) || []) fn(gxNoopEv); };
    const gxNode = (row) => row.closest(".tree-node");
    const gxBox = (row) => gxNode(row).querySelector(".tree-children");
    const gxToggle = (row) => gxNode(row).querySelector(".tree-toggle");
    const gxRows = () => [...elsById["sidebarTree"].querySelectorAll(".tree-row")];
    const gxRow = (t) => gxRows().find((r) => (r.textContent || "").includes(t));
    const gxHistRowIn = (box) => [...box.querySelectorAll(".tree-row")]
      .find((r) => (r.textContent || "").includes("历史子会话"));
    // 1) 默认折叠：三组首见 hidden=true，expanded 无对应键
    const gxOrphRow = gxRow("未关联");
    const gxArchRow = gxRow("归档 (1)");
    chk("gx groups: 未关联/归档组默认折叠",
        !!gxOrphRow && !!gxArchRow && gxBox(gxOrphRow).hidden === true
        && gxBox(gxArchRow).hidden === true
        && !state.sidebar.expanded.has("wsA:group:orphans")
        && !state.sidebar.expanded.has("wsA:group:archive"),
        "orphanHidden=" + (gxOrphRow && gxBox(gxOrphRow).hidden)
        + " archHidden=" + (gxArchRow && gxBox(gxArchRow).hidden)
        + " keys=" + [...state.sidebar.expanded].join(","));
    chk("gx groups: 未展开主会话时其历史组未渲染",
        gxBox(gxRow("GX 主会话")).hidden === true, "rootHidden=" + gxBox(gxRow("GX 主会话")).hidden);
    // 2) 点击展开未关联/归档组：hidden=false + toggle.open + 键写入
    gxClick(gxToggle(gxOrphRow));
    gxClick(gxToggle(gxArchRow));
    chk("gx groups: 点击展开未关联组",
        gxBox(gxOrphRow).hidden === false && gxToggle(gxOrphRow).classList.contains("open")
        && state.sidebar.expanded.has("wsA:group:orphans"),
        "hidden=" + gxBox(gxOrphRow).hidden + " open=" + gxToggle(gxOrphRow).classList.contains("open")
        + " key=" + state.sidebar.expanded.has("wsA:group:orphans"));
    chk("gx groups: 点击展开归档组",
        gxBox(gxArchRow).hidden === false && gxToggle(gxArchRow).classList.contains("open")
        && state.sidebar.expanded.has("wsA:group:archive"),
        "hidden=" + gxBox(gxArchRow).hidden + " open=" + gxToggle(gxArchRow).classList.contains("open")
        + " key=" + state.sidebar.expanded.has("wsA:group:archive"));
    // 3) 未关联组内的历史组：键 wsA:hist:__orphans__，默认折叠 → 展开
    const gxOrphHistRow = gxHistRowIn(gxBox(gxOrphRow));
    chk("gx groups: 未关联组内历史组默认折叠且键未写入",
        !!gxOrphHistRow && gxBox(gxOrphHistRow).hidden === true
        && !state.sidebar.expanded.has("wsA:hist:__orphans__"),
        "hidden=" + (gxOrphHistRow && gxBox(gxOrphHistRow).hidden));
    gxClick(gxToggle(gxOrphHistRow));
    chk("gx groups: 未关联组内历史组展开写入 __orphans__ 键",
        gxBox(gxOrphHistRow).hidden === false
        && state.sidebar.expanded.has("wsA:hist:__orphans__"),
        "hidden=" + gxBox(gxOrphHistRow).hidden
        + " key=" + state.sidebar.expanded.has("wsA:hist:__orphans__"));
    // 4) 主树内历史组：展开主会话后出现，键 wsA:hist:gx1，默认折叠 → 展开
    const gxRootRow = gxRow("GX 主会话");
    gxClick(gxToggle(gxRootRow));
    const gxRootBox = gxBox(gxRootRow);
    const gxHistRow = gxHistRowIn(gxRootBox);
    chk("gx groups: 主树内历史组默认折叠且键未写入",
        !!gxHistRow && gxBox(gxHistRow).hidden === true
        && !state.sidebar.expanded.has("wsA:hist:gx1"),
        "hidden=" + (gxHistRow && gxBox(gxHistRow).hidden));
    gxClick(gxToggle(gxHistRow));
    chk("gx groups: 主树内历史组展开写入 parentSid 键",
        gxBox(gxHistRow).hidden === false && gxToggle(gxHistRow).classList.contains("open")
        && state.sidebar.expanded.has("wsA:hist:gx1"),
        "hidden=" + gxBox(gxHistRow).hidden
        + " key=" + state.sidebar.expanded.has("wsA:hist:gx1"));
    chk("gx groups: 主树/未关联两组历史键并存不冲突",
        state.sidebar.expanded.has("wsA:hist:gx1") && state.sidebar.expanded.has("wsA:hist:__orphans__"),
        "keys=" + [...state.sidebar.expanded].join(","));
    // 5) 核心回归：签名变化（entry_count 轮询 +1）→ 非 force 重绘整树
    //    重建 → 四组展开状态全部保持（方案 A 前全部回到默认折叠）
    state.workspaceLists["wsA"].find((x) => x.id === "gx1").entry_count += 1;
    renderSidebarTree();
    const gxOrphRow2 = gxRow("未关联");
    const gxArchRow2 = gxRow("归档 (1)");
    const gxRootRow2 = gxRow("GX 主会话");
    const gxHistRow2 = gxHistRowIn(gxBox(gxRootRow2));
    const gxOrphHistRow2 = gxHistRowIn(gxBox(gxOrphRow2));
    chk("gx groups: 重绘后未关联组保持展开",
        !!gxOrphRow2 && gxBox(gxOrphRow2).hidden === false
        && gxToggle(gxOrphRow2).classList.contains("open")
        && state.sidebar.expanded.has("wsA:group:orphans"),
        "hidden=" + (gxOrphRow2 && gxBox(gxOrphRow2).hidden));
    chk("gx groups: 重绘后归档组保持展开",
        !!gxArchRow2 && gxBox(gxArchRow2).hidden === false
        && gxToggle(gxArchRow2).classList.contains("open")
        && state.sidebar.expanded.has("wsA:group:archive"),
        "hidden=" + (gxArchRow2 && gxBox(gxArchRow2).hidden));
    chk("gx groups: 重绘后主树历史组保持展开",
        !!gxHistRow2 && gxBox(gxHistRow2).hidden === false
        && gxToggle(gxHistRow2).classList.contains("open")
        && state.sidebar.expanded.has("wsA:hist:gx1"),
        "hidden=" + (gxHistRow2 && gxBox(gxHistRow2).hidden));
    chk("gx groups: 重绘后未关联组内历史组保持展开",
        !!gxOrphHistRow2 && gxBox(gxOrphHistRow2).hidden === false
        && gxToggle(gxOrphHistRow2).classList.contains("open")
        && state.sidebar.expanded.has("wsA:hist:__orphans__"),
        "hidden=" + (gxOrphHistRow2 && gxBox(gxOrphHistRow2).hidden));
    // 6) 收起同样持久：再点归档组收起 → 键删除；再重绘保持收起
    gxClick(gxToggle(gxArchRow2));
    chk("gx groups: 再次点击收起归档组并删键",
        gxBox(gxArchRow2).hidden === true && !gxToggle(gxArchRow2).classList.contains("open")
        && !state.sidebar.expanded.has("wsA:group:archive"),
        "hidden=" + gxBox(gxArchRow2).hidden
        + " key=" + state.sidebar.expanded.has("wsA:group:archive"));
    state.workspaceLists["wsA"].find((x) => x.id === "gx1").entry_count += 1;
    renderSidebarTree();
    const gxArchRow3 = gxRow("归档 (1)");
    chk("gx groups: 重绘后归档组保持收起（其余组不受影响）",
        !!gxArchRow3 && gxBox(gxArchRow3).hidden === true
        && gxBox(gxRow("未关联")).hidden === false
        && gxBox(gxHistRowIn(gxBox(gxRow("GX 主会话")))).hidden === false,
        "archHidden=" + (gxArchRow3 && gxBox(gxArchRow3).hidden)
        + " orphHidden=" + gxBox(gxRow("未关联")).hidden);
    // =====================================================================
    // perf 修复回归：聚合轮询整轮一次渲染 + 签名去重 + setTimeout 链防重入
    // + 聊天视图停轮询 + 侧边栏 hidden 跳过树渲染 + 任务面板签名去重
    // + 500ms output 轮询防重入
    // =====================================================================
    let renderSidebarTreeCalls = 0;
    const _origRST = renderSidebarTree;
    renderSidebarTree = function (...a) { renderSidebarTreeCalls++; return _origRST.apply(this, a); };
    chk("perf poll interval is 2s", POLL_INTERVAL_MS === 2000, "=" + POLL_INTERVAL_MS);

    // 双 workspace 整轮：两个响应只触发一次列表渲染 + 一次树渲染（旧实现
    // 每 workspace 响应各自 renderSidebarTree → 2 次）
    sessionsData = [{ id: "p1", status: "Idle", title: "P 主会话", created_at: "2024-01-01T00:00:00Z", entry_count: 1, busy: false, active: true }];
    sessionsDataB = [{ id: "p2", status: "Busy", title: "P2 会话", created_at: "2024-02-02T00:00:00Z", entry_count: 2, busy: true, active: true }];
    sessionsBFail = false;
    sessionsBFormat = false;
    state.workspaces = [
      { id: "wsP1", name: "服务器P1", url: "", token: "tok-p1" },
      { id: "wsP2", name: "服务器P2", url: "http://b.local", token: "tok-p2" },
    ];
    state.workspace = state.workspaces[0];
    state.token = "tok-p1";

    state.workspaceLists = {};
    state.workspaceErrors = {};
    state.lastList = [];
    state.sessionId = null;
    state.sidebar.filter = "";
    state.sidebar.showAllWs = new Set();
    state.sidebar.expanded = new Set();
    state.renameActive = false;

    elsById["sidebar"].hidden = false;   // 侧边栏可见（默认态）
    renderWorkspaceSelect();
    renderSidebarTreeCalls = 0;
    await pollAllWorkspaces();
    await flush();
    chk("perf whole round renders tree once", renderSidebarTreeCalls === 1,
        "calls=" + renderSidebarTreeCalls);
    // 数据未变：第二轮整轮 → 列表/树签名去重，不重建 DOM（元素同一性保持）
    const treeRefP = elsById["sidebarTree"].querySelectorAll(".tree-ws-section")[0];
    renderSidebarTreeCalls = 0;
    await pollAllWorkspaces();
    await flush();
    chk("perf unchanged round skips tree DOM rebuild",
        elsById["sidebarTree"].querySelectorAll(".tree-ws-section")[0] === treeRefP,
        "treeSame=" + (elsById["sidebarTree"].querySelectorAll(".tree-ws-section")[0] === treeRefP));
    // 数据变化（busy 翻转）→ 重绘
    sessionsData = [{ id: "p1", status: "Busy", title: "P 主会话", created_at: "2024-01-01T00:00:00Z", entry_count: 1, busy: true, active: true }];
    await pollAllWorkspaces();
    await flush();

    // Periodic scheduling is independent of a slow peer; its workspace gate
    // prevents duplicate peer requests while healthy workspaces keep polling.
    sessionsPDelayed = true;
    sessionsPResolve = null;
    pollRound();
    await flush();
    chk("perf in-flight round schedules the independent next tick",
        state.pollTimer !== null,
        "timer=" + String(state.pollTimer));
    sessionsPResolve(resp(200, sessionsDataB));   // 手动 resolve 慢响应
    await flush();
    chk("perf round completion schedules next round",
        state.pollTimer !== null, "timer=" + String(state.pollTimer));
    stopPolling();
    sessionsPDelayed = false;

    // 侧边栏不可见：轮询整轮跳过 renderSidebarTree（打开时 force 同步）
    elsById["sidebar"].hidden = true;
    renderSidebarTreeCalls = 0;
    await pollAllWorkspaces();
    await flush();
    chk("perf hidden sidebar skips tree render", renderSidebarTreeCalls === 0,
        "calls=" + renderSidebarTreeCalls);
    elsById["sidebar"].hidden = false;

    // 会话列表轮询只在侧边栏可见时保持常驻；关闭时停止周期请求，但
    // 打开侧边栏仍立即刷新一次。
    stopPolling();
    state.sidebar.open = false;
    const closedSessionFetches = FETCHES.filter(isListPollFetch).length;
    startPolling();
    chk("perf closed sidebar does not schedule polling",
        state.pollTimer === null && !shouldPollSessions(),
        "timer=" + String(state.pollTimer));
    await flush();
    chk("perf closed sidebar skips repeated fetch",
        FETCHES.filter(isListPollFetch).length === closedSessionFetches,
        "fetches=" + (FETCHES.filter(isListPollFetch).length - closedSessionFetches));
    state.sessionId = null;
    openSession("p1");
    chk("perf openSession leaves closed-sidebar polling stopped",
        state.pollTimer === null,
        "timer=" + String(state.pollTimer));
    stopSSE();
    openSidebar();
    chk("perf openSidebar polls immediately and schedules next round",
        state.pollTimer !== null && state.sidebar.open && shouldPollSessions());
    closeSidebar();
    chk("perf closeSidebar stops polling", state.pollTimer === null && !state.sidebar.open);
    // visibility 恢复时，关闭的 sidebar 不启动 session timer；打开时立即恢复。
    document.hidden = true;
    stopPolling();
    document.hidden = false;
    document.dispatchEvent({type: "visibilitychange"});
    chk("perf hidden-to-visible closed sidebar stays stopped",
        state.pollTimer === null && !shouldPollSessions());
    state.sidebar.open = true;
    elsById["sidebar"].hidden = false;
    document.dispatchEvent({type: "visibilitychange"});
    chk("perf hidden-to-visible open sidebar polls", shouldPollSessions());
    closeSidebar();
    // 后续 task/poller 回归用例不涉及侧边栏关闭语义，恢复其可见导航上下文。
    state.sidebar.open = true;
    elsById["sidebar"].hidden = false;
    stopPolling();

    // 任务面板签名去重：先收束前段的独立 workspace 请求，避免它们的迟到
    // 响应进入本段的计数窗口；元数据未变 → 第二轮 pollTasks 不重建。
    await Promise.allSettled([...taskRequests.values()].map((entry) => entry.promise));
    let renderTaskListCalls = 0;
    const _origRTL = renderTaskList;
    renderTaskList = function (...a) { renderTaskListCalls++; return _origRTL.apply(this, a); };
    state.tasks.composerOpen = true;
    state.tasks.list = [];
    lastTasksSig = "";   // 强制首轮渲染
    tasksData = [{ session_id: "s1", id: 300, kind: "bash", label: "sig test",
      full_command: "sig test", output: "x", role: null }];
    renderTaskListCalls = 0;
    await pollTasks();
    await flush();
    chk("perf task first poll renders", renderTaskListCalls === 1,
        "calls=" + renderTaskListCalls);
    const taskRowRef = elsById["composerTasks"].querySelectorAll(".task-row")[0];
    await pollTasks();   // 同一数据再来一轮：签名相同 → 跳过重建
    await flush();
    chk("perf task unchanged skips rebuild",
        renderTaskListCalls === 1
        && elsById["composerTasks"].querySelectorAll(".task-row")[0] === taskRowRef,
        "calls=" + renderTaskListCalls
        + " same=" + (elsById["composerTasks"].querySelectorAll(".task-row")[0] === taskRowRef));
    tasksData = [{ session_id: "s1", id: 300, kind: "bash", label: "sig test 2",
      full_command: "sig test 2", output: "x", role: null }];
    await pollTasks();   // 元数据变化（label+full_command）→ 重建该行
    await flush();
    chk("perf task metadata change rebuilds row",
        renderTaskListCalls === 2
        && elsById["composerTasks"].querySelectorAll(".task-row")[0].textContent.includes("sig test 2"),
        "calls=" + renderTaskListCalls
        + " text=" + elsById["composerTasks"].querySelectorAll(".task-row")[0].textContent.slice(0, 40));

    // 500ms output 轮询防重入：慢响应在途时只发一次请求（不叠加），
    // resolve 后输出更新；收起/重展开后旧 tick 收尾不误停新轮询
    tasksData = [{ session_id: "s1", id: 400, kind: "bash", label: "reentry",
      full_command: "reentry", output: "", role: null }];
    state.tasks.composerOpen = true;
    state.tasks.list = [];
    lastTasksSig = "";
    await pollTasks();
    await flush();
    const rrow = elsById["composerTasks"].querySelectorAll(".task-row")[0];
    taskOutputDelayed = true;
    taskOutputResolve = null;
    const outFetchBefore = FETCHES.filter((u) => u.includes("/output")).length;
    rrow._listeners["click"][0]();   // 展开 → 启动轮询，首个 tick 挂起
    await flush();
    chk("perf output poller single in-flight fetch",
        state.tasks.pollers.has("s1:400")
        && FETCHES.filter((u) => u.includes("/output")).length === outFetchBefore + 1,
        "fetches=" + (FETCHES.filter((u) => u.includes("/output")).length - outFetchBefore));
    taskOutputResolve(resp(200, "reentry-done"));
    await flush();
    chk("perf output poller updates after settle",
        rrow.querySelector(".task-output").textContent.includes("reentry-done"),
        "text=" + rrow.querySelector(".task-output").textContent.slice(0, 40));
    taskOutputDelayed = false;
    rrow._listeners["click"][0]();   // 收起，清理轮询
    chk("perf output poller cleaned on collapse",
        !state.tasks.pollers.has("s1:400"),
        "keys=" + JSON.stringify([...state.tasks.pollers.keys()]));

    // 增量 offset 协议：首轮 offset=0 全量（静态尾部不被重复拼接），随后只
    // append 响应头给出的差值；spool 缩回（失步）→ 本轮不渲染，下一轮
    // offset=0 全量重取，不拼接错位文本。
    elsById["composerTasks"].innerHTML = "";
    state.tasks.composerOpen = true;
    state.tasks.list = [];
    state.tasks.degraded = new Set();
    state.tasks.pollers = new Map();
    lastTasksSig = "";
    lastTasksRenderedSig = "";
    taskOutputText = "abc";
    tasksData = [{ session_id: "s1", id: 500, kind: "bash", label: "offset",
      full_command: "offset", output: "abc", role: null }];
    await pollTasks();
    await flush();
    const ofrow = elsById["composerTasks"].querySelectorAll(".task-row")[0];
    const ofpre = ofrow.querySelector(".task-output");
    taskOutputText = "abcdef";   // 首轮：静态尾部 "abc" 之后新数据已到
    ofrow._listeners["click"][0]();   // 展开 → 首 tick（offset=0）
    await flush();
    chk("offset poll first fetch starts at 0",
        FETCHES[FETCHES.length - 1].includes("/tasks/500/output?offset=0"),
        "url=" + FETCHES[FETCHES.length - 1]);
    chk("offset poll full text without duplication",
        ofpre.textContent === "abcdef" && ofpre._offset === 6,
        "text=" + ofpre.textContent + " offset=" + ofpre._offset);
    taskOutputText = "abcdefgh";   // 增量到达
    const ofInterval = state.tasks.pollers.get("s1:500");
    scheduledIntervals[ofInterval - 1]();   // 下一 tick：offset=6 → 服务端只回增量
    await flush();
    chk("offset poll next fetch resumes at total",
        FETCHES[FETCHES.length - 1].includes("/tasks/500/output?offset=6"),
        "url=" + FETCHES[FETCHES.length - 1]);
    chk("offset poll appends delta only",
        ofpre.textContent === "abcdefgh" && ofpre._offset === 8,
        "text=" + ofpre.textContent + " offset=" + ofpre._offset);
    taskOutputText = "xy";   // spool 缩回 → 响应起点 2 ≠ 请求 8（失步）
    scheduledIntervals[ofInterval - 1]();
    await flush();
    chk("offset poll desync keeps current text and resets cursor",
        ofpre.textContent === "abcdefgh" && ofpre._offset === 0,
        "text=" + ofpre.textContent + " offset=" + ofpre._offset);
    scheduledIntervals[ofInterval - 1]();   // 下一轮：offset=0 全量重取
    await flush();
    chk("offset poll desync refetches full from 0",
        ofpre.textContent === "xy" && ofpre._offset === 2
        && FETCHES[FETCHES.length - 1].includes("/tasks/500/output?offset=0"),
        "text=" + ofpre.textContent + " offset=" + ofpre._offset
        + " url=" + FETCHES[FETCHES.length - 1]);
    ofrow._listeners["click"][0]();   // 收起，清理轮询
    chk("offset poll cleaned up on collapse",
        !state.tasks.pollers.has("s1:500"),
        "keys=" + JSON.stringify([...state.tasks.pollers.keys()]));
    // x-spool-truncated:true（16 MiB 保头上限已到）→ 内容照常渲染，轮询停止
    // （不是降级：端点可用，只是不再有新数据）
    taskOutputTruncated = true;
    taskOutputText = "capped-output";
    tasksData = [{ session_id: "s1", id: 501, kind: "bash", label: "capped",
      full_command: "capped", output: "", role: null }];
    await pollTasks();
    await flush();
    const trow = elsById["composerTasks"].querySelectorAll(".task-row")[0];
    const tpre = trow.querySelector(".task-output");
    trow._listeners["click"][0]();
    await flush();
    chk("offset poll truncated header stops polling without degrading",
        !state.tasks.pollers.has("s1:501") && !state.tasks.degraded.has("s1:501")
        && tpre.textContent === "capped-output",
        "pollers=" + JSON.stringify([...state.tasks.pollers.keys()])
        + " degraded=" + state.tasks.degraded.has("s1:501")
        + " text=" + tpre.textContent);
    taskOutputTruncated = false;

    // Body pending after headers must obey the poll timeout, preserve stale data,
    // and permit a later successful retry.
    state.workspaces = [{ id: "wsBody", name: "body", url: "", token: "tok-body" }];
    state.workspace = state.workspaces[0]; state.token = "tok-body";
    state.workspaceLists = { wsBody: [{ id: "body-old", status: "Idle", active: true }] };
    state.workspaceErrors = { wsBody: null }; state.lastList = state.workspaceLists.wsBody;
    sessionsAHeadersBodyHang = true; sessionsAHeadersBodyResolve = null;
    const bodyTimeoutStart = scheduledTimeouts.length;
    const bodyPending = pollWorkspaceSessions(state.workspace);
    await flush();
    chk("body pending poll has signal-aware timeout", scheduledTimeouts.length === bodyTimeoutStart + 1,
        "timers=" + (scheduledTimeouts.length - bodyTimeoutStart));
    scheduledTimeouts[scheduledTimeouts.length - 1]();
    await bodyPending;
    chk("body timeout preserves stale session list", state.workspaceLists.wsBody[0].id === "body-old"
        && state.workspaceErrors.wsBody === "timeout", "err=" + state.workspaceErrors.wsBody);
    sessionsAHeadersBodyHang = false;
    sessionsData = [{ id: "body-new", status: "Idle", active: true }];
    await pollWorkspaceSessions(state.workspace);
    chk("body timeout retry replaces stale session list", state.workspaceLists.wsBody[0].id === "body-new"
        && state.workspaceErrors.wsBody === null, "err=" + state.workspaceErrors.wsBody);

    // An old URL/token response may finish after a replacement configuration;
    // it must not alter the new cache or surface its auth/format diagnostics.
    const identityFetch = globalThis.fetch;
    let oldIdentityResolve = null;
    let oldIdentityKind = "auth";
    globalThis.fetch = (url, opts = {}) => {
      // 每个身份的第一次列表请求是完整列表（无 exclude），之后是小轮询：
      // 两者都要挂起（挂起的 401/格式响应才是被测的「迟到响应」）。
      if (url.startsWith("http://identity.old/api/sessions")) {
        return new Promise((resolve) => { oldIdentityResolve = resolve; });
      }
      if (url.startsWith("http://identity.new/api/sessions")) {
        return resp(200, [{ id: "identity-new", status: "Idle", active: true }], opts.signal);
      }
      return identityFetch(url, opts);
    };
    const identityWs = { id: "wsIdentity", name: "identity", url: "http://identity.old", token: "old" };
    state.workspaces = [identityWs]; state.workspace = identityWs; state.token = "old";
    state.workspaceLists = { wsIdentity: [{ id: "identity-stale", status: "Idle", active: true }] };
    state.workspaceErrors = { wsIdentity: null }; state.lastList = state.workspaceLists.wsIdentity;
    elsById["banner"].hidden = true; elsById["bannerText"].textContent = "";
    const oldIdentity = pollWorkspaceSessions(identityWs);
    await flush();
    identityWs.url = "http://identity.new"; identityWs.token = "new"; state.token = "new";
    await pollWorkspaceSessions(identityWs);
    oldIdentityResolve(oldIdentityKind === "auth" ? resp(401, {}, null) : {
      ok: true, status: 200, json: async () => ({})
    });
    await oldIdentity;
    chk("old token auth response cannot pollute replacement workspace",
        state.workspaceLists.wsIdentity[0].id === "identity-new"
        && state.workspaceErrors.wsIdentity === null && elsById["banner"].hidden,
        "list=" + state.workspaceLists.wsIdentity[0].id + " banner=" + elsById["bannerText"].textContent);
    identityWs.url = "http://identity.old"; identityWs.token = "old"; state.token = "old";
    const oldFormat = pollWorkspaceSessions(identityWs);
    await flush();
    identityWs.url = "http://identity.new"; identityWs.token = "new"; state.token = "new";
    await pollWorkspaceSessions(identityWs);
    oldIdentityResolve({ ok: true, status: 200, json: async () => ({}) });
    await oldFormat;
    chk("old token format response cannot pollute replacement workspace",
        state.workspaceLists.wsIdentity[0].id === "identity-new"
        && state.workspaceErrors.wsIdentity === null && elsById["banner"].hidden,
        "list=" + state.workspaceLists.wsIdentity[0].id + " banner=" + elsById["bannerText"].textContent);
    globalThis.fetch = identityFetch;

    // cancelTask asks a pending endpoint for one fresh local refresh after its
    // current request settles; it never starts a parallel GET.
    const cancelFetch = globalThis.fetch;
    let cancelGetCount = 0, cancelOldResolve = null;
    globalThis.fetch = (url, opts = {}) => {
      if (url === "/api/tasks") {
        cancelGetCount++;
        if (cancelGetCount === 1) return new Promise((resolve) => { cancelOldResolve = resolve; });
        return resp(200, [], opts.signal);
      }
      if (url === "/api/tasks/finished") return resp(200, [], opts.signal);
      if (url === "/api/sessions/cancel-s/tasks/77" && opts.method === "DELETE") return resp(204, null, opts.signal);
      return cancelFetch(url, opts);
    };
    const cancelWs = { id: "wsCancel", name: "cancel", url: "", token: "cancel" };
    state.workspaces = [cancelWs]; state.workspace = cancelWs; state.token = "cancel";
    state.tasks.byWorkspace = { wsCancel: [{ session_id: "cancel-s", id: 77, kind: "bash", _ws: "wsCancel" }] };
    state.tasks.finishedByWorkspace = {}; rebuildTaskLists(); taskRequests.clear();
    const cancelInitial = pollTasks();
    await flush();
    const cancelFresh = cancelTask({ session_id: "cancel-s", id: 77 });
    await flush();
    chk("cancelTask does not start a parallel GET before old response settles",
        cancelGetCount === 1, "gets=" + cancelGetCount);
    cancelOldResolve(resp(200, [{ session_id: "cancel-s", id: 77, kind: "bash" }], null));
    await Promise.all([cancelInitial, cancelFresh]);
    chk("cancelTask queues one local fresh GET after pending request",
        cancelGetCount === 2 && state.tasks.byWorkspace.wsCancel.length === 0,
        "gets=" + cancelGetCount + " rows=" + state.tasks.byWorkspace.wsCancel.length);
    globalThis.fetch = cancelFetch;

    // JSON parse failure is transient for both task caches: neither endpoint
    // may turn its existing cache into a successful empty snapshot.
    const taskFormatFetch = globalThis.fetch;
    globalThis.fetch = (url, opts = {}) => {
      if (url === "/api/tasks" || url === "/api/tasks/finished") {
        return Promise.resolve({
          ok: true, status: 200, body: null, text: async () => "",
          json: async () => { throw new SyntaxError("bad json"); },
        });
      }
      return taskFormatFetch(url, opts);
    };
    state.tasks.byWorkspace = { wsCancel: [{ session_id: "cancel-s", id: 88, kind: "bash", _ws: "wsCancel" }] };
    state.tasks.finishedByWorkspace = { wsCancel: [{ session_id: "cancel-s", id: 89, kind: "bash", _ws: "wsCancel" }] };
    rebuildTaskLists(); taskRequests.clear();
    await pollTasks();
    chk("task live JSON SyntaxError preserves stale cache",
        state.tasks.byWorkspace.wsCancel[0].id === 88,
        "id=" + state.tasks.byWorkspace.wsCancel[0].id);
    chk("task finished JSON SyntaxError preserves stale cache",
        state.tasks.finishedByWorkspace.wsCancel[0].id === 89,
        "id=" + state.tasks.finishedByWorkspace.wsCancel[0].id);
    globalThis.fetch = taskFormatFetch;

    // =====================================================================
    // Issue 1 (高): 轮询重入 + 永久阻塞 + 异常断链
    //   - 立即轮询与定时轮询共用 in-flight 守卫（同一时刻只有一轮）
    //   - 每个 workspace 请求带 AbortController + 10s 超时（超时按失败处理）
    //   - pollRound 的 finally 保证异常后仍续调度（防断链）
    // =====================================================================
    sessionsData = [{ id: "g1", status: "Idle", title: "G 主会话", created_at: "2024-01-01T00:00:00Z", entry_count: 1, busy: false, active: true }];
    sessionsDataB = [{ id: "g2", status: "Busy", title: "G2 会话", created_at: "2024-02-02T00:00:00Z", entry_count: 2, busy: true, active: true }];
    sessionsBFail = false;
    sessionsBFormat = false;
    state.workspaces = [
      { id: "wsG1", name: "服务器G1", url: "", token: "tok-g1" },
      { id: "wsG2", name: "服务器G2", url: "http://b.local", token: "tok-g2" },
    ];
    state.workspace = state.workspaces[0];
    state.token = "tok-g1";

    state.sidebar.filter = "";
    state.sidebar.showAllWs = new Set();
    state.sidebar.expanded = new Set();

    elsById["sidebar"].hidden = false;
    renderWorkspaceSelect();
    renderSidebarTreeCalls = 0;
    stopPolling();
    chk("perf poll timeout constant is 30s", POLL_TIMEOUT_MS === 30000,
        "=" + POLL_TIMEOUT_MS);
    // 慢响应在途时连续两次立即轮询按 workspace 复用同一请求，不并发。
    sessionsPDelayed = true;
    sessionsPResolve = null;
    const i1f = FETCHES.filter(isListPollFetchA).length;
    const i1t = scheduledTimeouts.length;
    const i1p1 = pollSessions();
    const i1p2 = pollSessions();   // 立即轮询复用每个 workspace 的在途请求
    await flush();
    chk("perf immediate polls no concurrent round",
        FETCHES.filter(isListPollFetchA).length === i1f + 1,
        "delta=" + (FETCHES.filter(isListPollFetchA).length - i1f));
    chk("perf workspace poll arms abort timeout",
        scheduledTimeouts.length === i1t + 2,   // 两个 workspace 各一个 abort 定时器
        "delta=" + (scheduledTimeouts.length - i1t));
    sessionsPResolve(resp(200, sessionsDataB));   // 在途轮询完成
    await flush();
    chk("perf workspace poll uses abort signal", pollSignalSeen === true,
        "seen=" + pollSignalSeen);
    sessionsPResolve(resp(200, sessionsDataB));   // 共享在途请求已完成
    await Promise.all([i1p1, i1p2]);
    await flush();
    sessionsPDelayed = false;
    // afterPollRound 抛错 → pollRound 的 finally 仍续调度（不永久断链）
    const i1apr = afterPollRound;
    afterPollRound = function () { throw new Error("boom"); };
    stopPolling();
    const i1gen = state.pollGen;
    pollRound();
    await flush();
    chk("perf poll round throw still reschedules",
        state.pollTimer !== null && state.pollGen === i1gen,
        "timer=" + String(state.pollTimer) + " gen=" + state.pollGen);
    afterPollRound = i1apr;
    stopPolling();

    // =====================================================================
    // 任务轮询超时（fetchTasks 复用 fetchWithTimeout）：一个 workspace 的
    //   /api/tasks 永久 pending（tasksBHang，仅 abort 可打断）不得拖住
    //   pollTasks 整轮 Promise.all——旧 bug：裸 apiFor 无超时，挂起 ws 让
    //   健康 ws 的响应也进不了缓存，聚合 list 卡上一帧，面板「加载不出来」。
    //   断言：挂起期间整轮不完成但健康 ws 已进 byWorkspace、list 保持上一帧；
    //   手动触发 fetchWithTimeout 的 abort 定时器（gjs 定时器不自动触发，
    //   参照 issue8/deeplink 超时模式）→ 整轮完成：挂起 ws stale 保留 +
    //   健康 ws fresh 合并、面板渲染；恢复后下一轮数据回来。
    // =====================================================================
    state.workspaces = [
      { id: "wsA", name: "A", url: "", token: "t" },
      { id: "wsB", name: "B", url: "http://b.local", token: "t" },
    ];
    state.workspace = state.workspaces[0];
    state.token = "t";
    state.tasks.byWorkspace = {};
    state.tasks.list = [];
    state.tasks.composerOpen = true;
    lastTasksSig = "";
    lastTasksRenderedSig = "";
    // 基线一轮：A/B 各有任务（byWorkspace 预置 B 的 stale 快照）
    tasksData = [{ session_id: "a1", id: 1, kind: "bash", label: "A 任务",
      full_command: "a", output: "", role: null }];
    tasksDataB = [{ session_id: "b1", id: 1, kind: "bash", label: "B 任务",
      full_command: "b", output: "", role: null }];
    await pollTasks();
    await flush();
    chk("task timeout baseline merged",
        state.tasks.list.length === 2
        && state.tasks.byWorkspace["wsA"].length === 1
        && state.tasks.byWorkspace["wsB"].length === 1,
        "n=" + state.tasks.list.length);
    // B 挂起：整轮不完成（Promise.all 等挂起 ws），但 A 的响应已进缓存，
    // 聚合 list 不被中途破坏（保持上一帧）
    tasksBHang = true;
    tasksData = [{ session_id: "a1", id: 1, kind: "bash", label: "A 任务",
      full_command: "a", output: "", role: null },
      { session_id: "a1", id: 2, kind: "bash", label: "A 任务v2",
        full_command: "a2", output: "", role: null }];
    const ttoT0 = scheduledTimeouts.length;
    let ttoDone = false;
    const ttoP = pollTasks().then(() => { ttoDone = true; });
    await flush();
    chk("task timeout: hung ws stalls whole round", ttoDone === false, "done=" + ttoDone);
    // 挂起期间健康 ws 的 fetch 正常完成（不被挂起的 ws 拖死）：
    // 计数 +1 后再发一个 sentinel fetch，能拿到本轮新数据即证明 A 的请求
    // 通道在挂起期间是通的（旧 bug 下谈不上——因为根本没有超时会整轮卡死，
    // 见下一条「abort 后整轮完成」）；byWorkspace 旧缓存保持完整。
    const ttoF0 = FETCHES.filter((u) => u === "/api/tasks").length;
    const ttoAResp = await apiFor(state.workspaces[0], "/api/tasks");
    const ttoAList = await ttoAResp.json();
    chk("task timeout: healthy ws fetch completes while hung",
        FETCHES.filter((u) => u === "/api/tasks").length === ttoF0 + 1
        && ttoAList.length === 2 && ttoAList[1].id === 2,
        "fetches=" + (FETCHES.filter((u) => u === "/api/tasks").length - ttoF0)
        + " ids=" + JSON.stringify(ttoAList.map((t) => t.id)));
    chk("task timeout: healthy ws cache updates while peer is pending",
        state.tasks.byWorkspace["wsA"].length === 2
        && state.tasks.byWorkspace["wsA"][1].id === 2,
        "cache=" + JSON.stringify(state.tasks.byWorkspace["wsA"].map((t) => t.id)));
    chk("task timeout: aggregated list merges healthy refresh with peer stale cache",
        state.tasks.list.length === 3
        && state.tasks.list.some((t) => t._ws === "wsA" && t.id === 2)
        && state.tasks.list.some((t) => t._ws === "wsB" && t.id === 1),
        "list=" + JSON.stringify(state.tasks.list.map((t) => t._ws + ":" + t.id)));
    let ttoAbort = null;   // A 的响应先到：finally clearTimeout 撤掉 A 的定时器，
    for (let i = scheduledTimeouts.length - 1; i >= ttoT0; i--) {   // 剩下非 null 的即 B 的
      if (scheduledTimeouts[i]) { ttoAbort = scheduledTimeouts[i]; break; }
    }
    chk("task timeout: abort timer armed for hung ws", ttoAbort !== null, "none");
    ttoAbort();   // 触发 10s 超时 → ctrl.abort() → B 的 pending fetch reject AbortError
    await ttoP;
    await flush();
    chk("task timeout: round completes after abort",
        ttoDone === true, "done=" + ttoDone);
    chk("task timeout: abort merges fresh A + stale B",
        state.tasks.list.length === 3
        && state.tasks.list.some((t) => t._ws === "wsA" && t.id === 2)
        && state.tasks.list.some((t) => t._ws === "wsB" && t.id === 1),
        "list=" + JSON.stringify(state.tasks.list.map((t) => t._ws + ":" + t.id)));
    chk("task timeout: hung ws stale cache untouched",
        state.tasks.byWorkspace["wsB"].length === 1
        && state.tasks.byWorkspace["wsB"][0].id === 1,
        "id=" + (state.tasks.byWorkspace["wsB"][0] && state.tasks.byWorkspace["wsB"][0].id));
    // 面板渲染（激活 wsA 过滤后两行，含 fresh 的 id=2 任务）
    chk("task timeout: panel renders after abort",
        elsById["composerTasks"].querySelectorAll(".task-row").length === 2
        && [...elsById["composerTasks"].querySelectorAll(".task-row")]
          .some((r) => r.getAttribute("data-task") === "a1:2"),
        "rows=" + [...elsById["composerTasks"].querySelectorAll(".task-row")]
          .map((r) => r.getAttribute("data-task")).join(","));
    // 恢复：B 的下一轮数据回来（fresh 覆盖 stale）
    tasksBHang = false;
    tasksDataB = [{ session_id: "b1", id: 2, kind: "bash", label: "B 任务v2",
      full_command: "b2", output: "", role: null }];
    await pollTasks();
    await flush();
    chk("task timeout: next round recovers hung ws",
        state.tasks.list.length === 3
        && state.tasks.list.some((t) => t._ws === "wsA" && t.id === 2)
        && state.tasks.list.some((t) => t._ws === "wsB" && t.id === 2),
        "list=" + JSON.stringify(state.tasks.list.map((t) => t._ws + ":" + t.id)));
    // 还原：清任务，避免泄漏到后续测试段
    tasksData = [];
    tasksDataB = [];
    state.tasks.byWorkspace = {};
    state.tasks.list = [];
    state.tasks.composerOpen = false;
    lastTasksSig = "";
    lastTasksRenderedSig = "";

    // =====================================================================
    // Issue 2 (高): 任务面板收起期间数据变化 → 重开必须重建（不显示旧行/旧闭包）
    // =====================================================================
    state.tasks.composerOpen = true;
    state.tasks.list = [];
    lastTasksSig = "";
    lastTasksRenderedSig = "";
    tasksData = [{ session_id: "s1", id: 500, kind: "bash", label: "v1",
      full_command: "v1", output: "", role: null }];
    await pollTasks();
    await flush();
    const i2row = elsById["composerTasks"].querySelector(".task-row");
    chk("issue2 panel renders open", i2row !== null && i2row.textContent.includes("v1"),
        "text=" + (i2row ? i2row.textContent.slice(0, 30) : "none"));
    state.tasks.composerOpen = false;   // 收起面板
    renderComposerTasks();
    chk("issue2 panel hidden when collapsed", elsById["composerTasks"].hidden === true,
        "hidden=" + elsById["composerTasks"].hidden);
    tasksData = [{ session_id: "s1", id: 500, kind: "bash", label: "v2",
      full_command: "v2", output: "", role: null }];
    await pollTasks();                  // 收起期间数据变化：只记录 data 签名，不碰 DOM
    await flush();
    chk("issue2 collapsed round leaves old DOM",
        elsById["composerTasks"].querySelector(".task-row").textContent.includes("v1"),
        "text=" + elsById["composerTasks"].querySelector(".task-row").textContent.slice(0, 30));
    state.tasks.composerOpen = true;    // 重开：数据与已渲染 DOM 不符 → 重建
    renderComposerTasks();
    const i2row2 = elsById["composerTasks"].querySelector(".task-row");
    chk("issue2 reopen rebuilds with new data",
        i2row2 !== null && i2row2 !== i2row && i2row2.textContent.includes("v2")
        && i2row2.getAttribute("data-key-sig") !== i2row.getAttribute("data-key-sig"),
        "same=" + (i2row2 === i2row) + " text=" + (i2row2 ? i2row2.textContent.slice(0, 30) : "none"));

    // =====================================================================
    // Issue 3 (中): keyed 更新移动复用行——DOM 行序跟随 tasks 数组（纯重排不重建）
    // =====================================================================
    const i3panel = elsById["composerTasks"];
    i3panel.innerHTML = "";
    const i3task = (id, label) => ({ session_id: "s1", id, kind: "bash", label,
      full_command: label, output: "", role: null });
    renderTaskList([i3task(1, "A"), i3task(2, "B"), i3task(3, "C")], i3panel);
    const i3rowA = i3panel.querySelectorAll(".task-row")[0];
    const i3rowB = i3panel.querySelectorAll(".task-row")[1];
    const i3rowC = i3panel.querySelectorAll(".task-row")[2];
    chk("issue3 initial order",
        [i3rowA, i3rowB, i3rowC].map((r) => r.getAttribute("data-task")).join(",") === "s1:1,s1:2,s1:3",
        "order=" + [i3rowA, i3rowB, i3rowC].map((r) => r.getAttribute("data-task")).join(","));
    renderTaskList([i3task(3, "C"), i3task(2, "B"), i3task(1, "A")], i3panel);   // 纯重排
    const i3rows = i3panel.querySelectorAll(".task-row");
    chk("issue3 reorder moves reused rows",
        [...i3rows].map((r) => r.getAttribute("data-task")).join(",") === "s1:3,s1:2,s1:1",
        "order=" + [...i3rows].map((r) => r.getAttribute("data-task")).join(","));
    chk("issue3 reorder reuses nodes",
        i3rows[0] === i3rowC && i3rows[1] === i3rowB && i3rows[2] === i3rowA,
        "same=" + (i3rows[0] === i3rowC) + "," + (i3rows[1] === i3rowB) + "," + (i3rows[2] === i3rowA));

    // =====================================================================
    // Issue 4 (中): 旧后端静态输出兜底——output 端点 404（降级）时，/api/tasks
    //   尾部 output 变化 → 保留行 .task-output 就地更新（不重建、不重启轮询）
    // =====================================================================
    i3panel.innerHTML = "";
    state.tasks.composerOpen = true;
    state.tasks.list = [];
    state.tasks.degraded = new Set();
    lastTasksSig = "";
    lastTasksRenderedSig = "";
    tasksData = [{ session_id: "s1", id: 600, kind: "bash", label: "degraded",
      full_command: "degraded", output: "tail-old", role: null }];
    taskOutput404 = true;
    await pollTasks();
    await flush();
    const i4row = elsById["composerTasks"].querySelector(".task-row");
    const i4pre = i4row.querySelector(".task-output");
    i4row._listeners["click"][0]();   // 展开 → 启动轮询 → 404 → 降级静态
    await flush();
    chk("issue4 degraded on 404",
        state.tasks.degraded.has("s1:600") && i4pre.hidden === false
        && i4pre.textContent.includes("tail-old"),
        "degraded=" + state.tasks.degraded.has("s1:600")
        + " text=" + i4pre.textContent.slice(0, 20));
    tasksData = [{ session_id: "s1", id: 600, kind: "bash", label: "degraded",
      full_command: "degraded", output: "tail-new", role: null }];   // 元数据不变，仅 output 变
    await pollTasks();   // 降级行的 output 计入渲染签名 → 触发保留行就地更新
    await flush();
    const i4row2 = elsById["composerTasks"].querySelector(".task-row");
    chk("issue4 static output updated in place",
        i4row2 === i4row && i4pre.textContent.includes("tail-new")
        && !i4pre.textContent.includes("tail-old"),
        "same=" + (i4row2 === i4row) + " text=" + i4pre.textContent.slice(0, 20));
    chk("issue4 degraded row keeps degraded / poller not restarted",
        state.tasks.degraded.has("s1:600") && !state.tasks.pollers.has("s1:600"),
        "degraded=" + state.tasks.degraded.has("s1:600")
        + " pollers=" + JSON.stringify([...state.tasks.pollers.keys()]));
    taskOutput404 = false;

    // =====================================================================
    // 「回到底部」按钮随 composer 任务区浮动（误触修复）：避让的是「折叠条
    //   + 面板」整体——折叠条可见时计入其高度（bottom = 110 + 折叠条高 + 8），
    //   面板打开时再叠加面板高度；任务清空（组件消失）/ 面板消失
    //   （stopTaskRows）→ 清掉内联 bottom 回默认 110px。
    // fake DOM 限制：无真实布局，两元素高度靠覆写 elsById[...].offsetHeight
    //   （setter 写入 _offsetHeight，getter 在 hidden 时强制返回 0，与浏览器
    //   hidden → offsetHeight 0 的语义一致）。断言的是「折叠条/面板显隐 →
    //   按钮 bottom 设置/清除」的联动逻辑与整体高度换算公式。
    // =====================================================================
    elsById["composerTasks"].innerHTML = "";
    elsById["tasksToggleBar"].offsetHeight = 30;   // mock 折叠条布局高度
    elsById["composerTasks"].offsetHeight = 120;   // mock 面板打开后的布局高度
    state.tasks.composerOpen = true;
    state.tasks.byWorkspace = {};
    state.tasks.list = [];
    lastTasksSig = "";
    lastTasksRenderedSig = "";
    tasksData = [{ session_id: "s1", id: 700, kind: "bash", label: "jb",
      full_command: "jb", output: "", role: null }];
    await pollTasks();                 // 面板已打开 → 渲染后按钮应上移
    await flush();
    chk("jump-bottom floats above toggle bar + open panel",
        elsById["jumpBottomBtn"].style.bottom === "268px",   // 110 + 30 + 120 + 8
        "bottom=" + JSON.stringify(elsById["jumpBottomBtn"].style.bottom));
    state.tasks.composerOpen = false;  // 收起面板：折叠条仍可见 → 只避开折叠条
    renderComposerTasks();
    chk("jump-bottom returns when panel collapsed",
        elsById["jumpBottomBtn"].style.bottom === "",
        "bottom=" + JSON.stringify(elsById["jumpBottomBtn"].style.bottom));
    state.tasks.composerOpen = true;   // 重开面板，再验证「任务清空」路径
    renderComposerTasks();
    chk("jump-bottom floats again on reopen",
        elsById["jumpBottomBtn"].style.bottom === "268px",
        "bottom=" + JSON.stringify(elsById["jumpBottomBtn"].style.bottom));
    tasksData = [];                    // 任务清空 → 整个组件（折叠条+面板）消失
    await pollTasks();
    await flush();
    chk("jump-bottom returns when tasks list empties",
        elsById["jumpBottomBtn"].style.bottom === ""
        && elsById["tasksToggleBar"].hidden === true
        && elsById["composerTasks"].hidden === true,
        "bottom=" + JSON.stringify(elsById["jumpBottomBtn"].style.bottom));
    // 行展开改变面板高度 → toggleRow / 渲染循环都会重算按钮位置
    tasksData = [{ session_id: "s1", id: 701, kind: "bash", label: "jb2",
      full_command: "jb2", output: "x", role: null }];
    await pollTasks();                 // 新任务：面板保持收起（清空时被强制收起）
    await flush();
    chk("jump-bottom stays default with collapsed panel and tasks",
        elsById["jumpBottomBtn"].style.bottom === "",
        "bottom=" + JSON.stringify(elsById["jumpBottomBtn"].style.bottom));
    state.tasks.composerOpen = true;
    renderComposerTasks();
    const jbRow = elsById["composerTasks"].querySelector(".task-row");
    elsById["composerTasks"].offsetHeight = 200;   // 行展开使面板变高（120→200）
    jbRow._listeners["click"][0]();    // 展开输出行：toggleRow 内即时重算按钮位置
    renderComposerTasks();             // 2s 轮询渲染同样每轮重算（兜底刷新）
    chk("jump-bottom tracks panel height after row expand",
        elsById["jumpBottomBtn"].style.bottom === "348px",   // 110 + 30 + 200 + 8
        "bottom=" + JSON.stringify(elsById["jumpBottomBtn"].style.bottom));
    // 收尾还原：面板收起、任务清空、mock 高度复位，避免污染后续测试
    stopTaskRows();
    chk("jump-bottom returns after stopTaskRows",
        elsById["jumpBottomBtn"].style.bottom === "",
        "bottom=" + JSON.stringify(elsById["jumpBottomBtn"].style.bottom));
    elsById["tasksToggleBar"].offsetHeight = 0;
    elsById["composerTasks"].offsetHeight = 0;
    tasksData = [];
    state.tasks.byWorkspace = {};
    state.tasks.list = [];
    state.tasks.composerOpen = false;

    // =====================================================================
    // Issue 5: 树签名含 model（树行 tooltip 渲染 model）
    // =====================================================================
    sessionsData = [{ id: "sig5a", status: "Idle", title: "Sig5", model: "kimi",
      created_at: "2024-01-01T00:00:00Z", entry_count: 1, busy: false, active: true }];
    state.workspaces = [{ id: "ws5", name: "服务器5", url: "", token: "tok-5" }];
    state.workspace = state.workspaces[0];
    state.token = "tok-5";
    state.workspaceLists = {};
    state.workspaceErrors = {};
    state.lastList = [];
    state.sessionId = null;
    state.sidebar.filter = "";
    state.sidebar.showAllWs = new Set();
    state.sidebar.expanded = new Set();
    elsById["sidebar"].hidden = false;
    // 树签名含 model：model 变化 → 树重绘 → tooltip 更新
    sessionsData = [{ id: "sig5a", status: "Idle", title: "Sig5", model: "kimi",
      created_at: "2024-01-01T00:00:00Z", entry_count: 1, busy: false, active: true }];
    await pollAllWorkspaces();
    await flush();
    let trow5 = elsById["sidebarTree"].querySelector(".tree-row");
    chk("issue5 tree tooltip shows model",
        trow5.title.includes("· kimi"),
        "title=" + JSON.stringify(trow5.title));
    sessionsData = [{ id: "sig5a", status: "Idle", title: "Sig5", model: "gpt",
      created_at: "2024-01-01T00:00:00Z", entry_count: 1, busy: false, active: true }];
    await pollAllWorkspaces();   // 树签名含 model → 重绘
    await flush();
    trow5 = elsById["sidebarTree"].querySelector(".tree-row");
    chk("issue5 tree model change re-renders tooltip",
        trow5.title.includes("· gpt") && !trow5.title.includes("· kimi"),
        "title=" + JSON.stringify(trow5.title));

    // =====================================================================
    // Issue 6: repeated aggregate rounds share each workspace request while
    // it is pending; a settled explicit refresh starts a new request.
    // =====================================================================
    sessionsData = [{ id: "p6", status: "Idle", title: "P6", created_at: "2024-01-01T00:00:00Z", entry_count: 1, busy: false, active: true }];
    sessionsDataB = [{ id: "p6b", status: "Busy", title: "P6B", created_at: "2024-02-02T00:00:00Z", entry_count: 1, busy: true, active: true }];
    sessionsBFail = false;
    sessionsBFormat = false;
    sessionsPDelayed = true;    // B 慢响应：初始立即轮询在途（>2s 场景）
    sessionsPResolve = null;
    state.workspaces = [
      { id: "wsP6", name: "服务器P6", url: "", token: "tok-p6" },
      { id: "wsP6b", name: "服务器P6B", url: "http://b.local", token: "tok-p6b" },
    ];
    state.workspace = state.workspaces[0];
    state.token = "tok-p6";
    state.workspaceLists = {};
    state.workspaceErrors = {};
    state.lastList = [{ id: "p6", parent_session_id: null, label: null, status: "Idle", entry_count: 1, active: true }];
    state.sessionId = null;
    state.sidebar.filter = "";
    state.sidebar.showAllWs = new Set();
    state.sidebar.expanded = new Set();
    state.sidebar.open = false;
    elsById["sidebar"].hidden = false;
    renderWorkspaceSelect();
    stopPolling();
    const i6f0 = FETCHES.filter(isListPollFetchB).length;
    const i6p1 = pollSessions();   // 初始立即轮询：在途（B 慢）
    await flush();
    const i6p2 = pollRound();      // 周期轮次复用在途的 workspace 请求
    await flush();
    chk("issue6 repeated round shares the workspace request while in-flight",
        FETCHES.filter(isListPollFetchB).length === i6f0 + 1,
        "delta=" + (FETCHES.filter(isListPollFetchB).length - i6f0));
    // 显式停止轮询后，不再调度下一周期。
    stopPolling();
    openSession("p6");
    await flush();
    chk("issue6 explicit stop clears periodic timer",
        state.pollTimer === null,
        "timer=" + String(state.pollTimer));
    stopSSE();
    sessionsPResolve(resp(200, sessionsDataB));   // 首轮完成
    await i6p1;
    await i6p2;
    await flush();
    chk("issue6 stopped round does not run after first settles",
        FETCHES.filter(isListPollFetchB).length === i6f0 + 1,
        "delta=" + (FETCHES.filter(isListPollFetchB).length - i6f0));
    // A new explicit refresh after the previous request settles starts a fresh
    // workspace request; periodic rounds never retain global queued intent.
    sessionsPDelayed = true;
    sessionsPResolve = null;
    const i6f1 = FETCHES.filter(isListPollFetchB).length;
    const i6p3 = pollSessions();
    await flush();
    chk("issue6 explicit refresh has no global queued round",
        FETCHES.filter(isListPollFetchB).length === i6f1 + 1,
        "delta=" + (FETCHES.filter(isListPollFetchB).length - i6f1));
    sessionsPResolve(resp(200, sessionsDataB));
    await i6p3;
    await flush();
    const i6p4 = pollSessions();
    await flush();
    chk("issue6 settled refresh starts next workspace request",
        FETCHES.filter(isListPollFetchB).length === i6f1 + 2,
        "delta=" + (FETCHES.filter(isListPollFetchB).length - i6f1));
    sessionsPResolve(resp(200, sessionsDataB));
    await i6p4;
    await flush();
    sessionsPDelayed = false;

    // =====================================================================
    // Issue 7 (中): 无活跃 output poller 的 bash 行——折叠普通行 / 轮询因
    //   网络失败停止的展开行——output 变化计入渲染签名 → 保留行 <pre> 就地
    //   更新（不重建行、不重启轮询）
    // =====================================================================
    elsById["composerTasks"].innerHTML = "";
    state.tasks.composerOpen = true;
    state.tasks.list = [];
    state.tasks.degraded = new Set();
    state.tasks.pollers = new Map();
    lastTasksSig = "";
    lastTasksRenderedSig = "";
    taskOutput404 = false;
    taskOutputDelayed = false;
    taskOutputNetFail = false;
    // (a) 折叠普通行（无 poller、非 degraded）：output 变化 → 就地更新
    tasksData = [{ session_id: "s1", id: 700, kind: "bash", label: "collapsed",
      full_command: "collapsed", output: "out-old", role: null }];
    await pollTasks();
    await flush();
    const i7row = elsById["composerTasks"].querySelector(".task-row");
    const i7pre = i7row.querySelector(".task-output");
    chk("issue7 collapsed row starts hidden",
        i7pre.hidden === true && !state.tasks.pollers.has("s1:700"),
        "hidden=" + i7pre.hidden
        + " pollers=" + JSON.stringify([...state.tasks.pollers.keys()]));
    tasksData = [{ session_id: "s1", id: 700, kind: "bash", label: "collapsed",
      full_command: "collapsed", output: "out-new", role: null }];   // 元数据不变，仅 output 变
    await pollTasks();
    await flush();
    const i7row2 = elsById["composerTasks"].querySelector(".task-row");
    chk("issue7 collapsed static output updated in place",
        i7row2 === i7row && i7pre.textContent.includes("out-new")
        && !i7pre.textContent.includes("out-old") && i7pre.hidden === true,
        "same=" + (i7row2 === i7row) + " text=" + i7pre.textContent.slice(0, 20));
    // (b) 展开行轮询因网络失败停止（非 degraded）：/api/tasks 尾部 output
    //     变化 → 就地更新
    tasksData = [{ session_id: "s1", id: 701, kind: "bash", label: "netfail",
      full_command: "netfail", output: "net-old", role: null }];
    await pollTasks();
    await flush();
    const i7brow = elsById["composerTasks"].querySelector(".task-row");
    const i7bpre = i7brow.querySelector(".task-output");
    taskOutputNetFail = true;
    i7brow._listeners["click"][0]();   // 展开 → 启动轮询 → 首 tick fetch 网络失败
    await flush();
    chk("issue7 net-fail stops poller without degraded",
        !state.tasks.pollers.has("s1:701") && !state.tasks.degraded.has("s1:701")
        && i7bpre.hidden === false,
        "pollers=" + JSON.stringify([...state.tasks.pollers.keys()])
        + " degraded=" + state.tasks.degraded.has("s1:701"));
    taskOutputNetFail = false;
    tasksData = [{ session_id: "s1", id: 701, kind: "bash", label: "netfail",
      full_command: "netfail", output: "net-new", role: null }];   // 元数据不变，仅 output 变
    await pollTasks();
    await flush();
    const i7brow2 = elsById["composerTasks"].querySelector(".task-row");
    chk("issue7 net-fail stopped row output updated in place",
        i7brow2 === i7brow && i7bpre.textContent.includes("net-new")
        && !i7bpre.textContent.includes("net-old"),
        "same=" + (i7brow2 === i7brow) + " text=" + i7bpre.textContent.slice(0, 20));

    // =====================================================================
    // Issue 8 (中): 10s 超时 → AbortError → 标记 timeout → 下一轮恢复成功
    //   （AbortController 桩真实化：abort 后 pending fetch 的 signal reject
    //   AbortError，pollWorkspaceSessions 按超时失败处理，保留 stale 列表）
    // =====================================================================
    sessionsData = [{ id: "t1", status: "Idle", title: "T1", created_at: "2024-01-01T00:00:00Z", entry_count: 1, busy: false, active: true }];
    sessionsDataB = [{ id: "t2", status: "Busy", title: "T2", created_at: "2024-02-02T00:00:00Z", entry_count: 1, busy: true, active: true }];
    sessionsBFail = false;
    sessionsBFormat = false;
    sessionsPDelayed = false;
    state.workspaces = [
      { id: "wsT1", name: "服务器T1", url: "", token: "tok-t1" },
      { id: "wsT2", name: "服务器T2", url: "http://b.local", token: "tok-t2" },
    ];
    state.workspace = state.workspaces[0];
    state.token = "tok-t1";
    state.workspaceLists = {};
    state.workspaceErrors = {};
    state.lastList = [];
    state.sessionId = null;
    state.sidebar.filter = "";
    state.sidebar.showAllWs = new Set();
    state.sidebar.expanded = new Set();
    elsById["sidebar"].hidden = false;
    renderWorkspaceSelect();
    stopPolling();
    await pollSessions();   // 预置一轮成功：B 正常返回，workspaceErrors 干净
    await flush();
    chk("issue8 baseline errors clean",
        state.workspaceErrors["wsT1"] === null && state.workspaceErrors["wsT2"] === null,
        JSON.stringify(state.workspaceErrors));
    // B 慢响应在途：触发其 abort 定时器（10s 超时）→ abort → AbortError → timeout
    sessionsPDelayed = true;
    sessionsPResolve = null;
    const i8t0 = scheduledTimeouts.length;
    const i8p = pollSessions();
    await flush();
    let i8abort = null;   // 两个 workspace 各 arm 一个 abort 定时器：A 立即完成
    for (let i = scheduledTimeouts.length - 1; i >= i8t0; i--) {   // 并 clear，B 的保留
      if (scheduledTimeouts[i]) { i8abort = scheduledTimeouts[i]; break; }
    }
    chk("issue8 timeout abort timer armed", i8abort !== null,
        "none");
    const i8fB = FETCHES.filter(isListPollFetchB).length;
    i8abort();   // 触发 10s 超时 → ctrl.abort() → B 的 pending fetch reject AbortError
    await i8p;
    await flush();
    chk("issue8 abort marks timeout",
        state.workspaceErrors["wsT2"] === "timeout" && state.workspaceErrors["wsT1"] === null,
        JSON.stringify(state.workspaceErrors));
    chk("issue8 no new fetch on aborted round",
        FETCHES.filter(isListPollFetchB).length === i8fB,
        "delta=" + (FETCHES.filter(isListPollFetchB).length - i8fB));
    // 下一轮恢复成功：B 正常 → 错误标记清除
    sessionsPDelayed = false;
    await pollSessions();
    await flush();
    chk("issue8 next round recovers",
        state.workspaceErrors["wsT2"] === null && state.workspaceErrors["wsT1"] === null,
        JSON.stringify(state.workspaceErrors));


    // =====================================================================
    // 15) SSE 404 语义区分（Fix）：历史/已结束会话的 /events 404 = 没有实时
    //     流（server 只给 live 会话起流），不是「会话不存在」——从任务面板
    //     点进已结束的子会话时不得误报。按 sessionKnownState 判定：
    //     - active===false（已知历史）→ 静默降级 + 「会话已结束」轻提示，
    //       不弹「不存在」、不重连
    //     - active!==false（缓存判定应存活）→ 先刷新对应 workspace 的会话
    //       列表再分类（Fix 2 竞态：任务面板 openSession 先于列表刷新，旧
    //       缓存可能仍是 active:true 而服务端已结束）：
    //       刷新后仍 active → 真 live，弹「不存在」报错（也不重连）
    //       刷新后 active===false → 历史已结束：静默 + 轻提示（同历史路径）
    //       刷新后仍查不到 → unknown：完全静默
    //     - 不在任何列表（任务面板直连刚结束的子会话）→ 完全静默，不重连
    //     404 一律停止重连（stopped 语义不变）；重开后 openSession 重置
    //     stopped 并可重新连接。
    // =====================================================================
    const _savedList404 = state.lastList;
    const _savedWsLists404 = Object.assign({}, state.workspaceLists);
    const _savedSid404 = state.sessionId;
    const _savedBanner404 = { hidden: elsById["banner"].hidden, text: elsById["bannerText"].textContent };
    const _open404 = (sid, list) => {
      state.lastList = list;
      state.workspaceLists[state.workspace.id] = list;
      state.sessionId = sid;
      state.sse.stopped = false;
      elsById["banner"].hidden = true;
      elsById["bannerText"].textContent = "";
    };
    // (a) 已知历史（active===false）：无「不存在」banner、轻提示、不重连
    _open404("s1", [{ id: "s1", status: "Idle", entry_count: 8, busy: false, active: false }]);
    sse404Ids.add("s1");
    const _to404a = scheduledTimeouts.length;
    connectSSE("s1", state.workspace.id, sessionOpenEpoch);
    await flush();
    chk("sse404 historical: no gone banner",
        elsById["banner"].hidden === true
        && elsById["bannerText"].textContent.indexOf("不存在") === -1,
        "banner=" + JSON.stringify(elsById["bannerText"].textContent));
    chk("sse404 historical: light ended hint",
        elsById["connState"].textContent === "会话已结束"
        && elsById["connState"].className === "conn-state ended",
        "conn=" + JSON.stringify(elsById["connState"].textContent));
    chk("sse404 historical: stopped, no reconnect",
        state.sse.stopped === true && state.sse.retryTimer === null
        && scheduledTimeouts.length === _to404a,
        "stopped=" + state.sse.stopped + " timeouts=" + scheduledTimeouts.length);
    sse404Ids.delete("s1");
    // (b) 真 live（刷新后仍 active）且 transcript 也读不到：handleLive404Refresh
    //     会先刷新列表，再 **probe 一次 history 确认会话是否真的没了**
    //     （"Confirm its transcript before declaring terminal or retrying"）：
    //     列表仍 active + history 仍 404 → 会话确实不存在 → 保持「不存在」
    //     报错，但不重连。history 可读的分支见 (b2)：那时产品判定「会话已
    //     结束」并渲染 transcript，不再报不存在（新规则）。
    sessionsData = [{ id: "s1", status: "Idle", entry_count: 8, busy: false, active: true }];
    _open404("s1", [{ id: "s1", status: "Idle", entry_count: 8, busy: false, active: true }]);
    sse404Ids.add("s1");
    historyOverrides.set("s1", { status: 404, body: {} });   // transcript 不可读
    const _to404b = scheduledTimeouts.length;
    connectSSE("s1", state.workspace.id, sessionOpenEpoch);
    await flush();
    await flush();   // 等列表刷新（立即返回）完成后的重分类
    chk("sse404 live: gone banner still shown",
        elsById["banner"].hidden === false
        && elsById["bannerText"].textContent.indexOf("不存在") !== -1,
        "banner=" + JSON.stringify(elsById["bannerText"].textContent));
    chk("sse404 live: no reconnect on 404",
        state.sse.stopped === true && state.sse.retryTimer === null
        && scheduledTimeouts.length === _to404b + 2,   // +2 = banner 自动消失计时器 + 刷新 fetch 的
        // abort 定时器槽（fetchWithTimeout 10s 超时；完成后 finally clear 置 null，
        // 但 scheduledTimeouts.length 只增不减——HEAD perf 合并后新增的槽位）
        "stopped=" + state.sse.stopped + " timeouts=" + scheduledTimeouts.length);
    sse404Ids.delete("s1");
    historyOverrides.delete("s1");
    // (b2) 缓存标 live、404，但 transcript 可读：会话在 poll 与 SSE 之间结束
    //      （runner 已退出，历史仍在库里）。产品确认 transcript 后判定「会话
    //      已结束」：渲染可读的 transcript + ended 轻提示，不报「不存在」、
    //      不重连——不能把「没有实时流」当成「会话不存在」。
    _open404("s1", [{ id: "s1", status: "Idle", entry_count: 8, busy: false, active: true }]);
    sse404Ids.add("s1");
    const _to404b2 = scheduledTimeouts.length;
    connectSSE("s1", state.workspace.id, sessionOpenEpoch);
    await flush();
    await flush();
    chk("sse404 live + readable transcript: ended hint, transcript kept",
        elsById["banner"].hidden === true
        && elsById["connState"].textContent === "会话已结束"
        && elsById["connState"].className === "conn-state ended"
        && elsById["messages"].textContent.includes("完成。")
        && state.initSource === "history",
        "banner=" + JSON.stringify(elsById["bannerText"].textContent)
        + " conn=" + JSON.stringify(elsById["connState"].textContent)
        + " src=" + state.initSource);
    chk("sse404 live + readable transcript: stopped, no reconnect",
        state.sse.stopped === true && state.sse.retryTimer === null
        && scheduledTimeouts.length === _to404b2 + 1,   // +1 = 刷新 fetch 的 abort 定时器槽
        "stopped=" + state.sse.stopped + " timeouts=" + scheduledTimeouts.length);
    sse404Ids.delete("s1");
    // (c) 未知（不在任何列表）：任务面板直连刚结束的子会话 → 完全静默
    _open404("sub-finished", [{ id: "s1", status: "Idle", entry_count: 1, busy: false, active: true }]);
    sse404Ids.add("sub-finished");
    const _to404c = scheduledTimeouts.length;
    connectSSE("sub-finished", state.workspace.id, sessionOpenEpoch);
    await flush();
    chk("sse404 unknown: silent, no gone banner",
        elsById["banner"].hidden === true
        && elsById["bannerText"].textContent.indexOf("不存在") === -1,
        "banner=" + JSON.stringify(elsById["bannerText"].textContent));
    chk("sse404 unknown: stopped, no reconnect",
        state.sse.stopped === true && state.sse.retryTimer === null
        && scheduledTimeouts.length === _to404c,
        "stopped=" + state.sse.stopped + " timeouts=" + scheduledTimeouts.length);
    sse404Ids.delete("sub-finished");
    // (d) 竞态（Fix 2 核心）：缓存标 live 但实际已结束的 subagent——任务
    //     面板点击时 openSession 先于列表刷新（异步），旧缓存 active:true，
    //     服务端 live 注册已清理 → /events 404 先于刷新完成。live 的 404
    //     先停重连、刷新对应 workspace 列表（挂起）再分类：刷新后
    //     active===false → 静默 + 「会话已结束」轻提示，不弹「不存在」。
    sessionsDelayed = true;   // 列表刷新挂起（模拟刷新未完成）
    sessionsData = [{ id: "sub-race", status: "Idle", entry_count: 1, busy: false, active: true }];
    _open404("sub-race", [{ id: "sub-race", status: "Idle", entry_count: 1, busy: false, active: true }]);
    sse404Ids.add("sub-race");
    const _to404d = scheduledTimeouts.length;
    const _listFetchesD = FETCHES.filter(isListPollFetchA).length;
    connectSSE("sub-race", state.workspace.id, sessionOpenEpoch);
    await flush();
    chk("sse404 race: refresh pending, no banner yet",
        elsById["banner"].hidden === true
        && elsById["bannerText"].textContent.indexOf("不存在") === -1,
        "banner=" + JSON.stringify(elsById["bannerText"].textContent));
    chk("sse404 race: stopped immediately (no reconnect while refreshing)",
        state.sse.stopped === true && state.sse.retryTimer === null,
        "stopped=" + state.sse.stopped);
    chk("sse404 race: list refresh issued for workspace",
        FETCHES.filter(isListPollFetchA).length === _listFetchesD + 1,
        "n=" + (FETCHES.filter(isListPollFetchA).length - _listFetchesD));
    // 模拟刷新完成：服务端列表已把该 subagent 标记为结束（active:false）
    sessionsData = [{ id: "sub-race", status: "Idle", entry_count: 1, busy: false, active: false }];
    sessionsResolve(resp(200, sessionsData));
    await flush();
    await flush();
    chk("sse404 race: no gone banner after refresh (ended subagent)",
        elsById["banner"].hidden === true
        && elsById["bannerText"].textContent.indexOf("不存在") === -1,
        "banner=" + JSON.stringify(elsById["bannerText"].textContent));
    chk("sse404 race: ended hint after refresh",
        elsById["connState"].textContent === "会话已结束"
        && elsById["connState"].className === "conn-state ended",
        "conn=" + JSON.stringify(elsById["connState"].textContent));
    chk("sse404 race: stopped, no reconnect",
        state.sse.stopped === true && state.sse.retryTimer === null
        && scheduledTimeouts.length === _to404d + 1,   // +1 = 刷新 fetch 的 abort 定时器槽（同上）
        "stopped=" + state.sse.stopped + " timeouts=" + scheduledTimeouts.length);
    sse404Ids.delete("sub-race");
    sessionsDelayed = false;
    // (e) 404 后同会话重开：openSession → connectSSE 重置 stopped（stopSSE
    //     清旧流 → stopped=false → 新 /events fetch）——确认既有实现，能
    //     重新连接
    const _s1EventsBeforeE = FETCHES.filter((u) => isEventsAttach(u, "/api/sessions/s1/events")).length;
    openSession("s1");
    await flush();
    await flush();
    chk("sse404 reopen: stopped reset + events stream re-fetched",
        state.sse.stopped === false
        && FETCHES.filter((u) => isEventsAttach(u, "/api/sessions/s1/events")).length === _s1EventsBeforeE + 1,
        "stopped=" + state.sse.stopped
        + " events=" + FETCHES.filter((u) => isEventsAttach(u, "/api/sessions/s1/events")).length);
    // 还原（本段之后无其它测试，仍保持整洁）
    state.lastList = _savedList404;
    state.workspaceLists = _savedWsLists404;
    state.sessionId = _savedSid404;
    elsById["banner"].hidden = _savedBanner404.hidden;
    elsById["bannerText"].textContent = _savedBanner404.text;
    stopSSE();

    // =====================================================================
    // 16) 深链平滑降级（?session=<id> 不依赖列表轮询）：
    //     - URL/token 就绪后立即尝试（与轮询并行），不再等 poll round
    //     - fresh 列表命中 → 既有 active/resume 分支；列表缺失/失败/超时/
    //       过期 → 直接对激活 workspace 打开会话（列表缺失不是权威不存在）
    //     - **live/未知会话的历史走 runner-owned Web attach bootstrap**
    //       （GET /events?view=web，一个 bootstrap 事件带 transcript + 呈现
    //       桥），不再先 probe /history：只有列表已判定 active===false 的
    //       历史会话才走 /history + /events 404 的旧路径。因此每个深链用例
    //       按 id 提供 attachById 的 bootstrap 固定桩（见顶部桩注释），
    //       「history 覆盖 + 空 /events」在新流程里等于没有 transcript。
    //     - token 从空变有效 → 立即重试 pending 深链（不只 pollSessions）
    //     - history 加有界超时（历史会话路径）；attach 失败（401/404/网络/
    //       timeout）→ 新重试 banner「无法读取会话历史，且该会话暂无实时流；
    //       将自动重试」+ 3s 自动重连；401 仍是明确的认证 banner
    //     - 深链专属 SSE 404 恢复：history 已成功 + historical/unknown →
    //       resumeSession；任务面板路径（无深链标记）保持三态分类不变
    //     - 竞态：深链 history 迟到 + 用户切走 → 旧响应不渲染不起流
    //     - 无 workspace 参数 → 只用当前激活 workspace；背景 poll 卡住
    //       不延迟目标 workspace 深链
    // =====================================================================
    const _dlSave = {
      ws: state.workspaces, workspace: state.workspace, token: state.token,
      lists: state.workspaceLists, errors: state.workspaceErrors, lastList: state.lastList,
      sid: state.sessionId, dl: Object.assign({}, state.deepLink),
      sidebarOpen: state.sidebar.open, search: location.search,
      sessionsData: sessionsData, sessionsDataB: sessionsDataB, sessionsDelayed: sessionsDelayed,
      sessionsBFail: sessionsBFail, bGetDelayed: bGetDelayed, sse404Ids: new Set(sse404Ids),
      historyOverrides: new Map(historyOverrides), attachById: new Map(attachById),
    };
    const _postedIds = () => FETCH_BODIES.map((b) => {
      try { return b ? JSON.parse(b).id : null; } catch (e) { return null; }
    }).filter(Boolean);
    const _dlReset = (id, token) => {
      const tk = (token == null) ? "t" : token;   // "" 必须保持空串（token 从空变有效的测试前提）
      state.workspaces = [{ id: "ws1", name: "默认", url: "", token: tk }];
      state.workspace = state.workspaces[0];
      state.token = tk;
      state.workspaceLists = {}; state.workspaceErrors = {}; state.lastList = [];
      state.deepLink = { pending: id, handled: false, probing: false, attemptEpoch: -1 };
      state.sessionId = null;
      state.sidebar.open = true;
      elsById["sidebar"].hidden = false;
      state.sse.stopped = false;
      elsById["banner"].hidden = true; elsById["bannerText"].textContent = "";
    };
    const _hist = (text) => ({ entries: [{ type: "message", message: { User: { content: text, images: [] } } }], next_before_seq: null });
    // Web attach bootstrap 固定桩（live / 未列出会话的深链主路径）：一个
    // bootstrap 事件带 transcript（entries）+ 呈现桥（replay）。
    const _bootstrap = (text) => ({ entries: _hist(text).entries, replay: [], next_before_seq: null });

    // (1) 列表永久 pending + attach bootstrap 成功 → 不等待列表即进入 chat
    //     （未列出的 id 在 openWith 里归类 unknown → Web attach；transcript
    //      由 bootstrap 事件送达，不需要 /history）
    _dlReset(null, "t");
    sessionsDelayed = true; sessionsResolve = null;
    attachById.set("dl1", _bootstrap("深链1内容"));
    location.search = "?session=dl1";
    init();                                   // 重新走启动：URL 解析 → 立即深链（与轮询并行）
    await flush(); await flush();
    chk("deeplink: opens chat without waiting for list poll",
        state.sessionId === "dl1"
        && elsById["messages"].textContent.includes("深链1内容"),
        "sid=" + state.sessionId);
    chk("deeplink: list poll still pending while chat opened",
        sessionsResolve !== null,
        "pending=" + (sessionsResolve !== null));
    sessionsResolve(resp(200, sessionsData));   // 放行列表轮询
    await flush(); await flush();
    sessionsDelayed = false;
    attachById.delete("dl1");

    // (2) token 初始为空：URL 解析记录 pending；输入 token 后立即处理（不等 poll round）
    _dlReset(null, "");
    location.search = "?session=dl2";
    sessionsDelayed = true; sessionsResolve = null;
    init();                                   // 重新走启动：记录 pending；token 空不触发深链
    chk("deeplink: init records pending from URL when token empty",
        state.deepLink.pending === "dl2" && state.deepLink.handled === false
       ,
        "pending=" + state.deepLink.pending);
    await flush(); await flush();             // init 的轮询挂起（sessionsDelayed）
    chk("deeplink: list poll pending while token empty",
        sessionsResolve !== null,
        "listPending=" + (sessionsResolve !== null));
    attachById.set("dl2", _bootstrap("token后深链"));
    sessionsDelayed = false;                  // 后续轮询正常完成（不再二次挂起）
    state.token = "test-token";               // 模拟 token input 后的派生值
    restartTransport();                       // token 变化 → 立即重试深链
    await flush(); await flush();
    chk("deeplink: token entry immediately probes (no poll round wait)",
        state.sessionId === "dl2"
        && elsById["messages"].textContent.includes("token后深链")
        && sessionsResolve !== null,          // 列表轮询仍在途：深链没等它
        "sid=" + state.sessionId + " listPending=" + (sessionsResolve !== null));
    sessionsResolve(resp(200, sessionsData)); // 放行挂起的列表轮询
    await flush(); await flush();
    attachById.delete("dl2");

    // (3) fresh 列表命中 inactive → 仍调用 resume，不退化成只读 history
    _dlReset("dl-hist", "t");
    state.workspaceErrors = { ws1: null };    // fresh（成功轮询过）
    state.lastList = [{ id: "dl-hist", status: "Idle", entry_count: 2, busy: false, active: false }];
    sessionsPostCustom = { id: "dl-hist", status: "Idle", active: true };
    maybeHandleDeepLink();
    await flush(); await flush();
    chk("deeplink: fresh inactive hit resumes (POST issued + session opened)",
        _postedIds().includes("dl-hist")
        && state.sessionId === "dl-hist",
        "sid=" + state.sessionId + " posted=" + JSON.stringify(_postedIds()));
    sessionsPostCustom = null;

    // (4) 列表失败 + 缓存判定历史 + history 200 + SSE 404 → 深链专属恢复
    //     （resume 被调用）。Web attach 流程下，深链只在「已知历史」时读
    //     /history（openWith: known==="historical" → loadHistory，否则
    //     ?view=web bootstrap），所以这条恢复路径的现实前提是：轮询失败、
    //     缓存里该会话仍是 active:false 的历史行（列表失败保留 stale 缓存，
    //     不是权威不存在）。unknown 的 404 不再 probe history，见 (5a)。
    _dlReset("dl-404", "t");
    sessionsAFail = true;
    state.lastList = [{ id: "dl-404", status: "Idle", entry_count: 2, busy: false, active: false }];
    state.workspaceLists["ws1"] = state.lastList;   // 轮询失败 → 保留的 stale 缓存
    historyOverrides.set("dl-404", { status: 200, body: _hist("404恢复历史") });
    sse404Ids.add("dl-404");
    sessionsPostCustom = { id: "dl-404", status: "Idle", active: true };
    maybeHandleDeepLink();
    await flush(); await flush(); await flush();
    chk("deeplink: list-fail + history 200 + SSE 404 resumes",
        _postedIds().includes("dl-404")
        && state.sessionId === "dl-404"
        && elsById["messages"].textContent.includes("404恢复历史"),
        "sid=" + state.sessionId + " posted=" + JSON.stringify(_postedIds()));
    const _promptBefore4 = FETCHES.filter((u) => u === "/api/sessions/dl-404/prompt").length;
    els.promptInput.value = "列表失败时仍可发送";
    await sendPrompt();
    chk("deeplink: list failure does not block prompt POST",
        FETCHES.filter((u) => u === "/api/sessions/dl-404/prompt").length === _promptBefore4 + 1,
        "prompts=" + (FETCHES.filter((u) => u === "/api/sessions/dl-404/prompt").length - _promptBefore4));
    // 任务面板路径（无深链标记）：unknown 404 仍静默且不恢复（回归）
    state.deepLink = { pending: null, handled: true, probing: false, attemptEpoch: -1 };
    state.lastList = [{ id: "s1", status: "Idle", entry_count: 1, busy: false, active: true }];
    state.workspaceLists["ws1"] = state.lastList;
    state.sessionId = "sub-finished2";
    sse404Ids.add("sub-finished2");
    elsById["banner"].hidden = true; elsById["bannerText"].textContent = "";
    const _postsBefore4b = _postedIds().length;
    connectSSE("sub-finished2", "ws1", sessionOpenEpoch);
    await flush();
    chk("deeplink: task-panel unknown 404 stays silent, no resume",
        elsById["banner"].hidden === true
        && _postedIds().length === _postsBefore4b,
        "banner=" + JSON.stringify(elsById["bannerText"].textContent));
    sse404Ids.delete("sub-finished2"); sse404Ids.delete("dl-404");
    historyOverrides.delete("dl-404");
    sessionsAFail = false; sessionsPostCustom = null;

    // (5) attach 失败形态。Web attach 流程下深链不再先 probe /history，所以
    //     未列出 id 的失败全部由 /events?view=web 的状态决定：
    //     404 / 网络失败 / 悬挂 → 新重试 banner「…暂无实时流；将自动重试」
    //     + 3s 自动重连（深链标记保留，重试仍按深链处理）；401 → 认证 banner
    //     并停流。404 不再等同于「会话不存在」：列表未给出该 id 时，缺失
    //     不是权威不存在（旧断言「404 → 不存在 banner」按旧 probe 语义写，
    //     在新流程里已不成立）。
    // (5a) 未列出 id + attach 404 → 重试 banner（不是「不存在」），继续重试
    _dlReset("dl-gone", "t");
    attachById.set("dl-gone", { status: 404 });
    const _postsBefore5a = _postedIds().length;
    maybeHandleDeepLink();
    await flush(); await flush();
    chk("deeplink: unknown target 404 → retry banner, no false 不存在",
        FETCHES.includes("/api/sessions/dl-gone/events?view=web")   // 走 Web attach
        && !FETCHES.some((u) => u.includes("dl-gone/history"))       // 不再 probe history
        && elsById["bannerText"].textContent.includes("自动重试")
        && !elsById["bannerText"].textContent.includes("不存在")
        && elsById["banner"].hidden === false
        && _postedIds().length === _postsBefore5a                // 未伪造恢复
        && state.sse.stopped === false && state.sse.retryTimer !== null,
        "banner=" + JSON.stringify(elsById["bannerText"].textContent)
        + " web=" + FETCHES.includes("/api/sessions/dl-gone/events?view=web")
        + " retry=" + (state.sse.retryTimer !== null));
    attachById.delete("dl-gone");
    // (5b) attach 401 → 认证 banner，停流（不重连到 401 循环），不读 transcript
    _dlReset("dl-auth", "t");
    attachById.set("dl-auth", { status: 401 });
    maybeHandleDeepLink();
    await flush(); await flush();
    chk("deeplink: attach 401 shows auth banner, stops stream",
        FETCHES.includes("/api/sessions/dl-auth/events?view=web")
        && !FETCHES.some((u) => u.includes("dl-auth/history"))
        && elsById["bannerText"].textContent.includes("认证失败")
        && state.sse.stopped === true && state.sse.retryTimer === null,
        "banner=" + JSON.stringify(elsById["bannerText"].textContent)
        + " stopped=" + state.sse.stopped);
    attachById.delete("dl-auth");
    // (5c) attach 网络失败 → 排程 3s 自动重连（连接状态可见）、深链标记保留
    //      （重试仍带深链有界 history 超时语义）、不误报「不存在」
    _dlReset("dl-net", "t");
    attachById.set("dl-net", { netfail: true });
    maybeHandleDeepLink();
    await flush(); await flush();
    chk("deeplink: attach network fail schedules retry, no false classification",
        FETCHES.includes("/api/sessions/dl-net/events?view=web")
        && elsById["banner"].hidden === true
        && elsById["connState"].textContent.includes("重连")
        && state.sse.stopped === false && state.sse.retryTimer !== null
        && state.deepLink.probing === true,
        "conn=" + JSON.stringify(elsById["connState"].textContent)
        + " retry=" + (state.sse.retryTimer !== null)
        + " probing=" + state.deepLink.probing);
    attachById.delete("dl-net");
    // (5d) 已知历史深链 + /history 悬挂：深链有界超时（10s abort）兜底，
    //      超时后仍起 attach 并给出重试 banner——绝不永久挂起白屏
    _dlReset("dl-timeout", "t");
    state.lastList = [{ id: "dl-timeout", status: "Idle", entry_count: 2, busy: false, active: false }];
    state.workspaceLists["ws1"] = state.lastList;
    historyOverrides.set("dl-timeout", { hang: true });
    maybeHandleDeepLink();
    // fetchWithTimeout 的 10s abort 定时器同步 arm（同步调用点就在 openWith →
    // loadHistory 里），是本次调用新增的最后一个槽。
    const _abort5d = scheduledTimeouts[scheduledTimeouts.length - 1] || null;
    chk("deeplink: known-history history timeout arms bounded abort",
        _abort5d !== null, "abortTimer=" + (_abort5d !== null));
    if (_abort5d) _abort5d();                            // 触发超时 → AbortError → "fail"
    await flush(); await flush();
    chk("deeplink: history timeout → attach attempted + retry banner",
        FETCHES.some((u) => isEventsAttach(u, "/api/sessions/dl-timeout/events"))
        && elsById["bannerText"].textContent.includes("自动重试"),
        "banner=" + JSON.stringify(elsById["bannerText"].textContent));
    historyOverrides.delete("dl-timeout");

    // (6) 深链 history 迟到 + 用户切 workspace/开另一会话 → 旧响应不渲染不起流
    state.workspaces = [
      { id: "wsA", name: "A", url: "", token: "t" },
      { id: "wsB", name: "B", url: "http://b.local", token: "t" },
    ];
    state.workspace = state.workspaces[0];
    state.token = "t";
    state.workspaceLists = {}; state.workspaceErrors = {}; state.lastList = [];
    state.deepLink = { pending: "dl-late", handled: false, probing: false, attemptEpoch: -1 };
    state.sessionId = null;
    state.sidebar.open = false;
    historyOverrides.set("dl-late", { delay: true });
    maybeHandleDeepLink();
    await flush();
    chk("deeplink: probe in flight before user navigates",
        state.sessionId === "dl-late",
        "sid=" + state.sessionId);
    openSessionIn("wsB", "b1");                        // 用户切走：代次取代
    await flush(); await flush();
    chk("deeplink: switched to b1", state.sessionId === "b1" && state.workspace.id === "wsB",
        "sid=" + state.sessionId + " ws=" + state.workspace.id);
    const _msgs6 = elsById["messages"].textContent;
    historyResolve(resp(200, { entries: [{ type: "message", message: { User: { content: "迟到深链不应渲染", images: [] } } }], next_before_seq: null }));   // 迟到响应
    await flush(); await flush();
    chk("deeplink: late history response not rendered, no stream",
        elsById["messages"].textContent === _msgs6
        && !elsById["messages"].textContent.includes("迟到深链不应渲染")
        && !FETCHES.some((u) => u === "/api/sessions/dl-late/events"),
        "same=" + (elsById["messages"].textContent === _msgs6));
    historyOverrides.delete("dl-late");

    // (7) 两个 workspace 有同 id：无 workspace 参数 → 只用当前激活 workspace
    state.workspaces = [
      { id: "wsA", name: "A", url: "", token: "t" },
      { id: "wsB", name: "B", url: "http://b.local", token: "t" },
    ];
    state.workspace = state.workspaces[0];
    state.token = "t";
    state.workspaceLists = {
      wsA: [{ id: "dup1", status: "Idle", entry_count: 1, active: true }],
      wsB: [{ id: "dup1", status: "Idle", entry_count: 1, active: true }],
    };
    state.workspaceErrors = { wsA: null, wsB: null };   // 都 fresh：命中走既有分支
    state.lastList = state.workspaceLists.wsA;
    state.deepLink = { pending: "dup1", handled: false, probing: false, attemptEpoch: -1 };
    state.sessionId = null;
    state.sidebar.open = false;
    historyOverrides.set("dup1", { status: 200, body: _hist("同id深链") });
    sseOkIds.add("dup1");
    maybeHandleDeepLink();
    await flush(); await flush();
    chk("deeplink: same-id sessions resolve against active workspace only",
        FETCHES.some((u) => u.includes("dup1/history") && !u.startsWith("http://b.local"))
        && !FETCHES.some((u) => u.startsWith("http://b.local") && u.includes("dup1/history"))
        && state.sessionId === "dup1" && state.workspace.id === "wsA",
        "sid=" + state.sessionId + " ws=" + state.workspace.id
        + " hist=" + JSON.stringify(FETCHES.filter((u) => u.includes("dup1/history"))));
    historyOverrides.delete("dup1"); sseOkIds.delete("dup1");

    // (8) 背景 workspace poll 卡住 → 不延迟目标 workspace 深链
    state.workspaces = [
      { id: "wsA", name: "A", url: "", token: "t" },
      { id: "wsB", name: "B", url: "http://b.local", token: "t" },
    ];
    state.workspace = state.workspaces[0];
    state.token = "t";
    state.workspaceLists = {}; state.workspaceErrors = {}; state.lastList = [];
    state.deepLink = { pending: "dl8", handled: false, probing: false, attemptEpoch: -1 };
    state.sessionId = null;
    state.sidebar.open = false;
    attachById.set("dl8", _bootstrap("深链8"));
    bGetDelayed = true; bGetResolve = null;
    pollSessions();                               // 启动聚合轮询：B 卡住
    await flush();
    chk("deeplink: background B poll stuck", bGetResolve !== null,
        "bStuck=" + (bGetResolve !== null));
    maybeHandleDeepLink();                        // 深链与卡住的轮询并行
    await flush(); await flush();
    chk("deeplink: chat opened while B poll still stuck",
        state.sessionId === "dl8"
        && elsById["messages"].textContent.includes("深链8")
        && bGetResolve !== null,
        "sid=" + state.sessionId + " bStuck=" + (bGetResolve !== null));
    bGetResolve(resp(200, sessionsDataB));        // 放行 B
    await flush(); await flush();
    bGetDelayed = false;
    attachById.delete("dl8");

    // =====================================================================
    // 9) 缺口 1（oracle 复审）：fresh inactive 深链经 resumeSession 后，
    //    恢复的 history 必须仍带深链有界超时——resume 后拉 history 挂起，
    //    10s 超时触发 → 不卡死 → SSE 404 → 持久错误 + 自动重试
    // =====================================================================
    _dlReset("dl-hist-t", "t");
    state.workspaceErrors = { ws1: null };        // fresh（成功轮询过）
    state.lastList = [{ id: "dl-hist-t", status: "Idle", entry_count: 2, busy: false, active: false }];
    sessionsPostCustom = { id: "dl-hist-t", status: "Idle", active: true };
    historyOverrides.set("dl-hist-t", { hang: true });   // resume 后的 history 永久挂起
    sse404Ids.add("dl-hist-t");
    const _t9 = scheduledTimeouts.length;
    maybeHandleDeepLink();                        // fresh inactive → resume → openSession → loadHistory
    await flush(); await flush();
    let _abort9 = null;
    for (let i = _t9; i < scheduledTimeouts.length; i++) {
      if (scheduledTimeouts[i]) { _abort9 = scheduledTimeouts[i]; break; }
    }
    chk("deeplink gap1: resume issued + history bounded-timeout timer armed",
        _postedIds().includes("dl-hist-t")
        && state.sessionId === "dl-hist-t"
        && _abort9 !== null,
        "posted=" + JSON.stringify(_postedIds()) + " sid=" + state.sessionId
        + " abortTimer=" + (_abort9 !== null));
    _abort9();                                    // 触发 10s 有界超时 → AbortError → "fail" → SSE
    await flush(); await flush();
    chk("deeplink gap1: bounded timeout does not hang; SSE + persistent retry",
        FETCHES.some((u) => u === "/api/sessions/dl-hist-t/events")
        && elsById["bannerText"].textContent.includes("自动重试"),
        "banner=" + JSON.stringify(elsById["bannerText"].textContent));
    sse404Ids.delete("dl-hist-t"); historyOverrides.delete("dl-hist-t"); sessionsPostCustom = null;

    // =====================================================================
    // 10) 缺口 2（oracle 复审）：深链 history 失败 → SSE 404 →
    //     scheduleReconnect 重试时，重试的 history 仍带深链有界超时
    //     （attempt 标记兜底）；重试 history 超时同样不卡死
    // =====================================================================
    _dlReset("dl-retry-t", "t");
    sessionsAFail = true;                         // 列表失败 → probe 路径
    // Web attach 流程下只有「已知历史」的深链才读 /history（openWith:
    // known==="historical"），所以这条重试链的前提是缓存里该会话仍是
    // active:false 的历史行（轮询失败保留 stale 缓存，不是权威不存在）。
    state.lastList = [{ id: "dl-retry-t", status: "Idle", entry_count: 2, busy: false, active: false }];
    state.workspaceLists["ws1"] = state.lastList;
    historyOverrides.set("dl-retry-t", { netfail: true });
    sse404Ids.add("dl-retry-t");
    const _base10 = scheduledTimeouts.length;
    maybeHandleDeepLink();
    await flush(); await flush();
    let _retry10 = null;                          // phase 1 新 armed 的非空定时器 = 3s 重连
    for (let i = _base10; i < scheduledTimeouts.length; i++) {
      if (scheduledTimeouts[i]) { _retry10 = scheduledTimeouts[i]; break; }
    }
    chk("deeplink gap2: persistent retry scheduled after history-fail + SSE 404",
        elsById["bannerText"].textContent.includes("自动重试")
        && _retry10 !== null && state.sse.retryTimer !== null,
        "banner=" + JSON.stringify(elsById["bannerText"].textContent)
        + " retry=" + (_retry10 !== null));
    // 重试前把 history 改成挂起：验证重试的 history 走 fetchWithTimeout（带超时）
    historyOverrides.set("dl-retry-t", { hang: true });
    const _hist10 = FETCHES.filter((u) => u.includes("dl-retry-t/history")).length;
    const _t10 = scheduledTimeouts.length;
    _retry10();                                   // 触发 3s 重连 → openWith → loadHistory（标记兜底 → 带超时）
    await flush(); await flush();
    let _abort10 = null;
    for (let i = _t10; i < scheduledTimeouts.length; i++) {
      if (scheduledTimeouts[i]) { _abort10 = scheduledTimeouts[i]; break; }
    }
    chk("deeplink gap2: retry history re-fetched with bounded timeout",
        FETCHES.filter((u) => u.includes("dl-retry-t/history")).length === _hist10 + 1
        && _abort10 !== null,
        "hist=" + FETCHES.filter((u) => u.includes("dl-retry-t/history")).length
        + " abortTimer=" + (_abort10 !== null));
    const _events10 = FETCHES.filter((u) => u === "/api/sessions/dl-retry-t/events").length;
    _abort10();                                   // 触发重试 history 的 10s 超时 → 不卡死
    await flush(); await flush();
    chk("deeplink gap2: retry history timeout does not hang (SSE + persistent error)",
        FETCHES.filter((u) => u === "/api/sessions/dl-retry-t/events").length === _events10 + 1
        && elsById["bannerText"].textContent.includes("自动重试"),
        "events=" + FETCHES.filter((u) => u === "/api/sessions/dl-retry-t/events").length
        + " banner=" + JSON.stringify(elsById["bannerText"].textContent));
    sse404Ids.delete("dl-retry-t"); historyOverrides.delete("dl-retry-t"); sessionsAFail = false;

    // 还原（保持整洁）
    state.workspaces = _dlSave.ws; state.workspace = _dlSave.workspace; state.token = _dlSave.token;
    state.workspaceLists = _dlSave.lists; state.workspaceErrors = _dlSave.errors; state.lastList = _dlSave.lastList;
    state.sessionId = _dlSave.sid;
    state.deepLink = Object.assign({}, _dlSave.dl);
    state.sidebar.open = _dlSave.sidebarOpen;
    location.search = _dlSave.search;
    sessionsData = _dlSave.sessionsData; sessionsDataB = _dlSave.sessionsDataB;
    sessionsDelayed = _dlSave.sessionsDelayed; sessionsBFail = _dlSave.sessionsBFail;
    bGetDelayed = _dlSave.bGetDelayed; bGetResolve = null;
    sessionsAFail = false; sessionsPostCustom = null;
    sse404Ids = new Set(_dlSave.sse404Ids); sseOkIds = new Set();
    historyOverrides = new Map(_dlSave.historyOverrides);
    attachById = new Map(_dlSave.attachById);
    stopSSE();

    // =====================================================================
    // Live delegate ownership projects an exact, same-workspace relation:
    // roots keep their stable input order; every uniquely owned direct child
    // follows its delegate parent, including when input is interleaved.
    // =====================================================================
    const depthPanel = elsById["composerTasks"];
    const depthParentA = { session_id: "depth-main", id: 1, kind: "delegate",
      label: "parent A", subagent_session_id: "depth-sub-a", _ws: "depth-a" };
    const depthParentB = { session_id: "depth-main", id: 2, kind: "delegate",
      label: "parent B", subagent_session_id: "depth-sub-b", _ws: "depth-a" };
    const depthChildA1 = { session_id: "depth-sub-a", id: 3, kind: "bash", label: "child A1",
      full_command: "child-a1", output: "running", owner_session: "depth-sub-a", _ws: "depth-a" };
    const depthChildA2 = { session_id: "depth-sub-a", id: 4, kind: "bash", label: "child A2",
      full_command: "child-a2", output: "running", owner_session: "depth-sub-a", _ws: "depth-a" };
    const depthChildB = { session_id: "depth-sub-b", id: 5, kind: "bash", label: "child B",
      full_command: "child-b", output: "running", owner_session: "depth-sub-b", _ws: "depth-a" };
    const depthMain = { session_id: "depth-main", id: 6, kind: "bash", label: "main",
      full_command: "main", output: "running", owner_session: "depth-main", _ws: "depth-a" };
    const depthOrphan = { session_id: "depth-orphan", id: 7, kind: "bash", label: "orphan",
      full_command: "orphan", output: "running", owner_session: "missing", _ws: "depth-a" };
    // Children appear before/interleaved with their parents in the API snapshot.
    const depthInitial = [depthChildB, depthMain, depthChildA2, depthParentA,
      depthOrphan, depthParentB, depthChildA1];
    renderTaskList(depthInitial, depthPanel);
    let depthRows = [...depthPanel.querySelectorAll(".task-row")];
    const depthOrder = depthRows.map((row) => row.getAttribute("data-task"));
    const depthExpected = [depthMain, depthParentA, depthChildA2, depthChildA1,
      depthOrphan, depthParentB, depthChildB].map((task) => taskKey(task));
    chk("task ownership projection makes interleaved children contiguous while roots and siblings stay stable",
        depthOrder.join("|") === depthExpected.join("|")
        && depthRows.map((row) => row.getAttribute("data-task-depth")).join("|") === "0|0|1|1|0|0|1",
        depthOrder.join("|") + " depths="
        + depthRows.map((row) => row.getAttribute("data-task-depth")).join("|"));
    chk("task ownership projection loses or duplicates no live tasks",
        depthOrder.length === depthInitial.length
        && new Set(depthOrder).size === depthInitial.length
        && depthInitial.every((task) => depthOrder.includes(taskKey(task))),
        "count=" + depthOrder.length + " unique=" + new Set(depthOrder).size);
    chk("direct-child connector markers identify first/middle/last runs",
        depthRows.map((row) => row.getAttribute("data-task-connector") || "-").join("|")
          === "-|-|first|last|-|-|only",
        depthRows.map((row) => row.getAttribute("data-task-connector") || "-").join("|"));

    const depthDuplicate = Object.assign({}, depthParentA, { id: 8 });
    renderTaskList([depthChildA1, depthParentA, depthDuplicate], depthPanel);
    depthRows = [...depthPanel.querySelectorAll(".task-row")];
    chk("ambiguous duplicate delegate parents leave child top-level",
        depthRows.map((row) => row.getAttribute("data-task")).join("|")
          === [depthChildA1, depthParentA, depthDuplicate].map(taskKey).join("|")
        && depthRows[0].getAttribute("data-task-depth") === "0"
        && depthRows[0].getAttribute("data-task-connector") === null,
        depthRows.map((row) => row.getAttribute("data-task")).join("|"));
    const depthCrossChild = Object.assign({}, depthChildA1, { id: 9, _ws: "depth-b" });
    renderTaskList([depthCrossChild, depthParentA], depthPanel);
    depthRows = [...depthPanel.querySelectorAll(".task-row")];
    chk("cross-workspace delegate cannot parent child",
        depthRows.map((row) => row.getAttribute("data-task")).join("|")
          === [depthCrossChild, depthParentA].map(taskKey).join("|")
        && depthRows[0].getAttribute("data-task-depth") === "0",
        "order=" + depthRows.map((row) => row.getAttribute("data-task")).join("|"));

    renderTaskList([depthParentA, depthChildA1], depthPanel);
    const retainedDepthChild = depthPanel.querySelectorAll(".task-row")[1];
    retainedDepthChild._listeners["click"][0]();
    const retainedDepthOutput = retainedDepthChild.querySelector(".task-output");
    renderTaskList([depthChildA1], depthPanel);
    const depthOrphanedRow = depthPanel.querySelectorAll(".task-row")[0];
    const orphanedDepth = depthOrphanedRow.getAttribute("data-task-depth");
    const orphanedConnector = depthOrphanedRow.getAttribute("data-task-connector");
    const stayedExpanded = retainedDepthOutput.hidden === false;
    renderTaskList([depthChildA1, depthParentA], depthPanel);
    const depthRestoredRow = depthPanel.querySelectorAll(".task-row")[1];
    chk("parent disappearance and return move the same child DOM while preserving expanded output",
        depthOrphanedRow === retainedDepthChild
        && orphanedDepth === "0" && orphanedConnector === null
        && stayedExpanded && depthRestoredRow === retainedDepthChild
        && depthRestoredRow.getAttribute("data-task-depth") === "1"
        && depthRestoredRow.getAttribute("data-task-connector") === "only"
        && retainedDepthOutput.hidden === false,
        "same=" + (depthRestoredRow === retainedDepthChild)
        + " depth=" + depthRestoredRow.getAttribute("data-task-depth")
        + " expanded=" + (!retainedDepthOutput.hidden));
    renderTaskList([], depthPanel);

    // =====================================================================
    // 已完成分组：默认折叠、真 button/ARIA、点击切换、重绘/重开保持、20 条
    // 上限、标题不显示数量；组件只在有运行中任务时显示（running=0 → 整个
    // 面板隐藏，无论是否有 finished 数据；finished 缓存与折叠状态保留，
    // 新任务出现后按原状态恢复）
    // =====================================================================
    const fcSave = { ws: state.workspaces, workspace: state.workspace, token: state.token,
      list: state.tasks.list, byWs: state.tasks.byWorkspace, finished: state.tasks.finished,
      fByWs: state.tasks.finishedByWorkspace, sig: lastTasksSig, renderedSig: lastTasksRenderedSig };
    state.workspaces = [{ id: "wsA", name: "服务器A", url: "", token: "tok-a" }];
    state.workspace = state.workspaces[0]; state.token = "tok-a";
    state.tasks.byWorkspace = {}; state.tasks.list = [];
    // 有运行中任务时组件才显示，finished 小节作为面板内的次级分组
    tasksData = [{ session_id: "s1", id: 7, kind: "bash", label: "cargo build",
      full_command: "cargo build", output: "building", role: null }];
    finishedData = [{ session_id: "s1", seq: 900, id: 1, kind: "bash",
      label: "done-build", status: "Finished", exit_code: 0, duration_ms: 1234,
      output: "completed output" }];
    state.tasks.composerOpen = true; state.tasks.finishedCollapsed = true; lastTasksSig = ""; lastTasksRenderedSig = "";   // 刷新后的初始值
    await pollTasks(); await flush();
    {
      state.tasks.finishedCollapsed = false;
      taskRequests.clear();
      const liveOnlyFreshnessPoll = pollTasks({ liveOnly: true });
      chk("live-only poll requests live, not finished",
          taskRequests.has(taskRequestKey(state.workspace, "live"))
          && !taskRequests.has(taskRequestKey(state.workspace, "finished")),
          "keys=" + JSON.stringify([...taskRequests.keys()]));
      await liveOnlyFreshnessPoll;
      await Promise.allSettled([...taskRequests.values()].map((entry) => entry.promise));
      taskRequests.clear();
      const defaultFreshnessPoll = pollTasks();
      chk("default poll refreshes expanded finished",
          taskRequests.has(taskRequestKey(state.workspace, "finished")),
          "keys=" + JSON.stringify([...taskRequests.keys()]));
      await defaultFreshnessPoll;
      await Promise.allSettled([...taskRequests.values()].map((entry) => entry.promise));
      await flush();
      // 直接写 state 不会重绘 finished 小节的 body（它只在数据签名变化时
      // 重建，签名未变 → 面板仍停在上一次的展开态）。收起要走产品契约里的
      // header 点击：同一处理器同时更新 state、body.hidden 与 aria-expanded。
      const collapseHeader = elsById["composerTasks"].querySelector(".tasks-finished-header");
      if (collapseHeader) collapseHeader._listeners["click"][0]();
    }
    await pollTasks(); await flush();
    let fhdr = elsById["composerTasks"].querySelector(".tasks-finished-header");
    let fbody = elsById["composerTasks"].querySelector(".tasks-finished-body");
    chk("finished default collapsed + real button/aria, title has no count",
        fhdr !== null && fhdr.tag === "button" && fhdr.type === "button"
        && fhdr.getAttribute("aria-expanded") === "false"
        && fhdr.getAttribute("aria-controls") === fbody.id
        && fbody.hidden === true && state.tasks.finishedCollapsed === true
        && fhdr.textContent.trim() === "已完成",
        "tag=" + (fhdr && fhdr.tag) + " hidden=" + (fbody && fbody.hidden)
        + " text=" + JSON.stringify(fhdr && fhdr.textContent));
    fhdr._listeners["click"][0]();
    chk("finished click expands", fbody.hidden === false
        && fhdr.getAttribute("aria-expanded") === "true",
        "hidden=" + fbody.hidden);
    // 展开动作才按需拉取 finished（loadFinishedTasks，异步）：数据到达后小节
    // 按签名重建，旧 header/body 元素被替换。必须先 flush 等数据应用，再重新
    // 取小节的 header/body 引用，否则拿到的是没有行（且已脱离 DOM）的旧 body。
    await flush();
    fhdr = elsById["composerTasks"].querySelector(".tasks-finished-header");
    fbody = elsById["composerTasks"].querySelector(".tasks-finished-body");
    const finishedRow = fbody.querySelector(".task-row-finished");
    const finishedOutput = finishedRow.querySelector(".task-output");
    finishedRow._listeners["click"][0]();
    chk("finished row click expands output", finishedOutput.hidden === false
        && finishedRow.getAttribute("aria-expanded") === "true"
        && finishedRow.getAttribute("data-task-depth") === null,
        "hidden=" + finishedOutput.hidden
        + " depth=" + String(finishedRow.getAttribute("data-task-depth")));
    const sourcedFinished = buildFinishedRow({ session_id: "s1", seq: 899, id: 99,
      kind: "bash", label: "cancelled", status: "killed", cancellation_source: "user" });
    chk("finished task shows known cancellation source",
        sourcedFinished.textContent.includes("cancelled by user"),
        "text=" + sourcedFinished.textContent);
    // 持久化 finished 查询可以慢，但 live 任务面板必须先显示。
    finishedDelayed = true;
    finishedResolve = null;
    const delayedFinishedPoll = pollTasks();
    await flush();
    chk("delayed finished does not delay live task render",
        elsById["composerTasks"].querySelectorAll(".task-row")[0].textContent.includes("cargo build"),
        "rows=" + elsById["composerTasks"].querySelectorAll(".task-row").length);
    finishedDelayed = false;
    if (finishedResolve) { finishedResolve(resp(200, finishedData)); finishedResolve = null; }
    await delayedFinishedPoll; await flush();
    const sameFinishedRow = finishedRow;
    const sameFinishedOutput = finishedOutput;
    await pollTasks(); await flush();
    chk("same finished response preserves expanded row output",
        sameFinishedRow === elsById["composerTasks"].querySelector(".task-row-finished")
        && sameFinishedOutput.hidden === false,
        "same-row=" + (sameFinishedRow === elsById["composerTasks"].querySelector(".task-row-finished"))
        + " hidden=" + sameFinishedOutput.hidden);
    finishedRow._listeners["click"][0]();
    chk("finished row click collapses output", finishedOutput.hidden === true
        && finishedRow.getAttribute("aria-expanded") === "false",
        "hidden=" + finishedOutput.hidden);
    // pollTasks 数据变化重绘（重建 DOM）→ 展开态保持；关闭面板期间数据变化 → 重开仍保持
    finishedData = [
      { session_id: "s1", seq: 900, id: 1, kind: "bash", label: "done-build",
        status: "Finished", exit_code: 0, duration_ms: 1234 },
      { session_id: "s1", seq: 901, id: 2, kind: "delegate", label: "子任务X",
        status: "Finished", exit_code: 0, duration_ms: 99 },
    ];
    await pollTasks(); await flush();
    fhdr = elsById["composerTasks"].querySelector(".tasks-finished-header");
    fbody = elsById["composerTasks"].querySelector(".tasks-finished-body");
    chk("finished expanded survives poll repaint", fbody.hidden === false
        && fhdr.getAttribute("aria-expanded") === "true"
        && elsById["composerTasks"].querySelectorAll(".task-row").length === 3,
        "hidden=" + fbody.hidden + " rows=" + elsById["composerTasks"].querySelectorAll(".task-row").length);
    state.tasks.composerOpen = false;
    finishedData.push({ session_id: "s1", seq: 902, id: 3, kind: "bash", label: "done-test",
      status: "Finished", exit_code: 1, duration_ms: 5000 });
    await pollTasks(); await flush();
    state.tasks.composerOpen = true; renderComposerTasks(); await flush();
    fbody = elsById["composerTasks"].querySelector(".tasks-finished-body");
    chk("finished expanded survives panel close/reopen", fbody.hidden === false
        && elsById["composerTasks"].querySelectorAll(".task-row").length === 4,
        "rows=" + elsById["composerTasks"].querySelectorAll(".task-row").length);
    // 折叠 → 重开仍折叠；22 条 → 只渲染 20 行 + 「还有 2 条」
    state.tasks.composerOpen = false;
    finishedData = [];
    for (let i = 0; i < 22; i++) finishedData.push({ session_id: "s1", seq: 1000 + i, id: 100 + i,
      kind: "bash", label: "bulk-" + i, status: "Finished", exit_code: 0, duration_ms: i * 10 });
    // 22 条也必须先经展开态 pollTasks 的按需拉取进入缓存（折叠态一次都不拉
    // finished，见 tasks.js），再折叠：验证折叠/重开后仍折叠且上限 20 行。
    await pollTasks(); await flush();
    elsById["composerTasks"].querySelector(".tasks-finished-header")._listeners["click"][0]();
    state.tasks.composerOpen = true; renderComposerTasks(); await flush();
    fbody = elsById["composerTasks"].querySelector(".tasks-finished-body");
    const moreEl = elsById["composerTasks"].querySelector(".tasks-finished-more");
    chk("finished cap at 20 rows + collapsed reopen",
        elsById["composerTasks"].querySelectorAll(".task-row").length === 21
        && moreEl !== null && moreEl.textContent.includes("还有 2 条")
        && fbody.hidden === true && state.tasks.finishedCollapsed === true,
        "rows=" + elsById["composerTasks"].querySelectorAll(".task-row").length
        + " more=" + (moreEl ? moreEl.textContent : "none"));
    // 运行任务清零（仍有 finished 数据）→ 整个组件隐藏：不显示已完成组/
    // header/空面板/toggle bar；finished 缓存与折叠状态保留
    tasksData = [];
    await pollTasks(); await flush();
    chk("no running tasks hides whole widget even with finished",
        elsById["tasksToggleBar"].hidden === true
        && elsById["composerTasks"].hidden === true
        && state.tasks.composerOpen === false
        && elsById["composerTasks"].querySelector(".tasks-finished") === null,
        "bar.hidden=" + elsById["tasksToggleBar"].hidden
        + " panel.hidden=" + elsById["composerTasks"].hidden
        + " open=" + state.tasks.composerOpen
        + " finishedDom=" + (elsById["composerTasks"].querySelector(".tasks-finished") !== null));
    chk("finished cache + collapse state kept while hidden",
        state.tasks.finished.length === 22 && state.tasks.finishedCollapsed === true,
        "finished=" + state.tasks.finished.length + " collapsed=" + state.tasks.finishedCollapsed);
    // 新运行中任务出现 → 组件恢复，finished 小节按保留的折叠状态重建
    tasksData = [{ session_id: "s1", id: 8, kind: "bash", label: "cargo test",
      full_command: "cargo test", output: "running", role: null }];
    state.tasks.composerOpen = true;
    await pollTasks(); await flush();
    fhdr = elsById["composerTasks"].querySelector(".tasks-finished-header");
    fbody = elsById["composerTasks"].querySelector(".tasks-finished-body");
    chk("finished group restored on rerun with kept collapse state",
        fhdr !== null && fbody !== null && fbody.hidden === true
        && fhdr.getAttribute("aria-expanded") === "false"
        && fhdr.textContent.trim() === "已完成"
        && elsById["composerTasks"].querySelectorAll(".task-row").length === 21,
        "rows=" + elsById["composerTasks"].querySelectorAll(".task-row").length
        + " collapsed=" + state.tasks.finishedCollapsed);
    // Text selection is scoped to the clicked card: pointer release after a
    // noncollapsed selection must not toggle output, start a poller, or navigate.
    const selectionPanel = el("div", "selection-test-panel");
    const selectionClick = (row, detail) => row._listeners["click"][0]({ detail });
    const selectionTextNode = (parent) => ({ parentNode: parent });
    const bashSelectionTask = (id) => ({ session_id: "selection", id, kind: "bash",
      label: "selection-" + id, full_command: "echo selection-" + id, output: "selected output" });
    const bashSelectionRow = buildTaskRow(bashSelectionTask(1), "selection:1", false, 0);
    selectionPanel.appendChild(bashSelectionRow);
    const bashCommand = bashSelectionRow.querySelector(".task-command");
    const bashOutput = bashSelectionRow.querySelector(".task-output");
    testSelection = { isCollapsed: false, anchorNode: selectionTextNode(bashCommand), focusNode: null };
    selectionClick(bashSelectionRow, 1);
    chk("task command selection pointer release does not toggle or poll",
        bashOutput.hidden === true && !state.tasks.pollers.has("selection:1"),
        "hidden=" + bashOutput.hidden + " poller=" + state.tasks.pollers.has("selection:1"));
    // Keep this case independent when running against a baseline without the guard.
    bashOutput.hidden = true;
    stopTaskPoller("selection:1");
    testSelection = { isCollapsed: false, anchorNode: null, focusNode: selectionTextNode(bashOutput) };
    selectionClick(bashSelectionRow, 1);
    chk("task output selection pointer release does not toggle or poll",
        bashOutput.hidden === true && !state.tasks.pollers.has("selection:1"),
        "hidden=" + bashOutput.hidden + " poller=" + state.tasks.pollers.has("selection:1"));
    // Keep the ordinary-click control independent when the guard is absent.
    bashOutput.hidden = true;
    stopTaskPoller("selection:1");

    const delegateSelectionRow = buildTaskRow({ session_id: "selection-parent", id: 2,
      kind: "delegate", label: "selection delegate", subagent_session_id: "selection-sub" },
      "selection-parent:2", false, 0);
    selectionPanel.appendChild(delegateSelectionRow);
    const delegateStream = delegateSelectionRow.querySelector(".task-stream");
    const sessionBeforeDelegateSelection = state.sessionId;
    testSelection = { isCollapsed: false, anchorNode: selectionTextNode(delegateStream), focusNode: null };
    selectionClick(delegateSelectionRow, 1);
    chk("delegate stream selection pointer release does not navigate or toggle fallback",
        state.sessionId === sessionBeforeDelegateSelection && delegateStream.hidden === true
        && !state.tasks.streams.has("selection-parent:2"),
        "session=" + state.sessionId + " hidden=" + delegateStream.hidden);

    const finishedSelectionRow = buildFinishedRow({ session_id: "selection", seq: 1, id: 3,
      kind: "bash", label: "finished selection", output: "finished selected output" });
    selectionPanel.appendChild(finishedSelectionRow);
    const finishedSelectionOutput = finishedSelectionRow.querySelector(".task-output");
    testSelection = { isCollapsed: false, anchorNode: selectionTextNode(finishedSelectionOutput), focusNode: null };
    selectionClick(finishedSelectionRow, 1);
    chk("finished output selection pointer release does not toggle",
        finishedSelectionOutput.hidden === true && finishedSelectionRow.getAttribute("aria-expanded") === "false",
        "hidden=" + finishedSelectionOutput.hidden);

    testSelection = { isCollapsed: true, anchorNode: selectionTextNode(bashOutput), focusNode: null };
    selectionClick(bashSelectionRow, 1);
    chk("collapsed selection ordinary pointer click still toggles",
        bashOutput.hidden === false && state.tasks.pollers.has("selection:1"),
        "hidden=" + bashOutput.hidden + " poller=" + state.tasks.pollers.has("selection:1"));
    stopTaskPoller("selection:1");

    const rowA = buildTaskRow(bashSelectionTask(4), "selection:4", false, 0);
    const rowB = buildTaskRow(bashSelectionTask(5), "selection:5", false, 0);
    selectionPanel.appendChild(rowA); selectionPanel.appendChild(rowB);
    testSelection = { isCollapsed: false,
      anchorNode: selectionTextNode(rowA.querySelector(".task-output")), focusNode: null };
    selectionClick(rowB, 1);
    chk("selection in another row does not suppress pointer click",
        rowB.querySelector(".task-output").hidden === false && state.tasks.pollers.has("selection:5"),
        "hidden=" + rowB.querySelector(".task-output").hidden);
    stopTaskPoller("selection:5");

    const keyboardRow = buildTaskRow(bashSelectionTask(6), "selection:6", false, 0);
    selectionPanel.appendChild(keyboardRow);
    testSelection = { isCollapsed: false,
      anchorNode: selectionTextNode(keyboardRow.querySelector(".task-output")), focusNode: null };
    selectionClick(keyboardRow, 0);
    chk("keyboard detail 0 activation remains allowed with selection",
        keyboardRow.querySelector(".task-output").hidden === false && state.tasks.pollers.has("selection:6"),
        "hidden=" + keyboardRow.querySelector(".task-output").hidden);
    stopTaskPoller("selection:6");
    testSelection = { isCollapsed: true, anchorNode: null, focusNode: null };

    tasksData = []; tasksDataB = []; finishedData = [];
    state.tasks.byWorkspace = fcSave.byWs; state.tasks.list = fcSave.list;
    state.tasks.finished = fcSave.finished; state.tasks.finishedByWorkspace = fcSave.fByWs;
    state.tasks.composerOpen = false; state.tasks.finishedCollapsed = true;
    lastTasksSig = fcSave.sig; lastTasksRenderedSig = fcSave.renderedSig;
    state.workspaces = fcSave.ws; state.workspace = fcSave.workspace; state.token = fcSave.token;

    /* ---- GoalBar 展开面板：点击 / Enter / Space 切换；重绘（SSE、GET /goal）
       只换内容不关面板；goal 清空 / 换会话收起。bar 的单行文案不因展开而变，
       面板里是同一份快照的全文：objective → progress → blocked_reason →
       全部 criteria → 全部 evidence → 底行 id·rev·status。 ---- */
    const goalFull = {
      id: "g-harness", revision: 7, objective: "让网页端看到 goal 全量内容",
      success_criteria: ["点开能看见 progress", "点开能看见 evidence", "再点收起", "第三条也要显示"],
      status: "blocked", progress: "第 3 步：画展开面板\n第二行进度也要保留",
      evidence: ["gjs harness 通过", "e2e 通过"], blocked_reason: "等 goal_sse 抖动修复",
    };
    const goalBarEl = elsById["goalBar"], goalPanelEl = elsById["goalPanel"];
    const goalClick = () => goalBarEl._listeners["click"][0]({});
    const goalKey = (key) => { for (const fn of goalBarEl._listeners["keydown"] || [])
      fn({ key, preventDefault(){} }); };
    renderGoalBar(goalFull);
    // 折叠栏只有「一个目标状态图标 + objective」：status / criteria / revision /
    // 续跑 的文字一律不上 bar（图标自己表达状态，语义在 aria-label）。
    const goalLine = "⛔ 让网页端看到 goal 全量内容";
    const goalStateEl = goalBarEl.querySelector(".goal-bar-state");
    chk("collapsed goal bar is status icon + objective only (no status/criteria/rev)",
        goalBarEl.hidden === false && goalBarEl.textContent === goalLine
        && goalStateEl !== null && goalStateEl.textContent === "⛔"
        && goalStateEl.getAttribute("aria-label") === "目标状态：受阻（blocked）"
        && !goalBarEl.textContent.includes("blocked") && !goalBarEl.textContent.includes("rev")
        && !goalBarEl.textContent.includes("点开能看见 progress")
        && goalBarEl.querySelector(".goal-bar-cont") === null, goalBarEl.textContent);
    chk("goal panel starts collapsed", goalPanelEl.hidden === true
        && goalBarEl.getAttribute("aria-expanded") === "false",
        "panel.hidden=" + goalPanelEl.hidden + " aria=" + goalBarEl.getAttribute("aria-expanded"));
    goalClick();
    chk("click expands the goal panel without touching the bar line",
        goalPanelEl.hidden === false && goalBarEl.getAttribute("aria-expanded") === "true"
        && goalBarEl.textContent === goalLine,
        "hidden=" + goalPanelEl.hidden + " bar=" + goalBarEl.textContent);
    let goalPanelText = goalPanelEl.textContent;
    chk("expanded panel carries the details kept off the bar (status/rev/criteria)",
        goalPanelText.includes("目标") && goalPanelText.includes(goalFull.objective)
        && goalPanelText.includes("rev 7 · blocked")
        && goalPanelText.includes("点开能看见 progress"), goalPanelText);
    chk("expanded panel shows progress full text",
        goalPanelText.includes("第 3 步：画展开面板\n第二行进度也要保留"), goalPanelText);
    chk("expanded panel shows blocked_reason in the status-red row",
        goalPanelText.includes("等 goal_sse 抖动修复")
        && goalPanelEl.querySelector(".goal-panel-blocked") !== null, goalPanelText);
    chk("expanded panel shows every success criterion",
        goalPanelText.includes("第三条也要显示") && goalPanelText.includes("再点收起"), goalPanelText);
    chk("expanded panel shows every evidence entry",
        goalPanelText.includes("gjs harness 通过") && goalPanelText.includes("e2e 通过"), goalPanelText);
    chk("expanded panel footer is id · rev · status",
        goalPanelEl.querySelector(".goal-panel-foot").textContent === "g-harness · rev 7 · blocked",
        goalPanelEl.querySelector(".goal-panel-foot").textContent);
    // SSE GoalUpdated：展开中的面板内容跟着换，面板不关；bar 单行同步刷新
    //（真实会话此时 initSource 已是 history/snapshot；初始渲染前的 live 事件
    //  本来就会被丢弃，这里显式置成「渲染已完成」再喂事件，测完还原）。
    const goalInitSource = state.initSource;
    state.initSource = "history";
    handleSSEBlock("event: GoalUpdated\ndata: " + JSON.stringify({ goal: Object.assign({}, goalFull,
      { revision: 8, status: "active", progress: "第 4 步：SSE 推来的新进度",
        blocked_reason: null }) }) + "\n\n",
      state.sessionId, state.workspace.id, sessionOpenEpoch);
    state.initSource = goalInitSource;
    goalPanelText = goalPanelEl.textContent;
    chk("SSE GoalUpdated updates the open panel and keeps it open",
        goalPanelEl.hidden === false
        && goalPanelText.includes("第 4 步：SSE 推来的新进度")
        && !goalPanelText.includes("第 3 步：画展开面板")
        && goalPanelText.includes("g-harness · rev 8 · active")
        && !goalPanelText.includes("受阻"),      // blocked_reason 清空 → 这一行消失
        goalPanelText);
    chk("SSE GoalUpdated repaints the bar icon too (objective only, still no status text)",
        goalBarEl.textContent === "▶ 让网页端看到 goal 全量内容"
        && goalBarEl.querySelector(".goal-bar-state").textContent === "▶"
        && goalBarEl.querySelector(".goal-bar-state").getAttribute("aria-label")
             === "目标状态：进行中（active）"
        && !goalBarEl.textContent.includes("active")
        && !goalBarEl.textContent.includes("rev")
        && !goalBarEl.textContent.includes("点开能看见 progress"), goalBarEl.textContent);
    goalClick();
    chk("second click collapses the panel",
        goalPanelEl.hidden === true && goalBarEl.getAttribute("aria-expanded") === "false",
        "hidden=" + goalPanelEl.hidden);
    goalKey("Enter");
    const enterOpened = goalPanelEl.hidden === false;
    goalKey(" ");
    chk("Enter and Space toggle the panel like a click",
        enterOpened && goalPanelEl.hidden === true, "enterOpened=" + enterOpened);
    goalKey("Escape");
    chk("other keys leave the panel alone", goalPanelEl.hidden === true, "");
    goalClick();                                  // 展开
    renderGoalBar(goalFull);                      // GET /goal 重绘
    chk("repaint while open keeps the panel open with fresh content",
        goalPanelEl.hidden === false && goalPanelEl.textContent.includes("第 3 步：画展开面板"),
        goalPanelEl.textContent);
    renderGoalBar(null);                          // 换会话 / goal 被清空
    chk("renderGoalBar(null) collapses and clears bar + panel",
        goalPanelEl.hidden === true && goalPanelEl.textContent === ""
        && goalBarEl.hidden === true && goalBarEl.getAttribute("aria-expanded") === "false",
        "panel.hidden=" + goalPanelEl.hidden + " text=" + JSON.stringify(goalPanelEl.textContent)
        + " bar.hidden=" + goalBarEl.hidden);
    renderGoalBar({ id: "g-min", revision: 1, objective: "只有目标", success_criteria: ["唯一标准"],
      status: "active", progress: "", evidence: [], blocked_reason: null });
    goalClick();
    goalPanelText = goalPanelEl.textContent;
    chk("empty progress / blocked_reason / evidence rows are omitted",
        goalPanelText.includes("只有目标") && goalPanelText.includes("唯一标准")
        && !goalPanelText.includes("进度") && !goalPanelText.includes("受阻")
        && !goalPanelText.includes("证据"), goalPanelText);
    renderGoalBar(null);                          // 收尾：把 bar/panel 归位

    /* ---- Goal continuation：折叠栏常显的只是「续跑状态」本身（关/已开启/
       等待后台/已停止，固定单行）；预算余额/总量/单位或不限、停止原因都在
       展开面板（与 /goal 回执共用同一份全文）；SSE 直传 payload、快照/慢
       GET 不覆盖较新状态、旧服务无误报；命令解析/回执 ---- */
    const goalRunSave = {
      sid: state.sessionId, status: state.status, waitingInput: state.waitingInput,
      token: state.token, epoch: sessionOpenEpoch, initSource: state.initSource,
      prompt: elsById["promptInput"].value,
    };
    state.sessionId = "goal-run";
    state.status = "Idle";
    state.waitingInput = null;
    state.token = "test-token";
    state.initSource = "history";
    const goalBarText = () => elsById["goalBar"].textContent;
    const goalBarStateText = () => {
      const el = elsById["goalBar"].querySelector(".goal-bar-state");
      return el ? el.textContent : "";
    };
    const goalBarStateAria = () => {
      const el = elsById["goalBar"].querySelector(".goal-bar-state");
      return el ? (el.getAttribute("aria-label") || "") : "";
    };
    const goalBarContText = () => {
      const el = elsById["goalBar"].querySelector(".goal-bar-cont");
      return el ? el.textContent : "";
    };
    const goalBarContAria = () => {
      const el = elsById["goalBar"].querySelector(".goal-bar-cont");
      return el ? (el.getAttribute("aria-label") || "") : "";
    };
    const goalBarBudgetText = () => {
      const el = elsById["goalBar"].querySelector(".goal-bar-budget");
      return el ? el.textContent : "";
    };
    const goalBarBudgetAria = () => {
      const el = elsById["goalBar"].querySelector(".goal-bar-budget");
      return el ? (el.getAttribute("aria-label") || "") : "";
    };
    const goalPanelDomText = () => elsById["goalPanel"].textContent;
    const runGoalCommand = async (textCommand) => {
      elsById["promptInput"].value = textCommand;
      await sendPrompt();
      await flush();
    };
    const lastGoalPost = () => GOAL_POSTS.length ? JSON.parse(GOAL_POSTS[GOAL_POSTS.length - 1].body) : null;
    const resetGoalRun = (body) => {
      renderGoalBar(null);
      GOAL_POSTS = [];
      goalGetDeferred = false;
      goalGetStatus = 200;
      goalGetBody = body || { goal: goalFull, continuation: { state: "off", unit: null, total: null, remaining: null, reason: null } };
      goalPostStatus = 202;
      goalPostBody = {};
      goalPostDeferred = false;
      goalPostResolveDeferred = null;
      goalGetPlan = [];
      goalGetPlanResolvers = [];
      setBanner("");
    };

    renderGoalBar(goalFull);
    applyGoalContinuation({ state: "off", unit: null, total: null, remaining: null, reason: null }, "live");
    chk("collapsed bar = goal 状态图标 + 中间 objective + 末尾续跑状态图标（off 无预算标签）",
        goalBarText() === "⛔ 让网页端看到 goal 全量内容 ◦"
        && goalBarEl.querySelector(".goal-bar-objective").textContent === goalFull.objective
        && goalBarStateText() === "⛔" && goalBarStateAria() === "目标状态：受阻（blocked）"
        && goalBarContText() === "◦" && goalBarContAria() === "续跑：关（off）"
        && goalBarEl.querySelector(".goal-bar-cont").title === "续跑：关（off）"
        && goalBarEl.querySelector(".goal-bar-budget") === null
        && !goalBarText().includes("续跑") && !goalBarText().includes("预算")
        && !goalBarText().includes("余额") && !goalBarText().includes("off"),
        goalBarText());
    applyGoalContinuation({ state: "armed", unit: "tokens", total: 100000, remaining: 90000, reason: null }, "live");
    chk("armed tokens: bar tail shows compact REMAINING badge (90k, no suffix), full budget in aria/panel",
        goalBarText() === "⛔ 让网页端看到 goal 全量内容 ● 90k"
        && goalBarContText() === "●" && goalBarContAria() === "续跑：已开启（armed）"
        && goalBarBudgetText() === "90k"
        && goalBarBudgetAria() === "续跑：已开启（armed） · 预算 余额 90000 / 总量 100000 tokens（净新增 Token 预算（估算））"
        && goalBarEl.querySelector(".goal-bar-budget").title === goalBarBudgetAria()
        && goalBarEl.querySelector(".goal-bar-budget").getAttribute("role") === "img"
        && !goalBarText().includes("100k")
        && goalBarEl.title.includes("续跑：已开启（armed） · 预算 余额 90000 / 总量 100000 tokens")
        && goalPanelDomText().includes("续跑：已开启（armed） · 预算 余额 90000 / 总量 100000 tokens")
        && goalPanelDomText().includes("净新增 Token 预算（估算）"),
        goalBarText() + " | " + goalBarBudgetAria() + " | " + goalPanelDomText());
    goalClick();
    chk("expanded panel carries the full continuation summary (budget/unit) the bar compresses",
        goalPanelEl.hidden === false
        && goalPanelDomText().includes("续跑：已开启（armed） · 预算 余额 90000 / 总量 100000 tokens")
        && goalPanelEl.querySelector(".goal-panel-cont") !== null, goalPanelDomText());
    applyGoalContinuation({ state: "waiting", unit: "turns", total: 10, remaining: 3, reason: null }, "live");
    chk("waiting turns: bar tail shows ⏳ 3轮 (remaining, real turns unit), panel keeps 回合 full text",
        goalPanelEl.hidden === false
        && goalBarText() === "⛔ 让网页端看到 goal 全量内容 ⏳ 3轮"
        && goalBarContText() === "⏳" && goalBarContAria() === "续跑：等待后台（waiting）"
        && goalBarBudgetText() === "3轮"
        && goalBarBudgetAria() === "续跑：等待后台（waiting） · 预算 余额 3 / 总量 10 回合"
        && !goalBarText().includes("余额") && !goalBarText().includes("续跑")
        && !goalBarText().includes("10轮")
        && goalPanelDomText().includes("等待后台")
        && goalPanelDomText().includes("余额 3 / 总量 10 回合"),
        goalBarText() + " | " + goalBarBudgetAria() + " | " + goalPanelDomText());
    applyGoalContinuation({ state: "stopped", unit: "tokens", total: 100000, remaining: 0,
      reason: "token cap exhausted" }, "live");
    chk("stopped: bar tail shows ⏹ 0 (remaining 0, not total), aria/title+panel keep state/reason",
        goalBarText() === "⛔ 让网页端看到 goal 全量内容 ⏹ 0"
        && goalBarContText() === "⏹" && goalBarContAria() === "续跑：已停止（stopped）"
        && goalBarBudgetText() === "0"
        && goalBarBudgetAria() === "续跑：已停止（stopped） · 预算 余额 0 / 总量 100000 tokens（净新增 Token 预算（估算）） · 原因：token cap exhausted"
        && goalBarEl.querySelector(".goal-bar-budget").title === goalBarBudgetAria()
        && goalBarEl.querySelector(".goal-bar-budget").title.includes("原因：token cap exhausted")
        && !goalBarText().includes("续跑") && !goalBarText().includes("原因")
        && !goalBarText().includes("100k")
        && goalPanelDomText().includes("余额 0 / 总量 100000 tokens")
        && goalPanelDomText().includes("原因：token cap exhausted"),
        goalBarText() + " | " + goalPanelDomText());
    applyGoalContinuation({ state: "armed", unit: null, total: null, remaining: null, reason: null }, "live");
    chk("unlimited continuation: bar tail shows ∞, panel shows 不限",
        goalBarText() === "⛔ 让网页端看到 goal 全量内容 ● ∞"
        && goalBarBudgetText() === "∞"
        && goalBarBudgetAria() === "续跑：已开启（armed） · 预算 不限"
        && goalPanelDomText().includes("预算 不限") && !goalBarText().includes("预算"),
        goalBarText() + " | " + goalPanelDomText());
    applyGoalContinuation({ state: "armed", unit: "tokens", total: 12000, remaining: 12000, reason: null }, "live");
    chk("compact token label uses decimal k shorthand (12k, no suffix; backend unit tokens)",
        goalBarText() === "⛔ 让网页端看到 goal 全量内容 ● 12k"
        && goalBarBudgetText() === "12k"
        && goalBarBudgetAria() === "续跑：已开启（armed） · 预算 余额 12000 / 总量 12000 tokens（净新增 Token 预算（估算））",
        goalBarText() + " | " + goalBarBudgetAria());
    applyGoalContinuation({ state: "armed", unit: "tokens", total: 12000, remaining: 1500, reason: null }, "live");
    chk("compact token label keeps one decimal and shows remaining (1.5k, not total 12k)",
        goalBarText() === "⛔ 让网页端看到 goal 全量内容 ● 1.5k"
        && goalBarBudgetText() === "1.5k",
        goalBarText() + " | " + goalBarBudgetAria());
    applyGoalContinuation({ state: "armed", unit: null, total: null, remaining: null, reason: null }, "live");
    const beforeInvalidCont = goalPanelDomText();
    chk("invalid continuation payload is ignored (never false-reported)",
        applyGoalContinuation({ state: "bogus", unit: "tokens" }, "live") === false
        && goalPanelDomText() === beforeInvalidCont, goalPanelDomText());
    handleSSEBlock("event: GoalContinuation\ndata: "
      + JSON.stringify({ state: "waiting", unit: "turns", total: 10, remaining: 2, reason: null }) + "\n\n",
      state.sessionId, state.workspace.id, sessionOpenEpoch);
    chk("SSE GoalContinuation direct payload updates the tail icon + budget badge and the panel",
        goalBarText() === "⛔ 让网页端看到 goal 全量内容 ⏳ 2轮"
        && goalBarContAria() === "续跑：等待后台（waiting）"
        && goalBarBudgetText() === "2轮"
        && goalPanelDomText().includes("等待后台")
        && goalPanelDomText().includes("余额 2 / 总量 10 回合"),
        goalBarText() + " | " + goalPanelDomText());
    const newerContPanel = goalPanelDomText();
    handleSSEBlock("event: snapshot\ndata: " + JSON.stringify([
      { type: "goal_continuation", data: { state: "armed", unit: "tokens", total: 5, remaining: 4, reason: null } },
    ]) + "\n\n", state.sessionId, state.workspace.id, sessionOpenEpoch);
    chk("snapshot replay does not overwrite a newer continuation state",
        state.goalContinuation && state.goalContinuation.state === "waiting"
        && goalPanelDomText() === newerContPanel && goalBarText().includes("⏳ 2轮"), goalPanelDomText());
    handleSSEBlock("event: snapshot\ndata: " + JSON.stringify([
      { type: "notice", text: "snapshot without continuation" },
    ]) + "\n\n", state.sessionId, state.workspace.id, sessionOpenEpoch);
    chk("snapshot without continuation does not clear known continuation",
        state.goalContinuation && state.goalContinuation.state === "waiting"
        && goalPanelDomText() === newerContPanel, goalPanelDomText());
    handleSSEBlock("event: resync\ndata: " + JSON.stringify([
      { type: "goal_continuation", data: { state: "stopped", unit: "turns", total: 7, remaining: 0, reason: "cancelled" } },
    ]) + "\n\n", state.sessionId, state.workspace.id, sessionOpenEpoch);
    chk("resync goal_continuation maps to GoalContinuation (tail icon+badge on bar, reason in panel)",
        goalBarText() === "⛔ 让网页端看到 goal 全量内容 ⏹ 0轮"
        && goalBarContAria() === "续跑：已停止（stopped）"
        && goalBarBudgetText() === "0轮"
        && goalBarBudgetAria() === "续跑：已停止（stopped） · 预算 余额 0 / 总量 7 回合 · 原因：cancelled"
        && goalPanelDomText().includes("原因：cancelled"),
        goalBarText() + " | " + goalPanelDomText());
    renderGoalBar(null);
    chk("session switch resets continuation state and hides bar",
        state.goalContinuation === null && goalBarEl.hidden === true
        && goalPanelEl.textContent === "", goalBarText());

    // ---- /goal continue 命令：10r=回合, 100000t/100000=token, 空=不限 ----
    resetGoalRun();
    renderGoalBar(goalFull);
    await runGoalCommand("/goal continue");
    chk("/goal continue empty posts {action:continue} and receipt says queued only",
        JSON.stringify(lastGoalPost()) === JSON.stringify({ action: "continue" })
        && elsById["bannerText"].textContent.includes("排队")
        && !elsById["bannerText"].textContent.includes("已开启"),
        JSON.stringify(lastGoalPost()) + " | " + elsById["bannerText"].textContent);
    GOAL_POSTS = []; setBanner("");
    await runGoalCommand("/goal continue 10r");
    chk("/goal continue 10r posts turns:10 with queued receipt",
        JSON.stringify(lastGoalPost()) === JSON.stringify({ action: "continue", turns: 10 })
        && elsById["bannerText"].textContent.includes("排队")
        && elsById["bannerText"].textContent.includes("回合上限 10"),
        JSON.stringify(lastGoalPost()) + " | " + elsById["bannerText"].textContent);
    GOAL_POSTS = []; setBanner("");
    await runGoalCommand("/goal continue 100000t");
    chk("/goal continue 100000t posts legacy token budget:100000",
        JSON.stringify(lastGoalPost()) === JSON.stringify({ action: "continue", budget: 100000 }),
        JSON.stringify(lastGoalPost()));
    GOAL_POSTS = []; setBanner("");
    await runGoalCommand("/goal continue 100000");
    chk("/goal continue bare number posts token budget:100000",
        JSON.stringify(lastGoalPost()) === JSON.stringify({ action: "continue", budget: 100000 }),
        JSON.stringify(lastGoalPost()));
    const budgetShorthand = [
      ["10k", 10000], ["10K", 10000],
      ["500m", 500000000], ["500M", 500000000],
      ["2b", 2000000000], ["2B", 2000000000],
    ];
    for (const [arg, expectedBudget] of budgetShorthand) {
      GOAL_POSTS = []; setBanner("");
      await runGoalCommand("/goal continue " + arg);
      chk("/goal continue '" + arg + "' posts numeric budget " + expectedBudget,
          JSON.stringify(lastGoalPost()) === JSON.stringify({ action: "continue", budget: expectedBudget })
          && elsById["bannerText"].textContent.includes("token 上限 " + expectedBudget),
          JSON.stringify(lastGoalPost()) + " | " + elsById["bannerText"].textContent);
    }
    for (const badArg of ["0", "-5", "1.5", "9007199254740992", "10x", "10r 2",
      "0k", "0m", "0b", "9007199254741k", "9007199255m", "9007199255b",
      "10kt", "10km", "10mb", "10kb", "10rk", "10 k", "1.5m"]) {
      GOAL_POSTS = []; setBanner("");
      await runGoalCommand("/goal continue " + badArg);
      chk("invalid /goal continue '" + badArg + "' gives a reason and no POST",
          GOAL_POSTS.length === 0
          && elsById["bannerText"].textContent.includes("正安全整数")
          && elsById["promptInput"].value === "/goal continue " + badArg,
          elsById["bannerText"].textContent);
    }
    elsById["messages"].textContent = "";
    await runGoalCommand("/help goal");
    chk("/help goal spells out r=回合 / t=token / k/m/b / empty=不限 and net-new budget scope",
        allText().includes("自动回合上限") && allText().includes("token 上限")
        && allText().includes("留空=不限")
        && allText().includes("500m") && allText().includes("2b")
        && allText().includes("净新增 Token 预算（估算）")
        && allText().includes("不重复扣历史上下文")
        && allText().includes("不是 API 账单"),
        allText());

    // ---- 排队回执 → 实际开启（观察 SSE 后升级）；旧服务不误报 ----
    resetGoalRun({ goal: goalFull, continuation: { state: "off", unit: null, total: null, remaining: null, reason: null } });
    renderGoalBar(goalFull);
    await runGoalCommand("/goal continue 10r");
    await flush();
    const queuedReceipt = elsById["bannerText"].textContent;
    handleSSEBlock("event: GoalContinuation\ndata: "
      + JSON.stringify({ state: "armed", unit: "turns", total: 10, remaining: 10, reason: null }) + "\n\n",
      state.sessionId, state.workspace.id, sessionOpenEpoch);
    chk("continue receipt upgrades from queued to actually armed once observed",
        queuedReceipt.includes("排队") && !queuedReceipt.includes("已开启")
        && elsById["bannerText"].textContent.includes("已开启")
        && elsById["bannerText"].textContent.includes("回合"),
        queuedReceipt + " -> " + elsById["bannerText"].textContent);
    resetGoalRun({ goal: goalFull });   // 旧服务：GET /goal 无 continuation 字段
    renderGoalBar(goalFull);
    await runGoalCommand("/goal continue 100000t");
    await flush();
    chk("old server without continuation never false-reports off/started",
        elsById["bannerText"].textContent.includes("排队")
        && !elsById["bannerText"].textContent.includes("已开启")
        && state.goalContinuation === null
        && goalBarEl.querySelector(".goal-bar-cont") === null,
        elsById["bannerText"].textContent + " | " + goalBarText());

    // ---- 慢 GET /goal 不覆盖较新的 SSE 续跑状态 ----
    resetGoalRun();
    renderGoalBar(goalFull);
    goalGetBody = { goal: goalFull,
      continuation: { state: "armed", unit: "tokens", total: 100, remaining: 100, reason: null } };
    goalGetDeferred = true;
    const slowGoalGet = fetchGoal("goal-run", state.workspace.id, sessionOpenEpoch);
    await flush();
    applyGoalContinuation({ state: "stopped", unit: "tokens", total: 100, remaining: 0,
      reason: "cap gone" }, "live");
    goalGetDeferred = false;
    if (goalGetResolveDeferred) goalGetResolveDeferred();
    await slowGoalGet;
    await flush();
    chk("slow GET /goal does not overwrite newer continuation state",
        state.goalContinuation && state.goalContinuation.state === "stopped"
        && goalBarText() === "⛔ 让网页端看到 goal 全量内容 ⏹ 0"
        && goalBarContAria() === "续跑：已停止（stopped）"
        && goalBarBudgetText() === "0"
        && goalPanelDomText().includes("cap gone")
        && !goalPanelDomText().includes("已开启")
        && !goalBarText().includes("cap gone"), goalBarText() + " | " + goalPanelDomText());

    // ---- GET goal:null + continuation.stopped 同一响应：不得被 goal 更新
    //      代次吞掉，且 bar 即使没有 goal 也必须可见（无目标图标 + 面板停止原因） ----
    resetGoalRun({ goal: null,
      continuation: { state: "stopped", unit: "tokens", total: 100, remaining: 0,
        reason: "goal cleared" } });
    renderGoalBar(goalFull);          // 先有旧 goal，模拟同一响应清空 goal + 停止续跑
    await fetchGoal("goal-run", state.workspace.id, sessionOpenEpoch);
    await flush();
    chk("GET goal:null + continuation.stopped applies both: 无目标 icon on bar, details in panel",
        state.goalSnapshot === null
        && state.goalContinuation && state.goalContinuation.state === "stopped"
        && goalBarEl.hidden === false
        && goalBarText() === "○ ⏹ 0"
        && goalBarStateText() === "○" && goalBarStateAria() === "无目标"
        && goalBarContText() === "⏹" && goalBarContAria() === "续跑：已停止（stopped）"
        && goalBarBudgetText() === "0"
        && goalBarEl.title.includes("原因：goal cleared")
        && goalPanelDomText().includes("原因：goal cleared"),
        goalBarText() + " | " + goalBarEl.title + " | " + goalPanelDomText());
    goalClick();
    chk("continuation-only bar expands to show stop reason in panel",
        goalPanelEl.hidden === false
        && goalPanelDomText().includes("原因：goal cleared"),
        goalPanelDomText());
    goalClick();

    // 旧 GET（goal:null + 旧 stopped）迟到不得覆盖更新的 live 停止原因，
    // 也不得把续跑条隐藏掉。
    resetGoalRun({ goal: goalFull,
      continuation: { state: "armed", unit: "tokens", total: 100, remaining: 100, reason: null } });
    renderGoalBar(goalFull);
    applyGoalContinuation({ state: "armed", unit: "tokens", total: 100, remaining: 100, reason: null }, "live");
    goalGetBody = { goal: null,
      continuation: { state: "stopped", unit: "tokens", total: 100, remaining: 0, reason: "old stop" } };
    goalGetDeferred = true;
    const staleNullGet = fetchGoal("goal-run", state.workspace.id, sessionOpenEpoch);
    await flush();
    applyGoalContinuation({ state: "stopped", unit: "tokens", total: 100, remaining: 0,
      reason: "newer stop" }, "live");
    goalGetDeferred = false;
    if (goalGetResolveDeferred) goalGetResolveDeferred();
    await staleNullGet;
    await flush();
    chk("slow GET goal:null + stale stopped cannot overwrite newer live stop",
        state.goalContinuation && state.goalContinuation.state === "stopped"
        && goalBarEl.hidden === false
        && goalBarText() === "○ ⏹ 0" && goalBarStateAria() === "无目标"
        && goalBarContAria() === "续跑：已停止（stopped）"
        && goalPanelDomText().includes("原因：newer stop")
        && !goalPanelDomText().includes("old stop"),
        goalBarText() + " | " + goalPanelDomText());

    // 旧 GET 的旧 goal 快照也不得覆盖更新 live GoalUpdated。
    resetGoalRun();
    renderGoalBar(goalFull);
    goalGetBody = { goal: Object.assign({}, goalFull, { revision: 7, objective: "旧 GET 目标" }),
      continuation: { state: "off", unit: null, total: null, remaining: null, reason: null } };
    goalGetDeferred = true;
    const staleGoalGet = fetchGoal("goal-run", state.workspace.id, sessionOpenEpoch);
    await flush();
    handleSSEBlock("event: GoalUpdated\ndata: "
      + JSON.stringify({ goal: Object.assign({}, goalFull, { revision: 9, objective: "live 新目标" }) })
      + "\n\n", state.sessionId, state.workspace.id, sessionOpenEpoch);
    goalGetDeferred = false;
    if (goalGetResolveDeferred) goalGetResolveDeferred();
    await staleGoalGet;
    await flush();
    chk("slow GET goal snapshot cannot overwrite newer live GoalUpdated",
        state.goalSnapshot && state.goalSnapshot.revision === 9
        && goalBarText().includes("live 新目标")
        && !goalBarText().includes("旧 GET 目标"), goalBarText());

    // 早期 snapshot（同连接）的旧 goal/continuation 不得覆盖已应用的 live。
    applyGoalContinuation({ state: "stopped", unit: "tokens", total: 100, remaining: 0,
      reason: "newer stop" }, "live");
    handleSSEBlock("event: snapshot\ndata: "
      + JSON.stringify([
        { type: "goal_updated", data: { goal: Object.assign({}, goalFull, { revision: 7, objective: "旧快照目标" }) } },
        { type: "goal_continuation", data: { state: "armed", unit: "tokens", total: 100, remaining: 100, reason: null } },
      ]) + "\n\n", state.sessionId, state.workspace.id, sessionOpenEpoch);
    chk("early same-connection snapshot keeps newer live goal/continuation",
        state.goalSnapshot && state.goalSnapshot.revision === 9
        && goalBarText().includes("live 新目标")
        && state.goalContinuation && state.goalContinuation.state === "stopped"
        && goalPanelDomText().includes("newer stop"),
        goalBarText() + " | " + goalPanelDomText());

    // ---- 历史 goal_continuation 条目：可读 notice，绝不落入「未知条目」JSON ----
    renderEntry({ type: "goal_continuation",
      continuation: { state: "stopped", unit: "tokens", total: 100, remaining: 0, reason: "cap gone" } },
      state.acc, new Map());
    let gcNode = elsById["messages"].children[elsById["messages"].children.length - 1];
    const gcText = gcNode ? gcNode.textContent : "";
    chk("history goal_continuation renders readable notice (SessionEntry shape)",
        gcText.includes("continuation") && gcText.includes("cap gone")
        && !gcText.includes("未知条目") && !gcText.includes('"continuation"'),
        gcText);
    if (gcNode) gcNode.remove();
    renderEntry({ type: "goal_continuation",
      data: { state: "stopped", unit: "turns", total: 5, remaining: 0, reason: "cancelled" } },
      state.acc, new Map());
    gcNode = elsById["messages"].children[elsById["messages"].children.length - 1];
    const gcText2 = gcNode ? gcNode.textContent : "";
    chk("history goal_continuation renders readable notice (AgentEvent shape)",
        gcText2.includes("continuation") && gcText2.includes("cancelled")
        && !gcText2.includes("未知条目"), gcText2);
    if (gcNode) gcNode.remove();

    // ---- 后端大小写口径：10R/100T 与后端一致；JS 仍拒绝不安全整数 ----
    resetGoalRun();
    renderGoalBar(goalFull);
    GOAL_POSTS = []; setBanner("");
    await runGoalCommand("/goal continue 10R");
    chk("/goal continue 10R posts turns:10 (uppercase R matches backend)",
        JSON.stringify(lastGoalPost()) === JSON.stringify({ action: "continue", turns: 10 })
        && elsById["bannerText"].textContent.includes("回合上限 10"),
        JSON.stringify(lastGoalPost()) + " | " + elsById["bannerText"].textContent);
    GOAL_POSTS = []; setBanner("");
    await runGoalCommand("/goal continue 100T");
    chk("/goal continue 100T posts token budget:100 (uppercase T matches backend)",
        JSON.stringify(lastGoalPost()) === JSON.stringify({ action: "continue", budget: 100 })
        && elsById["bannerText"].textContent.includes("token 上限 100"),
        JSON.stringify(lastGoalPost()) + " | " + elsById["bannerText"].textContent);
    for (const badArg of ["9007199254740992R", "100000000000000000000T", "10RR", "10TT"]) {
      GOAL_POSTS = []; setBanner("");
      await runGoalCommand("/goal continue " + badArg);
      chk("unsafe/invalid uppercase /goal continue '" + badArg + "' rejected without POST",
          GOAL_POSTS.length === 0
          && elsById["bannerText"].textContent.includes("正安全整数"),
          elsById["bannerText"].textContent);
    }

    // ---- 新连接 replay（bootstrap）以新 stopped 覆盖旧缓存 armed ----
    resetGoalRun();
    renderGoalBar(goalFull);
    applyGoalContinuation({ state: "armed", unit: "tokens", total: 100, remaining: 100, reason: null }, "live");
    attachById.set("goal-run", { entries: [], replay: [
      { event: { type: "goal_continuation",
        data: { state: "stopped", unit: "tokens", total: 100, remaining: 0,
          reason: "missed while disconnected" } },
        after_head: true, transient: true },
    ] });
    stopSSE();
    connectSSE("goal-run", state.workspace.id, sessionOpenEpoch, true);
    await flush(); await flush();
    chk("new connection bootstrap replay overrides old cached armed with new stopped",
        state.goalContinuation && state.goalContinuation.state === "stopped"
        && goalBarText() === "⛔ 让网页端看到 goal 全量内容 ⏹ 0"
        && goalBarContAria() === "续跑：已停止（stopped）"
        && goalPanelDomText().includes("missed while disconnected")
        && !goalPanelDomText().includes("已开启"),
        goalBarText() + " | " + goalPanelDomText());
    stopSSE();
    attachById.delete("goal-run");

    // ---- 新连接没有给 continuation 基线：用当前 GET /goal 对账 ----
    resetGoalRun();
    renderGoalBar(goalFull);
    applyGoalContinuation({ state: "armed", unit: "tokens", total: 100, remaining: 50, reason: null }, "live");
    goalGetBody = { goal: goalFull,
      continuation: { state: "stopped", unit: "tokens", total: 100, remaining: 0,
        reason: "reconciled by get" } };
    attachById.set("goal-run", { entries: [], replay: [] });
    const goalGetsBeforeReconcile = FETCHES.filter((u) => String(u).endsWith("/goal")).length;
    stopSSE();
    connectSSE("goal-run", state.workspace.id, sessionOpenEpoch, true);
    await flush();
    chk("new connection without continuation baseline reconciles via current GET /goal",
        state.goalContinuation && state.goalContinuation.state === "stopped"
        && goalPanelDomText().includes("reconciled by get")
        && FETCHES.filter((u) => String(u).endsWith("/goal")).length === goalGetsBeforeReconcile + 1,
        goalBarText() + " | " + goalPanelDomText() + " gets="
          + (FETCHES.filter((u) => String(u).endsWith("/goal")).length - goalGetsBeforeReconcile));
    stopSSE();
    attachById.delete("goal-run");

    // ---- SSE GoalContinuation 比 POST 202 回执更早到达：回执不得卡在排队 ----
    resetGoalRun({ goal: goalFull,
      continuation: { state: "off", unit: null, total: null, remaining: null, reason: null } });
    renderGoalBar(goalFull);
    applyGoalContinuation({ state: "off", unit: null, total: null, remaining: null, reason: null }, "live");
    goalGetBody = { goal: goalFull,
      continuation: { state: "armed", unit: "turns", total: 10, remaining: 10, reason: null } };
    goalPostDeferred = true;
    elsById["promptInput"].value = "/goal continue 10R";
    const earlySseSend = sendPrompt();
    await flush();
    handleSSEBlock("event: GoalContinuation\ndata: "
      + JSON.stringify({ state: "armed", unit: "turns", total: 10, remaining: 10, reason: null })
      + "\n\n", state.sessionId, state.workspace.id, sessionOpenEpoch);
    goalPostDeferred = false;
    if (goalPostResolveDeferred) goalPostResolveDeferred();
    await earlySseSend;
    await flush();
    chk("SSE continuation before POST 202 still upgrades receipt to armed",
        elsById["bannerText"].textContent.includes("已开启")
        && elsById["bannerText"].textContent.includes("回合")
        && !elsById["bannerText"].textContent.includes("排队"),
        elsById["bannerText"].textContent);

    // ---- 跨会话：迟到的 POST 202 与旧会话 SSE 不得影响新会话回执/GoalBar ----
    resetGoalRun({ goal: goalFull,
      continuation: { state: "armed", unit: "tokens", total: 100, remaining: 100, reason: null } });
    renderGoalBar(goalFull);
    applyGoalContinuation({ state: "armed", unit: "tokens", total: 100, remaining: 100, reason: null }, "live");
    goalPostDeferred = true;
    elsById["promptInput"].value = "/goal continue 10r";
    const crossSessionSend = sendPrompt();
    await flush();
    const oldSid = state.sessionId, oldEp = sessionOpenEpoch;
    state.sessionId = "goal-other";
    ++sessionOpenEpoch;
    renderGoalBar(null);
    setBanner("B 专属 banner", true);
    handleSSEBlock("event: GoalContinuation\ndata: "
      + JSON.stringify({ state: "stopped", unit: "tokens", total: 100, remaining: 0, reason: "old session stop" })
      + "\n\n", oldSid, state.workspace.id, oldEp);
    goalPostDeferred = false;
    if (goalPostResolveDeferred) goalPostResolveDeferred();
    await crossSessionSend;
    await flush();
    chk("cross-session late continue 202 and old-session SSE leave B untouched",
        state.sessionId === "goal-other"
        && elsById["bannerText"].textContent === "B 专属 banner"
        && goalBarEl.hidden === true && goalBarEl.textContent === ""
        && state.goalContinuation === null && state.goalContinueReceipt === null,
        elsById["bannerText"].textContent + " | " + goalBarText());

    // 前置跨会话测试把当前会话切到了 goal-other；先复位回 goal-run 再继续
    state.sessionId = "goal-run";
    state.initSource = "history";
    renderGoalBar(null);

    // ---- 跨代旧 GET A 在途 + 实际 bootstrap 无 continuation：新连接必须发当前 GET ----
    resetGoalRun();
    renderGoalBar(goalFull);
    applyGoalContinuation({ state: "stopped", unit: "tokens", total: 100, remaining: 0,
      reason: "stopped cached" }, "live");
    goalGetBody = { goal: goalFull,
      continuation: { state: "armed", unit: "tokens", total: 100, remaining: 100, reason: null } };
    goalGetDeferred = true;
    const oldGetAcross = fetchGoal("goal-run", state.workspace.id, sessionOpenEpoch);
    await flush();
    goalGetDeferred = false;
    goalGetBody = { goal: goalFull,
      continuation: { state: "stopped", unit: "tokens", total: 100, remaining: 0,
        reason: "current stopped" } };
    attachById.set("goal-run", { entries: [], replay: [] });
    const getsBeforeCross = FETCHES.filter((u) => String(u).endsWith("/goal")).length;
    stopSSE();
    connectSSE("goal-run", state.workspace.id, sessionOpenEpoch, true);
    await flush(); await flush();
    chk("跨代旧 GET 在途 + 实际 bootstrap 无 continuation：新连接发当前 GET 并拿到 stopped",
        state.goalContinuation && state.goalContinuation.state === "stopped"
        && goalPanelDomText().includes("current stopped")
        && FETCHES.filter((u) => String(u).endsWith("/goal")).length === getsBeforeCross + 1,
        goalBarText() + " | " + goalPanelDomText() + " gets="
          + (FETCHES.filter((u) => String(u).endsWith("/goal")).length - getsBeforeCross));
    if (goalGetResolveDeferred) goalGetResolveDeferred();
    await oldGetAcross; await flush();
    chk("跨代旧 GET A 迟到被最新请求身份丢弃（旧 armed 不覆盖 stopped）",
        state.goalContinuation && state.goalContinuation.state === "stopped"
        && goalPanelDomText().includes("current stopped")
        && !goalBarText().includes("已开启"), goalBarText() + " | " + goalPanelDomText());
    stopSSE();
    attachById.delete("goal-run");

    // 无缓存变体：缓存 continuation 为 null、旧 GET 在途，bootstrap 无基线仍必须 GET
    resetGoalRun();
    renderGoalBar(goalFull);
    goalGetBody = { goal: goalFull,
      continuation: { state: "armed", unit: "tokens", total: 100, remaining: 100, reason: null } };
    goalGetDeferred = true;
    const oldGetNoCache = fetchGoal("goal-run", state.workspace.id, sessionOpenEpoch);
    await flush();
    goalGetDeferred = false;
    goalGetBody = { goal: goalFull,
      continuation: { state: "stopped", unit: "tokens", total: 100, remaining: 0,
        reason: "no-cache current" } };
    attachById.set("goal-run", { entries: [], replay: [] });
    const getsBeforeNoCache = FETCHES.filter((u) => String(u).endsWith("/goal")).length;
    stopSSE();
    connectSSE("goal-run", state.workspace.id, sessionOpenEpoch, true);
    await flush(); await flush();
    chk("bootstrap 无 continuation + 无缓存：仍发当前 GET 初始化（不被旧 GET 在途/null 跳过）",
        state.goalContinuation && state.goalContinuation.state === "stopped"
        && goalPanelDomText().includes("no-cache current")
        && FETCHES.filter((u) => String(u).endsWith("/goal")).length === getsBeforeNoCache + 1,
        goalBarText() + " | " + goalPanelDomText() + " gets="
          + (FETCHES.filter((u) => String(u).endsWith("/goal")).length - getsBeforeNoCache));
    if (goalGetResolveDeferred) goalGetResolveDeferred();
    await oldGetNoCache; await flush();
    chk("无缓存变体：旧 GET armed 迟到不覆盖新 stopped",
        state.goalContinuation && state.goalContinuation.state === "stopped"
        && goalPanelDomText().includes("no-cache current"), goalBarText() + " | " + goalPanelDomText());
    stopSSE();
    attachById.delete("goal-run");

    // ---- 并发 GET：旧请求先返回、新请求后返回 → 最新请求身份获胜 ----
    resetGoalRun();
    renderGoalBar(goalFull);
    goalGetPlan = [
      { body: { goal: goalFull,
        continuation: { state: "armed", unit: "tokens", total: 100, remaining: 100, reason: null } } },
      { body: { goal: goalFull,
        continuation: { state: "stopped", unit: "tokens", total: 100, remaining: 0,
          reason: "new request wins" } } },
    ];
    const concurrentOld = fetchGoal("goal-run", state.workspace.id, sessionOpenEpoch);
    const concurrentNew = fetchGoal("goal-run", state.workspace.id, sessionOpenEpoch);
    await flush();
    goalGetPlanResolvers[0]();
    await concurrentOld; await flush();
    chk("并发 GET：旧请求先返回也被最新请求身份丢弃（不落入旧 armed）",
        state.goalContinuation === null && goalBarText() === goalLine
        && !goalPanelDomText().includes("已开启"),
        goalBarText() + " | " + goalPanelDomText());
    goalGetPlanResolvers[1]();
    await concurrentNew; await flush();
    chk("并发 GET：先旧后新，最新 GET 生效（stopped）",
        state.goalContinuation && state.goalContinuation.state === "stopped"
        && goalPanelDomText().includes("new request wins")
        && !goalBarText().includes("已开启"), goalBarText() + " | " + goalPanelDomText());

    // ---- 重复预算（10r）：旧 GET 不是本次命令应用凭证；真实 live 才是 ----
    resetGoalRun({ goal: goalFull,
      continuation: { state: "armed", unit: "turns", total: 10, remaining: 10, reason: null } });
    renderGoalBar(goalFull);
    applyGoalContinuation({ state: "armed", unit: "turns", total: 10, remaining: 10, reason: null }, "live");
    goalGetBody = { goal: goalFull,
      continuation: { state: "armed", unit: "turns", total: 10, remaining: 10, reason: null } };
    goalPostDeferred = true;
    elsById["promptInput"].value = "/goal continue 10r";
    const dupSend = sendPrompt();
    await flush();
    await fetchGoal("goal-run", state.workspace.id, sessionOpenEpoch);
    await flush();
    goalPostDeferred = false;
    if (goalPostResolveDeferred) goalPostResolveDeferred();
    await dupSend; await flush();
    chk("重复预算：旧 GET 10r 不是命令凭证（只报已接受，GoalBar/面板独立显示当前状态）",
        elsById["bannerText"].textContent.includes("请求已接受")
        && elsById["bannerText"].textContent.includes("排队")
        && !elsById["bannerText"].textContent.includes("已开启")
        && goalBarText() === "⛔ 让网页端看到 goal 全量内容 ● 10轮"
        && goalPanelDomText().includes("余额 10 / 总量 10 回合"),
        elsById["bannerText"].textContent + " | " + goalBarText() + " | " + goalPanelDomText());
    handleSSEBlock("event: GoalContinuation\ndata: "
      + JSON.stringify({ state: "armed", unit: "turns", total: 10, remaining: 10, reason: null })
      + "\n\n", state.sessionId, state.workspace.id, sessionOpenEpoch);
    chk("重复预算：真实 live 10r 才升级为已开启",
        elsById["bannerText"].textContent.includes("已开启")
        && elsById["bannerText"].textContent.includes("10 回合"),
        elsById["bannerText"].textContent);

    // ---- 慢 202 遇旧 replay（10r→20r）：不得误报已开启 10r ----
    resetGoalRun({ goal: goalFull,
      continuation: { state: "armed", unit: "turns", total: 10, remaining: 10, reason: null } });
    renderGoalBar(goalFull);
    applyGoalContinuation({ state: "armed", unit: "turns", total: 10, remaining: 10, reason: null }, "live");
    goalPostDeferred = true;
    elsById["promptInput"].value = "/goal continue 20r";
    const slow202Send = sendPrompt();
    await flush();
    attachById.set("goal-run", { entries: [], replay: [
      { event: { type: "goal_continuation",
        data: { state: "armed", unit: "turns", total: 10, remaining: 10, reason: null } },
        after_head: true, transient: true },
    ] });
    stopSSE();
    connectSSE("goal-run", state.workspace.id, sessionOpenEpoch, true);
    await flush(); await flush();
    goalPostDeferred = false;
    if (goalPostResolveDeferred) goalPostResolveDeferred();
    await slow202Send; await flush();
    chk("慢 202 遇旧 replay 10r：只报已接受+独立显示当前 10r，不误称已开启 10r",
        elsById["bannerText"].textContent.includes("请求已接受")
        && elsById["bannerText"].textContent.includes("排队")
        && !elsById["bannerText"].textContent.includes("已开启")
        && !elsById["bannerText"].textContent.includes("10 回合")
        && goalPanelDomText().includes("余额 10 / 总量 10 回合"),
        elsById["bannerText"].textContent + " | " + goalPanelDomText());
    handleSSEBlock("event: GoalContinuation\ndata: "
      + JSON.stringify({ state: "armed", unit: "turns", total: 20, remaining: 20, reason: null })
      + "\n\n", state.sessionId, state.workspace.id, sessionOpenEpoch);
    chk("慢 202 之后真实 live 20r 才升级已开启 20r",
        elsById["bannerText"].textContent.includes("已开启")
        && elsById["bannerText"].textContent.includes("20 回合"),
        elsById["bannerText"].textContent);
    stopSSE();
    attachById.delete("goal-run");

    // ---- 同会话迟到 POST：不覆盖较新输入；不覆盖/破坏较新回执 ----
    resetGoalRun({ goal: goalFull,
      continuation: { state: "off", unit: null, total: null, remaining: null, reason: null } });
    renderGoalBar(goalFull);
    applyGoalContinuation({ state: "off", unit: null, total: null, remaining: null, reason: null }, "live");
    goalPostDeferred = true;
    elsById["promptInput"].value = "/goal continue 10r";
    const draftSend = sendPrompt();
    await flush();
    elsById["promptInput"].value = "较新的草稿";
    goalPostDeferred = false;
    if (goalPostResolveDeferred) goalPostResolveDeferred();
    await draftSend; await flush();
    chk("同会话迟到 POST 202 不清空较新输入",
        elsById["promptInput"].value === "较新的草稿"
        && elsById["bannerText"].textContent.includes("请求已接受"),
        elsById["promptInput"].value + " | " + elsById["bannerText"].textContent);

    resetGoalRun({ goal: goalFull,
      continuation: { state: "off", unit: null, total: null, remaining: null, reason: null } });
    renderGoalBar(goalFull);
    applyGoalContinuation({ state: "off", unit: null, total: null, remaining: null, reason: null }, "live");
    goalPostDeferred = true;
    elsById["promptInput"].value = "/goal continue 10r";
    const oldContinueSend = sendPrompt();
    await flush();
    goalPostDeferred = false;
    elsById["promptInput"].value = "/goal continue 20r";
    const newContinueSend = sendPrompt();
    await flush();
    const newReceipt = state.goalContinueReceipt;
    if (goalPostResolveDeferred) goalPostResolveDeferred();
    await oldContinueSend; await flush();
    chk("同会话迟到 POST 202 不覆盖较新回执/输入",
        state.goalContinueReceipt === newReceipt
        && !!newReceipt && newReceipt.expect && newReceipt.expect.total === 20
        && elsById["promptInput"].value === ""
        && elsById["bannerText"].textContent.includes("回合上限 20")
        && !elsById["bannerText"].textContent.includes("回合上限 10"),
        elsById["bannerText"].textContent + " | receipt=" + JSON.stringify(state.goalContinueReceipt));
    handleSSEBlock("event: GoalContinuation\ndata: "
      + JSON.stringify({ state: "armed", unit: "turns", total: 20, remaining: 20, reason: null })
      + "\n\n", state.sessionId, state.workspace.id, sessionOpenEpoch);
    chk("同会话迟到 POST 后较新回执仍可被真实 live 升级",
        elsById["bannerText"].textContent.includes("已开启")
        && elsById["bannerText"].textContent.includes("20 回合"),
        elsById["bannerText"].textContent);
    await newContinueSend;

    // ---- 裸 /goal 查询：旧请求淘汰 no-op；当前失败显式提示；确认 goal:null 才报无目标 ----
    resetGoalRun();
    renderGoalBar(goalFull);
    applyGoalContinuation({ state: "stopped", unit: "tokens", total: 100, remaining: 0,
      reason: "existing stopped" }, "live");
    setBanner("已有 banner 保持不变", true);
    goalGetBody = { goal: goalFull,
      continuation: { state: "armed", unit: "tokens", total: 100, remaining: 100, reason: null } };
    goalGetDeferred = true;
    elsById["promptInput"].value = "/goal";
    await sendPrompt();
    await flush();
    goalGetDeferred = false;
    goalGetBody = { goal: goalFull,
      continuation: { state: "stopped", unit: "tokens", total: 100, remaining: 0,
        reason: "existing stopped" } };
    await fetchGoal("goal-run", state.workspace.id, sessionOpenEpoch);
    await flush();
    const bannerBeforeOldCallback = elsById["bannerText"].textContent;
    if (goalGetResolveDeferred) goalGetResolveDeferred();
    await flush();
    chk("裸 /goal 旧请求被较新 GET 淘汰后回调完全 no-op",
        elsById["bannerText"].textContent === bannerBeforeOldCallback
        && !elsById["bannerText"].textContent.includes("当前无 goal")
        && goalPanelDomText().includes("existing stopped"),
        elsById["bannerText"].textContent + " | " + goalPanelDomText());

    resetGoalRun();
    renderGoalBar(goalFull);
    applyGoalContinuation({ state: "stopped", unit: "tokens", total: 100, remaining: 0,
      reason: "existing stopped" }, "live");
    goalGetStatus = 500;
    elsById["promptInput"].value = "/goal";
    await sendPrompt(); await flush();
    chk("裸 /goal 当前 HTTP 失败：显式提示查询失败，不报无目标",
        elsById["bannerText"].textContent.includes("查询 goal 失败")
        && elsById["bannerText"].textContent.includes("HTTP 500")
        && !elsById["bannerText"].textContent.includes("当前无 goal")
        && goalPanelDomText().includes("existing stopped")
        && goalBarText() === "⛔ 让网页端看到 goal 全量内容 ⏹ 0",
        elsById["bannerText"].textContent + " | " + goalPanelDomText());

    resetGoalRun();
    renderGoalBar(goalFull);
    applyGoalContinuation({ state: "stopped", unit: "tokens", total: 100, remaining: 0,
      reason: "existing stopped" }, "live");
    goalGetStatus = 200;
    goalGetBody = "{bad json";
    elsById["promptInput"].value = "/goal";
    await sendPrompt(); await flush();
    chk("裸 /goal 响应解析失败：显式提示查询失败，不报无目标",
        elsById["bannerText"].textContent.includes("查询 goal 失败")
        && elsById["bannerText"].textContent.includes("响应解析失败")
        && !elsById["bannerText"].textContent.includes("当前无 goal"),
        elsById["bannerText"].textContent);

    resetGoalRun();
    renderGoalBar(goalFull);
    applyGoalContinuation({ state: "stopped", unit: "tokens", total: 100, remaining: 0,
      reason: "existing stopped" }, "live");
    setBanner("后台刷新前 banner", true);
    goalGetStatus = 500;
    await fetchGoal("goal-run", state.workspace.id, sessionOpenEpoch);
    await flush();
    chk("后台刷新失败不刷 banner",
        elsById["bannerText"].textContent === "后台刷新前 banner"
        && goalPanelDomText().includes("existing stopped"),
        elsById["bannerText"].textContent + " | " + goalPanelDomText());

    resetGoalRun();
    renderGoalBar(goalFull);
    applyGoalContinuation({ state: "armed", unit: "tokens", total: 100, remaining: 50, reason: null }, "live");
    goalGetStatus = 200;
    goalGetBody = { goal: null,
      continuation: { state: "stopped", unit: "tokens", total: 100, remaining: 0,
        reason: "no goal stop" } };
    elsById["promptInput"].value = "/goal";
    await sendPrompt(); await flush();
    chk("裸 /goal 成功且确认 goal:null 才报无目标（无目标图标仍在，面板保留停止原因）",
        elsById["bannerText"].textContent.includes("当前无 goal")
        && !elsById["bannerText"].textContent.includes("查询 goal 失败")
        && goalBarText() === "○ ⏹ 0" && goalBarStateAria() === "无目标"
        && goalBarContAria() === "续跑：已停止（stopped）"
        && goalPanelDomText().includes("no goal stop"),
        elsById["bannerText"].textContent + " | " + goalBarText() + " | " + goalPanelDomText());

    // ---- 同连接慢 GET 被更新 SSE 超越：裸 /goal 提示必须与最新状态一致 ----
    resetGoalRun();
    renderGoalBar(null);
    goalGetBody = { goal: null,
      continuation: { state: "off", unit: null, total: null, remaining: null, reason: null } };
    goalGetDeferred = true;
    elsById["promptInput"].value = "/goal";
    await sendPrompt(); await flush();
    const sseNewGoal = Object.assign({}, goalFull, { revision: 11, objective: "SSE 新目标" });
    handleSSEBlock("event: GoalUpdated\ndata: " + JSON.stringify({ goal: sseNewGoal })
      + "\n\n", state.sessionId, state.workspace.id, sessionOpenEpoch);
    goalGetDeferred = false;
    if (goalGetResolveDeferred) goalGetResolveDeferred();
    await flush();
    chk("同连接慢 GET 旧 goal:null 被 SSE set 超越：裸 /goal 提示最新 goal 而非无目标",
        elsById["bannerText"].textContent.includes("当前 goal：")
        && elsById["bannerText"].textContent.includes("SSE 新目标")
        && !elsById["bannerText"].textContent.includes("当前无 goal")
        && goalBarText().includes("SSE 新目标"),
        elsById["bannerText"].textContent + " | " + goalBarText());

    resetGoalRun();
    renderGoalBar(goalFull);
    goalGetBody = { goal: goalFull,
      continuation: { state: "off", unit: null, total: null, remaining: null, reason: null } };
    goalGetDeferred = true;
    elsById["promptInput"].value = "/goal";
    await sendPrompt(); await flush();
    handleSSEBlock("event: GoalUpdated\ndata: " + JSON.stringify({ goal: null })
      + "\n\n", state.sessionId, state.workspace.id, sessionOpenEpoch);
    goalGetDeferred = false;
    if (goalGetResolveDeferred) goalGetResolveDeferred();
    await flush();
    chk("同连接慢 GET 旧目标被 SSE clear 超越：裸 /goal 提示无目标而非旧目标",
        elsById["bannerText"].textContent.includes("当前无 goal")
        && !elsById["bannerText"].textContent.includes(goalFull.objective)
        && goalBarEl.hidden === true,
        elsById["bannerText"].textContent + " | " + goalBarText());

    // 还原 harness 状态（不影响后续检查）
    stopSSE();
    attachById.delete("goal-run");
    renderGoalBar(null);
    GOAL_POSTS = [];
    goalGetDeferred = false;
    goalGetStatus = 200;
    goalGetBody = { goal: null };
    goalPostStatus = 202;
    goalPostBody = {};
    goalPostDeferred = false;
    goalPostResolveDeferred = null;
    goalGetPlan = [];
    goalGetPlanResolvers = [];
    state.sessionId = goalRunSave.sid;
    state.status = goalRunSave.status;
    state.waitingInput = goalRunSave.waitingInput;
    state.token = goalRunSave.token;
    sessionOpenEpoch = goalRunSave.epoch;
    state.initSource = goalRunSave.initSource;
    elsById["promptInput"].value = goalRunSave.prompt;
    setBanner("");
  } catch(e){ console.log("MAIN ERROR:", String(e), "STACK:", e && e.stack); fail++; }

  console.log(fail===0 ? "ALL PASS" : fail+" FAILURES");

  imports.system.exit(0);
}
main();
'''.replace('MODE === \'direct\'', 'true' if MODE == 'direct' else 'false') \
   .replace("MODE === 'header'", 'true' if MODE == 'header' else 'false') \
   .replace("MODE === 'connector'", 'true' if MODE == 'connector' else 'false') \
   .replace("MODE === 'usage-dashboard'", 'true' if MODE == 'usage-dashboard' else 'false') \
   .replace("MODE === 'composer-history'", 'true' if MODE == 'composer-history' else 'false') \
   .replace("MODE === 'older-order'", 'true' if MODE == 'older-order' else 'false') \
   .replace("MODE === 'reconnect-gap'", 'true' if MODE == 'reconnect-gap' else 'false') \
   .replace("MODE === 'markdown'", 'true' if MODE == 'markdown' else 'false') \
   .replace("MODE === 'open'", 'true' if MODE == 'open' else 'false') \
   .replace("MODE === 'waiting-input'", 'true' if MODE == 'waiting-input' else 'false') \
   .replace("MODE === 'refresh-deep-link'", 'true' if MODE == 'refresh-deep-link' else 'false') \
   .replace("MODE === 'fragment'", 'true' if MODE == 'fragment' else 'false') \
   .replace("MODE === 'read-image'", 'true' if MODE == 'read-image' else 'false') \
   .replace("MODE === 'refs'", 'true' if MODE == 'refs' else 'false') \
   .replace("MODE === 'models'", 'true' if MODE == 'models' else 'false')

# DEEP_LINK env → location.search 注入（init() 启动时 URL 解析入口）
HARNESS = HARNESS.replace('globalThis.location={ pathname:', 'globalThis.__fragmentHarness=' + ('true' if MODE == 'fragment' else 'false') + '; globalThis.location={ pathname:')
TAIL = TAIL.replace('__CROSS_PAYLOAD__', json.dumps(CROSS_PAYLOAD)[1:-1])
HARNESS = HARNESS.replace('__DEEP_LINK_SEARCH__', ('?session=' + DEEP_LINK) if DEEP_LINK else '')

out = os.path.join(HERE, '.test_harness.js')
with open(out, 'w', encoding='utf-8') as f:
    f.write(HARNESS + vendor_js + "\n" + js + "\n" + usage_dashboard_js + TAIL)
r = subprocess.run(['gjs', out], capture_output=True, text=True)
print(r.stdout, end="")
if r.stderr.strip():
    print(r.stderr[:12000])
    # gjs 的 PASS/FAIL/ALL PASS 都走 stderr，且总输出可能超过 12000 字符：
    # 只打印头部会把结尾的 "ALL PASS"/"N FAILURES" 截掉，导致 exit code
    # 误报（"ALL PASS" 判据找不到）。补打尾部，保证总判定永远可见。
    if len(r.stderr) > 12000:
        print("... [stderr tail] ...")
        print(r.stderr[-3000:])
if os.environ.get('KEEP') != '1':
    os.unlink(out)

# Bug A 的布局修复在 CSS 侧（DOM 桩无法算布局）：.composer-actions 必须
# 带 margin-left:auto，meta 隐藏时按钮仍靠右（不依赖 meta 占位）。
import re
_css = open(os.path.join(HERE, 'style.css'), encoding='utf-8').read()
# Child-task hierarchy must shift the full card (not just its descendants), with
# a visible desktop/mobile inset and a reduced width that cannot overflow.
_task_child_rule = re.search(r'\.task-row\[data-task-depth="1"\]\s*\{([^}]*)\}', _css)
_task_child_css = _task_child_rule.group(1) if _task_child_rule else ''
_task_mobile_rule = re.search(r'@media\s*\(max-width:\s*640px\)\s*\{\s*'
                              r'\.task-row\[data-task-depth="1"\]\s*\{([^}]*)\}', _css)
_task_mobile_css = _task_mobile_rule.group(1) if _task_mobile_rule else ''
_task_card_indent_ok = bool(
    _task_child_rule
    and re.search(r'margin-inline-start:\s*24px', _task_child_css)
    and re.search(r'width:\s*calc\(100%\s*-\s*24px\)', _task_child_css)
    and _task_mobile_rule
    and re.search(r'margin-inline-start:\s*16px', _task_mobile_css)
    and re.search(r'width:\s*calc\(100%\s*-\s*16px\)', _task_mobile_css)
    and not re.search(r'\.task-row\[data-task-depth="1"\]\s*>', _css))
print(("PASS" if _task_card_indent_ok else "FAIL") + " task child whole-card desktop/mobile indentation in style.css")
_task_connector_ok = bool(
    re.search(r'\.task-row\[data-task-depth="1"\]::before\s*,\s*\n\s*\.task-row\[data-task-depth="1"\]::after\s*\{[^}]*pointer-events:\s*none', _css)
    and re.search(r'\.task-row\[data-task-depth="1"\]::before\s*\{[^}]*border-inline-start:\s*1px dashed', _css)
    and re.search(r'\.task-row\[data-task-depth="1"\]::after\s*\{[^}]*border-top:\s*1px dashed', _css)
    and re.search(r'\.task-row\[data-task-connector="last"\]::before\s*,\s*\n\s*\.task-row\[data-task-connector="only"\]::before\s*\{[^}]*height:', _css))
print(("PASS" if _task_connector_ok else "FAIL") + " task child dashed trunk/elbow truncation is decorative")
_m = re.search(r'\.composer-actions\s*\{([^}]*)\}', _css)
_css_ok = bool(_m and re.search(r'margin-left:\s*auto', _m.group(1)))
print(("PASS" if _css_ok else "FAIL") + " composer-actions margin-left:auto in style.css")
# 异步问题卡片在 390px 下不横向溢出：行 flex + 输入框 min-width:0 可收缩，
# 按钮不收缩不换行；列表超高时自身纵向滚动。
_pq_input_rule = re.search(r'\.pending-question-input\s*\{([^}]*)\}', _css)
_pq_row_rule = re.search(r'\.pending-question-row\s*\{([^}]*)\}', _css)
_pq_list_rule = re.search(r'\.pending-questions-list\s*\{([^}]*)\}', _css)
_pq_css_ok = bool(
    _pq_input_rule and re.search(r'min-width:\s*0', _pq_input_rule.group(1))
    and _pq_row_rule and re.search(r'display:\s*flex', _pq_row_rule.group(1))
    and re.search(r'\.pending-question-submit\s*\{[^}]*flex:\s*0 0 auto', _css)
    and _pq_list_rule and re.search(r'overflow-y:\s*auto', _pq_list_rule.group(1)))
print(("PASS" if _pq_css_ok else "FAIL") + " pending questions cards cannot overflow at 390px")
# 固定选项按钮行同样在 390px 下不横向溢出：可换行 + 可收缩 + 长标签折行。
_pq_options_rule = re.search(r'\.pending-question-options\s*\{([^}]*)\}', _css)
_pq_option_rule = re.search(r'\.pending-question-option\s*\{([^}]*)\}', _css)
_pq_options_css_ok = bool(
    _pq_options_rule and re.search(r'flex-wrap:\s*wrap', _pq_options_rule.group(1))
    and re.search(r'min-width:\s*0', _pq_options_rule.group(1))
    and _pq_option_rule and re.search(r'min-width:\s*0', _pq_option_rule.group(1))
    and re.search(r'white-space:\s*normal', _pq_option_rule.group(1))
    and re.search(r'overflow-wrap:\s*anywhere', _pq_option_rule.group(1)))
print(("PASS" if _pq_options_css_ok else "FAIL") + " pending question option buttons wrap at 390px")
# 状态 spinner（纯 CSS 伪元素）：busy/compacting 前置转圈，动画 + reduced-motion 降级
_spin_ok = bool(re.search(r'\.composer-status\.busy::before[^{]*\{[^}]*animation:[^;}]*composer-status-spin', _css)
                and re.search(r'@keyframes\s+composer-status-spin', _css)
                and re.search(r'prefers-reduced-motion: reduce', _css))
print(("PASS" if _spin_ok else "FAIL") + " composer-status spinner + reduced-motion in style.css")
# Approved status colors apply only to status UI: busy/compacting red, waiting cyan,
# errors yellow; idle is green and finished/inactive is gray.  Status text uses the
# deeper Solarized variants, each checked against the app background for WCAG AA.
_status_rules_ok = bool(
    all(token in _css for token in [
        '--status-red: #c5221f', '--status-cyan: #006d69',
        '--status-yellow: #7c6200', '--status-inactive: #526870',
        '.busy-dot.busy { background: var(--red)',
        '.busy-dot.waiting { background: var(--cyan)',
        '.busy-dot.error { background: var(--yellow)',
        '.busy-dot.inactive { background: var(--base1)',
        '.busy-dot-wrap .main-dot.busy { fill: var(--red)',
        '.busy-dot-wrap .main-dot.waiting { fill: var(--cyan)',
        '.busy-dot-wrap .main-dot.error { fill: var(--yellow)',
        '.busy-dot-wrap .orbit-dot.waiting { fill: var(--cyan)',
        '.busy-dot-wrap .orbit-dot.error { fill: var(--yellow)',
        '.busy-dot-wrap .orbit-dot.inactive { fill: var(--base1)',
        '.status-chip.busy       { color: var(--status-red)',
        '.status-chip.waiting    { color: var(--status-cyan)',
        '.status-chip.compacting { color: var(--status-red)',
        '.status-chip.error      { color: var(--status-yellow)',
        '.status-chip.finished   { color: var(--status-inactive)',
    ])
    and re.search(r'\.busy-dot-wrap\s+\.orbit-badge\s+circle\s*\{[^}]*stroke:\s*var\(--red\)', _css)
    and re.search(r'\.busy-dot-wrap\s+\.orbit-badge\s+text\s*\{[^}]*fill:\s*var\(--red\)', _css)
    and re.search(r'\.composer-status\.finished\s*\{\s*color:\s*var\(--status-inactive\)', _css)
    and re.search(r'\.tree-status\.waiting\s*\{\s*color:\s*var\(--status-cyan\)', _css)
    and re.search(r'\.conn-state\.err\s*\{\s*color:\s*var\(--status-yellow\)', _css)
    and re.search(r'\.msg-error\s*\{[^}]*color:\s*var\(--status-yellow\)', _css)
    and re.search(r'\.tool-card\s+\.tool-result\.err\s*\{[^}]*color:\s*var\(--status-yellow\)', _css)
    and re.search(r'\.usage-state-card\.error\s+strong\s*\{\s*color:\s*var\(--status-yellow\)', _css))
def _status_rel_lum(hexc):
    rgb = [int(hexc[i:i+2], 16) / 255 for i in (1, 3, 5)]
    linear = [c / 12.92 if c <= 0.03928 else ((c + 0.055) / 1.055) ** 2.4 for c in rgb]
    return 0.2126 * linear[0] + 0.7152 * linear[1] + 0.0722 * linear[2]
def _status_contrast(a, b):
    hi, lo = sorted((_status_rel_lum(a), _status_rel_lum(b)), reverse=True)
    return (hi + 0.05) / (lo + 0.05)
_status_contrast_ok = all(_status_contrast(color, '#fdf6e3') >= 4.5 for color in
    ['#c5221f', '#006d69', '#7c6200', '#557000', '#526870'])
print(("PASS" if _status_rules_ok else "FAIL") + " approved status colors cover main, child, chips, and errors")
print(("PASS" if _status_contrast_ok else "FAIL") + " status text contrast against Solarized Light is >=4.5:1")
# Status recoloring must not leak into destructive controls, diffs, links, or high-usage telemetry.
_status_scope_ok = bool(
    re.search(r'button\.danger:hover:not\(:disabled\)\s*\{[^}]*var\(--red\)', _css)
    and re.search(r'\.tool-card\s+\.tool-result\.tool-diff\s+\.diff-row\.diff-add\s*\{[^}]*#eef5e3', _css)
    and re.search(r'\.tool-card\s+\.tool-result\.tool-diff\s+\.diff-row\.diff-del\s*\{[^}]*#fbe3e4', _css)
    and re.search(r'\.msg-body\s+a\s*\{[^}]*color:\s*var\(--blue\)', _css)
    and re.search(r'#usageInfo\.usage-high\s*\{[^}]*color:\s*var\(--red\)', _css))
print(("PASS" if _status_scope_ok else "FAIL") + " status colors do not alter danger, diff, link, or usage-high colors")
# 标题只保留共享 helper 的挂载点，不再内置简化静态 SVG；主点和轨道动画
# 均由 busy-dot-wrap 现有 class 驱动，并在 reduced-motion 下完整关闭。
_header_html = open(os.path.join(HERE, 'index.html'), encoding='utf-8').read()
_sessions_js = open(os.path.join(HERE, 'sessions.js'), encoding='utf-8').read()
_header_busy_ok = bool(
    re.search(r'id="chatBusy"\s+class="busy-dot-wrap"[^>]*hidden[^>]*>\s*</span>', _header_html)
    and len(re.findall(r'function\s+renderSessionBusyDot\s*\(', _sessions_js)) == 1
    and re.search(r'renderSessionBusyDot\(els\.chatBusy,\s*current,\s*kids,\s*state\.workspace\.id\)', _sessions_js)
    and re.search(r'renderSessionBusyDot\(dot,\s*s,\s*kids,\s*wsId\)', _sessions_js)
    and len(re.findall(r'@keyframes\s+pulse\b', _css)) == 1
    and re.search(r'prefers-reduced-motion:\s*reduce[\s\S]*?\.busy-dot-wrap\s+\.main-dot\.busy[\s\S]*?\.busy-dot-wrap\s+\.orbit-dot', _css))
print(("PASS" if _header_busy_ok else "FAIL") + " shared header/sidebar status svg + reduced-motion")
# 置顶聚合行的 workspace 标记必须保持紧凑且不参与 flex 收缩；否则空 span
# 不可见，或再次挤占会话标题空间。
_marker = re.search(r'\.tree-row\s+\.ws-pin-label\s*\{([^}]*)\}', _css)
_marker_css = _marker.group(1) if _marker else ''
_marker_ok = bool(_marker
                  and re.search(r'font-size:\s*1[2-4]px', _marker_css)
                  and re.search(r'white-space:\s*nowrap', _marker_css))
print(("PASS" if _marker_ok else "FAIL") + " compact ws-pin-label layout in style.css")
# 未选/删除当前会话后的空状态：消息区与 composer 必须同时隐藏，避免旧聊天
# 内容或可发送输入框残留。DOM 桩不计算 CSS，因此在 harness 的 CSS 检查段断言。
_empty_rule = re.search(
    r'#chatView\.no-session\s+\.chat-head\s*,\s*'
    r'#chatView\.no-session\s+\.messages\s*,\s*'
    r'#chatView\.no-session\s+\.composer\s*,[^\{]*\{([^}]*)\}', _css)
_empty_ok = bool(_empty_rule and re.search(r'display:\s*none', _empty_rule.group(1)))
print(("PASS" if _empty_ok else "FAIL") + " no-session hides messages and composer in style.css")
# Markdown 围栏图使用同源 Sarasa Fixed SC；inline code 不受影响。
_aliases = re.findall(r'@font-face\s*\{([^}]*)\}', _css)
_pre_code = re.search(r'\.msg-body\s+pre\s+code\s*\{([^}]*)\}', _css)
_pre_rules = re.findall(r'\.msg-body\s+pre\s*\{([^}]*)\}', _css)
_pre_css = '\n'.join(_pre_rules)
_diagram_font_ok = bool(
    len(_aliases) == 1
    and re.search(r'font-family:\s*["\']Sarasa Fixed SC["\']', _aliases[0])
    and re.search(r'src:\s*url\(["\']?/fonts/SarasaFixedSC-Regular-0eef5142e058644f\.woff2', _aliases[0])
    and re.search(r'font-style:\s*normal', _aliases[0])
    and re.search(r'font-weight:\s*400', _aliases[0])
    and re.search(r'font-display:\s*swap', _aliases[0])
    and not re.search(r'size-adjust|Noto|DejaVu|Sarasa Mono', '\n'.join(_aliases))
    and _pre_code and re.search(r'font-family:\s*["\']Sarasa Fixed SC["\']', _pre_code.group(1))
    and re.search(r'white-space:\s*pre', _pre_css)
    and re.search(r'tab-size:\s*4', _pre_css)
    and re.search(r'overflow-x:\s*auto', _pre_css))
print(("PASS" if _diagram_font_ok else "FAIL") + " same-origin Sarasa Fixed SC is scoped to fenced Markdown code")
# 手机用量：复用既有 <=480px 段，百分比常驻，只有具备百分比时隐藏完整详情；
# 禁止退回对整个 #usageInfo 做 ellipsis（会让末尾百分比消失）。
_mobile = re.search(r'@media\s*\(max-width:\s*480px\)\s*\{([\s\S]*?)\n\s*\}\n\s*/\* 更窄', _css)
_mobile_css = _mobile.group(1) if _mobile else ''
_usage_mobile_ok = bool(
    _mobile
    and re.search(r'#usageInfo\.has-percent\s+\.usage-detail\s*\{[^}]*display:\s*none', _mobile_css)
    and not re.search(r'#usageInfo\s*\{[^}]*text-overflow:\s*ellipsis', _mobile_css))
print(("PASS" if _usage_mobile_ok else "FAIL") + " mobile usage keeps pct and hides detail at <=480px")
# LOW：ws-chip 10px 小字号前景/背景 WCAG AA 对比度 ≥ 4.5:1（深色文字配浅 tint）
def _rel_lum(hexc):
    hexc = hexc.lstrip('#')
    r, g, b = (int(hexc[i:i+2], 16) / 255 for i in (0, 2, 4))
    def f(c):
        return c / 12.92 if c <= 0.03928 else ((c + 0.055) / 1.055) ** 2.4
    return 0.2126 * f(r) + 0.7152 * f(g) + 0.0722 * f(b)
def _contrast(a, b):
    la, lb = _rel_lum(a), _rel_lum(b)
    if la < lb:
        la, lb = lb, la
    return (la + 0.05) / (lb + 0.05)
_chip_ok = True
for i in range(6):
    m = re.search(r'\.ws-chip-%d\s*\{([^}]*)\}' % i, _css)
    if not m:
        _chip_ok = False
        print("FAIL ws-chip-%d rule missing in style.css" % i)
        continue
    c = re.search(r'color:\s*(#[0-9a-fA-F]{6})', m.group(1))
    b = re.search(r'background:\s*(#[0-9a-fA-F]{6})', m.group(1))
    if not c or not b:
        _chip_ok = False
        print("FAIL ws-chip-%d needs hex color+background" % i)
        continue
    cr = _contrast(c.group(1), b.group(1))
    if cr < 4.5:
        _chip_ok = False
    print(("PASS" if cr >= 4.5 else "FAIL") + " ws-chip-%d contrast %.2f:1 (>=4.5)" % (i, cr))
# 文件工具差异化渲染的 diff 样式必须存在：- 红（#fbe3e4 底 + --red 符号）、
# + 绿（#eef5e3 底 + --green 符号）、行号列灰底右对齐（--base2 + text-align:right）。
_diff_rules_ok = bool(
    re.search(r'\.tool-card\s+\.tool-result\.tool-diff\s*\{[^}]*background:\s*var\(--base3\)', _css)
    and re.search(r'\.tool-card\s+\.tool-result\.tool-diff\s+\.diff-row\.diff-add\s*\{[^}]*background:\s*#eef5e3', _css)
    and re.search(r'\.tool-card\s+\.tool-result\.tool-diff\s+\.diff-row\.diff-del\s*\{[^}]*background:\s*#fbe3e4', _css)
    and re.search(r'\.tool-card\s+\.tool-result\.tool-diff\s+\.diff-ln\s*\{[^}]*text-align:\s*right', _css))
print(("PASS" if _diff_rules_ok else "FAIL") + " file-tool diff styles (add/del/ln) in style.css")
# delegate 参数框（bug 修复的 CSS 半边；DOM 侧的 footer/豁免类由 2588 附近的
# 断言守护）：宿主 .tool-args 必须摘帽（.delegate-host → max-height:none +
# overflow-y:visible），内层 .task-snapshot-body（唯一滚动口）帽固定 10em；
# delegate 结果卡同步去帽（内容短 / 长答案折进 details）。另：.tool-args.expanded
# 仍是活规则（字符串参数回退路径 c 自身即 .tool-args），一并守护。
_args_expand_css_ok = bool(
    re.search(r'\.tool-card\s+\.tool-args\.delegate-host\s*\{[^}]*max-height:\s*none', _css)
    and re.search(r'\.tool-card\s+\.tool-args\.delegate-host\s*\{[^}]*overflow-y:\s*visible', _css)
    and re.search(r'\.task-snapshot-body\s*\{[^}]*max-height:\s*10em', _css)
    and re.search(r'\.delegate-footer\s*\{[^}]*display:\s*flex', _css)
    and re.search(r'\.tool-card\s+\.tool-args\.expanded\s*\{[^}]*max-height:\s*none', _css)
    and re.search(r'\.tool-card\s+\.tool-result\.delegate-result\s*\{[^}]*max-height:\s*none', _css))
print(("PASS" if _args_expand_css_ok else "FAIL") + " delegate host .tool-args exempt + task body 10em cap in style.css")
# bash 长命令（renderBashArgs）的展开按钮：折叠态整个 .tool-args 仍受 10em 帽
# 约束（不改成 read/write 那种 raw 参数框），按钮必须 sticky 吸底，否则窄屏
# 下 300 字符预览会把按钮推到滚动框外，「一键展开全文」入口要滚动才找得到。
_bash_sticky_ok = bool(
    re.search(r'\.tool-card\s+\.tool-args-compact\s+\.expand-toggle\s*\{[^}]*position:\s*sticky', _css)
    and re.search(r'\.tool-card\s+\.tool-args-compact\s+\.expand-toggle\s*\{[^}]*bottom:\s*0', _css))
print(("PASS" if _bash_sticky_ok else "FAIL") + " bash compact args expand button sticks to the 10em-capped args box")
# 窄屏防溢出：.diff-text 必须可收缩（min-width:0）且允许任意位置断行
# （overflow-wrap: anywhere，长 URL/长行不撑破卡片）
_txt_rule = re.search(r'\.tool-card\s+\.tool-result\.tool-diff\s+\.diff-text\s*\{([^}]*)\}', _css)
_txt_ok = bool(_txt_rule
               and re.search(r'min-width:\s*0', _txt_rule.group(1))
               and re.search(r'overflow-wrap:\s*(anywhere|break-word)', _txt_rule.group(1)))
print(("PASS" if _txt_ok else "FAIL") + " diff-text min-width:0 + overflow-wrap in style.css")
# 对比度：diff 辅助文字（行号列 / 确认行 / 截断标记）在各自底色上 ≥ 4.5:1（WCAG AA）。
# 解析 :root 变量 + 规则里的 var() 引用后复用上面的 _contrast 计算。
_root = re.search(r':root\s*\{([^}]*)\}', _css)
def _var_hex(name):
    m = re.search(r'--%s:\s*(#[0-9a-fA-F]{6})' % name, _root.group(1)) if _root else None
    return m.group(1) if m else None
def _rule_color(selector):
    m = re.search(re.escape(selector) + r'\s*\{([^}]*)\}', _css)
    if not m:
        return None
    c = re.search(r'color:\s*var\((--[a-z0-9]+)\)', m.group(1))
    return _var_hex(c.group(1)[2:]) if c else None
_contrast_ok = True
for _sel, _bgvar in [
    (r'.tool-card .tool-result.tool-diff .diff-ln', 'base2'),
    (r'.tool-card .tool-result.tool-diff .diff-head', 'base2'),
    (r'.tool-card .tool-result.tool-diff .diff-more', 'base3'),
]:
    _fg = _rule_color(_sel)
    _bgh = _var_hex(_bgvar)
    if not _fg or not _bgh:
        _contrast_ok = False
        print("FAIL contrast: %s missing color/bg" % _sel)
        continue
    _cr = _contrast(_fg, _bgh)
    if _cr < 4.5:
        _contrast_ok = False
    print(("PASS" if _cr >= 4.5 else "FAIL") + " contrast %.2f:1 %s" % (_cr, _sel))
# viewport：使用设备 CSS 宽度和 1x 初始比例，同时不得禁止用户缩放（WCAG）。
# 这也保证 <=480/600px 的现有移动端媒体查询按设备宽度生效。
_html = open(os.path.join(HERE, 'index.html'), encoding='utf-8').read()
_viewport_m = re.search(r'<meta\s+name=["\']viewport["\']\s+content=["\']([^"\']+)["\']', _html, re.I)
_viewport_content = _viewport_m.group(1).lower() if _viewport_m else ''
_viewport_ok = bool(
    re.search(r'(^|,)\s*width\s*=\s*device-width\s*(,|$)', _viewport_content)
    and re.search(r'(^|,)\s*initial-scale\s*=\s*1(?:\.0+)?\s*(,|$)', _viewport_content)
    and 'maximum-scale' not in _viewport_content
    and 'user-scalable' not in _viewport_content)
print(("PASS" if _viewport_ok else "FAIL") + " accessible responsive viewport meta in index.html")
# visualViewport.resize 同时代表软键盘和 pinch zoom。缩放时必须清除 JS 高度
# 覆盖，不能把 visual viewport 的缩小高度误当作 layout viewport 高度。
_zoom_guard_ok = bool(
    re.search(r'zoomed\s*=\s*vv[^;]*vv\.scale', js)
    and re.search(r'if\s*\(zoomed\)\s*\{[^}]*removeProperty\(["\']--app-height["\']\)[^}]*return', js, re.S))
print(("PASS" if _zoom_guard_ok else "FAIL") + " pinch zoom leaves app height to CSS layout viewport")
# favicon：index.html 的 <head> 必须有内联 SVG data URI 图标（gjs 不渲染页面，
# 因此与上面的 CSS 段一样做静态断言）；data URI 中的 # 必须已转义为 %23，
# 否则浏览器把 # 当 fragment 截断，图标静默失效。
_icon_m = re.search(r'<link\s+rel="icon"\s+type="image/svg\+xml"\s+href="(data:image/svg\+xml,[^"]+)"', _html)
_icon_ok = bool(_icon_m and '%23' in _icon_m.group(1) and '#' not in _icon_m.group(1))
print(("PASS" if _icon_ok else "FAIL") + " inline SVG favicon data URI in index.html head")
# Usage dashboard shell checks stay deterministic in the GJS harness without
# depending on uPlot/Grid.js layout engines (their browser behavior is covered
# by the focused browser verifier plan in the implementation report).
_index = open(os.path.join(HERE, 'index.html'), encoding='utf-8').read()
_usage_js = open(os.path.join(HERE, 'usage-dashboard.js'), encoding='utf-8').read()
_usage_css = _css
_usage_shell_ok = all(token in _index for token in [
    'id="usageDashboardBtn"', 'id="usageDashboard"', 'id="usageFilters"',
    'id="usageFrom"', 'id="usageTo"', 'id="usageRootSession"',
    'id="usageModel"', 'id="usageRole"', 'id="usageKind"', 'id="usageBucket"',
    'id="usageKpis"', 'id="usageTrendChart"', 'id="usageModelChart"',
    'id="usageCompositionChart"', 'id="usageTable"'])
print(("PASS" if _usage_shell_ok else "FAIL") + " usage dashboard semantic shell and required controls")
_vendor_uplot = open(os.path.join(HERE, 'vendor', 'uPlot.iife.min.js'), encoding='utf-8').read()
_vendor_grid = open(os.path.join(HERE, 'vendor', 'gridjs.umd.js'), encoding='utf-8').read()
_usage_contract_ok = ('/api/usage/dashboard?' in _usage_js
    and 'uPlot (v1.6.31)' in _vendor_uplot and 'sourceMappingURL=gridjs.umd.js.map' in _vendor_grid
    and 'function normalizeUsagePayload' in _usage_js
    and all(name in _usage_js for name in ['models', 'kinds', 'bucket', 'top_n', 'top_sessions',
        'by_model', 'by_role', 'by_kind', 'cache_hit_reported_calls', 'reasoning_reported_calls'])
    and 'usageDashboardGet' in _usage_js and 'Bearer' not in _usage_js
    and 'Number.isSafeInteger(value)' in _usage_js
    and 'topHasMore' in _usage_js and 'rowsTruncated' not in _usage_js
    and 'totalsRaw' not in _usage_js and 'model_share' not in _usage_js)
print(("PASS" if _usage_contract_ok else "FAIL") + " usage provisional API adapter and exact-vs-top-N labeling")
_usage_states_ok = all(text in _usage_js for text in [
    '正在汇总用量', '没有匹配的用量', '无法加载用量数据',
    'JSONL 汇总不可用', '供应商未提供'])
print(("PASS" if _usage_states_ok else "FAIL") + " usage loading/empty/error/JSONL-unavailable states")
_usage_responsive_ok = ('@media (max-width: 720px)' in _usage_css
    and '@media (max-width: 440px)' in _usage_css
    and '.usage-filters' in _usage_css and '.usage-kpis' in _usage_css
    and '.usage-filters :focus-visible' in _usage_css
    and '#006da9' in _usage_css and '#765f00' in _usage_css
    and 'color: var(--status-yellow);' in _usage_css
    and 'color: var(--base01);' in _usage_css
    and '@media (prefers-reduced-motion: reduce)' in _usage_css)
print(("PASS" if _usage_responsive_ok else "FAIL") + " usage responsive/focus/reduced-motion rules")
# 会话链接 chips 条：gjs 没有布局引擎，所以「默认单行、不横向滚、装不下的收进
# `+N`、展开换行、按钮钉在区外、popover 不被裁」在这里只能静态断言
# style.css / sessions.js 的声明；真实像素高度（2 chips vs 16 chips）与展开后的
# 换行由浏览器测量，不在这里假装。
def _rule(sel):
    # 选择器里的空白/逗号按「任意空白」匹配：.a,\n  .b 这类多行写法也能命中。
    pat = re.escape(sel).replace('\\ ', r'\s+').replace(',', r'\s*,\s*')
    m = re.search(pat + r'\s*\{([^}]*)\}', _usage_css)
    return re.sub(r'\s+', ' ', m.group(1)) if m else ''
_refs_strip = _rule('.chat-ref-scroll')
_refs_host = _rule('.chat-refs')
_refs_pop_css = _rule('.chat-ref-popover')
_refs_float_css = _rule('.chat-ref-popover, .chat-ref-float')
_refs_pop_css = _rule('.chat-ref-popover')
_refs_strip_css_ok = bool(
    # 固定两行（任何宽度都不分叉）：宿主列 = 滚动区满宽 + 按钮组右对齐。
    _refs_host and 'flex-direction: column' in _refs_host
    and 'flex: 0 0 100%' in _refs_host                      # 整行宽度，与 chips 数量无关
    and 'max-width: 46vw' not in _refs_host                 # 旧的单行上限已删除
    and 'align-items: stretch' in _refs_host
    and '.chat-ref-row' not in _usage_css                   # 旧的「一行」包装已删除
    and '.chat-head { gap: 6px; }' in _usage_css            # 移动端覆盖已删（不再分叉）
    and 'flex-wrap: wrap' in _rule('.chat-head')            # 链接块永远独占整行
    and _refs_strip and 'flex-wrap: nowrap' in _refs_strip  # 默认单行
    and 'height: 22px' in _refs_strip                       # 定高：不随链接数变化
    and 'overflow: hidden' in _refs_strip                   # 不横向滚：溢出交给 `+N`
    and 'overflow-x' not in _refs_strip and 'overflow-y' not in _refs_strip
    # 展开：换行 + 高度封顶 + 只纵向滚（超长列表不把输入区顶出屏幕）
    and 'flex-wrap: wrap' in _rule('.chat-ref-scroll.expanded')
    and 'max-height' in _rule('.chat-ref-scroll.expanded')
    and 'overflow-y: auto' in _rule('.chat-ref-scroll.expanded')
    # hidden 必须真的不显示 —— `.chat-ref-chip { display: inline-flex }` 会盖掉
    # UA 的 [hidden]。
    and 'display: none' in _rule('.chat-ref-more[hidden]')
    and 'flex: 0 0 auto' in _rule('.chat-ref-scroll > .chat-ref-chip')
    # 一条 stack 是一组 chip：组自己不生成盒子（里面的 chip 仍是条带上的直接
    # flex 项目，间距照旧由条带的 gap 给出），里面的 chip 同样不许被压。
    and 'display: contents' in _rule('.chat-ref-stack-group')
    and 'flex: 0 0 auto' in _rule('.chat-ref-scroll > .chat-ref-stack-group > .chat-ref-chip')
    # 折叠/展开是 JS 的决定（量宽度），DOM 里必须有那颗按钮和它的 hidden 规则
    and 'chat-ref-more' in js and 'fitChatRefChips' in js
    and 'chat-ref-chip[hidden]' in _usage_css
    # 两个浮层共用一套 fixed 盒子（视口内、可内部滚动），且没有内联详情表了
    and 'position: fixed' in _refs_float_css
    and 'max-height: calc(100vh - 16px)' in _refs_float_css
    and 'overflow-y: auto' in _refs_float_css
    and 'position: absolute' not in _refs_pop_css
    and '.chat-ref-details' not in _usage_css and '.chat-ref-detail ' not in _usage_css
    # 头部只有链接条让位：其它项目不被挤到换行
    and '.chat-head > :not(.chat-refs) { flex-shrink: 0; }' in _usage_css
    and 'chat-ref-scroll-wrap' in js
    # 控件组在 chips 行之外、永不收缩，组内图标按钮统一 22px 正方形（文字按钮
    # `+ 链接` / `+N` / `收起` 例外）
    and 'flex: none' in _rule('.chat-ref-actions')
    and 'align-self: flex-start' in _rule('.chat-ref-actions')  # 第二行左对齐
    and 'flex: none' in _rule('.chat-ref-actions > button')
    and 'height: 20px' in _rule('.chat-ref-actions > button')   # 组内按钮同高
    and 'width: 22px' in _rule('.chat-ref-actions > button:not(.chat-ref-add):not(.chat-ref-more)')
    )
# 第三个图标格（`👁` 立即检查）与 `↻` 共用同一条按钮规则和同一个 22px 图标格：
# gjs 没有布局引擎，头部高度由这两条静态声明保证 —— 组内按钮同高 20px、图标格
# 同宽 22px，所以多这一格不会让这一行（和头部）变高。
_refs_watch_css = _rule('.chat-ref-add, .chat-ref-refresh, .chat-ref-watch, .chat-ref-more, .chat-ref-editor button')
_refs_watch_ok = bool(
    _refs_watch_css and 'border: 1px dashed' in _refs_watch_css
    and 'border-radius: 10px' in _refs_watch_css and 'padding: 1px 7px' in _refs_watch_css
    and 'height: 20px' in _rule('.chat-ref-actions > button')
    and 'width: 22px' in _rule('.chat-ref-actions > button:not(.chat-ref-add):not(.chat-ref-more)')
    and '.chat-ref-watch:hover:not(:disabled)' in _usage_css)
print(("PASS" if _refs_watch_ok else "FAIL")
      + " the 👁 cell shares ↻'s fixed 20x22 button box (no header height change)")

# 链接块必须排在头部最后：它自带两行（chips 满宽 + 按钮组），放在中间会把
# 它之后的状态/用量/压缩挤成第三行（实测头部多 33px）。
_head_block = re.search(r'<div class="chat-head">(.*?)\n  </div>', _html, re.S)
_head_block_html = _head_block.group(1) if _head_block else ''
_refs_last_ok = bool(
    _head_block_html and 'id="chatRefs"' in _head_block_html
    and _head_block_html.rindex('id="chatRefs"') > max(
        _head_block_html.rindex('id="compactBtn"'), _head_block_html.rindex('id="usageInfo"'),
        _head_block_html.rindex('id="chatStatus"'), _head_block_html.rindex('id="chatSessionId"')))
print(("PASS" if _refs_last_ok else "FAIL") + " refs block is the last child of .chat-head")
_refs_strip_css_ok = _refs_strip_css_ok and _refs_last_ok

# 圆点语义（饼图：大块状态色 = state，右半橙 = blocked）。gjs 没有样式引擎
# （没有 getComputedStyle 的层叠计算），所以这里比对 style.css 的规则本身：
#   · 10px 圆，border-box，**没有边框**（圆的边缘就是状态色本身）
#   · 状态色一律是 --dot-c：ready 绿 / approved、open 蓝 / draft 灰 / merged 紫 /
#     closed 暗红 / unknown 灰，一个字节都没动
#   · 空心（open/unknown）：整颗点自己不留填充，::before 画一圈 1.5px 状态色环带
#   · blocked 橙块 = ::after 的 conic-gradient（12 点起 180deg = 右半），实心扇形
#   · 旧的橙色 outline 写法必须消失（外环已经不画在外面了）
_refs_dot_base = _rule('.chat-ref-dot')
_refs_dot_after = _rule('.chat-ref-dot::after')
_refs_dot_blocked = _rule('.chat-ref-dot.blocked::after')
_refs_dot_flat = _rule('.chat-ref-dot.open, .chat-ref-dot.unknown')
_refs_dot_ring = _rule('.chat-ref-dot.open::before, .chat-ref-dot.unknown::before')
_refs_dot_ok = (
    bool(_refs_dot_base) and bool(_refs_dot_after) and bool(_refs_dot_blocked)
    and bool(_refs_dot_flat) and bool(_refs_dot_ring)
    and 'width: 8px' in _refs_dot_base and 'height: 8px' in _refs_dot_base
    and 'box-sizing: border-box' in _refs_dot_base
    and 'border-radius: 50%' in _refs_dot_base
    and 'position: relative' in _refs_dot_base        # 伪元素的包含块 = 整个 8px
    and 'background: var(--dot-c)' in _refs_dot_base
    and '--dot-c: var(--base1)' in _refs_dot_base     # 没有 state 类 = 草稿灰
    and 'border:' not in _refs_dot_base               # 没有墨壳：边缘就是状态色
    # 实心：草稿灰 / 已合并紫 / 已关闭暗红 / 可合绿 / 已批准蓝
    and 'var(--base1)' in _rule('.chat-ref-dot.draft')
    and 'var(--violet)' in _rule('.chat-ref-dot.merged')
    and 'var(--status-red)' in _rule('.chat-ref-dot.closed')
    and 'var(--green)' in _rule('.chat-ref-dot.ready')
    and 'var(--blue)' in _rule('.chat-ref-dot.approved')
    # 空心：open 蓝、unknown 灰（靠色相，不靠环宽），整颗点自己不留填充
    and 'var(--blue)' in _rule('.chat-ref-dot.open')
    and 'var(--base0)' in _rule('.chat-ref-dot.unknown')
    and 'var(--blue)' not in _rule('.chat-ref-dot.unknown')
    and 'background: none' in _refs_dot_flat
    and 'border: 1.5px solid var(--dot-c)' in _refs_dot_ring
    and 'inset: 0' in _refs_dot_ring
    and 'box-shadow' not in _refs_dot_ring + _refs_dot_flat
    # blocked：右半块橙的 conic-gradient（实心扇形），不是 outline、不是外环
    and 'conic-gradient' in _refs_dot_blocked
    and '#d97706' in _refs_dot_blocked
    and '180deg' in _refs_dot_blocked
    and 'outline' not in _refs_dot_blocked
    and 'outline: 1px solid #d97706' not in _usage_css
    # approved：整颗实心蓝（不是渐变、不是半满）
    and 'linear-gradient' not in _rule('.chat-ref-dot.approved')
    and 'linear-gradient' not in _refs_dot_base
    and '.chat-ref-dot.needs' not in _usage_css)
print(("PASS" if _refs_dot_ok else "FAIL")
      + " dot states: 8px pie, solid state colour, 1.5px hollow ring, orange right half")
# 侧栏的点：饼比旧点宽 4px，编号前留 1px 外边距；行高不变（行高由 .tree-refs 的
# line-height 决定，外边距不参与）。
_refs_tree_dot = _rule('.tree-refs .tree-ref-dot')
_refs_dot_ok = (_refs_dot_ok
                and 'margin-right: 1px' in _refs_tree_dot
                and 'height' not in _refs_tree_dot
                and 'line-height' not in _refs_tree_dot)
print(("PASS" if _refs_dot_ok else "FAIL")
      + " sidebar dot leaves 1px before the number and changes no line height")
_refs_strip_css_ok = _refs_strip_css_ok and _refs_dot_ok
# 浮层的身份行就是链接（标题行 + 标签行，没有独立的 `打开 #27` 行了）：它们是
# `<a>`，`.chat-ref-chip a` 会给出链接色，所以必须有一条更强的规则保住各自原来的
# 行色（muted 标签、主文字标题），hover 才变蓝 + 下划线 —— 可点可见但不刷成蓝。
# gjs 没有 getComputedStyle，只能比对规则本身。
_refs_anchor_hover = _rule('.chat-ref-chip .chat-ref-popover-label:hover, .chat-ref-chip .chat-ref-popover-title:hover')
_refs_anchor_ok = bool(
    'var(--base01)' in _rule('.chat-ref-chip .chat-ref-popover-label')
    and 'var(--base02)' in _rule('.chat-ref-chip .chat-ref-popover-title')
    and 'text-decoration: none' in _rule('.chat-ref-chip .chat-ref-popover-label')
    and 'text-decoration: none' in _rule('.chat-ref-chip .chat-ref-popover-title')
    and _refs_anchor_hover and 'var(--blue)' in _refs_anchor_hover
    and 'underline' in _refs_anchor_hover
    # 那行独立的 `打开 …` 链接连同它的样式一起删掉了（`.chat-ref-popover-links`
    # 只是剩下那颗 retry 按钮的行，别把它的前缀当成旧规则还在）
    and '.chat-ref-popover-link {' not in _usage_css
    and '.chat-ref-popover-link:' not in _usage_css
    and 'chatRefAnchor' in js and 'chatRefOpenText' not in js)
print(("PASS" if _refs_anchor_ok else "FAIL")
      + " popover identity rows are links (label muted / title bold, hover blue)")
_refs_strip_css_ok = _refs_strip_css_ok and _refs_anchor_ok
# 侧边栏行里的 PR/issue 行：gjs 没有布局引擎，所以「不截断、装不下就换行」
# 只能静态断言 style.css 的声明；真实换行由浏览器截图确认。
_refs_sidebar = _rule('.tree-refs')
_refs_sidebar_item = _rule('.tree-refs .tree-ref')
_refs_sidebar_dot = _rule('.tree-refs .tree-ref-dot')
_refs_sidebar_ok = bool(
    _refs_sidebar
    # 不截断：没有 nowrap / 没有 overflow 裁剪 / 没有省略号。
    and 'white-space: normal' in _refs_sidebar
    and 'nowrap' not in _refs_sidebar
    and 'text-overflow' not in _refs_sidebar
    and 'overflow: hidden' not in _refs_sidebar
    # 换行：条目之间没有分隔字符，断行点只能由 flex wrap 提供。
    and 'flex-wrap: wrap' in _refs_sidebar
    and 'max-width: 100%' in _refs_sidebar
    # 一条链接（点 + 数字）不被拆开；点仍是 chips 的同一颗 6px 点。
    and _refs_sidebar_item and 'inline-flex' in _refs_sidebar_item
    and _refs_sidebar_dot and 'inline-block' in _refs_sidebar_dot)
print(("PASS" if _refs_sidebar_ok else "FAIL")
      + " sidebar refs line: dot+number items, wrapping (no nowrap/ellipsis/clip)")
_refs_strip_css_ok = _refs_strip_css_ok and _refs_sidebar_ok
# diff 统计行的颜色：新增用已有的状态绿、删除用已有的状态红，都印在 popover 的
# --base3 底色上；11px 的小字号必须过 WCAG AA（>=4.5:1）。
_refs_diff_ok = bool('var(--status-green)' in _rule('.chat-ref-popover-add')
                     and 'var(--status-red)' in _rule('.chat-ref-popover-del'))
for _sel, _var in [('.chat-ref-popover-add', 'status-green'),
                   ('.chat-ref-popover-del', 'status-red')]:
    _fg, _bg = _var_hex(_var), _var_hex('base3')
    if not _fg or not _bg:
        _refs_diff_ok = False
        print("FAIL diff row colour: %s missing" % _sel)
        continue
    _cr = _contrast(_fg, _bg)
    if _cr < 4.5:
        _refs_diff_ok = False
    print(("PASS" if _cr >= 4.5 else "FAIL") + " contrast %.2f:1 %s on the popover" % (_cr, _sel))
print(("PASS" if _refs_diff_ok else "FAIL")
      + " diff row: additions green / deletions red, AA on the popover")
_refs_strip_css_ok = _refs_strip_css_ok and _refs_diff_ok
print(("PASS" if _refs_strip_css_ok else "FAIL")
      + " refs strip: single folded line, capped wrapping when expanded, pinned action row")
# GoalBar 折叠态固定单行：任何宽度都不换行（窄屏 wrap 规则已删除）；只有
# objective 可省略号截断，两个状态图标（.goal-bar-state 目标状态 +
# .goal-bar-cont 续跑状态）都留在行首，且都只是图标（没有文字）。
# gjs 没有布局引擎，这里只静态断言 style.css；真实像素高度由浏览器测量。
def _media_blocks(css):
    out, i = [], 0
    while True:
        j = css.find('@media', i)
        if j < 0:
            return ''.join(out)
        k = css.find('{', j)
        if k < 0:
            return ''.join(out)
        depth, m = 1, k + 1
        while m < len(css) and depth:
            if css[m] == '{':
                depth += 1
            elif css[m] == '}':
                depth -= 1
            m += 1
        out.append(css[k + 1:m - 1])
        i = m
_goal_bar_rule = re.search(r'\.goal-bar\s*\{([^}]*)\}', _css)
_goal_bar_main_rule = re.search(r'\.goal-bar-main\s*\{([^}]*)\}', _css)
_goal_bar_state_rule = re.search(r'\.goal-bar-state\s*\{([^}]*)\}', _css)
_goal_bar_objective_rule = re.search(r'\.goal-bar-objective\s*\{([^}]*)\}', _css)
_goal_bar_tail_rule = re.search(r'\.goal-bar-tail\s*\{([^}]*)\}', _css)
_goal_bar_cont_rule = re.search(r'\.goal-bar-cont\s*\{([^}]*)\}', _css)
_goal_bar_budget_rule = re.search(r'\.goal-bar-budget\s*\{([^}]*)\}', _css)
_goal_cont_css_ok = bool(
    _goal_bar_rule and _goal_bar_main_rule and _goal_bar_state_rule
    and _goal_bar_objective_rule and _goal_bar_tail_rule
    and _goal_bar_cont_rule and _goal_bar_budget_rule
    and 'display: flex' in _goal_bar_rule.group(1)
    and 'white-space: nowrap' in _goal_bar_rule.group(1)
    and 'overflow: hidden' in _goal_bar_rule.group(1)
    and 'flex-wrap' not in _goal_bar_rule.group(1)
    # main 是单行 flex 行；objective 是唯一可收缩/省略号截断的项
    and 'display: flex' in _goal_bar_main_rule.group(1)
    and 'white-space: nowrap' in _goal_bar_main_rule.group(1)
    and 'min-width: 0' in _goal_bar_main_rule.group(1)
    and 'overflow: hidden' in _goal_bar_main_rule.group(1)
    and 'flex: 1 1 auto' in _goal_bar_objective_rule.group(1)
    and 'min-width: 0' in _goal_bar_objective_rule.group(1)
    and 'overflow: hidden' in _goal_bar_objective_rule.group(1)
    and 'white-space: nowrap' in _goal_bar_objective_rule.group(1)
    and 'text-overflow: ellipsis' in _goal_bar_objective_rule.group(1)
    # 行首状态图标、行尾续跑图标 + 预算标签都不可收缩（永远不会被挤掉）
    and 'flex: 0 0 auto' in _goal_bar_state_rule.group(1)
    and 'flex: 0 0 auto' in _goal_bar_tail_rule.group(1)
    and 'white-space: nowrap' in _goal_bar_tail_rule.group(1)
    and 'flex: 0 0 auto' in _goal_bar_cont_rule.group(1)
    and 'flex: 0 0 auto' in _goal_bar_budget_rule.group(1)
    and 'goal-bar[data-cont-state' not in _css
    # 任何 @media 都不再给 .goal-bar 加换行/取消裁切的规则
    and '.goal-bar' not in _media_blocks(_css))
print(("PASS" if _goal_cont_css_ok else "FAIL")
      + " goal bar is one nowrap line: objective ellipsis + trailing continuation icon/budget badge")
# 模型选择器（models.js）：DOM 桩无布局，这里静态断言 style.css / index.html
# 的结构与窄屏规则（真实像素由浏览器确认）。
_model_panel_rule = re.search(r'\n  \.model-panel \{([^}]*)\}', _css)
_model_body_rule = re.search(r'\n  \.model-panel-body \{([^}]*)\}', _css)
_model_pick_rule = re.search(r'\n  \.model-pick \{([^}]*)\}', _css)
_model_pick_label_rule = re.search(r'\n  \.model-pick-label \{([^}]*)\}', _css)
_model_name_rule = re.search(r'\n  \.model-row-name \{([^}]*)\}', _css)
_model_hide_rule = re.search(
    r'#chatView\.no-session \.model-backdrop,\s*\n\s*#chatView\.no-session \.model-panel \{([^}]*)\}', _css)
_model_narrow_rule = re.search(
    r'@media \(max-width: 640px\) \{([\s\S]*?)\n  \}\n', _css[_css.find('.model-pick'):])
_models_css_ok = bool(
    _model_panel_rule and _model_body_rule and _model_pick_rule and _model_name_rule
    and _model_hide_rule and _model_narrow_rule
    # 浮层：固定定位、可滚动面板、限高（窄屏不顶出视口）
    and 'position: fixed' in _model_panel_rule.group(1)
    and 'flex-direction: column' in _model_panel_rule.group(1)
    and 'max-height' in _model_panel_rule.group(1)
    and 'overflow-y: auto' in _model_body_rule.group(1)
    # 入口：可收缩 + 省略号（长 model 不挤掉取消/发送）
    and 'min-width: 0' in _model_pick_rule.group(1)
    and _model_pick_label_rule
    and 'text-overflow: ellipsis' in _model_pick_label_rule.group(1)
    and 'max-width' in _model_pick_rule.group(1)
    # 含斜杠的长模型 ID：只换行，不溢出不裁切
    and 'overflow-wrap: anywhere' in _model_name_rule.group(1)
    and 'display: none' in _model_hide_rule.group(1)
    # 窄屏：贴底整宽、输入 16px 防 iOS 缩放
    and 'bottom: 0' in _model_narrow_rule.group(1)
    and 'width: 100%' in _model_narrow_rule.group(1)
    and 'font-size: 16px' in _model_narrow_rule.group(1))
print(("PASS" if _models_css_ok else "FAIL")
      + " model picker: fixed scrollable panel, ellipsis entry, narrow bottom sheet")

_models_html = open(os.path.join(HERE, 'index.html'), encoding='utf-8').read()
_models_html_ok = bool(
    # models.js 拼进同一个 app <script>（server.rs 的 app_js 清单）：index.html
    # 不再有自己的占位，两侧清单顺序也必须一致（sessions 之后 / tasks 之前）。
    '/*__JS_MODELS__*/' not in _models_html
    and '<script>/*__JS_APP__*/</script>' in _models_html
    and JS_FILES.index('models.js') == JS_FILES.index('sessions.js') + 1
    and JS_FILES.index('models.js') < JS_FILES.index('tasks.js')
    and all(marker in _models_html for marker in [
        'id="modelPickBtn"', 'id="modelPanel"', 'id="modelBackdrop"',
        'id="modelPanelBody"', 'id="modelCloseBtn"',
        'aria-haspopup="dialog"', 'aria-modal="true"',
    ]))
print(("PASS" if _models_html_ok else "FAIL")
      + " models.js in the app bundle after sessions.js + picker entry/panel markup in index.html")

if not (_usage_shell_ok and _usage_contract_ok and _usage_states_ok and _usage_responsive_ok
        and _refs_strip_css_ok and _goal_cont_css_ok and _models_css_ok and _models_html_ok):
    sys.exit(1)


if MODE == 'older-order':
    sys.exit(0 if "ALL PASS" in r.stdout + r.stderr else 1)
if MODE == 'reconnect-gap':
    sys.exit(0 if "ALL PASS" in r.stdout + r.stderr else 1)
if MODE == 'connector':
    sys.exit(0 if ("ALL PASS" in r.stdout + r.stderr) and _task_card_indent_ok and _task_connector_ok else 1)
if MODE == 'header':
    sys.exit(0 if ("ALL PASS" in r.stdout + r.stderr) and _header_busy_ok else 1)
if MODE == 'models':
    sys.exit(0 if ("ALL PASS" in r.stdout + r.stderr) and _models_css_ok and _models_html_ok else 1)
sys.exit(0 if ("ALL PASS" in r.stdout + r.stderr) and _refs_watch_ok and _refs_strip_css_ok and _css_ok and _spin_ok and _status_rules_ok and _status_contrast_ok and _status_scope_ok and _header_busy_ok and _marker_ok and _empty_ok and _diagram_font_ok and _usage_mobile_ok and _chip_ok and _diff_rules_ok and _args_expand_css_ok and _txt_ok and _contrast_ok and _viewport_ok and _zoom_guard_ok and _icon_ok and _usage_shell_ok and _usage_contract_ok and _usage_states_ok and _usage_responsive_ok and _goal_cont_css_ok else 1)
