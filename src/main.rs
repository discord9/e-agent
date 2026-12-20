use std::backtrace::Backtrace;
use std::ffi::OsStr;
use std::fmt;
use std::io::{ErrorKind, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, anyhow};
use e_agent::agent::{AgentEvent, AudioPart, ImagePart, preview};
use e_agent::codex_auth::{login, logout};
use e_agent::runner::{IdlePolicy, SessionHandle, SessionResult, SessionStatus, SessionTask};
use e_agent::session_factory::{SessionFactory, UnfinishedPolicy};
use e_agent::tui;
use unicode_width::UnicodeWidthStr;

const BUILD_VERSION: &str = env!("CARGO_PKG_VERSION");

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let raw_arguments: Vec<String> = std::env::args().skip(1).collect();
    match version_requested(&raw_arguments) {
        Ok(true) => {
            println!("{}", version_line());
            return Ok(());
        }
        Err(error) => {
            eprintln!("e-agent: {error:#}");
            std::process::exit(1);
        }
        Ok(false) => {}
    }
    e_agent::init_logging()?;
    install_panic_hook();
    notify_crash_if_exists();
    if let Err(error) = run(raw_arguments).await {
        let text = format!("{error:#}");
        if let Some(friendly) = friendly_failure(&text) {
            eprintln!("{friendly}");
        } else {
            eprintln!("e-agent: {text}");
        }
        std::process::exit(1);
    }
    Ok(())
}

fn version_line() -> String {
    let commit = env!("E_AGENT_COMMIT");
    if commit == "unknown" {
        format!("e-agent {BUILD_VERSION}")
    } else {
        format!("e-agent {BUILD_VERSION} ({commit})")
    }
}

fn version_requested(arguments: &[String]) -> anyhow::Result<bool> {
    let Some(flag) = arguments
        .iter()
        .find(|argument| matches!(argument.as_str(), "--version" | "-V"))
    else {
        return Ok(false);
    };
    if arguments.len() != 1 {
        return Err(anyhow!("e-agent {flag} does not accept arguments"));
    }
    Ok(true)
}

/// Whether the invocation requests a read-only session (`--read-only`): the
/// same policy as a read-only role — no write/edit tools, no MCP tools, and
/// a narrowed read-only bash sandbox (no bash at all without the sandbox).
fn read_only_requested(arguments: &[String]) -> bool {
    arguments.iter().any(|argument| argument == "--read-only")
}

/// Recognize GreptimeDB concurrent-write conflicts (backend message carries
/// the fixed `concurrent write conflict` substring) and render a friendly
/// multi-line Chinese hint with the raw English detail kept below. Returns
/// `None` for any other text so callers print it unchanged.
fn friendly_failure(text: &str) -> Option<String> {
    if !text.contains("concurrent write conflict") {
        return None;
    }
    Some(
        [
            "会话被其他客户端占用，已停止写入以避免数据冲突。".to_owned(),
            "请关闭另一个 TUI / Web 窗口 / 导入工具后再试，或新开会话继续。".to_owned(),
            format!("详情: {text}"),
        ]
        .join("\n"),
    )
}

async fn run(raw_arguments: Vec<String>) -> anyhow::Result<()> {
    if let Some(command) = raw_arguments
        .first()
        .filter(|value| *value == "login" || *value == "logout")
    {
        if raw_arguments.len() != 1 {
            return Err(anyhow!("e-agent {command} does not accept arguments"));
        }
        if command == "login" {
            login().await?;
            println!("ChatGPT login saved.");
        } else {
            logout()?;
            println!("ChatGPT login removed.");
        }
        return Ok(());
    }
    if raw_arguments.first().map(String::as_str) == Some("usage") {
        return usage_command(raw_arguments).await;
    }
    let mut base_url = None;
    let mut model = None;
    let mut profile = None;
    let mut workspace = None;
    let mut session: Option<String> = None;
    let mut fork: Option<String> = None;
    let mut at: Option<usize> = None;
    let mut max_rounds = None;
    let mut repl_mode = false;
    let mut serve_mode = false;
    let mut host = None;
    let mut port = None;
    let mut prompt = Vec::new();
    let read_only = read_only_requested(&raw_arguments);
    let mut raw_arguments = raw_arguments;
    // `e-agent web` subcommand: a first non-empty positional "web" selects
    // headless serve mode, equivalent to `--serve`.
    if let Some(position) = raw_arguments
        .iter()
        .position(|argument| !argument.is_empty())
        && raw_arguments[position] == "web"
    {
        raw_arguments.remove(position);
        serve_mode = true;
    }
    let mut arguments = raw_arguments.into_iter();
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--base-url" => base_url = Some(next_value(&mut arguments, "--base-url")?),
            "--model" => model = Some(next_value(&mut arguments, "--model")?),
            "--profile" => profile = Some(next_value(&mut arguments, "--profile")?),
            "--workspace" => workspace = Some(next_value(&mut arguments, "--workspace")?),
            "--session" | "-s" => session = Some(next_value(&mut arguments, "--session")?),
            "--fork" => fork = Some(next_value(&mut arguments, "--fork")?),
            "--at" => {
                let value = next_value(&mut arguments, "--at")?;
                let parsed = value.parse::<usize>().ok().filter(|n| *n > 0);
                at = Some(parsed.with_context(|| {
                    format!("--at must be a 1-based entry index, got {value:?}")
                })?);
            }
            "--max-rounds" => {
                max_rounds = Some(
                    next_value(&mut arguments, "--max-rounds")?
                        .parse::<usize>()
                        .context("--max-rounds must be a positive integer")?,
                )
            }
            "--repl" => repl_mode = true,
            "--serve" => serve_mode = true,
            "--host" => host = Some(next_value(&mut arguments, "--host")?),
            "--port" | "-p" => {
                port = Some(
                    next_value(&mut arguments, &argument)?
                        .parse::<u16>()
                        .context("--port must be a number between 0 and 65535")?,
                )
            }
            "--read-only" => {} // consumed via read_only_requested above
            "--help" | "-h" => {
                println!(
                    "usage: e-agent --version|-V\n       e-agent login|logout\n       e-agent usage [--workspace PATH]\n       e-agent --serve [--host ADDR] [--port PORT] [--profile PROFILE] [--base-url URL] [--model MODEL] [--workspace PATH] [--read-only]\n       e-agent web [-p PORT] [--host ADDR] [--profile PROFILE] [--base-url URL] [--model MODEL] [--workspace PATH] [--read-only]\n       e-agent [--profile PROFILE] [--base-url URL] [--model MODEL] [--workspace PATH] [--session|-s ID] [--fork SESSION] [--at N] [--max-rounds N] [--read-only] [--repl] [PROMPT]\n\nwithout --session a fresh unique session id is created every launch;\npass --session <id> to resume it (ids print on startup);\npass --fork <id> to start a new session from a completed turn of an existing one\n(--at N forks at the N-th entry, 1-based and inclusive, and must be a turn boundary);\n--read-only applies the read-only role policy to the main session only (no write/edit tools, no MCP tools, narrowed bash sandbox); delegated subagents keep their full default toolset and can write — give their role template read_only = true to make them read-only too;\nthe web subcommand starts a headless HTTP server (default http://127.0.0.1:8766);\n--serve runs a headless HTTP server (default http://127.0.0.1:8766) with a token-authenticated /api and a web UI;\nthe usage subcommand prints token-usage statistics per session/model/kind (Greptime/SQLite backends only)"
                );
                return Ok(());
            }
            value => prompt.push(value.to_owned()),
        }
    }
    if at.is_some() && fork.is_none() {
        return Err(anyhow!("--at requires --fork <session-id>"));
    }
    if fork.is_some() && session.is_some() {
        return Err(anyhow!(
            "--fork cannot be combined with --session (the forked session gets a new id)"
        ));
    }
    // Headless mode: build the process-global factory once and hand it to
    // the HTTP server, which builds sessions on demand. Everything below
    // (TUI/REPL/stdin prompt handling) is skipped.
    if serve_mode {
        let factory = SessionFactory::new(
            match workspace {
                Some(path) => path.into(),
                None => std::env::current_dir()?,
            },
            profile.as_deref(),
            base_url,
            model,
            read_only,
            true,
        )?;
        return e_agent::server::run(
            factory,
            host.as_deref().unwrap_or("127.0.0.1"),
            port.unwrap_or(8766),
        )
        .await;
    }
    let tui_mode = prompt.is_empty() && std::io::stdout().is_terminal() && !repl_mode;
    let prompt = if prompt.is_empty() && !tui_mode && !repl_mode {
        let mut input = String::new();
        std::io::stdin().read_to_string(&mut input)?;
        input
    } else {
        prompt.join(" ")
    };
    if !tui_mode && !repl_mode && prompt.trim().is_empty() {
        return Err(anyhow!("a prompt argument or stdin content is required"));
    }
    // Resolve all process-global startup state once: workspace, config,
    // models, sandbox. Per-session construction happens in
    // SessionFactory::build.
    let factory = SessionFactory::new(
        match workspace {
            Some(path) => path.into(),
            None => std::env::current_dir()?,
        },
        profile.as_deref(),
        base_url,
        model,
        read_only,
        !tui_mode,
    )?;
    let session = match session {
        Some(name) => {
            e_agent::session::validate_session_name(&name)?;
            name
        }
        None => {
            let id = e_agent::session::new_id();
            // TUI mode shows the id in the input border instead (printing
            // here would pollute the screen before the alternate screen).
            // A --fork run replaces this placeholder with the forked id, so
            // do not announce it.
            if !tui_mode && fork.is_none() {
                eprintln!("e-agent: session {id}");
            }
            id
        }
    };
    // TUI-mode session-report guard: prints session info to stderr when
    // the function returns (regardless of Ok/Err).  Non-TUI sessions set
    // session=None so the guard is a no-op.
    let mut _tui_report = TuiSessionReport {
        session: if tui_mode {
            Some(session.clone())
        } else {
            None
        },
        success: false,
    };
    let fork_from = fork.map(|source| (source, at));
    let policy = if tui_mode || repl_mode {
        IdlePolicy::WaitForInput
    } else {
        IdlePolicy::FinishWhenIdle
    };
    let built = factory
        .build(
            &session,
            fork_from,
            max_rounds,
            policy,
            UnfinishedPolicy::Consume,
        )
        .await?;
    if tui_mode {
        // The fork (if any) happened inside build; report the effective id.
        _tui_report.session = Some(built.session.clone());
        let task = built.runner.start(None);
        // Parent session identity for the btw task's `parent_session_id` link.
        // The parent session's runner projects the btw task row; the child
        // session's runner projects tasks started inside that child.
        // Cloned before the moved `built.session` / `built.store` args below.
        let record_in = Some(e_agent::session_store::BackgroundRecord {
            root: factory.root().to_path_buf(),
            session: built.session.clone(),
            store: built.store.clone(),
        });
        // `/model <profile>` resolves profiles at runtime through the same
        // factory; shadow the factory with an Arc so the TUI can hold it.
        // The config watcher hot-reloads `[models]`/`[providers]`/`[roles]`
        // (and any other config the runtime reads) while the TUI runs.
        let factory = std::sync::Arc::new(factory);
        factory.spawn_config_watcher();
        let result = tui::run(
            built.handle,
            task,
            factory.root().to_path_buf(),
            built.session,
            built.background,
            built.sessions,
            built.model_name,
            built.role_name,
            factory.main_context_window(),
            built.store,
            factory.main_model().clone(),
            factory.workspace().clone(),
            factory.sandbox_policy(),
            factory.backend().clone(),
            read_only,
            record_in,
            built.local_permit,
            factory.clone(),
            factory.tui_keys()?,
        )
        .await;
        _tui_report.success = result.is_ok();
        return result;
    }
    let local_permit = built.local_permit;
    let task = built.runner.start((!repl_mode).then_some(prompt));
    if repl_mode {
        repl(
            built.handle,
            task,
            local_permit,
            factory.workspace().clone(),
        )
        .await
    } else {
        let (_, events, status) = built.handle.attach();
        let render = tokio::spawn(consume_stderr_events(events));
        task.join().await?;
        let result = status.borrow().clone();
        drop(built.handle);
        let _ = render.await;
        if let SessionStatus::Finished(SessionResult::Completed(Some(answer))) = result {
            println!("{answer}");
        }
        Ok(())
    }
}

/// `e-agent usage [--workspace PATH]` — token-usage statistics.
///
/// Aggregates the `usage_entries` table (Greptime/SQLite backends) per
/// (session, model, kind) and prints an aligned table: total input/output
/// tokens, 日均 (total / days since the session was created) and 平均速率
/// (total / seconds of session lifetime, shown per hour). A session with
/// no metadata row (or created in the last 24h) shows "-" for 日均/速率.
/// The JSONL backend has no usage table and prints a hint instead.
async fn usage_command(arguments: Vec<String>) -> anyhow::Result<()> {
    let mut workspace = None;
    let mut arguments = arguments.into_iter().skip(1);
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--workspace" => workspace = Some(next_value(&mut arguments, "--workspace")?),
            "--help" | "-h" => {
                println!("usage: e-agent usage [--workspace PATH]");
                return Ok(());
            }
            value => {
                return Err(anyhow!("e-agent usage does not accept argument {value:?}"));
            }
        }
    }
    let root = match workspace {
        Some(path) => PathBuf::from(path),
        None => std::env::current_dir()?,
    };
    let config = e_agent::config::Config::load_for_workspace(&root)?;
    let backend = config
        .as_ref()
        .map(|c| c.session_backend())
        .unwrap_or_default();
    let store = e_agent::session_store::SessionStore::connect_meta(&backend, &root).await?;
    let rows = store.usage_summary(&root).await?;
    if rows.is_empty() {
        println!(
            "工作区 {} 暂无 token 用量记录（JSONL 后端不记录用量，或还没有产生用量）。",
            root.display()
        );
        return Ok(());
    }
    // 会话创建/最近活跃时间（sessions 元数据表），用于日均与速率。
    let metas = store.list_meta(&root).await?;
    let meta_of: std::collections::HashMap<&str, &e_agent::session_store::SessionMeta> = metas
        .iter()
        .map(|meta| (meta.session_id.as_str(), meta))
        .collect();

    // 对齐打印：中文（CJK 双宽）按 2 列计。
    fn pad(text: &str, width: usize) -> String {
        let mut out = text.to_owned();
        let w = UnicodeWidthStr::width(text);
        if w < width {
            out.push_str(&" ".repeat(width - w));
        }
        out
    }

    let header = [
        "会话",
        "模型",
        "类型",
        "输入 tokens",
        "输出 tokens",
        "合计",
        "日均",
        "速率/小时",
    ];
    let mut lines: Vec<Vec<String>> = Vec::with_capacity(rows.len());
    for row in &rows {
        let total = row.input_tokens + row.output_tokens;
        let (daily, rate) = match meta_of.get(row.session_id.as_str()) {
            Some(meta) => {
                let now = chrono::Utc::now().naive_utc();
                let days = (now - meta.created_at).num_days();
                let daily = if days > 0 {
                    format!("{}", total / days as u64)
                } else {
                    "-".to_owned()
                };
                let secs = (meta.last_active_at - meta.created_at).num_seconds();
                let rate = if secs > 0 {
                    format!(
                        "{}",
                        ((total as f64) / (secs as f64 / 3600.0)).round() as u64
                    )
                } else {
                    "-".to_owned()
                };
                (daily, rate)
            }
            None => ("-".to_owned(), "-".to_owned()),
        };
        lines.push(vec![
            preview(&row.session_id, 24),
            row.model.clone(),
            row.kind.clone(),
            row.input_tokens.to_string(),
            row.output_tokens.to_string(),
            total.to_string(),
            daily,
            rate,
        ]);
    }
    let mut widths = [0usize; 8];
    for (i, head) in header.iter().enumerate() {
        widths[i] = UnicodeWidthStr::width(*head);
    }
    for line in &lines {
        for (i, cell) in line.iter().enumerate() {
            widths[i] = widths[i].max(UnicodeWidthStr::width(cell.as_str()));
        }
    }
    let render = |cells: &[String]| {
        cells
            .iter()
            .enumerate()
            .map(|(i, cell)| pad(cell, widths[i]))
            .collect::<Vec<_>>()
            .join("  ")
    };
    let header: Vec<String> = header.iter().map(|head| head.to_string()).collect();
    println!("{}", render(&header));
    for line in &lines {
        println!("{}", render(line));
    }
    let total_input: u64 = rows.iter().map(|row| row.input_tokens).sum();
    let total_output: u64 = rows.iter().map(|row| row.output_tokens).sum();
    println!(
        "\n合计: 输入 {total_input} tokens, 输出 {total_output} tokens, 共 {} tokens（{} 行分组）",
        total_input + total_output,
        rows.len()
    );
    Ok(())
}

/// Lines printed by TuiSessionReport Drop (pure for testability).
fn tui_report_lines(session: &str, success: bool) -> Vec<String> {
    let resume = format!("e-agent: resume with: e-agent --session {session}");
    if success {
        vec![resume]
    } else {
        vec![
            format!("e-agent: session {session} (the failed turn may not have been persisted)"),
            resume,
        ]
    }
}

/// TUI-mode guard: prints session info to stderr on drop (terminal restored).
/// Non-TUI sessions set session=None and the guard is a no-op.
struct TuiSessionReport {
    session: Option<String>,
    success: bool,
}

impl Drop for TuiSessionReport {
    fn drop(&mut self) {
        let Some(session) = &self.session else {
            return;
        };
        for line in tui_report_lines(session, self.success) {
            eprintln!("{line}");
        }
    }
}

async fn consume_stderr_events(mut events: tokio::sync::broadcast::Receiver<AgentEvent>) {
    let mut streaming = false;
    let mut reasoning = false;
    while let Ok(event) = events.recv().await {
        match event {
            AgentEvent::PromptQueued(_) | AgentEvent::PromptConsumed => {}
            AgentEvent::UserPrompt { .. } => {}
            AgentEvent::Notice(text) | AgentEvent::Display(text) => {
                eprintln!("{}", text);
            }
            AgentEvent::Error(text) => eprintln!("error: {text}"),
            AgentEvent::AssistantText(text) => eprintln!("assistant: {}", preview(&text, 500)),
            AgentEvent::AssistantDelta(text) => {
                if reasoning {
                    eprintln!();
                    reasoning = false;
                }
                eprint!("{text}");
                streaming = true;
            }
            AgentEvent::ReasoningDelta(text) => {
                eprint!("\x1b[2m{text}\x1b[0m");
                reasoning = true;
            }
            AgentEvent::ToolCall {
                name, arguments, ..
            } => {
                if streaming || reasoning {
                    eprintln!();
                    streaming = false;
                    reasoning = false;
                }
                eprintln!("tool: {name} {}", preview(&arguments, 200))
            }
            AgentEvent::ToolResult {
                is_error, content, ..
            } => eprintln!(
                "  {}: {}",
                if is_error { "error" } else { "ok" },
                preview(&content, 500)
            ),
            AgentEvent::BackgroundCompleted {
                id,
                output,
                label,
                archived_only,
                ..
            } => {
                if archived_only {
                    // Main session: the report is panel/transcript archive
                    // material. The REPL chat is not interrupted; the batched
                    // Notice (with the read pointers) arrives when idle.
                    continue;
                }
                let title = label
                    .as_deref()
                    .filter(|l| !l.trim().is_empty())
                    .map(|l| format!(": {l}"))
                    .unwrap_or_default();
                eprintln!(
                    "background task {id} finished{title}: {}",
                    preview(&output, 500)
                );
            }
            AgentEvent::BackgroundCompletionNotice {
                output,
                archived_only,
                ..
            } => {
                if archived_only {
                    // See the previous arm: archive-only reports never
                    // interrupt the REPL chat.
                    continue;
                }
                // REPL/stderr: show a finite preview with middle ellipsis
                let lines: Vec<&str> = output.lines().collect();
                if lines.len() <= 8 && output.len() <= 500 {
                    for line in &lines {
                        eprintln!("  {line}");
                    }
                } else {
                    let head: Vec<&str> = lines.iter().take(5).copied().collect();
                    let tail: Vec<&str> = lines.iter().rev().take(3).rev().copied().collect();
                    let omitted = lines.len() - head.len() - tail.len();
                    for line in &head {
                        eprintln!("  {line}");
                    }
                    eprintln!(
                        "  … ({omitted} lines, {} chars omitted)",
                        output.len().saturating_sub(
                            head.iter().map(|l| l.len()).sum::<usize>()
                                + tail.iter().map(|l| l.len()).sum::<usize>()
                        )
                    );
                    for line in &tail {
                        eprintln!("  {line}");
                    }
                }
            }
            AgentEvent::GoalUpdated { goal } => match goal {
                Some(goal) => eprintln!(
                    "goal [{}] {} (rev {})",
                    goal.status.label(),
                    goal.objective,
                    goal.revision
                ),
                None => eprintln!("goal cleared"),
            },
            AgentEvent::GoalContinuation { continuation } => {
                eprintln!("goal continuation: {}", continuation.describe())
            }
            AgentEvent::Usage {
                context_input,
                context_window: _,
                session,
            } => eprintln!(
                "\x1b[2mctx {}, session {} in / {} out\x1b[0m",
                context_input, session.input_tokens, session.output_tokens
            ),
        }
    }
}

async fn repl(
    handle: SessionHandle,
    task: SessionTask,
    _local_permit: e_agent::session_factory::LocalSessionPermit,
    workspace: e_agent::workspace::Workspace,
) -> anyhow::Result<()> {
    let (_, events, mut status) = handle.attach();
    let render = tokio::spawn(consume_stderr_events(events));
    let stdin = std::io::stdin();
    // Image attached via `/image <path>`; rides along with the next prompt.
    let mut pending_image: Option<(String, ImagePart)> = None;
    // Audio attached via `/audio <path>`; rides along with the next prompt.
    let mut pending_audio: Option<(String, AudioPart)> = None;
    // Video attached via `/video <path>`; rides along with the next prompt.
    let mut pending_video: Option<(String, e_agent::video::VideoPart)> = None;
    // Answers already given for the OPEN blocking request, in asking order. A
    // request asking several questions is answered one line at a time and
    // submitted whole once the last one is given (see `repl_collect_answer`).
    let mut answers: Vec<(String, String)> = Vec::new();
    let mut answers_call_id: Option<String> = None;
    loop {
        // Dispatch the status we are IN on EVERY iteration, not only the one
        // seen before waiting for the runner: a prompt first wakes us on
        // `Busy`, so the blocking question arrives while we are INSIDE that
        // wait. Checking it only once before the wait would leave that
        // question unanswered forever. `borrow_and_update` marks the
        // dispatched value seen: a plain `borrow` left a question read here
        // unseen, so the `changed()` AFTER answering it returned immediately
        // for that same question and the next pipe line was offered to it.
        let current = status.borrow_and_update().clone();
        match current {
            // WaitingInput is readable by the REPL: consume one line as the
            // answer bound to the currently exposed request, rather than spin
            // waiting for Idle.
            SessionStatus::WaitingInput(request) => {
                // A DIFFERENT request starts at its first question; the same one
                // re-published keeps the answers already given below.
                if answers_call_id.as_deref() != Some(request.call_id.as_str()) {
                    answers.clear();
                    answers_call_id = Some(request.call_id.clone());
                }
                let Some(question) = request.questions.get(answers.len()) else {
                    continue;
                };
                eprintln!("{}", repl_question_title(&request, answers.len()));
                for option in &question.options {
                    match option.description.as_deref() {
                        Some(description) => {
                            eprintln!("  {} — {description} (id: {:?})", option.label, option.id)
                        }
                        None => eprintln!("  {} (id: {:?})", option.label, option.id),
                    }
                }
                print!("answer> ");
                std::io::stdout().flush()?;
                let mut answer = String::new();
                match stdin.read_line(&mut answer) {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(error) => return Err(error.into()),
                }
                let answer = repl_answer(question, &answer);
                if is_repl_exit(&answer) {
                    break;
                }
                if repl_answer_is_blank(&answer) {
                    // An all-blank line answers nothing. It is rejected HERE and
                    // the SAME question is asked again: an option id keeps its
                    // exact bytes, so `" x "` still counts as an answer.
                    eprintln!("e-agent: answer must not be empty");
                } else {
                    let call_id = request.call_id.clone();
                    // One question is the historical single-text submission; a
                    // batch collects this line and, once the LAST question is
                    // answered, submits the complete set in one command.
                    let submission = if request.questions.len() == 1 {
                        handle.submit_prompt_with_call_id(Some(call_id), answer)
                    } else if let Some(complete) =
                        repl_collect_answer(&request, &mut answers, answer)
                    {
                        handle.submit_answers(call_id, complete)
                    } else {
                        continue; // ask the next question
                    };
                    match submission {
                        e_agent::runner::PromptSubmission::Conflict => {
                            eprintln!("e-agent: input request is stale");
                            answers.clear();
                        }
                        e_agent::runner::PromptSubmission::Closed => break,
                        e_agent::runner::PromptSubmission::Invalid(error) => {
                            // Nothing was accepted. Go back to the question the
                            // runner BLAMED (it writes its id) and drop that
                            // answer and the ones after it, so the human fixes
                            // the answer that was actually wrong — never a blind
                            // "last line again". Without a named question only
                            // the last line is dropped.
                            match repl_invalid_question_index(&request, &error) {
                                Some(index) => answers.truncate(index),
                                None => {
                                    answers.pop();
                                }
                            }
                            eprintln!("e-agent: {error}")
                        }
                        // The runner leaves WaitingInput (Busy) when it takes
                        // the answer: consume that transition here, so the next
                        // iteration reads a PROMPT line instead of offering the
                        // same stale question a second answer.
                        e_agent::runner::PromptSubmission::Answered => {
                            answers.clear();
                            status.changed().await?
                        }
                        e_agent::runner::PromptSubmission::Queued => unreachable!(),
                    }
                }
                continue;
            }
            // Finished is a terminal state: the watch channel gets no further
            // values, so waiting for Idle would hang forever. Report a failure
            // and end the REPL.
            SessionStatus::Finished(result) => {
                if let SessionResult::Failed(text) = result {
                    match friendly_failure(&text) {
                        Some(friendly) => eprintln!("{friendly}"),
                        None => eprintln!("e-agent: session failed: {text}"),
                    }
                }
                drop(handle);
                drop(task);
                render.abort();
                return Ok(());
            }
            // Anything else is a turn in flight: wait for the next status and
            // dispatch THAT one (it may be the question).
            SessionStatus::Idle => {}
            SessionStatus::Busy | SessionStatus::Compacting => {
                status.changed().await?;
                continue;
            }
        }
        print!("e-agent> ");
        std::io::stdout().flush()?;
        let mut line = String::new();
        match stdin.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::InvalidData => {
                eprintln!("e-agent: ignored invalid UTF-8 input");
                continue;
            }
            Err(error) => return Err(error.into()),
        }
        let trimmed = line.trim();
        if is_repl_exit(trimmed) {
            break;
        }
        // A bare attachment command (no path, including trailing whitespace)
        // prints usage and is never forwarded as a prompt — it also leaves
        // any pending attachment bound to the next message.
        if let Some(usage) = repl_attachment_usage(trimmed) {
            eprintln!("{usage}");
            continue;
        }
        match trimmed {
            "" => {}
            "/compact" => {
                handle.compact();
                status.changed().await?;
            }
            "/goal" => {
                match handle.goal() {
                    Some(goal) => eprintln!(
                        "goal [{}] {} ({}, rev {})",
                        goal.status.label(),
                        goal.objective,
                        goal.id,
                        goal.revision
                    ),
                    None => eprintln!("no goal set（创建：/goal set <目标>）"),
                }
                eprintln!(
                    "goal continuation: {}",
                    handle.goal_continuation().describe()
                );
            }
            command if command == "/goal continue" || command.starts_with("/goal continue ") => {
                let raw = command.strip_prefix("/goal continue").unwrap();
                match e_agent::agent::GoalContinuationBudget::parse(raw) {
                    Ok(budget) => {
                        if !handle.continue_goal(budget) {
                            eprintln!("goal command not accepted: session is finished or closed");
                        }
                    }
                    Err(usage) => {
                        eprintln!("用法：/goal continue [N|Nt|Nr]，{usage}；省略参数=不限")
                    }
                }
            }
            command if command.starts_with("/goal ") => {
                // Human goal mutation through the SAME SessionHandle
                // transport as the TUI/web (no second persistence path);
                // the runner persists the GoalUpdated entry and fans the
                // result/error back as an event.
                let rest = command.trim_start_matches("/goal").trim();
                let set = rest.strip_prefix("set ").map(str::trim);
                let action = match rest {
                    "pause" => Some(e_agent::agent::GoalAction::Pause),
                    "resume" => Some(e_agent::agent::GoalAction::Resume),
                    "clear" => Some(e_agent::agent::GoalAction::Clear),
                    _ => None,
                };
                match (set, action) {
                    (Some(objective), _) if !objective.is_empty() => {
                        handle.goal_command(e_agent::runner::GoalCommand::Create {
                            objective: objective.to_owned(),
                            success_criteria: Vec::new(),
                        });
                    }
                    (_, Some(action)) => {
                        handle.goal_command(e_agent::runner::GoalCommand::Action(action));
                    }
                    _ => eprintln!(
                        "用法：/goal set <目标>（创建）；/goal pause|resume|clear（状态操作）；/goal continue [N|Nt|Nr]（启动实时继续：数字/t 为净新增 token 上限（估算），k/m/b=千/百万/十亿 token，r 为自动回合上限，留空=不限，重设替换）；/goal（查看 goal 与续跑状态）"
                    ),
                }
            }
            command if command.starts_with("/image ") => {
                // Entrance A (human attaches an image): store it in the
                // global content-addressed store and attach it to the next
                // prompt. The placeholder line also reaches the model text.
                let path = command.trim_start_matches("/image").trim();
                match e_agent::agent::attach_image_from_path(path) {
                    Ok(part) => {
                        pending_image = Some((path.to_owned(), part));
                        eprintln!("[image attached: {path}]");
                    }
                    Err(error) => eprintln!("e-agent: {error}"),
                }
            }
            command if command.starts_with("/audio ") => {
                // Human attaches an audio clip (wav/mp3): validate the real
                // container header, store the bytes in the global
                // content-addressed audio store, and attach the reference to
                // the next prompt. The placeholder line also reaches the
                // model text.
                let path = command.trim_start_matches("/audio").trim();
                match e_agent::agent::attach_audio_from_path(path) {
                    Ok(part) => {
                        pending_audio = Some((path.to_owned(), part));
                        eprintln!("[audio attached: {path}]");
                    }
                    Err(error) => eprintln!("e-agent: {error}"),
                }
            }
            command if command.starts_with("/video ") => {
                // Human attaches one video clip: read through the workspace
                // capability (bounded), validate/probe it through the shared
                // video store, and attach the reference to the next prompt.
                // The placeholder line also reaches the model text.
                let path = command.trim_start_matches("/video").trim();
                match attach_video_from_workspace(&workspace, path).await {
                    Ok(part) => {
                        pending_video = Some((path.to_owned(), part));
                        eprintln!("[video attached: {path}]");
                    }
                    Err(error) => eprintln!("e-agent: {error}"),
                }
            }
            prompt => {
                let image = pending_image.take();
                let audio = pending_audio.take();
                let video = pending_video.take();
                if image.is_none() && audio.is_none() && video.is_none() {
                    handle.prompt(prompt);
                } else {
                    let mut text = prompt.to_owned();
                    let mut images = Vec::new();
                    let mut audios = Vec::new();
                    let mut videos = Vec::new();
                    if let Some((path, part)) = image {
                        text.push_str(&format!("\n[image attached: {path}]"));
                        images.push(part);
                    }
                    if let Some((path, clip)) = audio {
                        text.push_str(&format!("\n[audio attached: {path}]"));
                        audios.push(clip);
                    }
                    if let Some((path, part)) = video {
                        text.push_str(&format!("\n[video attached: {path}]"));
                        videos.push(part);
                    }
                    handle.prompt_with_attachments(text, images, audios, videos);
                }
                status.changed().await?;
            }
        }
    }
    drop(handle);
    drop(task);
    render.abort();
    Ok(())
}

/// Usage line for a bare attachment command (`/image`, `/audio`, `/video`
/// without a path — trailing whitespace included). None for every other line,
/// so the REPL never forwards a bare command as a prompt.
fn repl_attachment_usage(command: &str) -> Option<String> {
    match command.trim() {
        "/image" | "/audio" | "/video" => Some(format!("用法：{} <path>", command.trim())),
        _ => None,
    }
}

/// Attach one manual video from the workspace: bounded capability-relative
/// read, MIME sniffed from the extension whitelist, then validated, probed,
/// and stored by the shared video store.
async fn attach_video_from_workspace(
    workspace: &e_agent::workspace::Workspace,
    path: &str,
) -> Result<e_agent::video::VideoPart, String> {
    let mime = e_agent::video::video_mime_from_extension(path).ok_or_else(|| {
        format!("unsupported video type for {path}: expected .mp4, .m4v, .mov, .webm, or .mkv")
    })?;
    let bytes = workspace.read_media(path)?;
    e_agent::video::store_video(&bytes, mime).await
}

fn is_repl_exit(line: &str) -> bool {
    matches!(line, "/exit" | "/quit")
}

/// Normalize one REPL answer line for the question it answers.
///
/// A question with fixed options is answered by an option id, and an id is an
/// identity: strip only a COMPLETE line terminator (`\r\n` or `\n`) and keep
/// every other byte, including surrounding spaces (`" x "` and `"x"` may be
/// two different options). A final unterminated line (a piped `--repl` at EOF)
/// has no terminator, so its trailing `\r` belongs to the id. A free-text
/// question has no identity to protect, so its answer keeps the existing trim.
fn repl_answer(question: &e_agent::runner::UserQuestion, raw: &str) -> String {
    let line = raw
        .strip_suffix("\r\n")
        .or_else(|| raw.strip_suffix('\n'))
        .unwrap_or(raw);
    if question.options.is_empty() {
        line.trim().to_owned()
    } else {
        line.to_owned()
    }
}

/// Whether one REPL line answers nothing. Only the DECISION trims: an option id
/// is an identity, so `" x "` is a real answer and `"   "` is not.
fn repl_answer_is_blank(answer: &str) -> bool {
    answer.trim().is_empty()
}

/// The index of the question a runner `Invalid` text blames, so the REPL
/// re-asks the answer that was actually refused instead of blindly dropping the
/// last line. The id comes from the message PREFIX only
/// ([`e_agent::runner::invalid_question_id`]): the body quotes the submitted
/// text and the allowed option ids, which may contain another question's marker.
fn repl_invalid_question_index(
    request: &e_agent::runner::UserInputRequest,
    error: &str,
) -> Option<usize> {
    let id = e_agent::runner::invalid_question_id(error)?;
    request
        .questions
        .iter()
        .position(|question| question.id == id)
}

/// The header line the REPL prints for the question at `index`: the prompt,
/// prefixed with `(i/N)` when the request asks more than one question, so the
/// human knows another one follows. A one-question request prints exactly the
/// prompt, as before.
fn repl_question_title(request: &e_agent::runner::UserInputRequest, index: usize) -> String {
    let prompt = &request.questions[index].prompt;
    if request.questions.len() > 1 {
        format!("({}/{}) {prompt}", index + 1, request.questions.len())
    } else {
        prompt.clone()
    }
}

/// Collect one REPL answer for the question at `answers.len()` of `request`.
/// `None` while more questions remain (the REPL then shows the next one);
/// `Some` with the COMPLETE ordered answer set once the last question is
/// answered, which the caller submits in one `submit_answers` call — a batch is
/// never submitted halfway.
fn repl_collect_answer(
    request: &e_agent::runner::UserInputRequest,
    answers: &mut Vec<(String, String)>,
    answer: String,
) -> Option<Vec<(String, String)>> {
    let question = request.questions.get(answers.len())?;
    answers.push((question.id.clone(), answer));
    if answers.len() < request.questions.len() {
        return None;
    }
    Some(answers.clone())
}

fn next_value(arguments: &mut impl Iterator<Item = String>, flag: &str) -> anyhow::Result<String> {
    arguments
        .next()
        .ok_or_else(|| anyhow!("{flag} requires a value"))
}

// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~
// Panic crash diagnostics
// ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

/// Resolve crash directory from env, pure for testability.
fn crash_dir_inner(xdg: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
    if let Some(x) = xdg
        && !x.is_empty()
    {
        Some(PathBuf::from(x).join("e-agent/crash"))
    } else {
        home.map(|h| PathBuf::from(h).join(".config/e-agent/crash"))
    }
}
fn crash_dir() -> Option<PathBuf> {
    crash_dir_inner(
        std::env::var_os("XDG_STATE_HOME").as_deref(),
        e_agent::home_dir()
            .as_deref()
            .map(std::path::Path::as_os_str),
    )
}

/// Build crash report string (pure, for testability).
fn format_crash_report(ts: u64, thread: &str, location: Option<&str>, bt: &str) -> String {
    let mut r = format!("timestamp: {ts}\nthread: {thread}\n");
    if let Some(loc) = location {
        r.push_str(&format!("location: {loc}\n"));
    }
    r.push_str("panic payload omitted\nbacktrace:\n");
    r.push_str(bt);
    if !bt.ends_with('\n') {
        r.push('\n');
    }
    r
}

/// Create the crash directory without changing permissions on its config parent.
///
/// The directory may already exist from an older version; in that case only the
/// `crash` directory itself is made private.
fn create_private_crash_dir(dir: &Path) -> Result<(), String> {
    let parent = dir
        .parent()
        .ok_or_else(|| format!("invalid crash directory: {}", dir.display()))?;
    std::fs::create_dir_all(parent)
        .map_err(|error| format!("create {}: {error}", parent.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        match std::fs::DirBuilder::new().mode(0o700).create(dir) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => return Err(format!("create {}: {error}", dir.display())),
        }
        if !dir.is_dir() {
            return Err(format!("create {}: not a directory", dir.display()));
        }
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|error| format!("set permissions on {}: {error}", dir.display()))?;
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir(dir)
            .or_else(|error| {
                if error.kind() == ErrorKind::AlreadyExists {
                    Ok(())
                } else {
                    Err(error)
                }
            })
            .map_err(|error| format!("create {}: {error}", dir.display()))?;
        if !dir.is_dir() {
            return Err(format!("create {}: not a directory", dir.display()));
        }
    }
    Ok(())
}

fn open_private_crash_file(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

fn make_crash_file_private(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

/// Atomically replace `latest.log` with a private crash report.
///
/// Errors are returned to the panic hook, which is deliberately responsible
/// for printing them without invoking any further error-handling machinery.
fn write_crash_report(dir: &Path, report: &str) -> Result<PathBuf, String> {
    create_private_crash_dir(dir)?;
    let latest = dir.join("latest.log");
    let tmp = latest.with_extension("tmp");
    let mut file = open_private_crash_file(&tmp)
        .map_err(|error| format!("create {}: {error}", tmp.display()))?;
    make_crash_file_private(&tmp)
        .map_err(|error| format!("set permissions on {}: {error}", tmp.display()))?;
    file.write_all(report.as_bytes())
        .map_err(|error| format!("write {}: {error}", tmp.display()))?;
    file.sync_all()
        .map_err(|error| format!("sync {}: {error}", tmp.display()))?;
    drop(file);
    std::fs::rename(&tmp, &latest)
        .map_err(|error| format!("rename {} to {}: {error}", tmp.display(), latest.display()))?;
    Ok(latest)
}

/// Write a panic diagnostic without panicking again if stderr is unavailable.
fn panic_stderr(args: fmt::Arguments<'_>) {
    let mut stderr = std::io::stderr().lock();
    let _ = stderr.write_fmt(args);
}

/// Install the global hook. Rust calls it even for a Tokio task panic that is
/// later observed as a `JoinError`, so this hook only restores the TUI on the
/// main thread. It reports all panics but does not decide process fatality.
fn install_panic_hook() {
    // Do not call the previous hook: it conditionally prints a backtrace based
    // on RUST_BACKTRACE, and would duplicate the forced stack below. The panic
    // payload remains deliberately omitted because it can contain secrets.
    let _previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current()
            .name()
            .unwrap_or("<unnamed>")
            .to_owned();
        if thread == "main" {
            // A main-thread panic is normally fatal. Restore before writing a
            // potentially long stack so it is visible outside the TUI.
            let _ = crossterm::terminal::disable_raw_mode();
            let _ = crossterm::execute!(
                std::io::stderr(),
                crossterm::terminal::LeaveAlternateScreen,
                crossterm::cursor::Show,
            );
        }

        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()));
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let bt = Backtrace::force_capture();
        let backtrace = format!("{bt:#}");
        let report = format_crash_report(ts, &thread, location.as_deref(), &backtrace);
        let write_result = crash_dir().map(|dir| write_crash_report(&dir, &report));

        // Keep this self-contained and non-recursive: a hook can run while
        // unwinding, and a Tokio worker panic may be caught by its JoinHandle.
        let mut diagnostic =
            format!("e-agent: Rust panic on thread {thread} (panic payload omitted)\n");
        if let Some(location) = location {
            diagnostic.push_str(&format!("  location: {location}\n"));
        }
        if thread != "main" {
            diagnostic.push_str(
                "  note: a non-main Tokio task panic may be caught as a JoinError; this diagnostic alone is not a fatal application status.\n",
            );
        }
        diagnostic.push_str(&format!("  backtrace:\n{backtrace}"));
        if !diagnostic.ends_with('\n') {
            diagnostic.push('\n');
        }
        match write_result {
            Some(Ok(path)) => {
                diagnostic.push_str(&format!("e-agent: crash report: {}\n", path.display()))
            }
            Some(Err(error)) => {
                diagnostic.push_str(&format!("e-agent: crash report write failed: {error}\n"))
            }
            None => diagnostic
                .push_str("e-agent: crash report write failed: no XDG_STATE_HOME or HOME\n"),
        }
        panic_stderr(format_args!("{diagnostic}"));
    }));
}

/// Acknowledge a previous crash: print brief notice and rename to
/// `previous.log` so the notice is one-shot. Returns `true` if a crash
/// file was found and acknowledged.
fn acknowledge_crash(latest: &Path, previous: &Path) -> bool {
    let content = match std::fs::read_to_string(latest) {
        Ok(content) => content,
        Err(error) if error.kind() == ErrorKind::NotFound => return false,
        Err(error) => {
            eprintln!(
                "e-agent: crash report read failed ({}): {error}",
                latest.display()
            );
            return false;
        }
    };
    let location = content
        .lines()
        .find_map(|line| line.strip_prefix("location: "))
        .unwrap_or("<unknown>");
    eprintln!("e-agent: previous crash at {location}");
    let report_path = match std::fs::rename(latest, previous) {
        Ok(()) => previous,
        Err(error) => {
            eprintln!(
                "e-agent: crash report rename failed ({} to {}): {error}",
                latest.display(),
                previous.display()
            );
            latest
        }
    };
    eprintln!("  crash report: {}", report_path.display());
    true
}

fn notify_crash_if_exists() {
    let Some(dir) = crash_dir() else { return };
    acknowledge_crash(&dir.join("latest.log"), &dir.join("previous.log"));
}

// The skill scan + disclosure-index helpers live in session_factory.rs (the
// factory's constructor owns the startup snapshot and the main-session
// read-only skills capability); main_tests.rs imports them directly.

#[cfg(test)]
#[path = "main_tests.rs"]
mod tests;
