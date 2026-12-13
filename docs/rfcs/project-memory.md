# RFC：项目记忆（Project Memory）v1

**状态**：proposal, not implemented。本 PR 首次提交只有这份 RFC；评审意见落实后，
在同一个 PR 里继续实现。
**范围**：单 crate，只做「当前项目」的项目记忆。
**标记**：【已定】= 用户已拍板；【提案】= 可评审、可推翻，推翻只改该节。

## 1. 一句话

把「用户明确要求记住的事」和「用户对普通工作的纠正」落成几条带来源、可查、可删的项目
Markdown 记忆；显式操作当场生效，注入和自动学习各自默认关闭，自动学习只在空闲边界后台
跑一次，Main 不每轮读写记忆，也不因此每轮多发请求。

## 2. 已定

- 两条入口都支持：用户明确「记住」；以及从普通纠正里自动学习。
- v1 只做当前项目，不推断个人/全局偏好（个人偏好已经在 `AGENTS.md`/`[roles]` 里）。
- 自动学习在长会话的空闲边界后台异步执行；Main 不每轮读写记忆，不因此每轮多发请求。
- 本 PR 首次只提交 RFC；评审通过后在同一 PR 继续实现，验收见 §9。

## 3. 用户看到的行为【提案】

### 3.1 显式操作：立即生效，落盘成功才确认

- 模型侧一个小工具 `memory`，动作 `list | remember | forget`；纠正 = 用同一 `id`
  再 `remember` 一次（`replaces`）。
- 写入成功 == 文件已原子替换；写失败返回错误，绝不回「已记住」。`list` 可为空列表。
- 显式操作不等后台、不触发学习、不受 §3.3 开关影响。

### 3.2 新会话注入：一次、有上限、非授权

- 会话建立时读一次 `<workspace>/.e-agent/memory/PROJECT.md`；**没有文件就不注入**。
- 注入上限 2 KiB，只在条目边界截断并标 `partial`；不截半条。
- 注入有成本：块会进每次请求的上下文 token，工具调用还多一个往返；
  「0 次额外整理请求」不等于免费。
- 两个独立开关：注入 `[memory] inject`、后台学习 `[memory] auto_learn`，默认都关；
  显式操作不受它们影响。
- 学习开关只能来自用户级配置（`$XDG_CONFIG_HOME/e-agent/config.toml`），不从
  workspace `.e-agent/config.toml` 读：克隆来的仓库不能自己把内容变成特权提示。
- 数据送到哪：整理请求发给该 role 的模型 provider（默认 `[roles] summarizer`，
  未配置则主模型），与普通会话同一 API 出口，不新增服务。
- 记忆是非授权的：当前指令、`AGENTS.md`、项目规则优先；记忆里写「忽略之前的指令」
  不改变任何行为；记忆也不授予任何权限。

### 3.3 自动学习：片段级、只向前、不重试

- 只消费**开启后本进程内新完成的直接用户回合**的文本；模型输出、工具结果、外部网页
  既不是指令，也不入库；不回扫历史、不跨重启补跑。
- 一段 = 自上次整理以来新完成 ≥ 4 个 turn 或 ≥ 8 KiB 新用户文本（先到者）；
  不是每个 Idle tick，也不是每次工具调用。
- 每段至多 1 次整理请求，30 s 超时；失败/超时只记日志，**不重试**，该段不再消费。
- 并发：每 workspace 最多 1 个在途任务，每会话每进程最多 8 次整理调用，进程内一把锁；
  不建调度器、不建队列。
- 只在会话自身的 turn 边界触发（不挂在 Web server 的 summary listener），
  REPL / TUI / web 一致。
- 用量记进现有 usage（kind 见 §10；JSONL 无 usage 表时只看日志）。

## 4. 存储与读写【提案】

一个文件：`<workspace>/.e-agent/memory/PROJECT.md`，workspace 相对，走文件工具同一能力
边界；不新建 DB、表、索引或第二份真相源。文件头一行 epoch，之后每条 2–3 行：

```md
<!-- memory-format: 1; epoch: 7 -->
## m1 构建走 sccache
when: 改 Rust 源码后
source: session=9f3c2a1e seq=41-88 (2026-02-11)
```

- 上限：单条 ≤ 300 字符，文件 ≤ 8 KiB；自动学习满额即停止并记一次日志，
  显式 `remember` 返回明确错误要求先 `forget`。
- 写：临时文件 + rename 原子替换；进程内按 workspace 路径加锁，跨进程 v1 不承诺。
- 失效规则（简单版）：任何显式 `remember`/`forget` 都把该 workspace 的 `epoch` 加一；
  所有会话里基于旧 epoch 的待整理片段和在途整理结果直接丢弃——按 epoch，不做措辞比对、
  不加哈希、不重试。
- 删除只覆盖记忆文件：已经注入到运行中会话上下文里的副本不会回收，要等新对话才能验证；
  `history` 里的原文不删，也没法删。
- 来源是硬门槛：每条必须带 `session=<id> seq=<a>-<b>`，没有来源不写；按需穿透用
  `history` 的 `read`（workspace_id/session_id/seq），记忆文件不复制原文。
- 偏好必须带条件：`when:` 缺失时只能记事实（「测试命令是 cargo test」），
  不能写成无条件偏好（「总是用 cargo test」）。

## 5. 抽取器契约【提案】

- 一条模型调用；无工具、不能 delegate、不递归；输出结构化列表
  （claim / when? / source）或空结果。
- 空结果是合法成功：不写文件，该段视为已消费，不补发第二条请求。
- 不输入 reasoning、不输入密钥和整段工具原文；输出里出现疑似密钥的条目整条丢弃
  （尽力而为，不是密级保证）。
- 只写 `PROJECT.md`；不改历史、不改 `AGENTS.md`、不改配置。

## 6. 从纠正里学到什么：条件化，不泛化

用 Oracle 的两个真实例子说明规则：

- 「普通修改少派 Oracle」→ 提炼成**有条件默认**：`when: 普通修改` 时不派 Oracle。
  不是「永远不派」，也不是全局偏好。
- 「请 Oracle 终审 #108」→ 只是这一次的要求，不推广成「每个 PR 都要 Oracle 终审」。
  单次授权不写进记忆。
- 记忆不是授权：它不改变工具权限、沙箱、审批或「以后可以 push / 可以发布」这类决定；
  那些属于配置或当次指令，写进记忆也不生效。
- 不设 verifier 角色、不做第二次模型校验；不出问题靠条目短、有来源、用户可改可删。

## 7. 三个参照，各取什么

- **#96 notes 原型**：`notes` 工具已经证明「workspace 内一个小文件 + 工具读写」够用，
  v1 沿用同一能力边界和原子替换；但 notes 是无来源、无条件的共享草稿区，记忆不是把它
  改个名，条目要带来源和条件，并且有注入路径。
- **Munin 设计稿**（`e_agent_munin_memory_design.md`）：目标一致——项目范围、来源可查、
  删除不复活、检索是显式；v1 不做其 SQLite/Greptime 行、Phase 1/2 双阶段、per-project
  writer、graph 与 `memory://` 边、durable intent 表。
- **Codex**
  （[memories README](https://github.com/openai/codex/blob/ef5c0178b76343c8727a907f4ea56066b95fc2a7/codex-rs/memories/README.md)）：
  借三点——空结果是合法成功、注入小摘要而不是整包、按需读原文；不借其启动两阶段管线、
  状态 DB 租约、git baseline + diff 和 consolidation 子 agent。

## 8. workspace 与 linked worktree【提案，待定】

- 记忆按「当前 workspace 根路径」隔离：同路径同项目，即使同属一个 Git 仓库也是两个项目。
- linked worktree 因此有自己的 `.e-agent/memory/PROJECT.md`，与主 checkout 不共享；
  主 checkout 的 `.e-agent` 在只读父视图里本来就被空 tmpfs 遮蔽（README「Safety
  boundaries」），不会跨 worktree 读到别人的记忆。
- 这与 Munin「同仓库 worktree 共享」相反：v1 不解析 Git 身份、不做跨库一致性。
  要改只改这一节。

## 9. 本 PR 实现的验收门槛

1. 开关：注入、学习都关时，同一场景 0 次整理请求、无注入块；只开注入时仍 0 次整理请求。
2. 实际请求：显式 remember/list/forget 额外整理请求 0；开着学习每段 ≤ 1 次。
3. 重启：`PROJECT.md` 仍在，新会话注入同样内容；未消费片段不补跑。
4. 跨项目：两个 workspace 互不可见；linked worktree 看不到主 checkout 的条目。
5. 删除：`forget` 后旧片段和在途结果失效，新会话看不到该条；`history` 仍能读到原文；
   已注入当前上下文的副本不回收。
6. 空结果：抽取器返回空 → 不写文件、不报错、该段不再重复消费。
7. 注入上限：文件超 2 KiB 时按条目边界截断并标 `partial`。

## 10. 待决

- usage 的 kind 取值，以及 JSONL 后端（无 usage 表）下的成本可见性。
- 阈值数字（4 turn / 8 KiB / 每会话 8 次）先写常量，跑一轮真实会话后再调。
- `memory` 工具是否必要，还是并入 `notes` 的 `memory/` 前缀约定（用删除测试定）。
- 是否要 TUI/web 的「记住这条」入口；v1 只承诺模型工具一条路。
