/* =============================================================================
 * render.js — 消息渲染：marked 配置 + renderMarkdown、长文本预览展开
 * （maybeTruncateEl）、消息/思考/工具卡片/notice/错误/压缩线渲染、增量
 * 累积（newAccumulator/freezeAssistant/reattachInFlight）、历史全量渲染
 * （renderEntry/renderMessage/renderEntries）、消息上限 pruneMessages、
 * 状态/用量展示（applyStatus/applyUsage）。
 * 依赖 app.js（state/els/escapeHtml/el/truncate/shortId/LONG_TEXT_THRESHOLD
 * 等）；被 sessions.js/tasks.js/sse.js 调用。
 * =============================================================================*/

/* 展开/收起统一模板（所有「展开全文」按钮的唯一创建入口）：
   创建 .expand-toggle 按钮，文案「展开全文（label）」或「展开全文」，
   设 _target=container（事件委托精确定位），追加到 container 末尾。
   调用方须先把 full 内容（.expand-full / .diff-full）append 进 container，
   再调用本函数——这样 DOM 顺序为 preview → full → btn：
   - 折叠态：full display:none 不占位，按钮视觉紧跟截断标记（preview / diff-more）
   - 展开态：full 显示，按钮自然落在全文末尾（阅读流终点可收起），不在全文头部
   事件委托（sse.js）按 .expand-toggle class + _target 定位，DOM 顺序无关。 */
function attachExpandToggle(container, label) {
  const btn = el("button", "expand-toggle", "展开全文" + (label ? "（" + label + "）" : ""));
  btn.type = "button";
  btn._target = container;
  container.appendChild(btn);
  return btn;
}

/* 长内容「预览 + 展开全文」辅助（Solarized Light 一致，文本可选中复制）：
   内容 ≤ threshold 直出（不增加任何交互成本）；超过则渲染截断预览 +
   「展开全文」按钮（箭头由 CSS ::after 绘制），完整文本以隐藏 span 常驻 DOM（display:none），
   点击按钮原地切换（展开显示全文 / 收起回预览，按钮文案随之切换）。
   完整文本常驻是为了 innerHTML 快照往返（会话缓存恢复、resync 离屏
   替换）后仍能展开——按钮监听走消息容器事件委托，快照重建后依然可点；
   代价是长内容在 DOM 里多一份文本。调用方传 pre（工具参数/结果、notice
   长文本等），保持 pre 语义：文本可选中复制。 */
function maybeTruncateEl(container, text, threshold, footerEl, label) {
  const s = String(text == null ? "" : text);
  const n = (threshold > 0) ? threshold : LONG_TEXT_THRESHOLD;
  if (s.length <= n) { container.textContent = s; return container; }
  container.textContent = "";
  container.classList.add("expandable", "expand-copy");
  const preview = el("span", "expand-preview", s.slice(0, n) + "\n… ");
  const full = el("span", "expand-full", s);
  container.append(preview, full);
  // 展开按钮：统一模板，追加到 container 末尾（full 之后）
  const btn = attachExpandToggle(container, label);
  // 「复制全文」图标按钮（.copy-toggle.icon-btn，SVG 双矩形图标）：CSS
  // .expandable.expand-copy 把它绝对定位到正文右上角（与文件工具 diff 的
  // .diff-copy 同形态），展开按钮不再与其并排。title/aria-label 标注用途，
  // 复制反馈由 copyTextToClipboard 改 title/aria + class 变色（成功绿/失败红）。
  // _srcText 存未截断原文，事件委托直接复制；_target 与展开按钮同机制。
  // 注意不能用 _text：El/textContent 内部用它做文本后备存储，会被原文
  // 覆盖掉按钮标签。innerHTML 快照往返后 expando（_srcText/_target）丢失，
  // 委托回退到常驻 DOM 的 .expand-full 取全文（随快照序列化）。
  const copy = el("button", "copy-toggle icon-btn");
  copy.innerHTML = copySvg();
  copy.type = "button";
  copy.title = "复制全文";
  copy.setAttribute("aria-label", "复制全文");
  copy._target = container;
  copy._srcText = s;
  container.appendChild(copy);
  if (footerEl) {
    footerEl.appendChild(btn);
    footerEl.appendChild(copy);
  }
  return container;
}
/* 「复制全文」剪贴板写入：navigator.clipboard.writeText（https/现代浏览器）
   优先；失败或不可用回退 document.execCommand("copy")（临时 textarea，兼容
   非 https 上下文与老浏览器）。成功按钮短暂显示「已复制」、失败显示
   「复制失败」，1.2s 后还原。图标按钮（.icon-btn 无文字标签）改为
   title/aria-label 反馈 + 加 class 变色。纯前端，不依赖后端。 */
function copyTextToClipboard(text, btn) {
  const isIcon = btn && btn.classList && btn.classList.contains("icon-btn");
  // 图标按钮无文字标签：记录各自默认 title/aria-label（diff 结果「复制结果」/
  // 长文本「复制全文」），1.2s 后还原，避免硬编码单一文案
  const origTitle = isIcon ? (btn.title || "") : "";
  const origAria = isIcon ? (btn.getAttribute("aria-label") || "") : "";
  const restore = () => {
    try {
      setTimeout(() => {
        if (!btn) return;
        if (isIcon) {
          // 图标按钮：撤变色 class + 恢复默认提示（与 pin/archive 按钮同机制）
          btn.classList.remove("copied", "copy-err");
          btn.title = origTitle;
          btn.setAttribute("aria-label", origAria);
        } else {
          btn.textContent = "复制全文";
        }
      }, 1200);
    }
    catch (e) { /* 无计时器环境（harness）：不还原也不报错 */ }
  };
  const show = (ok) => {
    if (!btn) return;
    if (isIcon) {
      // 成功绿（copied）/失败红（copy-err）变色 + title/aria 读屏反馈
      btn.classList.toggle("copied", ok);
      btn.classList.toggle("copy-err", !ok);
      btn.title = ok ? "已复制" : "复制失败";
      btn.setAttribute("aria-label", btn.title);
    } else {
      btn.textContent = ok ? "已复制" : "复制失败";
    }
    restore();
  };
  const fallback = () => show(fallbackCopyText(text));
  if (navigator.clipboard && typeof navigator.clipboard.writeText === "function") {
    try {
      const p = navigator.clipboard.writeText(text);
      if (p && typeof p.then === "function") p.then(() => show(true), fallback);
      else show(true);   // 同步返回（罕见实现）：视为成功
    } catch (e) { fallback(); }
  } else {
    fallback();
  }
}
/* execCommand 兜底：临时 textarea（fixed + 透明，不引起页面跳动），选中后
   document.execCommand("copy")；成功返回 true，任何一步异常（无 body / 无
   execCommand / 权限拒绝）都返回 false → 按钮显示「复制失败」。 */
function fallbackCopyText(text) {
  let ta = null;
  try {
    ta = document.createElement("textarea");
    ta.value = text;
    ta.setAttribute("readonly", "");
    ta.style.position = "fixed";
    ta.style.opacity = "0";
    (document.body || document.documentElement).appendChild(ta);
    ta.focus();
    ta.select();
    return typeof document.execCommand === "function" && document.execCommand("copy");
  } catch (e) {
    return false;
  } finally {
    if (ta) { try { ta.remove(); } catch (e) { /* ignore */ } }
  }
}
/* =====================================================================
 * 文件工具差异化渲染：edit_file → -/+ 两段 diff、read_file → 行号+内容
 * 视图、write_file → 全新增单侧 diff。解析逻辑平移自 TUI
 * （tui/keys.rs parse_edit_arguments / parse_edited_line；渲染镜像
 * tui/state.rs push_diff_side 的 30 行/侧截断 + "… (N more lines)"）。
 * 行号列灰底右对齐、删除红/新增绿，样式在 style.css .tool-card 区。
 * 三路径统一交互：截断时「展开全文（内容）」按钮（attachDiffExpand，
 * expand-toggle 委托）+ 结果末尾「复制结果」按钮（attachResultCopy，
 * 右上角绝对定位，复制结果原文）。
 * ===================================================================*/
const DIFF_LINE_LIMIT = 30;      // 镜像 TUI push_diff_side 的每侧截断行数
const DELEGATE_COLLAPSE_THRESHOLD = 200;  // delegate 完成答案超过该字符数时默认折叠

/* "file edited (line N)" → N（TUI parse_edited_line 的 JS 版）；解析失败返回
   null（调用方按「不编号」处理，镜像 TUI 的 start.unwrap_or(0) + 空 label） */
function parseEditedLine(content) {
  const m = /^file edited \(line (\d+)\)$/.exec(String(content == null ? "" : content).trim());
  return m ? parseInt(m[1], 10) : null;
}

/* edit_file arguments（原始 JSON 字符串）→ {path, old, new}（TUI
   parse_edit_arguments 的 JS 版）；非 edit_file / 解析失败返回 null */
function parseEditArguments(args) {
  let v;
  try { v = JSON.parse(String(args)); } catch (e) { return null; }
  if (!v || typeof v !== "object") return null;
  const { path, old: oldText, new: newText } = v;
  if (typeof path !== "string" || typeof oldText !== "string" || typeof newText !== "string") return null;
  return { path, old: oldText, new: newText };
}

/* buildToolCard 时解析文件工具参数缓存到卡片 expando；innerHTML 快照往返
   （缓存恢复 / resync 离屏替换）后 expando 丢失，优先从 data-tool-args
   （原始参数，属性随快照序列化）重解析；再回退旧 .tool-args 的完整 JSON
   （展开态取 .expand-full 全文，直出取 textContent——兼容旧版本缓存快照，
   其 .tool-args 仍是 pretty JSON；新紧凑渲染不是 JSON，解析失败返回 null） */
function cardArgs(card) {
  if (card._toolArgs) return card._toolArgs;
  const raw = card.getAttribute("data-tool-args");
  if (raw != null) {
    try {
      const v = JSON.parse(raw);
      if (v && typeof v === "object") return v;
    } catch (e) { /* 落到旧 .tool-args 解析 */ }
  }
  const pre = card.querySelector(".tool-args");
  if (!pre) return null;
  const full = pre.querySelector(".expand-full");
  const text = full ? full.textContent : pre.textContent;
  try { return JSON.parse(text); } catch (e) { return null; }
}

/* 同上：expando 丢失后从 .tool-name 取工具名 */
function cardToolName(card) {
  if (card._toolName) return card._toolName;
  const nm = card.querySelector(".tool-name");
  return nm ? nm.textContent : "";
}

/* diff 文本 → 行数组（镜像 Rust str::lines()：结尾单个空段丢弃）。
   diffSideRows 与各 render*Diff 共用，保证预览/全文行切分一致。 */
function diffLines(text) {
  const lines = String(text == null ? "" : text).split("\n");
  if (lines.length > 1 && lines[lines.length - 1] === "") lines.pop();
  return lines;
}

/* 单行 diff 行：[符号][行号][内容]。sign 空串 → 无符号列（read_file 视图）；
   lineNo null → 无行号列（页脚行 / TUI 解析失败路径）。sign 决定行的
   diff-add / diff-del 底色类（+ 绿 / - 红） */
function diffRow(sign, lineNo, text, extraCls) {
  const kind = sign === "+" ? " diff-add" : (sign === "−" || sign === "-" ? " diff-del" : "");
  const row = el("div", "diff-row" + kind + (extraCls ? " " + extraCls : ""));
  if (sign) row.appendChild(el("span", "diff-sign", sign + " "));
  if (lineNo != null) row.appendChild(el("span", "diff-ln", String(lineNo)));
  const tx = el("span", "diff-text");
  tx.textContent = text;   // 原样保留（行内空白/尾随空格），CSS pre-wrap 呈现
  row.appendChild(tx);
  return row;
}

/* 单侧 diff 行序列（镜像 TUI push_diff_side）：最多 30 行，超出的行数用
   "… (N more lines)" 标记（带同侧符号）。startLine null → 行不编号 */
function diffSideRows(text, sign, startLine) {
  const rows = [];
  const s = String(text == null ? "" : text);
  if (s === "") return rows;   // 空 old/new/content：不生成空红/绿 diff 行（纯新增/纯删除）
  const lines = diffLines(s);
  const shown = Math.min(lines.length, DIFF_LINE_LIMIT);
  for (let i = 0; i < shown; i++) {
    rows.push(diffRow(sign, startLine != null ? startLine + i : null, lines[i]));
  }
  const remaining = lines.length - shown;
  if (remaining > 0) rows.push(el("div", "diff-more", sign + "… (" + remaining + " more lines)"));
  return rows;
}

/* 复制图标 SVG：经典双矩形（后板 + 前纸），fill 继承 currentColor
   （与 pinSvg/archiveSvg 同款 16px innerHTML 字符串，状态色经 class 切换）。 */
function copySvg() {
  return '<svg class="copy-icon" viewBox="0 0 24 24" width="16" height="16" ' +
    'aria-hidden="true" focusable="false" fill="currentColor">' +
    '<path d="M9 3a2 2 0 0 0-2 2v1H6a2 2 0 0 0-2 2v11a2 2 0 0 0 2 2h8a2 2 0 0 0 2-2v-1h1a2 2 0 0 0 2-2V8a2 2 0 0 0-2-2h-1V5a2 2 0 0 0-2-2H9Zm0 2h3v1H9V5Zm-3 3h8v11H6V8Z"/>' +
    '</svg>';
}

/* 文件工具结果统一控件：read_file / edit_file / write_file 结果末尾追加
   「复制结果」图标按钮。按钮绝对定位到结果区右上角（.diff-copy 留出
   padding-top，与 maybeTruncateEl 的 .expand-copy 按钮组同款控件风格），
   复制正文即结果原始文本（content，结构化 diff 的无损原文；_srcText 在
   快照往返后丢失，事件委托回退到 .expand-full 隐藏的原文 span 取文本）。
   无论结果长短都有按钮：文件内容复制是常用操作，不再依赖文本长度触发。
   图标按钮（无文字）：title/aria-label 标注用途；复制反馈由
   copyTextToClipboard 改 title/aria-label + 加 class 变色（成功绿/失败红）。 */
function attachResultCopy(resEl, content) {
  resEl.classList.add("diff-copy");
  const copy = el("button", "copy-toggle icon-btn");
  copy.innerHTML = copySvg();
  copy.type = "button";
  copy.title = "复制结果";
  copy.setAttribute("aria-label", "复制结果");
  copy._target = resEl;
  copy._srcText = content;
  resEl.appendChild(copy);
  // 原文隐藏 span：快照往返后委托回退取全文（与 maybeTruncateEl 同机制）
  resEl.appendChild(el("span", "expand-full", content));
}

/* diff 截断展开统一控件（read/edit/write 共用）：预览区之后追加
   .diff-full 全文区（剩余行），再经统一模板（attachExpandToggle）追加
   「展开全文（label）」按钮到容器末尾。容器标 .expandable（不含 .expanded）。
   点击走消息容器事件委托（expand-toggle class 委托，与 maybeTruncateEl 同机制）；
   .diff-full 常驻 DOM，innerHTML 快照往返后仍可展开。
   DOM 顺序：preview/diff-more → diff-full → expand-toggle（按钮在全文末尾，
   折叠态因 diff-full display:none 按钮视觉紧跟截断标记）。与右上角
   「复制结果」按钮位置区分（展开是内容导航，复制是操作）。 */
function attachDiffExpand(resEl, label, fullRows) {
  if (!fullRows.length) return;   // 未截断：无需展开
  resEl.classList.add("expandable");
  const full = el("div", "diff-full");
  for (const r of fullRows) full.appendChild(r);
  resEl.appendChild(full);
  attachExpandToggle(resEl, label);
}

/* edit_file 结果："file edited (line N)" → 行号 N 起，- 红 / + 绿 两段 diff
   （旧内容在上、新内容在下，镜像 TUI push_tool_result 的顺序）。
   单侧超 DIFF_LINE_LIMIT 行时：两侧预览 + 截断标记 + 一个「展开全文（内容）」
   按钮（展开后两侧全文同时显示）；末尾加「复制结果」（复制两侧原文拼接）。
   短 diff（两侧均 ≤30 行）：无展开按钮，仅「复制结果」。 */
/* 视口内行数上限：折叠态高度帽 14em ÷ 约 1.4em/行 ≈ 9 行可视。
   超过此行数的 diff 走预览+展开，让「展开」真正改变可视高度；
   ≤9 行的短 diff 直出（14em 帽内完整可见，无交互成本）。 */
const DIFF_VIEW_LINES = 9;

function renderEditDiff(resEl, args, content) {
  const line = parseEditedLine(content);
  resEl.classList.add("tool-diff");
  resEl.appendChild(el("div", "diff-head",
    "file edited" + (line != null ? " (line " + line + ")" : "")));
  // 空 old/new 与 diffSideRows 同语义：视为 0 行（diffLines("") 会返回 [""]，
  // 不特判则空侧渲染出幻影行，并抢占/污染预览截断行数与标记数字）
  const oldLines = args.old === "" ? [] : diffLines(args.old);
  const newLines = args.new === "" ? [] : diffLines(args.new);
  const totalRows = oldLines.length + newLines.length;
  if (totalRows <= DIFF_VIEW_LINES) {   // 短 diff：帽内完整可见，直出
    for (const r of diffSideRows(args.old, "−", line)) resEl.appendChild(r);
    for (const r of diffSideRows(args.new, "+", line)) resEl.appendChild(r);
    attachResultCopy(resEl, args.old + "\n" + args.new);   // 复制 = 旧+新原文
    return;
  }
  // 超过可视行数：预览（两侧合计前 DIFF_VIEW_LINES 行）+ 展开全文。
  // 预览按旧内容优先截断，剩余额度给新内容（镜像 TUI 旧上/新下顺序）。
  const oldShown = Math.min(oldLines.length, DIFF_VIEW_LINES);
  const newShown = Math.min(newLines.length, Math.max(0, DIFF_VIEW_LINES - oldShown));
  for (let i = 0; i < oldShown; i++)
    resEl.appendChild(diffRow("−", line != null ? line + i : null, oldLines[i]));
  if (oldLines.length > oldShown)
    resEl.appendChild(el("div", "diff-more", "−… (" + (oldLines.length - oldShown) + " more lines)"));
  for (let i = 0; i < newShown; i++)
    resEl.appendChild(diffRow("+", line != null ? line + i : null, newLines[i]));
  if (newLines.length > newShown)
    resEl.appendChild(el("div", "diff-more", "+… (" + (newLines.length - newShown) + " more lines)"));
  const full = [];
  for (let i = oldShown; i < oldLines.length; i++)
    full.push(diffRow("−", line != null ? line + i : null, oldLines[i]));
  for (let i = newShown; i < newLines.length; i++)
    full.push(diffRow("+", line != null ? line + i : null, newLines[i]));
  attachDiffExpand(resEl, "内容", full);
  attachResultCopy(resEl, args.old + "\n" + args.new);
}

/* write_file 结果："file written" 确认行 + 全新增（+ 绿）单侧 diff。
   新文件内容即全部行，行号从 1 起；覆盖写时旧内容前端不可得，纯新增
   视图即是诚实呈现（后端旧内容 marker 属后续项，不做）。
   超 DIFF_LINE_LIMIT 行时预览 + 截断 + 「展开全文（内容）」+ 剩余行全文区；
   末尾加「复制结果」（复制写入的完整内容）。 */
function renderWriteDiff(resEl, args, content) {
  resEl.classList.add("tool-diff");
  resEl.appendChild(el("div", "diff-head", content || "file written"));
  // 空 content：与 diffSideRows 同语义，不生成任何行（diffLines("") 会返回 [""]，
  // 不特判会渲染出 1 个空 add row，并因 1 > 0 误走截断分支生成 diff-more/expand）
  const lines = args.content === "" ? [] : diffLines(args.content);
  const shown = Math.min(lines.length, DIFF_VIEW_LINES);
  for (let i = 0; i < shown; i++)
    resEl.appendChild(diffRow("+", 1 + i, lines[i]));
  if (lines.length > shown) {
    resEl.appendChild(el("div", "diff-more", "+… (" + (lines.length - shown) + " more lines)"));
    const full = [];
    for (let i = shown; i < lines.length; i++)
      full.push(diffRow("+", 1 + i, lines[i]));
    attachDiffExpand(resEl, "内容", full);
  }
  attachResultCopy(resEl, args.content);
}

/* read_file 结果 → 行号 + 内容逐行视图：行号 = args.offset（默认 1）+ 行下标；
   页脚 "[showing lines X-Y of Z; ...]" 行原样显示但不编号；纯状态输出
   （[empty file] / [offset ... past end ...]）不做行号，走普通截断。
   超过 DIFF_LINE_LIMIT 行时预览 + "… (N more lines)" + 展开全文（复用
   expand-toggle 事件委托；全文常驻 .diff-full，快照往返后仍可展开）。
   末尾加「复制结果」（复制完整结果文本，含页脚）。 */
const READ_STATUS_RE = /^\[(empty file|offset \d+ is past end of file \(\d+ lines\))\]$/;
const READ_FOOTER_RE = /^\[showing lines \d+-\d+ of \d+[^\]]*\]$/;
function renderFileView(resEl, args, content) {
  const s = String(content == null ? "" : content);
  if (s === "") {   // 空内容与后端 "[empty file]" 语义一致：状态输出，不生成空行号行
    maybeTruncateEl(resEl, "[empty file]", LONG_TEXT_THRESHOLD, null);
    return;
  }
  if (READ_STATUS_RE.test(s.trim())) {          // 状态输出不是文件行：不编号
    maybeTruncateEl(resEl, s, LONG_TEXT_THRESHOLD, null);
    return;
  }
  const offset = Math.max(1, parseInt(args && args.offset, 10) || 1);
  const lines = diffLines(s);
  const rows = [];
  for (let i = 0; i < lines.length; i++) {
    const isFooter = READ_FOOTER_RE.test(lines[i].trim());
    rows.push(diffRow("", isFooter ? null : offset + i, lines[i], isFooter ? "diff-footer" : null));
  }
  resEl.classList.add("tool-diff");
  if (rows.length <= DIFF_VIEW_LINES) {
    for (const r of rows) resEl.appendChild(r);
    attachResultCopy(resEl, s);
    return;
  }
  for (const r of rows.slice(0, DIFF_VIEW_LINES)) resEl.appendChild(r);
  resEl.appendChild(el("div", "diff-more", "… (" + (rows.length - DIFF_VIEW_LINES) + " more lines)"));
  attachDiffExpand(resEl, "内容", rows.slice(DIFF_VIEW_LINES));
  attachResultCopy(resEl, s);
}

/* 文件工具结果渲染入口：edit_file → diff、read_file → 行号视图、write_file →
   单侧新增；参数/结果格式不符时退回普通文本截断。isError 由调用方排除。
   渲染前清空结果容器：pending 期间的 "等待结果…" 占位文本（maybeTruncateEl
   写入的 textContent）与可能残留的展开态不能混进结构化 diff 内容。 */
function renderFileToolResult(resEl, name, args, content) {
  resEl.textContent = "";
  resEl.classList.remove("expandable", "expanded");
  if (name === "edit_file" && args && typeof args.old === "string" && typeof args.new === "string") {
    renderEditDiff(resEl, args, content);
    return;
  }
  if (name === "read_file" && args) {
    renderFileView(resEl, args, content);
    return;
  }
  if (name === "write_file" && args && typeof args.content === "string") {
    renderWriteDiff(resEl, args, content);
    return;
  }
  maybeTruncateEl(resEl, content || "(无输出)", LONG_TEXT_THRESHOLD, null);
}
/* =====================================================================
 * 统一工具结果渲染入口（renderToolResult）+ 统一工具参数渲染
 * （renderToolArgs）：live（appendToolResult）与 history（renderMessage
 * 的 m.Tool 分支）共用同一套按工具分派的渲染，保证两种路径行为一致。
 * 设计约束：不做 renderer 框架，只有普通函数；所有用户内容走 textContent
 * （防 XSS），格式不匹配时安全回退原文（不丢信息）；不改后端工具协议。
 * ===================================================================*/
/* 普通文本结果（含错误）：短直出，长可展开。err 底色由调用方加 .err */
function renderPlainResult(resEl, content, emptyText) {
  resEl.textContent = "";
  resEl.classList.remove("expandable", "expanded");
  maybeTruncateEl(resEl, content || emptyText, LONG_TEXT_THRESHOLD, null);
}

/* web_search 结果：直接 markdown 化（renderMarkdown 自带转义 + 安全链接白名单，
   不做 Exa 结果结构解析）。容器在 buildToolCard 已是 div（.tool-markdown）。 */
function renderSearchResult(resEl, content) {
  resEl.classList.add("tool-markdown");
  resEl.innerHTML = renderMarkdown(String(content == null ? "" : content));
}

/* delegate 结果：
   - 后台启动回执 "started background task N: label\nsubagent session: sub-…" →
     「后台运行 任务 #N label」+ 「子代理会话 sub-…」
   - 同步完成 "subagent session: sub-…\n<答案>" → 「子代理会话 sub-…」+ 答案 markdown
   - 不匹配回退原文（错误正文由 isError 分支走 renderPlainResult，保持完整可复制）。
   长答案（>DELEGATE_COLLAPSE_THRESHOLD）默认折叠进 details.delegate-collapse
   （与 appendBackgroundCompletion 的 delegate 完成 notice 同一折叠形态）：
   markdown 答案整体隐藏、summary 「查看完整答案（N 字符）」点击展开；
   短答案直接显示，避免「已完成」这类短回复也要点开。 */
function renderDelegateResult(resEl, content) {
  const s = String(content == null ? "" : content);
  const bg = /^started background task (\d+): ([^\n]*)\nsubagent session: ([^\n]+)$/.exec(s);
  if (bg) {
    resEl.classList.add("delegate-result");
    const wrap = el("div", "delegate-result-wrap");
    const line = el("div", "delegate-bg-line");
    line.appendChild(el("span", "delegate-chip", "后台运行"));
    line.appendChild(el("span", "delegate-label",
      "任务 #" + bg[1] + (bg[2] ? " " + bg[2] : "")));
    wrap.appendChild(line);
    wrap.appendChild(el("div", "delegate-session", "子代理会话 " + bg[3]));
    resEl.appendChild(wrap);
    return;
  }
  const done = /^subagent session: ([^\n]+)\n?([\s\S]*)$/.exec(s);
  if (done) {
    resEl.classList.add("delegate-result");
    const wrap = el("div", "delegate-result-wrap");
    wrap.appendChild(el("div", "delegate-session", "子代理会话 " + done[1]));
    if (done[2]) {
      const md = el("div", "tool-markdown");
      md.innerHTML = renderMarkdown(done[2]);
      if (done[2].length <= DELEGATE_COLLAPSE_THRESHOLD) {
        wrap.appendChild(md);
      } else {
        const det = el("details", "delegate-collapse");
        det.open = false;                     // 默认折叠
        det.append(el("summary", "", "查看完整答案（" + done[2].length + " 字符）"), md);
        wrap.appendChild(det);
      }
    }
    resEl.appendChild(wrap);
    return;
  }
  maybeTruncateEl(resEl, s || "(无输出)", LONG_TEXT_THRESHOLD, null);
}

/* get_background_tasks 结果：
   - "No background tasks running." → 空状态「当前没有后台任务」
   - 否则首行标题 + 每行 "#N: desc" 拆成 id/描述行
   - 不匹配回退原文 */
const BG_EMPTY_RE = /^No background tasks running\.$/;
const BG_LINE_RE = /^#(\d+):\s*(.*)$/;
function renderBackgroundTaskList(resEl, content) {
  const s = String(content == null ? "" : content);
  if (s.trim() === "") {   // 空内容：格式不符，回退原文占位
    maybeTruncateEl(resEl, s || "(无输出)", LONG_TEXT_THRESHOLD, null);
    return;
  }
  if (BG_EMPTY_RE.test(s.trim())) {
    resEl.appendChild(el("div", "task-empty", "当前没有后台任务"));
    return;
  }
  const lines = s.split("\n");
  let ok = lines.length >= 1;
  for (let i = 1; i < lines.length; i++) {
    if (!BG_LINE_RE.test(lines[i])) { ok = false; break; }
  }
  if (!ok) { maybeTruncateEl(resEl, s || "(无输出)", LONG_TEXT_THRESHOLD, null); return; }
  resEl.classList.add("task-snapshot");
  const wrap = el("div", "task-snapshot-wrap");
  wrap.appendChild(el("div", "task-snapshot-head", lines[0]));
  for (let i = 1; i < lines.length; i++) {
    const m = BG_LINE_RE.exec(lines[i]);
    if (!m) continue;   // 空行等：跳过不渲染（结构校验已通过）
    const row = el("div", "task-snapshot-row");
    row.appendChild(el("span", "task-snapshot-id", "#" + m[1]));
    row.appendChild(el("span", "task-snapshot-desc", m[2]));
    wrap.appendChild(row);
  }
  resEl.appendChild(wrap);
}

/* read_image 结果：文字 receipt 保持原有可展开/复制渲染，图片作为独立兄弟节点追加，
   避免长文本预览/复制结构影响图片可见性；带图结果移除外层结果高度帽。 */
function renderImageReceipt(resEl, content, images) {
  if (!images || !images.some(image => image && image.hash)) {
    renderPlainResult(resEl, String(content == null ? "" : content), "(无输出)");
    return;
  }
  resEl.textContent = "";
  resEl.classList.remove("expandable", "expanded");
  const receipt = el("pre", "tool-image-receipt");
  renderPlainResult(receipt, String(content == null ? "" : content), "(无输出)");
  resEl.appendChild(receipt);
  if (appendImagesToTarget(resEl, images)) resEl.classList.add("tool-image");
}

/* 统一结果入口：isError → 纯文本（保持完整可复制）；否则按工具名分派。
   args 只对文件工具传入（diff 渲染需要）；其余工具结果渲染只依赖 content。 */
function renderToolResult(resEl, name, args, content, isError, images) {
  resEl.textContent = "";
  resEl.classList.remove("expandable", "expanded");
  if (isError) { renderPlainResult(resEl, content, "(无错误信息)"); return; }
  switch (name) {
    case "read_file":
    case "write_file":
    case "edit_file":
      renderFileToolResult(resEl, name, args, content);
      return;
    case "web_search":
      renderSearchResult(resEl, content);
      return;
    case "delegate":
      renderDelegateResult(resEl, content);
      return;
    case "get_background_tasks":
      renderBackgroundTaskList(resEl, content);
      return;
    case "read_image":
      renderImageReceipt(resEl, content, images);
      return;
    default:
      renderPlainResult(resEl, content, "(无输出)");
  }
}
/* =====================================================================
 * 统一工具参数渲染（renderToolArgs）：返回三种值——
 *   El（结构化紧凑渲染，buildToolCard append 进 .tool-args）
 *   string（原文回退 / MCP 未知工具 pretty JSON，buildToolCard 走
 *           maybeTruncateEl 保持长参数可展开）
 *   null（无参数工具：隐藏参数区，如 get_background_tasks）
 * 所有用户内容一律 textContent，不拼未转义 HTML。
 * ===================================================================*/
/* 文件工具 read_file：📄 path + 可选 chips（offset/limit） */
function renderReadFileArgs(parsed, rawText) {
  if (!parsed || typeof parsed !== "object" || typeof parsed.path !== "string") return rawText;
  const row = el("div", "tool-args-compact");
  row.appendChild(el("span", "tool-primary", "📄 " + parsed.path));
  if (parsed.offset != null) row.appendChild(el("span", "tool-chip", "offset " + parsed.offset));
  if (parsed.limit != null) row.appendChild(el("span", "tool-chip", "limit " + parsed.limit));
  return row;
}

/* write_file：✎ path + N 行 + N 字符（完整 content 不显示在参数区，结果 diff 已展示） */
function renderWriteFileArgs(parsed, rawText) {
  if (!parsed || typeof parsed !== "object" || typeof parsed.path !== "string"
      || typeof parsed.content !== "string") return rawText;
  const row = el("div", "tool-args-compact");
  row.appendChild(el("span", "tool-primary", "✎ " + parsed.path));
  row.appendChild(el("span", "tool-chip", parsed.content.split("\n").length + " 行"));
  row.appendChild(el("span", "tool-chip", parsed.content.length + " 字符"));
  return row;
}

/* edit_file：✎ path + 旧 N 行 → 新 M 行（old/new 正文不显示在参数区） */
function renderEditFileArgs(parsed, rawText) {
  if (!parsed || typeof parsed !== "object" || typeof parsed.path !== "string"
      || typeof parsed.old !== "string" || typeof parsed.new !== "string") return rawText;
  const row = el("div", "tool-args-compact");
  row.appendChild(el("span", "tool-primary", "✎ " + parsed.path));
  row.appendChild(el("span", "tool-chip", "旧 " + parsed.old.split("\n").length + " 行"));
  row.appendChild(el("span", "tool-arrow", "→"));
  row.appendChild(el("span", "tool-chip", "新 " + parsed.new.split("\n").length + " 行"));
  return row;
}

/* web_search：🔎 query */
function renderSearchArgs(parsed, rawText) {
  if (!parsed || typeof parsed !== "object" || typeof parsed.query !== "string") return rawText;
  const row = el("div", "tool-args-compact");
  row.appendChild(el("span", "tool-query", "🔎 " + parsed.query));
  return row;
}

/* delegate：role chip + background chip + label（有才显示）+ workspace 行 +
   resume 行（有才显示，随 workspace 位于卡片头部）+ task 正文（pre，长任务
   可展开）。执行上 delegate 已仅支持后台（新调用带 background 一律拒绝），
   此处仅为展示兼容：历史持久化的 background:false（当时的前台同步调用）
   显示“前台同步”，缺省/true 显示“后台运行”。全 textContent。 */
function renderDelegateArgs(parsed, rawText) {
  if (!parsed || typeof parsed !== "object" || typeof parsed.task !== "string") return rawText;
  const wrap = el("div", "delegate-args");
  const meta = el("div", "delegate-meta");
  if (parsed.role != null && parsed.role !== "") {
    meta.appendChild(el("span", "delegate-chip", "role: " + parsed.role));
  }
  const bg = parsed.background != null ? !!parsed.background : true;
  meta.appendChild(el("span", "delegate-chip" + (bg ? " delegate-bg" : ""),
    bg ? "后台运行" : "前台同步"));
  if (parsed.label != null && parsed.label !== "") {
    meta.appendChild(el("span", "delegate-label", String(parsed.label)));
  }
  wrap.appendChild(meta);
  const loc = el("div", "delegate-loc");
  loc.appendChild(el("div", "delegate-ws",
    "工作区: " + (parsed.workspace != null ? parsed.workspace : "")));
  if (parsed.resume != null && parsed.resume !== "") {
    loc.appendChild(el("div", "delegate-resume", "续接会话: " + parsed.resume));
  }
  wrap.appendChild(loc);
  // task 正文：超长时 maybeTruncateEl 把「展开全文/复制全文」按钮放进
  // .delegate-footer（而非 pre 末尾）——footer 是 pre 的兄弟节点，不被
  // pre 的滚动帽裁掉；仅当确有条目（超长分支）才插入，短任务零占位。
  const pre = el("pre", "task-snapshot-body");
  const foot = el("div", "delegate-footer");
  wrap.appendChild(maybeTruncateEl(pre, parsed.task, LONG_TEXT_THRESHOLD, foot));
  if (foot.firstChild) wrap.appendChild(foot);   // 无条目（短任务）不插入占位行
  return wrap;
}

/* get_background_tasks：无参数 → 隐藏参数区（返回 null）；异常形态回退原文 */
function renderBackgroundTaskArgs(parsed, rawText) {
  const empty = String(rawText).trim() === ""
    || (parsed && typeof parsed === "object" && Object.keys(parsed).length === 0);
  return empty ? null : rawText;
}

/* cancel_background_task：取消后台任务 #N */
function renderCancelBackgroundTaskArgs(parsed, rawText) {
  if (!parsed || typeof parsed !== "object" || parsed.id == null) return rawText;
  const row = el("div", "tool-args-compact");
  row.appendChild(el("span", "tool-primary", "取消后台任务 #" + parsed.id));
  return row;
}

/* read_image：🖼 path */
function renderReadImageArgs(parsed, rawText) {
  if (!parsed || typeof parsed !== "object" || typeof parsed.path !== "string") return rawText;
  const row = el("div", "tool-args-compact");
  row.appendChild(el("span", "tool-primary", "🖼 " + parsed.path));
  return row;
}

/* bash / pwsh（Windows 工具名）：$ command + background:true 时追加
   [background] 徽标；缺 command 字段回退原文。
   命令超长（> LONG_TEXT_THRESHOLD）时命令本体走 maybeTruncateEl：紧凑行内
   「$ 预览 … 」+「展开全文（命令）」+「复制全文」，与其它工具长参数同一机制
   （sse.js 事件委托把 .expanded 同步给最近的 .tool-args → 展开时放开 10em
   帽，折叠态仍受帽约束）；短命令直出，零交互成本、DOM 与旧实现逐字一致。
   「$ 」是终端提示符装饰，随文本一起截断/复制（与视图逐字一致）。 */
function renderBashArgs(parsed, rawText) {
  if (!parsed || typeof parsed !== "object" || typeof parsed.command !== "string") return rawText;
  const row = el("div", "tool-args-compact");
  const cmd = el("span", "tool-primary");   // 命令本体（含 "$ " 前缀）作可展开容器
  maybeTruncateEl(cmd, "$ " + parsed.command, LONG_TEXT_THRESHOLD, null, "命令");
  row.appendChild(cmd);
  if (parsed.background === true) {
    row.appendChild(el("span", "tool-chip tool-bg", "[background]"));
  }
  return row;
}

/* 统一参数入口：按工具名分派；MCP/未知工具保持 pretty JSON（向后兼容，
   旧快照的 .tool-args 也依赖此形态回退解析） */
function renderToolArgs(name, parsed, rawText) {
  switch (name) {
    case "read_file": return renderReadFileArgs(parsed, rawText);
    case "write_file": return renderWriteFileArgs(parsed, rawText);
    case "edit_file": return renderEditFileArgs(parsed, rawText);
    case "web_search": return renderSearchArgs(parsed, rawText);
    case "delegate": return renderDelegateArgs(parsed, rawText);
    case "get_background_tasks": return renderBackgroundTaskArgs(parsed, rawText);
    case "cancel_background_task": return renderCancelBackgroundTaskArgs(parsed, rawText);
    case "read_image": return renderReadImageArgs(parsed, rawText);
    case "bash":
    case "pwsh":
      return renderBashArgs(parsed, rawText);
    default:
      try { return JSON.stringify(JSON.parse(rawText), null, 2); }
      catch (e) { return rawText; }
  }
}
/* =====================================================================
 * Markdown 渲染：marked + KaTeX（内嵌，单 HTML 自包含）。
 * marked 配置在启动时注册一次：公式走扩展，代码由 marked 原样处理。
 * ===================================================================*/
marked.setOptions({ gfm: true, breaks: true });
function renderMath(token) {
  if (token.literal) return escapeHtml(token.text);
  try {
    return katex.renderToString(token.text, { displayMode: token.display, throwOnError: false });
  } catch (e) {
    return "<code>" + escapeHtml(token.text) + "</code>";
  }
}
function bareMath(body, after) {
  if (/^\n[ \t]*(?:\[[^\]\n]*\]|\()/.test(after)
      || !/(?:\\[A-Za-z]+|[_^]\{[^{}\n]+\})/.test(body)
      || /`|(?:^|\n)[ \t]*(?:["']|~{3,}|\/\/|#)|,|\[[^\]\n]+\]\([^\n)]*\)/.test(body)) return false;
  try { katex.renderToString(body, { displayMode: true, throwOnError: true }); }
  catch (e) { return false; }
  return true;
}
function blockMath(src) {
  const match = /^ {0,3}(?:\$\$([^`]*?)\$\$|\\\[([^`]*?)\\\]|\[[ \t]*\n([^`]*?)\n {0,3}\][ \t]*(?=\n|$))/.exec(src);
  if (!match) return;
  const body = match[1] ?? match[2] ?? match[3];
  // 不跨反引号、代码围栏或缩进代码；裸括号仍要求明显且可解析的 TeX。
  if (/(?:^|\n)(?: {0,3}~{3,}| {4,}\S)/.test(body)) return;
  if (match[3] !== undefined && !bareMath(body, src.slice(match[0].length))) return;
  return { type: "blockMath", raw: match[0], text: body, display: true };
}
marked.use({
  extensions: [{
    name: "blockMath",
    level: "block",
    start(src) {
      // 只在公式正文含会截断段落的块边界时中断；普通跨行代码留给 inline。
      // 只匹配已闭合候选，且不跨过下一同类开定界符；未闭合长串不反复扫描。
      const candidate = /\n(?= {0,3}(?:\$\$[^`]*?\$\$|\\\[(?:(?!\\\[)[^`])*?\\\]|\[[ \t]*\n(?! {0,3}\[[ \t]*\n)(?:(?!\n {0,3}\[[ \t]*\n)[^`])*?\n {0,3}\][ \t]*(?=\n|$)))/g;
      let match;
      while ((match = candidate.exec(src))) {
        const start = match.index + 1;
        const token = blockMath(src.slice(start));
        if (!token) continue;
        if (/\n[ \t]*\n|\n {0,3}(?:[-+*]|\d{1,9}[.)])[ \t]+/.test(token.text)) return start;
        candidate.lastIndex = start + token.raw.length;
      }
      return -1;
    },
    tokenizer: blockMath,
    renderer: renderMath,
  }, {
    name: "displayMath",
    level: "inline",
    start(src) {
      const latex = src.indexOf("\\[");
      const bare = src.search(/\n(?= {0,3}\[[ \t]*\n)/);
      return latex < 0 ? bare : bare < 0 ? latex : Math.min(latex, bare);
    },
    tokenizer(src, tokens) {
      if (this.lexer.state.inLink || this.lexer.state.inRawBlock) return;
      let match = /^\\\[([^`]+?)\\\]/.exec(src);
      if (!match) {
        // 裸括号只接受独占行的定界符和明显、可被 KaTeX 解析的 TeX。
        match = /^(?:\n)? {0,3}\[[ \t]*\n([\s\S]+?)\n {0,3}\][ \t]*(?=\n|$)/.exec(src);
        if (!match || (src[0] !== "\n" && tokens.length)
            || !bareMath(match[1], src.slice(match[0].length))) return;
      }
      return { type: "displayMath", raw: match[0], text: match[1], display: true };
    },
    renderer: renderMath,
  }, {
    name: "dollarMath",
    level: "inline",
    start(src) { return src.indexOf("$"); },
    tokenizer(src) {
      if (this.lexer.state.inRawBlock || src[0] !== "$") return;
      const display = src.startsWith("$$");
      // 遇到反引号交给 marked 处理，避免未闭合公式吞掉代码中的定界符。
      const match = display ? /^\$\$([^`]+?)\$\$/.exec(src) : /^\$([^\n$`]+?)\$/.exec(src);
      if (!match) {
        // 只消费未闭合定界符，让 marked 继续解析后面的 Markdown。
        if (display) return { type: "dollarMath", raw: "$$", text: "$$", literal: true };
        return;
      }
      return { type: "dollarMath", raw: match[0], text: match[1], display };
    },
    renderer: renderMath,
  }],
  renderer: {
    // Marked treats tag-shaped placeholders as HTML. Escape that token once
    // here: assigning the result to innerHTML then creates a text node, while
    // code spans/fences continue to use Marked's normal escaping.
    html(html) {
      return escapeHtml(html);
    },
    link(href, title, text) {
      // 只允许 http/https/mailto/# 链接；javascript: 等协议拒绝
      if (!/^(https?:|mailto:|#|\/)/i.test(href || "")) {
        return text;
      }
      return '<a href="' + escapeHtml(href) + '" target="_blank" rel="noopener noreferrer">' + text + "</a>";
    },
  },
});

function renderMarkdown(text) {
  const s = String(text == null ? "" : text).replace(/\r\n?/g, "\n");
  try {
    return marked.parse(s);
  } catch (e) {
    return escapeHtml(s);   // 解析失败兜底：纯文本
  }
}
/* =====================================================================
 * 消息渲染
 * ===================================================================*/
function newAccumulator() {
  return {
    assistantEl: null,   // 当前助手消息容器（流式累积）
    assistantBody: null,
    assistantText: "",   // 已累积的原文（唯一真源，用于替换/查重）
    renderedMarkdownText: "",  // assistantBody 最近一次由 renderMarkdown 写入的文本（幂等守卫）
    mdTimer: null,       // 流式 markdown 的挂起节流帧（结束/冻结时撤销）
    selWaiter: null,     // 选区期间挂起的补排回调（selectionchange 一次性监听）
    thinkingEl: null,    // 当前 thinking 折叠块
    thinkBody: null,
    thinkDot: null,      // 当前 thinking 的圆点元素（缓存：delta 追加不再 querySelector）
    toolStack: [],       // 未配对结果的工具卡片（live 事件按顺序配对）
    pendingByCall: new Map(), // call_id -> 卡片元素（history 渲染按 id 配对）
    compactionStreaming: false, // 压缩流中：delta 只进脚手架气泡，绝不续写压缩前的助手块
    compactionEl: null,  // 压缩流脚手架气泡（durable 投影到达时原地换成边界节点）
    compactionBody: null,
  };
}

function freezeAssistant(acc) {
  // 工具调用 / 新用户回合开始时，结束当前助手消息与思考区的累积，
  // 使下一回合的 delta 从新的消息块开始。
  // 流式中已按节流帧排版，这里撤销挂起的帧并用完整原文重算一次（收尾），
  // 让表格/代码块/公式在边界处立即定型、且与 history 渲染一致。
  if (!acc) return;   // 累积器未就绪（切工作区等）时直接返回，尾段赋值不能解引用 null
  finishStreamingAssistant(acc);
  // 思考结束：转圈 → 勾号（表示该轮思考完成）
  if (acc && acc.thinkingEl) {
    const dot = acc.thinkDot || acc.thinkingEl.querySelector(".think-dot");
    if (dot) {
      dot.classList.remove("active");
      dot.classList.add("done");
    }
  }
  acc.assistantEl = null;
  acc.assistantBody = null;
  acc.assistantText = "";
  acc.renderedMarkdownText = "";
  acc.thinkingEl = null;
  acc.thinkBody = null;
}

/* 历史前置插入期间抑制自动滚动：loadOlder 自己负责保持滚动位置 */
let suppressScroll = false;
// 用户主动上滑离开底部后，暂停自动跟随（流式/工具结果不再强扯回底部）；
// 用户滚回底部或开始新回合（新 UserPrompt）时恢复跟随。
let userScrolled = false;

function scrollBottom(force) {
  const m = els.messages;
  if (suppressScroll) return;
  if (userScrolled) return;   // 用户主动离开底部在看历史：任何自动滚动都不打扰
  const near = m.scrollHeight - m.scrollTop - m.clientHeight < 80;
  if (force || near) {
    m.scrollTop = m.scrollHeight;
    // 程序滚到底后同步按钮状态（scroll 事件被 isTrusted 拦截时不会触发）
    if (els.jumpBottomBtn) els.jumpBottomBtn.hidden = true;
  }
}

/* SSE delta 滚动合并（perf 修复）：delta 追加只标记「需要滚到底」，rAF 回调
   里每帧最多执行一次 scrollBottom——帧内多个 delta（思考+正文+工具事件）
   合并为一次 scrollHeight/scrollTop 布局读写，消除每 delta 的 forced reflow。
   force 路径（工具卡片/结果等一次性事件）仍即时执行，保持现有语义；
   scrollBottom 内部的 userScrolled/suppressScroll 锁定逻辑完全不变。
   无 rAF 环境（gjs harness / 极老浏览器）退化为 setTimeout(0) 模拟；
   两者都不可用则立即执行（保底不丢滚动）。 */
let scrollRafPending = false;
function scheduleScrollBottom() {
  if (scrollRafPending) return;      // 帧内已挂起：合并，不重复调度
  scrollRafPending = true;
  const run = () => {
    scrollRafPending = false;
    scrollBottom(false);
  };
  try {
    if (typeof requestAnimationFrame === "function") { requestAnimationFrame(run); return; }
  } catch (e) { /* 落到 setTimeout 兜底 */ }
  try {
    if (typeof setTimeout === "function") { setTimeout(run, 0); return; }
  } catch (e) { /* 立即执行保底 */ }
  run();
}

/* =====================================================================
 * 流式正文的连续 Markdown 渲染。
 * 唯一真源是原文（acc.assistantText）：body 的 DOM 只是它的投影——首块 delta
 * 立即排版一次，之后按节流帧整段重算（帧内多个 delta 合并成一次 renderMarkdown，
 * 绝不逐 token 重算）。帧与帧之间不往 DOM 里插原文：那会让同一段落掉到块级
 * 元素之外、每帧闪跳一次。回合结束 / 工具边界由 freezeAssistant 立即收尾，
 * 所以最终 DOM 与 history 同一条目的渲染结果一致。
 * ===================================================================*/
/* 在途气泡标记：body[data-streaming="1"]。功能上线前的旧缓存里尚未 markdown
   化的纯文本 body（无元素子节点）同样算在途，作为向后兼容回退。 */
function isStreamingBody(body) {
  if (!body) return false;
  if (body.getAttribute("data-streaming") === "1") return true;
  return !body.querySelector("*");
}

/* 节流间隔随正文长度退避：短回复 ~60ms 跟手，长回复 ~250ms 一次，避免整段
   重算把主线程拖住（有界刷新：帧数有界，不做每 delta 的 O(n) 重算）。 */
function streamRenderDelay(len) {
  return Math.min(250, 60 + Math.floor((len || 0) / 1000));
}

/* 用户正在正文里选中文字时绝不重写 innerHTML——替换会立即销毁选区。
   与 pruneMessages 的选择保护同一判定。 */
function streamingSelectionActive() {
  try {
    const sel = window.getSelection && window.getSelection();
    if (!sel || sel.isCollapsed) return false;
    return !!((sel.anchorNode && els.messages.contains(sel.anchorNode))
      || (sel.focusNode && els.messages.contains(sel.focusNode)));
  } catch (e) { return false; }
}

/* 有选区时挂起排版：等 selectionchange（用户放手）后立刻补排一次，不轮询。
   没有该事件（桩环境/极老浏览器）时，下一次 delta 的节流帧会自然追上。 */
function dropSelectionWaiter(acc) {
  const fn = acc && acc.selWaiter;
  if (!fn) return;
  acc.selWaiter = null;
  try { document.removeEventListener("selectionchange", fn); } catch (e) { /* 忽略 */ }
}

function waitForSelectionEnd(acc) {
  if (acc.selWaiter || typeof document === "undefined" || !document.addEventListener) return;
  const done = () => {
    dropSelectionWaiter(acc);
    if (state.acc === acc) flushStreamRender(acc);   // 选区已结束：追上累积原文
  };
  acc.selWaiter = done;
  try { document.addEventListener("selectionchange", done); }
  catch (e) { acc.selWaiter = null; }
}

function scheduleMarkdownRender(acc) {
  if (!acc || acc.mdTimer || !acc.assistantBody) return;
  acc.mdTimer = setTimeout(() => {
    acc.mdTimer = null;
    flushStreamRender(acc);
  }, streamRenderDelay(acc.assistantText.length));
}

/* 节流帧：整段重算一次 markdown。三重校验——累积器仍是当前会话的、body 仍
   连在文档里（resync 的离屏重放 / 切会话后的旧累积器绝不写）、文本确实变了。 */
function flushStreamRender(acc) {
  const body = acc && acc.assistantBody;
  if (!body || state.acc !== acc || !acc.assistantText) return;
  if (!body.isConnected) return;
  if (acc.assistantText === acc.renderedMarkdownText) return;
  if (streamingSelectionActive()) { waitForSelectionEnd(acc); return; }
  body.innerHTML = renderMarkdown(acc.assistantText);
  acc.renderedMarkdownText = acc.assistantText;
  // 排版后高度会变：贴底读者重新贴底；上滚/有选择时 scrollBottom 自己不动。
  scheduleScrollBottom();
}

/* 收尾：取消挂起帧、清在途标记、写最终 markdown（幂等）。回合结束（Idle）、
   工具边界、history 条目替换都走这里，保证完成态与历史渲染一致。 */
function finishStreamingAssistant(acc) {
  if (!acc) return;
  if (acc.mdTimer) { clearTimeout(acc.mdTimer); acc.mdTimer = null; }
  dropSelectionWaiter(acc);
  const body = acc.assistantBody;
  if (!body) return;
  if (body.getAttribute("data-streaming") === "1") body.removeAttribute("data-streaming");
  if (acc.assistantText && acc.assistantText !== acc.renderedMarkdownText) {
    body.innerHTML = renderMarkdown(acc.assistantText);
    acc.renderedMarkdownText = acc.assistantText;
  }
}

/* 保存会话视图时一并记下在途正文原文：DOM 里只有 markdown 投影，textContent
   取不回 ** / 表格竖线 / 围栏等标记，切回续写会丢掉排版语义。 */
function inFlightAssistantText(acc) {
  if (!acc || !acc.assistantBody || !acc.assistantBody.isConnected) return "";
  return isStreamingBody(acc.assistantBody) ? (acc.assistantText || "") : "";
}

function appendUserMsg(text) {
  freezeAssistant(state.acc);
  // 新回合开始：恢复自动跟随（用户发了新消息，理应看到后续输出）
  userScrolled = false;
  const msg = el("div", "msg msg-user");
  // 保留用户输入的原文，供空 composer 的 ↑ 恢复。使用消息 DOM 而不是独立
  // 历史栈：它会随现有 per-workspace/per-session 视图缓存一起保存和恢复，
  // live UserPrompt（包括随后失败的回合）也会立即进入同一来源。
  msg.setAttribute("data-user-text", String(text == null ? "" : text));
  const who = el("span", "who", "you>");
  const body = el("div", "msg-body");
  body.innerHTML = renderMarkdown(text);
  msg.append(who, body);
  els.messages.appendChild(msg);
  scrollBottom(false);
  pruneMessages();
}

/* 用户消息附带的图片（read_image / /image 附加的 ImagePart {hash, mime}）：
   渲染成可点开大图的 <img>，URL 指向「当前会话所在 workspace」的
   /api/images/<hash>（多 workspace 下图片字节存于会话所在实例，即激活
   workspace 的 base url）。<img> 标签无法带 Authorization header，
   require_auth 支持 ?token= query，所以 URL 带 token query；mime 一并带回
   （服务端白名单校验）。URL 用 encodeURIComponent 转义（hash 是服务端
   生成的 64 位 hex、mime 来自白名单，转义是防御性的）；属性一律
   setAttribute，不拼 innerHTML。 */
function appendImagesToTarget(target, images) {
  if (!images || !images.length) return false;
  let appended = false;
  const base = (state.workspace && state.workspace.url) ? state.workspace.url : "";
  const token = workspaceToken(state.workspace);
  for (const img of images) {
    if (!img || !img.hash) continue;
    let url = base + "/api/images/" + encodeURIComponent(img.hash);
    const params = [];
    if (img.mime) params.push("mime=" + encodeURIComponent(img.mime));
    if (token) params.push("token=" + encodeURIComponent(token));
    if (params.length) url += "?" + params.join("&");
    // 点击在新标签打开原图；缩略与限宽由 .attached-image 样式负责。
    const link = el("a", "attached-image-link");
    link.setAttribute("href", url);
    link.setAttribute("target", "_blank");
    link.setAttribute("rel", "noopener");
    const imgEl = el("img", "attached-image");
    imgEl.setAttribute("src", url);
    imgEl.setAttribute("loading", "lazy");
    imgEl.setAttribute("alt", "附带图片");
    link.appendChild(imgEl);
    target.appendChild(link);
    appended = true;
  }
  return appended;
}

function appendUserImages(images) {
  if (!images || !images.length) return;
  appendImagesToTarget(els.messages, images);
  scrollBottom(false);
  pruneMessages();
}

function appendSystemMsg(text) {
  freezeAssistant(state.acc);
  const msg = el("div", "msg msg-system");
  const who = el("span", "who", "system>");
  const body = el("div", "msg-body");
  body.textContent = text;
  msg.append(who, body);
  els.messages.appendChild(msg);
  pruneMessages();
}

/* 助手消息：有则累积，无则新建 */
function assistantBubble(acc, reason) {
  if (!acc.assistantEl) {
    const msg = el("div", "msg msg-assistant");
    const who = el("span", "who", "ai>");
    const body = el("div", "msg-body");
    msg.append(who, body);
    els.messages.appendChild(msg);
    acc.assistantEl = msg;      // 先绑定再 prune：进行中的助手块绝不折叠
    acc.assistantBody = body;   // 新 body：尚无 markdown 渲染
    acc.renderedMarkdownText = "";
    if (reason) scrollBottom(false);
    pruneMessages();
  }
  return acc.assistantBody;
}

function appendAssistantDelta(text, acc) {
  if (acc && acc.compactionStreaming) {
    // 压缩摘要的 delta 没有 tag（server 压缩期间只广播、不落 log）：绝不续写
    // 进压缩前的助手气泡（否则 live 是 "BEFORESUMMARY"，refresh 后是两块）。
    compactionBubble(acc).insertAdjacentText("beforeend", text);
    scheduleScrollBottom();
    return;
  }
  const body = assistantBubble(acc, true);
  acc.assistantText += text;
  // 在途标记先落：任何时刻 reattach / 快照续写都能看出这块仍在流式
  //（而不是「已完成的历史条目」）。
  body.setAttribute("data-streaming", "1");
  // 首块（新气泡 / 刚恢复的缓存）立即排版一次；其后合并到节流帧。帧间不往
  // DOM 插原文——那会让同一段落掉到块外、每帧闪跳一次，也让 textContent 与
  // 原文脱节。原文始终完整保存在 acc.assistantText 里。
  if (acc.renderedMarkdownText) scheduleMarkdownRender(acc);
  else flushStreamRender(acc);
  scheduleScrollBottom();   // rAF 批处理：帧内多个 delta 合并为一次滚动
}

/* 非流式回合结束时整段落文本 */
function setAssistantText(text, acc) {
  if (acc && acc.compactionStreaming) {
    // 同 appendAssistantDelta：压缩流的整段文本也留在脚手架里，等 durable
    // 投影到达时整体换成边界节点。
    compactionBubble(acc).innerHTML = renderMarkdown(text);
    scrollBottom(false);
    return;
  }
  const body = assistantBubble(acc, true);
  if (acc.mdTimer) { clearTimeout(acc.mdTimer); acc.mdTimer = null; }   // 最终全文：撤掉挂起的帧
  if (acc.assistantText) {
    // 已累积过 delta：整段覆盖（TUI 语义：同回合的最终完整文本）
    body.textContent = "";
    acc.assistantText = "";
  }
  body.innerHTML = renderMarkdown(text);
  // durable 完成文本：此后是完成态，不再算在途（后续 delta 会重新打上标记）
  if (body.getAttribute("data-streaming") === "1") body.removeAttribute("data-streaming");
  acc.assistantText = text;
  acc.renderedMarkdownText = text;   // 已是 markdown：idle 不再重复写
  scrollBottom(false);
}

/* thinking 折叠块：默认折叠（页面不再被大段思考内容撑爆）；
   折叠时 summary 左侧有转圈动画指示「思考进行中」。 */
function thinkingBlock(acc) {
  if (!acc.thinkingEl) {
    const det = el("details", "thinking");
    det.open = false;                       // 默认折叠
    const sum = el("summary", "", "");
    const dot = el("span", "think-dot");    // 转圈动画（活跃时转，停止时静止）
    const label = el("span", "think-label", "思考中…");
    sum.append(dot, label);
    const body = el("div", "think-body");
    det.append(sum, body);
    els.messages.appendChild(det);
    acc.thinkingEl = det;                   // 先绑定再 prune：进行中的思考块不折叠
    acc.thinkBody = body;
    acc.thinkDot = dot;                     // 缓存圆点：后续 delta 不再 querySelector
    pruneMessages();
  }
  return acc.thinkBody;
}

function appendReasoningDelta(text, acc) {
  // 压缩流期间不渲染压缩模型自己的思考：history 的 Compaction 条目只有摘要
  // （没有 reasoning），渲染它既制造 live/refresh 差异，也会把思考续写进压缩
  // 前的 thinking 块。
  if (acc && acc.compactionStreaming) return;
  const body = thinkingBlock(acc);
  body.insertAdjacentText("beforeend", text);
  // 思考进行中：折叠栏的圆点转圈（dot 引用在 thinkingBlock 创建时缓存）
  if (acc.thinkingEl) {
    const dot = acc.thinkDot || acc.thinkingEl.querySelector(".think-dot");
    if (dot) dot.classList.add("active");
  }
  scheduleScrollBottom();   // rAF 批处理：帧内多个 delta 合并为一次滚动
}

/* 工具调用卡片（live 事件优先按 call_id 配对结果，旧事件按顺序回退） */
function appendToolCall(name, args, acc, callId) {
  // An authoritative history head may already contain the whole assistant
  // tool-call batch when live delivery resumes at its first call. Reuse that
  // exact call-id card instead of creating a second logical call.
  if (callId && acc.pendingByCall.has(callId)) {
    const card = acc.pendingByCall.get(callId);
    const state = card.querySelector(".tool-state");
    if (state && state.textContent === "等待结果…") state.textContent = "执行中…";
    return;
  }
  freezeAssistant(acc);
  const card = buildToolCard(name, args, "执行中…", "pending", null);
  acc.toolStack.push({ el: card, filled: false });
  if (callId) acc.pendingByCall.set(callId, card);
  els.messages.appendChild(card);
  scrollBottom(true);   // 工具调用卡片出现时强制跟随底部（工具结果常几秒后一次性到达）
  pruneMessages();      // 卡片是「执行中…」：进行中，不折叠
}

function appendToolResult(isError, content, acc, callId, images) {
  let card = null;
  if (callId && acc.pendingByCall.has(callId)) {
    card = acc.pendingByCall.get(callId);
  }
  if (!card) {
    // 从后往前找最近一个未填充的卡片
    for (let i = acc.toolStack.length - 1; i >= 0; i--) {
      if (!acc.toolStack[i].filled) { card = acc.toolStack[i].el; acc.toolStack[i].filled = true; break; }
    }
  } else {
    for (const t of acc.toolStack) if (t.el === card) t.filled = true;
  }
  if (card) {
    if (callId) acc.pendingByCall.delete(callId);
    card.querySelector(".tool-state").textContent = isError ? "失败" : "完成";
    const resEl = card.querySelector(".tool-result");
    resEl.classList.remove("pending");
    resEl.classList.toggle("err", isError);
    // 统一结果渲染（与 history 的 renderMessage 同一条 renderToolResult 路径）。
    // 文件工具成功与带图片 read_image 结果需要保持可见；其余工具维持原行为：文本 + 收起。
    const name = cardToolName(card);
    const tArgs = (name === "edit_file" || name === "read_file" || name === "write_file")
      ? cardArgs(card) : null;
    const isFileTool = tArgs !== null;
    renderToolResult(resEl, name, tArgs, content, isError, images);
    if ((isFileTool || (name === "read_image" && resEl.querySelector("img.attached-image"))) && !isError) {
      card.setAttribute("open", "");
    } else {
      card.removeAttribute("open");   // 结果到达：收起为标题行（默认折叠）
    }
  } else {
    // 没有可配对的卡片：独立展示结果行
    const hasOrphanImages = !isError && images && images.length;
    const card2 = buildToolCard("工具结果", "", isError ? "失败" : "完成",
      isError ? "err" : "", content || "", !!hasOrphanImages);
    const orphanResult = card2.querySelector(".tool-result");
    orphanResult.classList.toggle("err", isError);
    if (hasOrphanImages) {
      renderImageReceipt(orphanResult, content, images);
      if (orphanResult.querySelector("img.attached-image")) card2.setAttribute("open", "");
    }
    els.messages.appendChild(card2);
    pruneMessages();
  }
  scrollBottom(true);   // 工具结果填充后强制滚到底（buildToolCard 内设置的
                        // stateText/resultText 也随此调用被包含）
}

function buildToolCard(name, args, stateText, stateCls, resultText, structuredResultOverride) {
  // 工具卡片：details 可折叠。pending（执行中/等待结果）时默认展开，
  // 结果到达后由 appendToolResult 收起（details.removeAttribute("open")）。
  // 文件工具与成功的图片 read_image 结果例外：结果到达后保持展开。
  const card = el("details", "tool-card");
  if (stateCls === "pending") card.setAttribute("open", "");
  const head = el("summary", "tool-head");
  const nm = el("span", "tool-name", name || "tool");
  const st = el("span", "tool-state", stateText);
  head.append(nm, st);

  const argsText = args != null ? String(args) : "";
  let parsed = null;
  try { parsed = JSON.parse(argsText); } catch (e) { /* 原文回退 */ }
  // 结构化结果（diff 行 / markdown / 任务列表）及 read_image receipt+图片容器用 div。
  const structuredResult = structuredResultOverride || name === "read_image" || name === "edit_file" || name === "read_file"
    || name === "write_file" || name === "web_search" || name === "delegate"
    || name === "get_background_tasks";
  const argsEl = el("div", "tool-args");
  const resEl = el(structuredResult ? "div" : "pre", "tool-result " + stateCls);
  card.append(head, argsEl, resEl);
  // 统一参数渲染：null → 隐藏参数区（无参数工具）；string → 原文/pretty JSON
  // （maybeTruncateEl 保持长参数可展开）；El → 结构化紧凑渲染直接放入
  const argsNode = renderToolArgs(name, parsed, argsText);
  if (argsNode === null) {
    argsEl.hidden = true;
  } else if (typeof argsNode === "string") {
    maybeTruncateEl(argsEl, argsNode, LONG_TEXT_THRESHOLD, null, "参数");
  } else {
    // delegate 内层已自带滚动帽（pre.task-snapshot-body 自身 10em + 滚动），
    // 外层 .tool-args 豁免 10em 帽/滚动：避免双层滚动条，也避免把内层
    // 生成的 footer（展开/复制按钮）裁进外层滚动区（用户报告的 bug）。
    if (name === "delegate") argsEl.classList.add("delegate-host");
    argsEl.appendChild(argsNode);
  }
  maybeTruncateEl(resEl,
    resultText != null ? resultText : (stateCls === "pending" ? "等待结果…" : ""),
    LONG_TEXT_THRESHOLD, null, "结果");
  // 原始参数存 data-tool-args（属性随 innerHTML 快照序列化）：快照往返
  // （缓存恢复 / resync 离屏替换）后 expando（_toolArgs）丢失，cardArgs
  // 优先从该属性重解析——文件工具的 .tool-args 已是紧凑渲染（不再含 JSON），
  // 没有它文件 diff 在快照恢复后会失效。
  card.setAttribute("data-tool-args", argsText);
  // 文件工具：解析参数供结果到达后的差异化渲染（diff / 行号视图）。
  // expando 在 innerHTML 快照往返后丢失，cardArgs/cardToolName 会从 DOM 重解析。
  card._toolName = name;
  card._toolArgs = parseToolArgs(name, argsText);
  return card;
}

/* buildToolCard 用的参数预解析：edit_file 严格校验 {path, old, new}；
   read_file / write_file 只要对象即可（字段在渲染时按需取用） */
function parseToolArgs(name, argsText) {
  if (name === "edit_file") return parseEditArguments(argsText);
  if (name === "read_file" || name === "write_file") {
    try {
      const v = JSON.parse(String(argsText));
      return v && typeof v === "object" ? v : null;
    } catch (e) { return null; }
  }
  return null;
}

/* 切回缓存会话（openSession restored 分支）时，把缓存 DOM 里「进行中」的
   元素重新绑定到新的累积器上：后续 ReasoningDelta / AssistantDelta /
   ToolResult 续写进旧块，而不是另起一块（否则同一个思考/助手/工具卡片会
   重复出现多个）。历史/已完成（dot.done / 已 markdown 化）的元素绝不绑定。
   streamText：saveSessionState 记下的在途原文（流式中 body 已是 markdown
   投影 + 尾巴，textContent 取不回 ** / 竖线 / 围栏等标记）。 */
function reattachInFlight(acc, streamText) {
  // 1. thinking：最后一个 details.thinking，且其 .think-dot 没有 .done（进行中）才绑定
  const thinks = [...els.messages.querySelectorAll("details.thinking")];
  const t = thinks[thinks.length - 1];
  if (t && !t.querySelector(".think-dot.done")) {
    acc.thinkingEl = t;
    acc.thinkBody = t.querySelector(".think-body");
    acc.thinkDot = t.querySelector(".think-dot");   // 缓存圆点：增量续写不再查找
  }
  // 2. assistant：最后一个 .msg-assistant，且其 .msg-body 仍在途（data-streaming
  //    标记；旧缓存里没有标记的纯文本 body 也算在途）→ 绑定并取回原文
  const as = [...els.messages.querySelectorAll(".msg-assistant")];
  const a = as[as.length - 1];
  if (a && a.classList.contains("compaction-stream")) {
    // 切回一个仍在压缩中的会话：缓存里的脚手架气泡继续接收压缩摘要 delta。
    // 把它绑成 assistantEl 就会让摘要续写进压缩前的助手块（本 bug 的另一条
    // 入口），所以这里恢复压缩流状态而不是助手累积状态。
    acc.compactionStreaming = true;
    acc.compactionEl = a;
    acc.compactionBody = a.querySelector(".msg-body");
  } else if (a) {
    const body = a.querySelector(".msg-body");
    if (isStreamingBody(body)) {
      acc.assistantEl = a;
      acc.assistantBody = body;
      // 原文优先用缓存对象里的 streamText；旧缓存没有该字段时回退 textContent
      // （那时 body 确实是未 markdown 化的纯文本，textContent 就是原文）。
      acc.assistantText = typeof streamText === "string" && streamText
        ? streamText : body.textContent;
      acc.renderedMarkdownText = "";          // 下一次节流帧/冻结时整段重算
    }
  }
  // 3. 工具卡片：所有 .tool-state 文本为 "执行中…" 的 details.tool-card →
  //    push 进 acc.toolStack（filled:false），供 appendToolResult 的 fallback 配对
  for (const c of [...els.messages.querySelectorAll("details.tool-card")]) {
    const st = c.querySelector(".tool-state");
    if (st && st.textContent === "执行中…") acc.toolStack.push({ el: c, filled: false });
  }
}

/* 提示行（Notice / 排队等） */
function appendNotice(text) {
  // 与 TUI 对 Notice 的「结束流式 lane」语义一致：通知穿插在流式回复中时
  // 结束当前助手/思考累积，使后续 delta 从新气泡开始（否则回合 N+1 的
  // 正文会续写进通知条上方的旧气泡，顺序反转）。
  freezeAssistant(state.acc);
  const n = el("div", "notice", text);
  els.messages.appendChild(n);
  scrollBottom(false);
  pruneMessages();
}

/* notice 变体：前缀 + 可能很长的正文（后台任务输出 / 未知条目 JSON）。
   正文走 maybeTruncateEl：短直出，长则预览 + 展开全文。 */
function appendNoticeLong(prefix, text) {
  freezeAssistant(state.acc);
  const n = el("div", "notice");
  if (prefix) n.append(prefix);
  const pre = maybeTruncateEl(el("pre", "notice-output"), text, LONG_TEXT_THRESHOLD, null);
  n.append(pre);
  els.messages.appendChild(n);
  scrollBottom(false);
  pruneMessages();
  return n;
}

/* 后台任务最终完成（live BackgroundCompleted 事件与 history background_completion
   条目共用）：output 以 "subagent session: " 开头 → delegate 完成（子代理会话 +
   markdown 答案）；否则走现有 bash 路径（appendNoticeLong）。 */
function appendBackgroundCompletion(id, label, output) {
  const s = String(output == null ? "" : output);
  const m = /^subagent session: ([^\n]+)\n?([\s\S]*)$/.exec(s);
  if (!m) {
    return appendNoticeLong("⌛ 后台任务 #" + (id ?? "?") + " 完成"
      + (label ? "（" + label + "）" : "") + "\n", s);
  }
  freezeAssistant(state.acc);
  const n = el("div", "notice delegate-complete");
  const line = el("div", "delegate-bg-line");
  line.appendChild(el("span", "delegate-chip", "后台运行"));
  line.appendChild(el("span", "delegate-label",
    "任务 #" + (id ?? "?") + (label ? " " + label : "")));
  n.appendChild(line);
  n.appendChild(el("div", "delegate-session", "子代理会话 " + m[1]));
  if (m[2]) {
    const md = el("div", "tool-markdown");
    md.innerHTML = renderMarkdown(m[2]);
    // delegate 答案：长答案（>200 字符）默认折叠——包进 details.delegate-collapse
    // （不 open），summary 显示字符数，点击展开；短答案直接展开显示，避免
    // 「已完成」这类短回复也要点开。与 renderDelegateResult（delegate 工具
    // 结果）同一折叠形态（details.delegate-collapse + 相同 summary 文案）。
    if (m[2].length <= DELEGATE_COLLAPSE_THRESHOLD) {
      n.appendChild(md);
    } else {
      const det = el("details", "delegate-collapse");
      det.open = false;                       // 默认折叠
      const sum = el("summary", "", "查看完整答案（" + m[2].length + " 字符）");
      det.append(sum, md);
      n.appendChild(det);
    }
  }
  els.messages.appendChild(n);
  scrollBottom(false);
  pruneMessages();
  return n;
}

/* =====================================================================
 * 归档后台完成通知（archived_only === true）：沿用旧版 appendBackgroundCompletion
 * 的 notice.delegate-complete + details.delegate-collapse 形态（不是 tool-card）：
 *   - 头部 .delegate-bg-line 只放已有安全元数据：任务 #id · 状态 · 标签 ·
 *     退出码 · 耗时 · 字符数——绝不放报告正文。
 *   - delegate 报告：子代理会话行 + 展开区里用 renderMarkdown 渲染的答案；
 *     shell 报告（无 delegate kind、也无 subagent session 前缀）：展开区里
 *     pre 原文直出，不做 Markdown 解析（Shell 原文保留）。
 *   - details 默认折叠，点开一次即全文（正文无高度帽）；不发请求、不触发
 *     模型 turn。模型上下文、archived_only 语义、批量 Notice 与持久化不变。
 * 幂等：data-bg-report-key = id + 内容长度 + 内容哈希（只看当前 DOM），
 * 所以 BackgroundCompleted 与落库后的 BackgroundCompletionNotice 各发一次
 * 也只出一张卡；resync / history 重建后 DOM 已清空，卡片自然会重新渲染
 * 一次，不会被跨会话的陈旧键挡住。
 * ===================================================================*/
function bgReportKey(id, output) {
  const s = String(output == null ? "" : output);
  let hash = 5381;
  for (let i = 0; i < s.length; i++) hash = ((hash * 33) ^ s.charCodeAt(i)) >>> 0;
  return String(id == null ? "?" : id) + ":" + s.length + ":" + hash.toString(36);
}

/* summary 的元数据串：状态（无显式 status 时为「完成」）· 标签 · exit ·
   耗时 · 字符数。全部是事件/条目本来就带的元数据，不含报告正文。 */
function bgReportSummaryState(p, length) {
  const parts = [];
  parts.push(typeof p.status === "string" && p.status ? p.status : "完成");
  const label = typeof p.label === "string" ? p.label.trim() : "";
  if (label) parts.push(label);
  if (p.exit_code != null) parts.push("exit " + p.exit_code);
  if (p.duration_ms != null) parts.push(Math.round(Number(p.duration_ms) / 100) / 10 + "s");
  parts.push(length + " 字符");
  return parts.join(" · ");
}

/* live（archived_only 的 BackgroundCompleted / BackgroundCompletionNotice）与
   history（background_completion 条目）共用：两者同形。 */
function appendArchivedBackgroundReport(entry) {
  const p = (entry && typeof entry === "object") ? entry : {};
  const id = p.id == null ? "?" : p.id;
  const output = String(p.output == null ? "" : p.output);
  const kind = typeof p.kind === "string" ? p.kind : "";
  const key = bgReportKey(id, output);
  for (const node of els.messages.querySelectorAll(".bg-report")) {
    if (node.getAttribute("data-bg-report-key") === key) return node;   // 同一张卡
  }
  // 先封口回复边界：通知长在消息流里，正在流式/已完成的助手气泡到此为止，
  // 下一条 delta 从通知之后的新气泡开始（与旧 notice 同一语义）。
  freezeAssistant(state.acc);
  const n = el("div", "notice delegate-complete bg-report");
  n.setAttribute("data-bg-report-key", key);
  const line = el("div", "delegate-bg-line");
  line.appendChild(el("span", "delegate-chip", "后台运行"));
  line.appendChild(el("span", "delegate-label",
    "⌛ 后台任务 #" + id + " · " + bgReportSummaryState(p, output.length)));
  n.appendChild(line);
  // 旧 delegate 完成通知的识别形态（subagent session 首行）；有显式 kind 时
  // 以 kind 为准——shell 输出保持原文，不当作 Markdown。
  const m = /^subagent session: ([^\n]+)\n?([\s\S]*)$/.exec(output);
  const isDelegate = kind === "delegate" || (!kind && !!m);
  if (isDelegate && m) n.appendChild(el("div", "delegate-session", "子代理会话 " + m[1]));
  const bodyText = isDelegate && m ? m[2] : output;
  const det = el("details", "delegate-collapse");
  det.open = false;                       // 归档默认折叠
  det.appendChild(el("summary", "",
    (isDelegate ? "查看完整答案" : "查看完整报告") + "（" + bodyText.length + " 字符）"));
  if (isDelegate) {
    const md = el("div", "tool-markdown");
    md.innerHTML = renderMarkdown(bodyText);
    det.appendChild(md);
  } else {
    const pre = el("pre", "notice-output");
    pre.textContent = output;             // Shell 原文全文，不再截断
    det.appendChild(pre);
  }
  n.appendChild(det);
  els.messages.appendChild(n);
  scrollBottom(false);
  pruneMessages();
  return n;
}
/* =====================================================================
 * 排队提示条（queueBar）：固定在输入区上方，不随消息滚动。
 * PromptQueued 入队、PromptConsumed 出队（FIFO）；最多显示 3 条 + "+N"。
 * ===================================================================*/
function renderQueueBar() {
  const bar = els.queueBar;
  bar.tabIndex = 0;
  bar.setAttribute("role", "region");
  bar.setAttribute("aria-label", "排队消息，可滚动查看");
  if (!state.queue.length) {
    bar.hidden = true;
    bar.textContent = "";
    return;
  }
  bar.innerHTML = "";
  const SHOWN = 3;
  const items = state.queue;
  const extra = items.length - SHOWN;
  const expanded = state.queueExpanded;
  const visible = expanded ? items : items.slice(0, SHOWN);
  for (const t of visible) {
    bar.appendChild(el("div", "queue-item", "⏳ 排队中: " + t));
  }
  if (extra > 0) {
    // 超过 3 条时给出展开/折叠按钮：展开看全部，再点收起
    const toggle = el("button", "queue-toggle",
      expanded ? "收起排队列表" : "+ " + extra + " 条排队中");
    toggle.type = "button";
    toggle.addEventListener("click", () => {
      state.queueExpanded = !state.queueExpanded;
      renderQueueBar();
    });
    bar.appendChild(toggle);
  }
  bar.hidden = false;
}

function queuePromptQueued(text) {
  state.queue.push(text);
  renderQueueBar();
}

function queuePromptConsumed() {
  if (state.queue.length) state.queue.shift();   // 移除最旧一条（正在被处理的那条）
  // 消费完（队列空）→ 清理该会话的快照，避免残留空快照/过期项
  if (!state.queue.length && state.sessionId) {
    delete state.queues[state.workspace.id + ":" + state.sessionId];
  }
  renderQueueBar();
}

/* 错误行 */
function appendError(text) {
  const e = el("div", "msg-error", "错误: " + text);
  els.messages.appendChild(e);
  scrollBottom(false);
  pruneMessages();
}

/* 压缩边界节点：分界线 + 摘要 notice。history（Compaction 条目）与 live
   （durable 的 Display "compacted: …"）共用这一份形状——两边必须完全同形。 */
function compactionBoundaryNodes(summary) {
  const nodes = [el("div", "compaction", "—— 上下文已压缩 ——")];
  if (summary) nodes.push(el("div", "notice", "摘要: " + summary));
  return nodes;
}

/* 压缩分界线（history 渲染入口） */
function appendCompaction(summary) {
  freezeAssistant(state.acc);
  for (const node of compactionBoundaryNodes(summary)) els.messages.appendChild(node);
  scrollBottom(false);
  pruneMessages();
}

/* 压缩流的脚手架气泡：压缩摘要是内部维护输出，history 里它只以「分界线 +
   摘要」出现（appendCompaction），从不是助手气泡。流式期间先写进这个专用
   气泡，durable 投影到达时整体换成边界节点（见 commitCompactionBoundary）。 */
function compactionBubble(acc) {
  if (!acc.compactionEl) {
    const msg = el("div", "msg msg-assistant compaction-stream");
    const body = el("div", "msg-body");
    msg.append(el("span", "who", "ai>"), body);
    els.messages.appendChild(msg);
    acc.compactionEl = msg;
    acc.compactionBody = body;
    scrollBottom(false);
    pruneMessages();
  }
  return acc.compactionBody;
}

/* 进入 Compacting：封口当前累积器。压缩摘要的 AssistantDelta/ReasoningDelta
   没有 tag（server 压缩期间只广播不落 log），不封口就会续写进压缩前的助手
   气泡，live 变成 "BEFORESUMMARY" 而 refresh 后是两块分开的消息。 */
function beginCompactionStream(acc) {
  if (!acc) return;
  freezeAssistant(acc);
  // 切回一个仍在线压缩的会话时，reattachInFlight 已经绑好了缓存里的脚手架气泡
  // ——继续用它。这里再清空会另起一个气泡，durable 投影只换掉新的那个，旧的
  // 流式前缀就留在 DOM 里（重复摘要）。新一次压缩的脚手架已由上一轮的
  // commitCompactionBoundary / endCompactionStream 清掉。
  if (!acc.compactionEl) acc.compactionBody = null;
  acc.compactionStreaming = true;
}

/* 离开 Compacting：压缩流结束。成功路径已在 commitCompactionBoundary 里把
   脚手架换成边界节点；失败/取消路径没有 durable 对应物（history 里根本不
   存在这段摘要），脚手架直接丢弃。随后再封口一次，避免后续轮次的 delta 续写
   进压缩流的残留气泡。 */
function endCompactionStream(acc) {
  if (!acc) return;
  if (acc.compactionStreaming) dropCompactionBubble(acc);
  acc.compactionStreaming = false;
  freezeAssistant(acc);
}

function dropCompactionBubble(acc) {
  const node = acc && acc.compactionEl;
  if (node) node.remove();
  if (acc) {
    acc.compactionEl = null;
    acc.compactionBody = null;
  }
}

/* durable 压缩投影（Display "compacted: …"）到达：live 边界必须与 refresh
   渲染的边界同形。脚手架气泡原地换成「分界线 + 摘要」，摘要文本只取自
   durable 投影——流式的脚手架随之移除，不会重复。 */
function commitCompactionBoundary(summary, acc) {
  // 缓存恢复 / 切换会话后累积器是新的：按 class 找回残留的脚手架气泡。
  const anchor = (acc && acc.compactionEl)
    || els.messages.querySelector(".compaction-stream");
  const parent = anchor ? anchor.parentNode : null;
  if (acc) {
    acc.compactionEl = null;
    acc.compactionBody = null;
  }
  freezeAssistant(acc);
  const nodes = compactionBoundaryNodes(summary);
  if (parent && anchor) {
    // 原地替换：边界节点插在脚手架气泡原来的位置（流式期间它可能已被后续
    // notice 超过），再移除脚手架。
    for (const node of nodes) parent.insertBefore(node, anchor);
    anchor.remove();
  } else {
    for (const node of nodes) els.messages.appendChild(node);
  }
  if (acc) acc.compactionStreaming = false;
  scrollBottom(false);
  pruneMessages();
}
/* =====================================================================
 * History 全量渲染（SessionEntry 数组）
 * ===================================================================*/
function renderEntry(entry, acc, pendingCards) {
  switch (entry.type) {
    case "message": return renderMessage(entry.message, acc, pendingCards);
    case "compaction": return appendCompaction(entry.summary);
    case "notice":
    case "display": return appendNotice(entry.text);
    case "error": return appendError(entry.text);
    case "background_completion":
      // archived_only === true：新 Main 的归档完成在聊天里渲染成默认折叠的
      // notice.delegate-complete + details.delegate-collapse（与 live 同一形；
      // 送达摘要仍是普通 Notice 条目，另行渲染）；字段缺失/false（旧记录、
      // 子代理）照旧走 appendBackgroundCompletion。
      if (entry.archived_only === true) return appendArchivedBackgroundReport(entry);
      return appendBackgroundCompletion(entry.id ?? "?", entry.label, entry.output || "");
    case "forked_from":
      // 新标记按「物理行」pin 切点（没有位置 at），旧标记才有 1-based at。
      els.messages.appendChild(el("div", "forked",
        "分叉自会话 " + shortId(entry.source) +
        (entry.at != null ? " @ 条目 #" + entry.at
          : entry.seq != null ? " @ 行 " + entry.seq : "")));
      return scrollBottom(false);
    case "goal_updated": {
      // goal 快照/墓碑：一行 notice（不当作用户消息）。兼容 SessionEntry
      //（扁平 goal）与 AgentEvent snapshot 形状（data.goal）。
      const goal = Object.prototype.hasOwnProperty.call(entry, "goal")
        ? entry.goal
        : (entry.data && typeof entry.data === "object" ? entry.data.goal : null);
      return goal
        ? appendNotice("goal [" + (goal.status || "?") + "] " + (goal.objective || ""))
        : appendNotice("goal cleared");
    }
    case "goal_continuation": {
      // 续跑状态是 runner 状态/审计行，不是消息：显示可读的一行，
      // 绝不落入 default 的「未知条目」JSON 包装。
      const raw = entry.continuation !== undefined
        ? entry.continuation
        : (entry.data && typeof entry.data === "object" ? entry.data : null);
      const cont = normalizeGoalContinuation(raw);
      return appendNotice(cont
        ? "🤖 continuation " + goalContinuationDescribe(cont)
        : "🤖 continuation");
    }
    case "prompt_queued":
      // 历史记录里的排队提示（后端演进若引入）：显示为 notice，不落入默认分支
      return appendNotice("⏳ 提示已排队: "
        + (typeof entry.text === "string" ? entry.text : ""));
    case "prompt_consumed":
      return appendNotice("▶ 开始处理排队的提示");
    default:
      // 未知条目类型：尽力显示原始 JSON（后端演进兼容）
      return appendNoticeLong("未知条目: ", JSON.stringify(entry));
  }
}

function renderMessage(m, acc, pendingCards) {
  if (!m) return;
  if (m.User) {
    appendUserMsg(m.User.content || "");
    appendUserImages(m.User.images || []);
    return;
  }
  if (m.System) { appendSystemMsg(m.System.content || ""); return; }
  if (m.Assistant) {
    const a = m.Assistant;
    if (a.reasoning) {
      const det = el("details", "thinking");
      det.open = false;
      const sum = el("summary", "", "");
      const dot = el("span", "think-dot done");  // 历史：已完成的思考，直接勾号
      const label = el("span", "think-label", "思考");
      sum.append(dot, label);
      det.append(sum);
      det.append(el("div", "think-body", a.reasoning));
      els.messages.appendChild(det);
    }
    // 每个 history 条目是完整消息：结束上一个助手消息的累积，另起一块
    freezeAssistant(acc);
    if (a.content) {
      const body = assistantBubble(acc, true);
      body.innerHTML = renderMarkdown(a.content);
      acc.assistantText = a.content;
      acc.renderedMarkdownText = a.content;
    } else if (!a.tool_calls || !a.tool_calls.length) {
      // 空内容助手消息：占位，避免空白
      const body = assistantBubble(acc, true);
      body.innerHTML = "<span class=\"dim\">（空回复）</span>";
    }
    for (const tc of a.tool_calls || []) {
      const card = buildToolCard(tc.name, tc.arguments, "等待结果…", "pending", null);
      els.messages.appendChild(card);
      pendingCards.set(tc.id, card);
      // Keep bootstrap history calls in the live accumulator too. A result
      // or repeated live ToolCall can then pair by the model call id.
      acc.pendingByCall.set(tc.id, card);
      acc.toolStack.push({ el: card, filled: false });
    }
    scrollBottom(false);
    return;
  }
  if (m.Tool) {
    const t = m.Tool;
    let card = pendingCards.get(t.call_id);
    if (card) {
      pendingCards.delete(t.call_id);
      acc.pendingByCall.delete(t.call_id);
      for (const item of acc.toolStack) if (item.el === card) item.filled = true;
      card.querySelector(".tool-state").textContent = t.is_error ? "失败" : "完成";
      const resEl = card.querySelector(".tool-result");
      resEl.classList.remove("pending");
      resEl.classList.toggle("err", t.is_error);
      const name = cardToolName(card);
      const tArgs = (name === "edit_file" || name === "read_file" || name === "write_file")
        ? cardArgs(card) : null;
      // 与 live 路径同一 renderToolResult：特殊结果（web_search / delegate /
      // get_background_tasks / 文件 diff）在 history 重放时渲染一致
      renderToolResult(resEl, name, tArgs, t.content, t.is_error, t.images);
      const isFileTool = tArgs !== null;
      if ((isFileTool || (name === "read_image" && resEl.querySelector("img.attached-image"))) && !t.is_error) {
        card.setAttribute("open", "");
      } else {
        card.removeAttribute("open");
      }
    } else {
      // 无对应 ToolCall 保持基线纯文本行为；图片 read_image 结果需要结构化容器。
      const hasImages = t.name === "read_image" && !t.is_error && t.images && t.images.length;
      const card2 = buildToolCard(t.name, "", t.is_error ? "失败" : "完成",
        t.is_error ? "err" : "", t.content || "", !!hasImages);
      if (hasImages) {
        const result = card2.querySelector(".tool-result");
        renderImageReceipt(result, t.content, t.images);
        if (result.querySelector("img.attached-image")) card2.setAttribute("open", "");
      }
      els.messages.appendChild(card2);
    }
    scrollBottom(false);
    return;
  }
  // 其他 message 形状
  appendNoticeLong("消息: ", JSON.stringify(m));
}

/* 渲染一批 SessionEntry。prepend=true 时把新条目插入容器开头（保留既有内容），
   用于滚动分页加载更早历史；prepend=false 时整体替换（初始 history 渲染）。 */

function applyBootstrapPresentation(item) {
  const ev = item.event;
  const TYPE = { notice:"Notice", display:"Display", error:"Error", background_completed:"BackgroundCompleted",
    background_completion_notice:"BackgroundCompletionNotice", goal_updated:"GoalUpdated",
    goal_continuation:"GoalContinuation" };
  const name = TYPE[ev.type];
  if (name) applyLiveEvent(name, ev.data !== undefined ? ev.data : ev, "replay");
}

function renderEntries(entries, prepend, locations, before, presentationAt) {
  const acc = newAccumulator();
  const pendingCards = new Map();
  const list = Array.isArray(entries) ? entries : [];
  const keys = Array.isArray(locations) ? locations : [];
  const prevAcc = state.acc;
  let sentinel = null;
  // 无论 prepend 与否，渲染期间都禁止自动滚动：每条消息的 scrollBottom
  // 都会触发一次强制布局读（forced reflow），N 条近似 O(N²) 累计开销，
  // 是长会话初始渲染阻塞主线程（触摸拖不动）的主要放大器。渲染结束后
  // 由调用方（renderHistory 末尾 scrollBottom(true) / loadOlder 自己
  // 保持位置）负责最终滚动。
  suppressScroll = true;
  if (prepend) {
    // 末尾放一个哨兵注释节点标记「旧内容结束」；渲染后把哨兵之后的节点按序移到开头
    sentinel = document.createComment("older-boundary");
    els.messages.appendChild(sentinel);
    // history 条目（compaction / user 消息等）会 freezeAssistant(state.acc)；
    // 前置插入不能动底部当前流的累积器。整批渲染是同步的，事件不会穿插，可安全临时切换。
    state.acc = acc;
  } else {
    state.acc = acc;
    // 清空消息区（jumpBottomBtn 在 messages 外，不受影响）
    els.messages.innerHTML = "";
    els.jumpBottomBtn.hidden = true;
  }
  try {
    for (let i = 0; i < list.length; i++) {
      const priorNodes = new Set(els.messages.children);
      renderEntry(list[i], acc, pendingCards);
      const location = keys[i];
      if (location) {
        const key = JSON.stringify(location);
        for (const node of els.messages.children) {
          if (!priorNodes.has(node) && node.nodeType === 1) node.dataset.entryLocation = key;
        }
      }
      const presentation = presentationAt && presentationAt.get(i + 1);
      if (presentation) {
        for (const item of presentation) applyBootstrapPresentation(item);
      }
    }
    const leading = presentationAt && presentationAt.get(0);
    if (leading) {
      // There is no prior entry for boundary zero; render it before the
      // completed head by moving newly appended nodes to the front.
      const marker = document.createComment("bootstrap-leading-presentation");
      const firstHistoryNode = els.messages.firstChild;
      els.messages.appendChild(marker);
      for (const item of leading) applyBootstrapPresentation(item);
      let node = marker.nextSibling;
      while (node) {
        const next = node.nextSibling;
        els.messages.insertBefore(node, firstHistoryNode);
        node = next;
      }
      marker.remove();
    }
  } finally {
    suppressScroll = false;
    if (prepend) state.acc = prevAcc;
  }
  if (prepend && sentinel) {
    // Gap pages belong immediately before the refreshed head; ordinary
    // pagination remains a true prepend. 边界行可能已被折叠（折叠只移动节点，
    // 不删除）：那时插到它所在的父节点里，跟住它的时间序位置，而不是硬塞进
    // 消息列表顶层。
    const host = (before && before.parentNode) || els.messages;
    const at = before || els.messages.firstChild;   // 旧内容第一个节点（或哨兵自身）
    let n = sentinel.nextSibling;
    while (n) {
      const next = n.nextSibling;
      host.insertBefore(n, at);
      n = next;
    }
    sentinel.remove();
    if (host !== els.messages) {
      // 插进折叠体：条数标签必须跟着刷新，入口可见性不变。
      const holder = host.closest && host.closest(".older-collapse");
      if (holder) refreshOlderHolder(holder);
    }
  }
  // 初始/整体渲染（非前置插入）：超限时折叠最早的已完成块。前置插入
  // （loadOlder）不 prune——刚加载的更早历史不立即折叠，等下一个底部新块。
  if (!prepend) pruneMessages();
}

/* =====================================================================
 * 消息列表上限（MAX_MESSAGE_BLOCKS）：新增块后 pruneMessages 维护上限。
 * 超过上限时把一批「已完成」块（用户/助手/系统消息、思考块、工具卡片、
 * notice/错误/压缩线/分叉行）移进占位 details.older-collapse：折叠 =
 * 移入占位容器，展开 = 原位显示。补页会把更早的页插到占位前面，所以占位不在
 * 最顶部时，占位之前的那一段要整段折进 body 头部、占位跟着挪到最早期块的
 * 位置（折叠体始终连续且顺序递增）；读者正在这段历史里、或前段跨不过去时本轮
 * 不折叠，等回到跟随底部再收拢。
 * 移动不销毁元素——expand 按钮（事件委托）、innerHTML 快照（会话缓存/
 * 恢复）都不受影响，快照反而更小（折叠进 details 后内容仍是完整的）。
 * 进行中（流式）的块绝不折叠：流式助手（state.acc.assistantEl）、流式
 * 思考（acc.thinkingEl）、执行中的工具卡片（.tool-state == "执行中…"）。
 * 只约束渲染块数：不删数据、不动后端（历史仍可滚动分页加载）。
 * 取舍：占位折叠的是块而不是删除，被折叠块的全部信息仍在 DOM 里；
 * 代价是长会话 DOM 总量不下降（上限约束的是「直接子块数」）。
 * ===================================================================*/
function isInflightBlock(k) {
  if (state.acc && (state.acc.assistantEl === k || state.acc.thinkingEl === k
      || state.acc.compactionEl === k)) return true;
  if (k.classList.contains("tool-card")) {
    const st = k.querySelector(".tool-state");
    return st && st.textContent === "执行中…";
  }
  return false;
}

function isFoldableBlock(k) {
  return k.classList.contains("msg") || k.classList.contains("notice")
    || k.classList.contains("msg-error") || k.classList.contains("compaction")
    || k.classList.contains("forked") || k.classList.contains("thinking")
    || k.classList.contains("tool-card")
    // 独立图片块（appendUserImages 直接挂在消息列表里的 a.attached-image-link）
    // 是它那条用户消息的一部分：必须能跟着消息按顺序折叠，否则它就是折叠段里
    // 跨不过去的块（占位之前有它 → 本轮永久不折叠）。
    || k.classList.contains("attached-image-link");
}

/* 消息列表里的「行」按文档顺序：直接子块，加上被折叠进 details.older-collapse
   的行——折叠只是把块移进占位，不删除，行的阅读位置仍由 tree order 决定。
   补页边界、阅读锚点都必须能找到折叠内的行，否则折叠内的位置会被当成「找不
   到」，退回整块高度补偿（浏览器 scroll anchoring 也补偿过 = 重复补偿）。 */
function messageRows() {
  const rows = [];
  for (const node of els.messages.children) {
    if (!node.classList) continue;
    if (node.classList.contains("older-collapse")) {
      const body = node.querySelector(".older-body");
      if (!body) continue;
      for (const inner of body.children) {
        if (inner.dataset && inner.dataset.entryLocation) rows.push(inner);
      }
      continue;
    }
    if (node.dataset && node.dataset.entryLocation) rows.push(node);
  }
  return rows;
}

/* 闭合折叠体内的行没有布局（offsetTop 恒 0）：它们不是可见行，绝不能当阅读
   锚点。展开的折叠体里的行有真实布局，照常参与。 */
function rowHiddenInFold(row) {
  const holder = row.closest && row.closest(".older-collapse");
  if (!holder) return false;
  return !(holder.open || (holder.hasAttribute && holder.hasAttribute("open")));
}

function inMessageList(node) {
  for (let n = node; n; n = n.parentNode) if (n === els.messages) return true;
  return false;
}

/* 阅读锚点：消息区顶端（scrollTop）之下第一条真实布局的行 + 它在视口里的偏移。
   闭合折叠体内的行没有布局（offsetTop 恒 0），不算可见行。 */
function captureReadingAnchor() {
  const top = els.messages.scrollTop;
  for (const row of messageRows()) {
    const at = row.offsetTop;
    if (typeof at !== "number" || at < top || rowHiddenInFold(row)) continue;
    return { node: row, key: row.dataset.entryLocation, offset: at - top };
  }
  return null;
}

/* 按锚点的绝对位置还原 scrollTop：幂等——即使浏览器 scroll anchoring 已经
   补偿过，也落到同一个位置，不会把高度差加两遍（= 阅读位置跳到底部）。
   优先用原节点实测（普通补页只往它上面插行，节点不变，同一 location 的多块也
   不会认错行）；节点被整体重建（重连 bootstrap / 缓存恢复）时按 location 找回
   可见的那一块。找不到可定位的行（无布局桩、锚点行已被折走）时返回 false，
   调用方退回高度差补偿。 */
function restoreReadingAnchor(anchor) {
  if (!anchor) return false;
  let row = anchor.node && inMessageList(anchor.node) ? anchor.node : null;
  if (!row) {
    const same = messageRows().filter((node) => node.dataset.entryLocation === anchor.key);
    row = same.find((node) => !rowHiddenInFold(node)) || same[0] || null;
  }
  if (!row || typeof row.offsetTop !== "number" || rowHiddenInFold(row)) return false;
  els.messages.scrollTop = row.offsetTop - anchor.offset;
  return true;
}

/* 占位折叠块的摘要刷新：条数标签 + 「加载更早历史」入口可见性（还有更早的
   正常游标，或还有一段待补的 gap 区间时可见，点击走 loadOlder）。补页把行插进
   折叠体后条数同样要跟着变。 */
function refreshOlderHolder(holder) {
  const body = holder.querySelector(".older-body");
  const n = body ? body.children.length : 0;
  const lbl = holder.querySelector(".older-label");
  if (lbl) lbl.textContent = "⬆ 更早的 " + n + " 条消息";
  const link = holder.querySelector(".older-load");
  if (link) {
    link.hidden = !((state.nextBeforeSeq !== null && !state.olderDone)
      || state.webGapCursor !== null);
  }
}

/* 选择保护：移动/重建已渲染节点会打断进行中的文本选择，所以移动节点前先检查
   选择是否落在消息区（移动包含选择锚点/焦点的块会打断选择）。已知缺口：
   renderHistory 非前置插入、resync、缓存快照恢复仍会整体重建，仍可能打断选择；
   这些故意不推迟——推迟同步渲染事务的一部分会丢失数据。 */
function pruneMessages() {
  if (suppressScroll) return;   // 批量渲染期间不折叠（loadOlder 前置插入 / 初始渲染）
  const m = els.messages;
  // 移入占位会移动已渲染的块，可能打断进行中的选择：有选择时跳过本轮折叠。
  const selection = window.getSelection && window.getSelection();
  if (selection && !selection.isCollapsed
      && m.contains(selection.anchorNode) && m.contains(selection.focusNode)) return;
  const kids = [...m.children];
  if (kids.length <= MAX_MESSAGE_BLOCKS) return;
  // 读者停在历史里（已离开底部自动跟随）就不折叠：折叠总是从最早的块开始，正好是
  // 刚补页加载 / 重连重建 / 缓存恢复后他正在读的那一段——重建也一样不能把正在读的
  // 锚点藏走。回到跟随底部后（userScrolled 变回 false）下一次追加自然把上限收拢。
  if (userScrolled) return;
  let holder = null;
  for (const k of kids) {
    if (k.classList && k.classList.contains("older-collapse")) { holder = k; break; }
  }
  let body = holder ? holder.querySelector(".older-body") : null;
  if (holder && !body) holder = null;   // 结构异常时按无占位处理
  const holderIndex = holder ? kids.indexOf(holder) : -1;
  // 补页会把更早的页插到占位之前（占位里的行比新页更晚），占位不再是最顶部的
  // 块。这些块必须整段折进 body 头部并把占位挪到最早期块的位置，折叠体才保持
  // 「连续且顺序递增」。前段跨不过去（进行中/非折叠块）时本轮干脆不折叠，否则
  // 只能把更晚的块追加进旧 body 尾部，折叠体内顺序反转。
  const earlier = [];
  if (holderIndex > 0) {
    for (let i = 0; i < holderIndex; i++) {
      const k = kids[i];
      if (!k.classList) continue;                            // 注释等非块节点跳过
      if (k.classList.contains("older-load")) continue;       // 顶部续补入口：不是内容块
      if (isInflightBlock(k) || !isFoldableBlock(k)) return;  // 不跨越：本轮不动
      earlier.push(k);
    }
  }
  let folded = 0;
  if (earlier.length) {
    m.insertBefore(holder, earlier[0]);                     // 占位挪到最早期块的位置
    for (let i = earlier.length - 1; i >= 0; i--) body.insertBefore(earlier[i], body.firstChild);
    folded = earlier.length;
  }
  for (let i = 0; i < kids.length; i++) {
    if (folded > 0 && kids.length - folded <= MAX_MESSAGE_BLOCKS) break;
    const k = kids[i];
    if (k === holder || !k.classList || i < holderIndex) continue;   // 占位之前已折进 body 头部
    if (k.classList.contains("older-load")) continue;   // 顶部续补入口：留在消息顶端
    if (isInflightBlock(k)) break;      // 进行中绝不折叠：从最早开始，遇到即停
    if (!isFoldableBlock(k)) continue;  // 注释等非块节点跳过
    if (!holder) {
      holder = el("details", "older-collapse");
      const sum = el("summary", "older-head");
      sum.appendChild(el("span", "older-label", "⬆ 更早的消息"));
      sum.appendChild(el("span", "older-load", "加载更早历史"));
      const b = el("div", "older-body");
      holder.append(sum, b);
      body = b;
      m.insertBefore(holder, k);        // 占位放在第一批被折叠块的位置（顺序不乱）
    }
    body.appendChild(k);                // 移入（不销毁：轮询/缓存/展开绑定仍在）
    folded++;
  }
  if (holder && folded > 0) refreshOlderHolder(holder);
}

function renderHistory(entries, locations, presentationAt) {
  renderEntries(entries, false, locations, undefined, presentationAt);
  scrollBottom(true);
}

/* =====================================================================
 * 会话状态（status 事件 / 列表 busy 字段）
 * ===================================================================*/
/* 草稿键：`workspace:session:call`，多问时再追加 `:question`——同一个 call 的
   每张卡各自保留自己的输入，问题的 1 问与多问两种形态也互不覆盖。 */
function waitingDraftKey(callId, sid, wid, qid) {
  const wsId = wid !== undefined ? wid
    : state.workspace && state.workspace.id ? state.workspace.id : "";
  const base = wsId + ":" + (sid !== undefined ? sid : state.sessionId || "") + ":" + callId;
  return qid ? base + ":" + qid : base;
}

/* 一张卡的当前答案：点选的选项 id 优先，否则是它自己的输入原文（渲染期间以
   输入框为准；state 里的草稿是给面板重绘——提交中、状态帧——恢复用的，所以
   已填的答案不会因为一次重绘而丢）。 */
function waitingCardAnswer(waiting, question) {
  const key = waitingDraftKey(waiting.callId, waiting.sid, waiting.wid, question.id);
  const choice = state.waitingChoices[key];
  if (typeof choice === "string" && choice) return choice;
  const entry = waiting.cards && waiting.cards[question.id];
  if (entry && entry.input) return entry.input.value;
  return state.waitingDrafts[key] || "";
}

function waitingAllAnswered(waiting) {
  return !!waiting && waiting.valid
    && waiting.questions.every((question) => waitingCardAnswer(waiting, question).trim() !== "");
}

/* 多问时底部只有一个提交按钮：全部卡都有答案时才可点，点一次提交全部回答
   （服务端要求答案覆盖每一个问题 id）。1 问的路径完全不经过这里。 */
function syncWaitingSubmitButton() {
  const waiting = state.waitingInput;
  if (!waiting || !waiting.multi) return;
  els.sendBtn.textContent = state.waitingSubmit
    ? state.waitingSubmit.accepted ? "已回答" : "提交中…"
    : "提交全部回答";
  els.sendBtn.disabled = !!state.waitingSubmit || !waitingAllAnswered(waiting);
}

/* 多问的选项按钮：只把这张卡填上该 id，不提交（其余问题还没答）。id 原样
   保留——" x " 与 "x" 可能是两个不同的选项。 */
function chooseWaitingOption(waiting, question, optionId) {
  if (state.waitingSubmit) return;
  const key = waitingDraftKey(waiting.callId, waiting.sid, waiting.wid, question.id);
  state.waitingChoices[key] = optionId;
  state.waitingDrafts[key] = "";
  const entry = waiting.cards[question.id];
  if (entry) {
    if (entry.input) entry.input.value = "";
    for (const button of entry.root.querySelectorAll(".pending-question-option")) {
      const chosen = button.getAttribute("data-option-id") === optionId;
      button.classList.toggle("chosen", chosen);
      // 点击走的是这条就地更新路径（不重绘），所以 aria 状态也必须在这里同步，
      // 否则视觉选中了、读屏仍报未选中。
      button.setAttribute("aria-pressed", String(chosen));
    }
  }
  syncWaitingSubmitButton();
}

/* 多问的输入框回车：跳到下一张还没答的卡（都答完就停在原地），绝不提交半份
   答案——提交只有一个入口，就是面板底部的按钮。 */
function focusNextWaitingCard(waiting, questionId) {
  const start = waiting.questions.findIndex((question) => question.id === questionId);
  for (let step = 1; step <= waiting.questions.length; step += 1) {
    const question = waiting.questions[(start + step) % waiting.questions.length];
    const entry = waiting.cards[question.id];
    if (!entry || !entry.input || entry.input.disabled) continue;
    if (waitingCardAnswer(waiting, question).trim()) continue;
    entry.input.focus();
    return;
  }
}

/* 一张问题卡：题干 + 它自己的选项（有的话）+ 它自己的输入框（可自由作答时）。
   严格问题（`free_text` 为假，例如 ACP 权限请求）只有选项，没有输入框。 */
function renderWaitingCard(waiting, question) {
  const card = el("div", "pending-question-card");
  card.setAttribute("data-question-id", question.id);
  card.appendChild(el("div", "waiting-input-question", question.prompt));
  const key = waitingDraftKey(waiting.callId, waiting.sid, waiting.wid, question.id);
  const options = questionOptions(question);
  const entry = { root: card, input: null };
  waiting.cards[question.id] = entry;
  if (options.length) {
    const list = el("div", "pending-question-options");
    list.setAttribute("role", "group");
    list.setAttribute("aria-label", "选项：" + question.prompt);
    for (const option of options) {
      const choice = document.createElement("button");
      choice.type = "button";
      choice.className = "pending-question-option primary";
      choice.textContent = typeof option.label === "string" && option.label
        ? option.label : option.id;
      choice.setAttribute("data-option-id", option.id);
      if (typeof option.description === "string" && option.description) {
        choice.title = option.description;
        choice.setAttribute("aria-description", option.description);
      }
      choice.disabled = !!state.waitingSubmit;
      const chosen = state.waitingChoices[key] === option.id;
      choice.classList.toggle("chosen", chosen);
      // The same fact for assistive tech: the visual fill alone would leave a
      // screen reader without the selection.
      choice.setAttribute("aria-pressed", String(chosen));
      choice.addEventListener("click", () => chooseWaitingOption(waiting, question, option.id));
      list.appendChild(choice);
    }
    card.appendChild(list);
  }
  if (!options.length || !!question.free_text) {
    const field = el("label", "pending-question-field");
    field.appendChild(el("span", "sr-only", "回答：" + question.prompt));
    const input = document.createElement("input");
    input.type = "text";
    input.className = "pending-question-input";
    input.placeholder = options.length ? "或直接输入回答（不是选项也可以）" : "输入回答…";
    input.autocomplete = "off";
    input.spellcheck = "false";
    input.setAttribute("aria-label", "回答：" + question.prompt);
    input.value = state.waitingChoices[key] ? "" : (state.waitingDrafts[key] || "");
    input.disabled = !!state.waitingSubmit;
    input.addEventListener("input", () => {
      state.waitingDrafts[key] = input.value;
      // 输入即放弃刚点选的选项：一张卡只有一个答案。
      if (state.waitingChoices[key]) {
        delete state.waitingChoices[key];
        for (const button of card.querySelectorAll(".pending-question-option")) {
          button.classList.remove("chosen");
          button.setAttribute("aria-pressed", "false");
        }
      }
      syncWaitingSubmitButton();
    });
    input.addEventListener("keydown", (ev) => {
      if (ev.key !== "Enter" || ev.isComposing || ev.keyCode === 229) return;
      ev.preventDefault();
      focusNextWaitingCard(waiting, question.id);
    });
    field.appendChild(input);
    card.appendChild(field);
    entry.input = input;
  }
  els.waitingInputQuestions.appendChild(card);
}

/* 一次请求的「点选答案」只对这次请求有意义：面板收起（已答完或作废）就释放，
   否则每张卡的选择会一直留在 state 里。草稿不动——它有意按 call_id 保留。 */
function forgetWaitingChoices(callId, sid, wid) {
  const prefix = waitingDraftKey(callId, sid, wid) + ":";
  for (const key of Object.keys(state.waitingChoices)) {
    if (key.startsWith(prefix)) delete state.waitingChoices[key];
  }
}

/* 1 问的题干与选项列表（历史 DOM 形状：题干一行 + 一行选项按钮）。格式无效
   时仍把服务器给的题干原样显示出来，便于对着错误横幅判断。 */
function renderWaitingSingleQuestion(waiting, options) {
  for (const question of waiting.questions) {
    const item = el("div", "waiting-input-question",
      question && question.prompt ? question.prompt : "");
    els.waitingInputQuestions.appendChild(item);
  }
  const question = waiting.questions[0];
  if (!options.length) return;
  // 选项按钮始终是主路径。严格问题（free_text 为假，例如 ACP 权限请求）
  // 里它是唯一路径；可自由作答的问题里文本框同时可用，点选仍提交 id，
  // 且 id 原样提交（" x " 与 "x" 是两个不同的选项）。
  const list = el("div", "pending-question-options");
  list.setAttribute("role", "group");
  list.setAttribute("aria-label", "选项：" + question.prompt);
  for (const option of options) {
    const choice = document.createElement("button");
    choice.type = "button";
    choice.className = "pending-question-option primary";
    choice.textContent = typeof option.label === "string" && option.label
      ? option.label : option.id;
    choice.setAttribute("data-option-id", option.id);
    if (typeof option.description === "string" && option.description) {
      choice.title = option.description;
      choice.setAttribute("aria-description", option.description);
    }
    choice.disabled = !waiting.valid || !!state.waitingSubmit;
    choice.classList.toggle("chosen", !!state.waitingSubmit
      && state.waitingSubmit.callId === waiting.callId
      && state.waitingSubmit.optionId === option.id);
    choice.addEventListener("click", () => submitWaitingAnswer(option.id));
    list.appendChild(choice);
  }
  els.waitingInputQuestions.appendChild(list);
}

/* 阻塞式等待面板。1 问：composer 就是回答框，回车提交、点选选项即提交
   （历史行为一字不变）。多问（一问一卡）：每问一张卡，全部答完后点面板底部
   的按钮一次性提交 {answers:[{id,text}], call_id}——服务端要求答案恰好覆盖每
   一个问题 id，半份答案没有意义，所以点选/回车都不自动提交。 */
function renderWaitingInput(payload) {
  const previous = state.waitingInput;
  const callId = typeof payload.call_id === "string" ? payload.call_id : "";
  const questions = Array.isArray(payload.questions) ? payload.questions : [];
  const valid = !!callId && questions.length >= 1
    && questions.every((q) => q && typeof q.id === "string" && q.id
      && typeof q.prompt === "string")
    && new Set(questions.map((q) => q.id)).size === questions.length;
  const multi = valid && questions.length > 1;
  const options = !multi && valid ? questionOptions(questions[0]) : [];
  // `free_text` 由问题生产者声明（request_user_input 为 true，ACP 权限问题为
  // false）：真时才允许绕过选项作答，选项仍保留为主路径。
  const freeText = !multi && valid && !!questions[0].free_text;
  const fixed = options.length > 0 && !freeText;
  const changed = !!previous && previous.callId !== callId;
  if (changed) {
    if (!previous.multi) {
      state.waitingDrafts[waitingDraftKey(previous.callId)] = els.promptInput.value;
    }
    // 换了 call id = 旧请求结束/被替换：它的点选答案不再需要（草稿仍按 call 保留）。
    forgetWaitingChoices(previous.callId, previous.sid, previous.wid);
  }
  if (state.waitingSubmit && state.waitingSubmit.callId !== callId) state.waitingSubmit = null;
  const priorDraft = previous ? previous.priorDraft : els.promptInput.value;
  state.waitingInput = {
    callId, questions, valid, multi, priorDraft, cards: {},
    sid: state.sessionId, wid: state.workspace && state.workspace.id,
  };
  els.waitingInputQuestions.textContent = "";
  if (multi) {
    for (const question of questions) renderWaitingCard(state.waitingInput, question);
  } else {
    renderWaitingSingleQuestion(state.waitingInput, options);
  }
  els.waitingInputPanel.hidden = false;
  els.waitingInputError.hidden = true;
  els.waitingInputError.textContent = "";
  els.waitingInputStatus.textContent = changed
    ? "问题已更新；上一问题的草稿已保留且未发送。"
    : multi
      ? "代理已暂停，正在等待你回答全部 " + questions.length + " 个问题。"
      : "代理已暂停，正在等待你的回答。";
  if (!valid) {
    els.waitingInputError.textContent =
      "无法回答：服务器返回的问题格式无效（需要 1 个以上带 id 和 prompt 的唯一问题）。";
    els.waitingInputError.hidden = false;
  }
  if (multi) {
    // 卡片各自持有输入框，composer 不再作答（也不接受回车提交）。
    els.promptLabel.textContent = "在卡片中逐题作答";
    els.promptInput.value = "";
    els.promptInput.disabled = true;
    els.promptInput.placeholder = "在卡片中逐题作答后点「提交全部回答」";
    syncWaitingSubmitButton();
    return;
  }
  if (!previous || changed) {
    els.promptInput.value = state.waitingDrafts[waitingDraftKey(callId)] || "";
    autosizeInput();
  }
  els.promptLabel.textContent = fixed ? "请选择上方选项" : "回答当前问题";
  els.promptInput.placeholder = fixed
    ? "请点击上方选项作答（选项 id 原样提交）"
    : options.length
      ? "或直接输入回答（不是选项也可以）"
      : "输入回答：Enter 提交，Shift+Enter 换行…";
  els.sendBtn.textContent = state.waitingSubmit
    ? state.waitingSubmit.accepted ? "已回答" : "提交中…"
    : fixed ? "请选择选项" : "回答";
  els.sendBtn.disabled = fixed || !valid || !!state.waitingSubmit;
  els.promptInput.disabled = fixed || !valid || !!state.waitingSubmit;
}

function clearWaitingInput(restoreDraft = true) {
  const previous = state.waitingInput;
  if (previous) {
    // 多问的每张卡各自在输入时就已写好自己的草稿；这里只收回 composer 那份。
    if (!previous.multi) {
      state.waitingDrafts[waitingDraftKey(previous.callId, previous.sid, previous.wid)] = els.promptInput.value;
    }
    if (restoreDraft && previous.sid === state.sessionId
        && previous.wid === (state.workspace && state.workspace.id)) {
      els.promptInput.value = previous.priorDraft || "";
      autosizeInput();
    }
    // 要区分「请求真的结束/作废」和「只是切走到别的会话」：
    //   * 切走（restoreDraft=false，openSession 用）：请求可能仍然开着，切回时
    //     面板由缓存的状态帧重建——点选答案必须还在，不能丢；
    //   * 结束/作废（状态帧不再是 WaitingInput）：这一次请求再也回不来了，释放
    //     它的点选答案（换 call 的路径见 renderWaitingInput 的 changed 分支）。
    if (restoreDraft) forgetWaitingChoices(previous.callId, previous.sid, previous.wid);
  }
  state.waitingInput = null;
  state.waitingSubmit = null;
  els.waitingInputPanel.hidden = true;
  els.waitingInputQuestions.textContent = "";
  els.waitingInputStatus.textContent = "";
  els.waitingInputError.hidden = true;
  els.waitingInputError.textContent = "";
  els.promptLabel.textContent = "消息";
  els.sendBtn.textContent = "发送";
}

/* =====================================================================
 * 异步 request_user_input（status 帧的 pending_questions）：
 * 独立于阻塞式 WaitingInput 的回答面板。会话不被阻塞——普通 composer
 * 保持可用；每张卡片只绑定自己的 call_id，可任意顺序回答。
 * ===================================================================*/
function normalizePendingQuestions(payload) {
  const raw = payload && Array.isArray(payload.pending_questions) ? payload.pending_questions : [];
  const out = [];
  for (const item of raw) {
    if (!item || typeof item.call_id !== "string" || !item.call_id) continue;
    const questions = (Array.isArray(item.questions) ? item.questions : [])
      .filter((q) => q && typeof q.prompt === "string");
    if (questions.length) out.push({ callId: item.call_id, questions });
  }
  return out;
}

/* 固定选项：老会话/自由文本问题没有 options 键（或为空）→ 保持文本框。 */
function questionOptions(question) {
  const options = question && Array.isArray(question.options) ? question.options : [];
  return options.filter((option) => option && typeof option.id === "string" && option.id);
}

/* 同一 call_id 的控件集合变化时才需要重建卡片：选项 id + label、是否附带
   文字回答框（free_text）。 */
function pendingOptionsKey(item) {
  const question = item.questions[0];
  return (question && question.free_text ? "text\u0001" : "")
    + questionOptions(question)
      .map((option) => option.id + "=" + (typeof option.label === "string" ? option.label : ""))
      .join("\u0000");
}

/* 一张卡片的文字回答控件（单行 input + 提交按钮）：没有选项的问题、以及
   `free_text` 的选项问题共用。两条路都走同一条 submitPendingAnswer →
   POST /prompt 路径，绝不另开提交通道。 */
function buildPendingAnswerRow(item, entry, promptText, placeholder) {
  const row = el("div", "pending-question-row");
  const field = el("label", "pending-question-field");
  field.appendChild(el("span", "sr-only", "回答：" + promptText));
  const input = document.createElement("input");
  input.type = "text";
  input.className = "pending-question-input";
  input.placeholder = placeholder;
  input.autocomplete = "off";
  input.spellcheck = "false";
  input.setAttribute("aria-label", "回答：" + promptText);
  field.appendChild(input);
  row.appendChild(field);
  const button = document.createElement("button");
  button.type = "button";
  button.className = "pending-question-submit primary";
  button.textContent = "回答";
  row.appendChild(button);
  entry.input = input;
  entry.button = button;
  // 键盘可达：Enter 提交本卡片（单行 input，无需 Shift+Enter 换行）。
  button.addEventListener("click", () => submitPendingAnswer(item.callId));
  input.addEventListener("keydown", (ev) => {
    if (ev.key !== "Enter" || ev.isComposing || ev.keyCode === 229) return;
    ev.preventDefault();
    submitPendingAnswer(item.callId);
  });
  input.addEventListener("input", () => {
    if (!entry.pending && !entry.submitted) entry.status.textContent = "";
  });
  return row;
}

function buildPendingQuestionCard(item) {
  const promptText = item.questions.map((q) => q.prompt).join("\n");
  const options = questionOptions(item.questions[0]);
  // `free_text` 由问题生产者声明：真时选项只是建议，卡片同时提供文本框；
  // 假时（例如 ACP 权限请求）选项就是唯一回答，绝不显示输入框。
  const freeText = !!item.questions[0].free_text;
  const root = el("article", "pending-question-card");
  root.setAttribute("data-call-id", item.callId);
  root.appendChild(el("p", "pending-question-prompt", promptText));
  const entry = {
    root, input: null, button: null, optionButtons: [], status: null,
    pending: false, submitted: false, chosen: "",
  };
  if (options.length) {
    // 选项按钮是主路径：一个选项一个按钮，点选即提交该选项的 id——与文本框走
    // 同一条 submitPendingAnswer → POST /prompt 路径。
    const list = el("div", "pending-question-options");
    list.setAttribute("role", "group");
    list.setAttribute("aria-label", "选项：" + promptText);
    for (const option of options) {
      const choice = document.createElement("button");
      choice.type = "button";
      choice.className = "pending-question-option primary";
      choice.textContent = typeof option.label === "string" && option.label
        ? option.label : option.id;
      choice.setAttribute("data-option-id", option.id);
      if (typeof option.description === "string" && option.description) {
        choice.title = option.description;
        choice.setAttribute("aria-description", option.description);
      }
      choice.addEventListener("click", () => submitPendingAnswer(item.callId, option.id));
      list.appendChild(choice);
      entry.optionButtons.push({ el: choice, id: option.id });
    }
    root.appendChild(list);
  }
  if (!options.length) {
    root.appendChild(buildPendingAnswerRow(item, entry, promptText, "输入回答…"));
  } else if (freeText) {
    root.appendChild(buildPendingAnswerRow(
      item, entry, promptText, "或直接输入回答（不是选项也可以）"));
  }
  const status = el("p", "pending-question-status");
  status.setAttribute("role", "status");
  root.appendChild(status);
  entry.status = status;
  return entry;
}

function syncPendingQuestionCards() {
  const finished = !!state.status && state.status.startsWith("Finished");
  for (const entry of state.pendingCards.values()) {
    const busy = !!entry.pending;
    // 已提交的卡片保持只读，直到下一次 status 帧把它移除（避免重复回答）。
    const locked = finished || busy || !!entry.submitted;
    if (entry.input) entry.input.disabled = locked;
    if (entry.button) entry.button.disabled = locked;
    for (const option of entry.optionButtons) {
      option.el.disabled = locked;
      option.el.classList.toggle("chosen", !!entry.chosen && option.id === entry.chosen);
    }
    entry.root.classList.toggle("submitted", !!entry.submitted);
    entry.root.classList.toggle("sending", busy);
    if (entry.button) {
      entry.button.textContent = entry.submitted ? "已提交" : (busy ? "提交中…" : "回答");
    }
  }
}

function clearPendingQuestions() {
  state.pendingQuestions = null;
  state.pendingCards = new Map();
  if (els.pendingQuestionsList) els.pendingQuestionsList.textContent = "";
  if (els.pendingQuestionsPanel) els.pendingQuestionsPanel.hidden = true;
}

function renderPendingQuestions(payload) {
  const items = normalizePendingQuestions(payload);
  if (!items.length) {
    clearPendingQuestions();
    return;
  }
  const incoming = new Set(items.map((item) => item.callId));
  // Reconcile by call_id, never rebuild the whole list: a new/removed question
  // must not wipe another card's half-typed answer, focus, in-flight submit or
  // submitted state.
  for (const [callId, entry] of state.pendingCards) {
    if (!incoming.has(callId)) {
      entry.root.remove();
      state.pendingCards.delete(callId);
    }
  }
  // Reorder only when the next expected node differs. Unconditionally
  // appendChild-ing an already-positioned card detaches/reinserts it, which
  // drops focus in a real DOM and needlessly rewrites the panel every frame.
  let cursor = els.pendingQuestionsList.firstChild;
  for (const item of items) {
    const promptText = item.questions.map((q) => q.prompt).join("\n");
    const optionsKey = pendingOptionsKey(item);
    let entry = state.pendingCards.get(item.callId);
    if (!entry) {
      entry = buildPendingQuestionCard(item);
      entry.promptText = promptText;
      entry.optionsKey = optionsKey;
      state.pendingCards.set(item.callId, entry);
    } else if (entry.optionsKey !== optionsKey) {
      // 同一 call_id 的选项集合变了：文本框与选项按钮不能就地互换，重建卡片并
      // 保留草稿/已提交/选中状态。
      const rebuilt = buildPendingQuestionCard(item);
      rebuilt.promptText = promptText;
      rebuilt.optionsKey = optionsKey;
      rebuilt.submitted = entry.submitted;
      rebuilt.chosen = entry.chosen;
      if (entry.input && rebuilt.input) rebuilt.input.value = entry.input.value;
      if (entry.root === cursor) cursor = cursor.nextSibling;
      els.pendingQuestionsList.insertBefore(rebuilt.root, entry.root);
      entry.root.remove();
      state.pendingCards.set(item.callId, rebuilt);
      entry = rebuilt;
    } else if (entry.promptText !== promptText) {
      // Same call id, changed prompt text: update labels in place; keep the
      // input value and submission state.
      const prompt = entry.root.querySelector(".pending-question-prompt");
      if (prompt) prompt.textContent = promptText;
      const label = entry.root.querySelector(".pending-question-field .sr-only");
      if (label) label.textContent = "回答：" + promptText;
      if (entry.input) entry.input.setAttribute("aria-label", "回答：" + promptText);
      entry.promptText = promptText;
    }
    if (entry.root === cursor) {
      cursor = cursor.nextSibling;   // already in place: do not touch the node
    } else {
      els.pendingQuestionsList.insertBefore(entry.root, cursor);
    }
  }
  state.pendingQuestions = items;
  els.pendingQuestionsPanel.hidden = false;
  syncPendingQuestionCards();
}

/* 回答一张卡片：POST 现有 /prompt，携带该卡片自己的 call_id。点选选项提交所点
   选项的 id，文本框提交输入的原文（与阻塞面板同一规则，同一条 POST 路径）；
   失败时保留状态并显示既有 banner；成功后卡片标记「已提交」，等下一次 status 帧
   移除。 */
async function submitPendingAnswer(callId, optionId) {
  const entry = state.pendingCards.get(callId);
  if (!entry || entry.pending || entry.submitted || !state.sessionId) return;
  const choice = typeof optionId === "string" ? optionId : "";
  // 只 trim 用来判断是否空白，提交的是原文：输入 " x " 必须命中 " x " 这个
  // 选项，不能被改写成 "x"（服务端先精确匹配 id，再在自由文本回退里 trim）。
  const raw = choice || (entry.input ? entry.input.value : "");
  if (!raw.trim()) {
    entry.status.textContent = "请输入回答后再提交。";
    if (entry.input) entry.input.focus();
    return;
  }
  const text = raw;
  const captured = {
    sid: state.sessionId,
    wid: state.workspace ? state.workspace.id : "",
    entry,
  };
  const current = () => state.sessionId === captured.sid
    && !!state.workspace && state.workspace.id === captured.wid
    && state.pendingCards.get(callId) === entry;
  entry.pending = true;
  entry.chosen = choice;
  syncPendingQuestionCards();
  entry.status.textContent = "正在提交…";
  try {
    const res = await api("/api/sessions/" + encodeURIComponent(captured.sid) + "/prompt",
      { method: "POST", body: JSON.stringify({ text, call_id: callId }) });
    if (!current()) return;   // 切走/面板已重建：迟到结果绝不作用于新卡片
    if (res.status !== 202) {
      const detail = await res.text().catch(() => "");
      if (!current()) return;
      throw new Error("HTTP " + res.status + (detail ? "：" + detail : ""));
    }
    entry.submitted = true;
    entry.status.textContent = "已提交";
  } catch (e) {
    if (!current()) return;
    setBanner("⚠ 回答未发送：" + e.message, true);
    entry.status.textContent = "未发送，请重试";
    entry.chosen = "";
  } finally {
    if (state.pendingCards.get(callId) === entry) {
      entry.pending = false;
      syncPendingQuestionCards();
    }
  }
}

function applyStatus(statusPayload) {
  const payload = statusPayload && typeof statusPayload === "object"
    ? statusPayload : { status: statusPayload };
  const previousStatus = state.status;
  state.status = payload.status || "Idle";
  // 压缩边界：进入 Compacting 封口（压缩摘要的 delta 绝不续写压缩前的助手
  // 气泡），离开 Compacting 收尾（丢弃没有 durable 对应物的脚手架气泡）。
  // 手动 /compact 没有 Display 前置通知，所以信号取状态而不是通知文本。
  if (state.status === "Compacting" && previousStatus !== "Compacting") {
    beginCompactionStream(state.acc);
  } else if (previousStatus === "Compacting" && state.status !== "Compacting") {
    endCompactionStream(state.acc);
  }
  if (state.status === "WaitingInput") renderWaitingInput(payload);
  else clearWaitingInput();
  // 异步问题与阻塞式 WaitingInput 相互独立：两者可同时可见，普通 composer
  // 始终可用。空/缺失 pending_questions（含 openSession 的 applyStatus("Idle")）
  // 会移除面板；相同集合只同步状态，不重建输入框。
  renderPendingQuestions(payload);
  els.chatStatus.textContent = statusLabel(state.status);
  els.chatStatus.className = "status-chip " + statusChipClass(state.status);
  els.chatStatus.setAttribute("role", "status");
  els.chatStatus.setAttribute("aria-live", "polite");
  els.chatStatus.setAttribute("aria-label", "当前会话状态：" + statusLabel(state.status));
  const busy = isRunningStatus(state.status);
  els.cancelBtn.disabled = !busy;         // Busy/Compacting 时可取消
  els.compactBtn.disabled = busy || state.status === "WaitingInput";
  // Finished：会话不再接受输入，禁用输入区（busy 的 subagent 仍可排队输入）
  const finished = !!state.status && state.status.startsWith("Finished");
  if (state.status !== "WaitingInput") {
    els.sendBtn.disabled = finished || !!state.waitingSubmit;
    els.promptInput.disabled = finished || !!state.waitingSubmit;
  }
  if (finished) {
    const s = (state.lastList || []).find((x) => x.id === state.sessionId);
    els.promptInput.placeholder = s && s.parent_session_id
      ? "子任务已结束，无法继续发送"
      : "会话已结束";
  } else if (state.status !== "WaitingInput") {
    els.promptInput.placeholder = PROMPT_PLACEHOLDER;  // 恢复默认（openSession 每次 applyStatus("Idle") 已重置）
  }
  syncComposerDraftLock();
  // 回合结束（回到 Idle）：撤销挂起的节流帧、清在途标记，并用完整原文重算
  // 一次 markdown，让表格/代码块/公式与 history 渲染完全一致；同时停思考动画。
  if (!busy && state.acc) {
    // 幂等：文本没变（含重复收到同一个 Idle）就不写 innerHTML——无谓的
    // 整体重写会打断用户正在进行的文本选择。空文本同样跳过。
    finishStreamingAssistant(state.acc);
    if (state.acc.thinkingEl) {
      const dot = state.acc.thinkDot || state.acc.thinkingEl.querySelector(".think-dot");
      if (dot) {
        dot.classList.remove("active");
        dot.classList.add("done");
      }
    }
  }
}

/* 渲染用量行：只显示当前上下文占用——最近一次正常模型请求的 Usage 事件的
   context_input / context_window（当前进程值）。不再展示全会话累计输入/输出
   （state.sessionUsage 不参与显示）。百分比与完整上下文分别渲染，窄屏可优先
   保留短标签而不依赖整行省略号。formatUsageLine 是纯函数（测试可直接断言）；
   applyUsage 在 SSE Usage 事件（含初始 snapshot 恢复）时调用，refreshUsageLine
   在 /usage 响应到达时重刷同一行。压缩成功后 runner 发出的 Usage 仍携带压缩前
   基线（refresh_context=false），此时 state.usagePreCompaction 为 true →
   追加“（压缩前）”标注，避免旧的高百分比误导；下一次普通轮的 fresh Usage
   到达时标注被清除。 */
function formatUsageLine(live) {
  const l = live || {};
  if (l.context_input == null) return { detail: "", pct: "", high: false };
  const suffix = state.usagePreCompaction ? "（压缩前）" : "";
  if (l.context_window) {
    const pct = Math.round(l.context_input / l.context_window * 100);
    return {
      detail: "上下文 " + l.context_input + "/" + l.context_window + " tok" + suffix,
      pct: pct + "%",
      high: pct >= 80,
    };
  }
  return { detail: "上下文 " + l.context_input + " tok" + suffix, pct: "", high: false };
}

function renderUsageLine(live) {
  const line = formatUsageLine(live);
  if (!line.detail) return;
  els.usageInfo.textContent = "用量: ";
  if (line.pct) els.usageInfo.appendChild(el("span", "usage-pct", line.pct));
  els.usageInfo.appendChild(el("span", "usage-detail", (line.pct ? " · " : "") + line.detail));
  els.usageInfo.classList.toggle("has-percent", !!line.pct);
  // >=80% 接近自动压缩阈值：标红提醒（两个语义片段共同继承）。
  els.usageInfo.classList.toggle("usage-high", line.high);
}

function applyUsage(usage) {
  if (!usage || typeof usage !== "object") return;
  state.lastUsage = usage;   // 记下最近一次 live 值：/usage 响应到达时按它重刷
  renderUsageLine(usage);
}

/* /usage 历史累计到达后重刷用量行（context 沿用最近 live 值——累计输入/
   输出已不再展示）；尚无 live Usage 事件时整行不显示（与旧行为一致：
   无数据不强行渲染空行）。 */
function refreshUsageLine() {
  renderUsageLine(state.lastUsage || null);
}
