//! Behavior-audit experiment harness: replay REAL e-agent session entries
//! through the agent's ACTUAL context projection.
//!
//! Usage:
//!   behavior_audit_harness --help
//!   behavior_audit_harness [--context-prefix FILE] [FILE | -]
//!
//! Reads JSONL from `FILE` (or stdin when `FILE` is absent or `-`). Each line
//! is either a raw `e_agent::agent::SessionEntry` JSON — a JSONL session line
//! or a SQLite/GreptimeDB `payload` column value — or the
//! `{"seq": <int>, "entry": <SessionEntry>}` envelope. Envelope sequences
//! supply synthetic locations for bounded output receipts; raw entries have
//! no location. An optional prefix file supplies the agent's system context.
//!
//! Known current `SessionEntry` variants are deserialized with `serde_json`;
//! a malformed known entry is a hard error. A line whose TOP-LEVEL `type` is
//! unknown (a future entry kind) is skipped and counted, so one newer entry
//! never fails a whole file.
//!
//! The kept entries are handed to a real `Agent` built with e-agent's real
//! builtin tool specs ([`builtins_with_bash_timeout`], bound to a temporary
//! workspace) and a stub `Model` that panics if it is ever called. The
//! harness then calls `Agent::restore_history` + `Agent::context_request` and
//! prints ONE JSON object to stdout:
//!
//! ```json
//! {"messages": [...], "tool_specs": [...], "entries": 12, "skipped_unknown": 1}
//! ```
//!
//! `messages` is the literal `Vec<Message>` returned by
//! `Agent::context_request` (the internal projection; the provider wire
//! conversion in `src/model.rs` is a separate step), and `tool_specs` is the
//! literal `ToolSpec` set of a session with this harness's builtins.
//!
//! The harness performs no network access, no model calls, no tool execution,
//! and no DB access; the temporary workspace is removed on exit. It is an
//! experiment tool, not part of the agent's runtime behavior.

use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::{Value, json};

use e_agent::agent::{
    Agent, AssistantMessage, Message, Model, ModelDeltaKind, SessionEntry, ToolSpec, Usage,
};
use e_agent::session_store::{EntryLocation, LocatedKey};
use e_agent::tools::builtins_with_bash_timeout;
use e_agent::workspace::Workspace;

const USAGE: &str = "\
behavior_audit_harness — replay real e-agent session entries through Agent::context_request

Usage:
  behavior_audit_harness [--help]
  behavior_audit_harness [--context-prefix FILE] [FILE | -]

Reads JSONL from FILE (stdin when FILE is absent or `-`). Each line is either
a raw SessionEntry JSON (a JSONL session line or a DB payload value) or
{\"seq\": <int>, \"entry\": <SessionEntry>}. Unknown top-level \"type\" values
are skipped and counted; a malformed known entry is a hard error. Envelope
sequences are used for truncated-output refs; refs are not resolvable here.
--context-prefix FILE reads UTF-8 system context to prepend to the messages.

Writes one JSON object to stdout:
  {\"messages\": [...], \"tool_specs\": [...], \"entries\": N, \"skipped_unknown\": K}

`messages` is the literal Vec<Message> from Agent::context_request (internal
projection, not the provider wire JSON); `tool_specs` is the session's literal
ToolSpec set. The model is a stub that panics if called, tools are never
executed, and no network/DB access happens. A temporary workspace is created
and removed.";

/// How many times the stub model was asked to complete. The harness must
/// leave this at zero; its tests assert that.
static MODEL_CALLS: AtomicUsize = AtomicUsize::new(0);

/// The model seam the harness installs: the agent must never call it, so a
/// call is a programming error, not a recoverable state.
struct StubModel;

#[async_trait::async_trait]
impl Model for StubModel {
    async fn complete(
        &mut self,
        _messages: &[Message],
        _tools: &[ToolSpec],
        _on_delta: Option<&mut (dyn for<'a> FnMut(ModelDeltaKind, &'a str) + Send)>,
    ) -> anyhow::Result<(AssistantMessage, Option<Usage>)> {
        MODEL_CALLS.fetch_add(1, Ordering::SeqCst);
        panic!("the behavior-audit harness must never call the model");
    }

    fn name(&self) -> &str {
        "behavior-audit-stub"
    }
}

/// `ToolSpec` (`src/agent.rs`) derives `Clone, Debug, PartialEq` but NOT
/// `Serialize`, so the harness serializes the struct's three actual fields
/// through a borrowed projection instead of inventing a schema: the emitted
/// object is exactly `{"name", "description", "parameters"}`. If `ToolSpec`
/// ever gains a field, this mirror is the one place to update (the smallest
/// public-API alternative is a `Serialize` derive on `ToolSpec` itself).
#[derive(Serialize)]
struct ToolSpecJson<'a> {
    name: &'a str,
    description: &'a str,
    parameters: &'a Value,
}

impl<'a> From<&'a ToolSpec> for ToolSpecJson<'a> {
    fn from(spec: &'a ToolSpec) -> Self {
        Self {
            name: &spec.name,
            description: &spec.description,
            parameters: &spec.parameters,
        }
    }
}

/// A throwaway workspace so the builtin tools bind their real capability
/// root without touching the caller's directory. Removed on drop.
struct TempWorkspace {
    path: PathBuf,
}

impl TempWorkspace {
    fn create() -> Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let unique = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "e-agent-behavior-audit-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path)
            .with_context(|| format!("cannot create the temporary workspace {}", path.display()))?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.path) {
            eprintln!(
                "warning: cannot remove the temporary workspace {}: {error}",
                self.path.display()
            );
        }
    }
}

/// Result of reading one JSONL input: the entries this agent version knows
/// how to apply, plus how many future-format lines were skipped.
#[derive(Debug)]
struct ParsedHistory {
    entries: Vec<SessionEntry>,
    locations: Vec<Option<EntryLocation>>,
    skipped_unknown: usize,
}

/// The agent's actual projection of a restored history.
struct ContextBundle {
    messages: Vec<Message>,
    tool_specs: Vec<ToolSpec>,
}

fn main() {
    let stdin = io::stdin();
    let stdout = io::stdout();
    if let Err(error) = run_cli(std::env::args().skip(1), stdin.lock(), stdout.lock()) {
        eprintln!("error: {error:#}");
        std::process::exit(1);
    }
}

fn run_cli(
    args: impl IntoIterator<Item = String>,
    stdin: impl BufRead,
    mut out: impl Write,
) -> Result<()> {
    let mut args = args.into_iter();
    let mut path = None;
    let mut prefix_path = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                writeln!(out, "{USAGE}")?;
                return Ok(());
            }
            "--context-prefix" => {
                if prefix_path.is_some() {
                    bail!("--context-prefix can only be specified once");
                }
                prefix_path = Some(
                    args.next()
                        .context("--context-prefix requires a file path")?,
                );
            }
            _ if arg.starts_with('-') && arg != "-" => bail!("unknown option {arg}\n\n{USAGE}"),
            _ if path.is_none() => path = Some(arg),
            _ => bail!("unexpected argument {arg}\n\n{USAGE}"),
        }
    }
    let prefix = prefix_path
        .map(|path| {
            std::fs::read_to_string(&path)
                .with_context(|| format!("cannot read context prefix {path}"))
        })
        .transpose()?;
    match path.as_deref() {
        None | Some("-") => run(stdin, out, prefix),
        Some(path) => {
            let file = std::fs::File::open(path).with_context(|| format!("cannot open {path}"))?;
            run(BufReader::new(file), out, prefix)
        }
    }
}

/// The whole harness: parse JSONL, rebuild the real agent context, emit the
/// report.
fn run(reader: impl BufRead, out: impl Write, prefix: Option<String>) -> Result<()> {
    let history = parse_entries(reader)?;
    let entry_count = history.entries.len();
    let skipped_unknown = history.skipped_unknown;
    let ContextBundle {
        messages,
        tool_specs,
    } = build_context(history, prefix)?;
    let tool_specs: Vec<ToolSpecJson<'_>> = tool_specs.iter().map(ToolSpecJson::from).collect();
    let report = json!({
        "messages": messages,
        "tool_specs": tool_specs,
        "entries": entry_count,
        "skipped_unknown": skipped_unknown,
    });
    let mut out = out;
    serde_json::to_writer(&mut out, &report).context("cannot serialize the harness report")?;
    writeln!(out).context("cannot write the harness report")?;
    Ok(())
}

/// Deserialize one `SessionEntry` per non-empty line.
///
/// A line whose top-level `type` tag is unknown is skipped (a future format
/// must never fail the whole file); anything else that fails to parse is a
/// hard error. Unknown-tag detection uses serde's own error text
/// (`unknown variant \`<tag>\`, expected one of ...`), so the recognized set
/// stays owned by the `SessionEntry` enum and is never duplicated here.
fn parse_entries(reader: impl BufRead) -> Result<ParsedHistory> {
    let mut entries = Vec::new();
    let mut locations = Vec::new();
    let mut skipped_unknown = 0usize;
    for (index, line) in reader.lines().enumerate() {
        let line_number = index + 1;
        let line =
            line.with_context(|| format!("line {line_number}: cannot read the input line"))?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let value: Value = serde_json::from_str(trimmed)
            .with_context(|| format!("line {line_number}: not valid JSON"))?;
        // A raw entry's own type takes precedence over an `entry` field.
        let (entry, location) = match &value {
            Value::Object(object)
                if !object.contains_key("type") && object.contains_key("entry") =>
            {
                let seq = object.get("seq").and_then(Value::as_i64).with_context(|| {
                    format!("line {line_number}: envelope `seq` must be a signed 64-bit integer")
                })?;
                // The envelope has only a sequence, not a backend identity or
                // payload hash. These locations reproduce direct projection refs;
                // this harness has no session store to resolve them.
                let location = EntryLocation {
                    backend: "jsonl",
                    fingerprint: String::new(),
                    backend_fp: String::new(),
                    session: String::new(),
                    key: LocatedKey::Jsonl { ordinal: seq },
                    entry_hash: String::new(),
                };
                (&object["entry"], Some(location))
            }
            _ => (&value, None),
        };
        let tag = entry.get("type").and_then(Value::as_str);
        match serde_json::from_value::<SessionEntry>(entry.clone()) {
            Ok(entry) => {
                entries.push(entry);
                locations.push(location);
            }
            Err(error) => match tag {
                Some(tag) if is_unknown_top_level_type(&error.to_string(), tag) => {
                    skipped_unknown += 1;
                }
                Some(tag) => {
                    return Err(error).with_context(|| {
                        format!(
                            "line {line_number}: malformed `{tag}` session entry \
                             (known variants must parse strictly)"
                        )
                    });
                }
                None => {
                    return Err(error).with_context(|| {
                        format!(
                            "line {line_number}: malformed session entry \
                             (no top-level `type` tag; known variants must parse strictly)"
                        )
                    });
                }
            },
        }
    }
    Ok(ParsedHistory {
        entries,
        locations,
        skipped_unknown,
    })
}

/// True exactly when serde rejected the entry's own top-level `type` tag.
/// The expected-variant list in the message is serde's, not ours.
fn is_unknown_top_level_type(message: &str, tag: &str) -> bool {
    message.starts_with(&format!("unknown variant `{tag}`"))
}

/// Build the real agent (real builtin tool specs, stub model) and project the
/// restored history through `Agent::context_request`.
fn build_context(history: ParsedHistory, prefix: Option<String>) -> Result<ContextBundle> {
    let workspace = TempWorkspace::create()?;
    let root = Workspace::new(workspace.path())
        .map_err(|error| anyhow::anyhow!("cannot open the temporary workspace: {error}"))?;
    let (tools, _background) = builtins_with_bash_timeout(
        root,
        // No bwrap policy: the harness never runs bash, so no sandbox is
        // needed to produce the actual tool specs.
        None,
        false,
        Some(Duration::from_secs(600)),
        Some(Duration::from_secs(120)),
    );
    // `Agent::tool_specs` is `pub(crate)`; collect the same actual specs from
    // the tools before `Agent::new` takes ownership of them.
    let tool_specs: Vec<ToolSpec> = tools.iter().map(|tool| tool.spec()).collect();
    let mut agent = Agent::new(Box::new(StubModel), tools);
    agent.restore_history(history.entries);
    agent.restore_locations(history.locations);
    if let Some(prefix) = prefix {
        agent.set_context_prefix(prefix);
    }
    Ok(ContextBundle {
        messages: agent.context_request(),
        tool_specs,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// A hand-written CURRENT-format JSONL fixture: a pre-compaction turn, a
    /// compaction with a retained current prompt, a notice, a structured
    /// background completion, a complete tool round, a goal update, an audit
    /// error, and a fork marker.
    const CURRENT_FIXTURE: &str = r#"{"type":"message","message":{"User":{"content":"old question","images":[]}}}
{"type":"message","message":{"Assistant":{"content":null,"tool_calls":[{"id":"call_old","name":"bash","arguments":"{\"command\":\"false\"}"}],"reasoning":null}}}
{"type":"message","message":{"Tool":{"call_id":"call_old","name":"bash","content":"command failed","is_error":true}}}
{"type":"compaction","summary":"rolled up the build investigation","retained":[{"User":{"content":"current question","images":[]}},{"Assistant":{"content":"looking into it","tool_calls":[]}}],"current_prompt_at":0}
{"type":"notice","text":"[background task 7 completed] killed by the user"}
{"type":"background_completion","id":42,"output":"build ok\n","label":"cargo build","status":"completed","exit_code":0}
{"type":"message","message":{"User":{"content":"now finish the task","images":[]}}}
{"type":"message","message":{"Assistant":{"content":"running the suite","tool_calls":[{"id":"call_new","name":"bash","arguments":"{\"command\":\"cargo test\"}"}],"reasoning":"plan: run tests"}}}
{"type":"message","message":{"Tool":{"call_id":"call_new","name":"bash","content":"test result: ok","is_error":false}}}
{"type":"goal_updated","goal":{"id":"goal-1","revision":2,"objective":"ship the behavior audit harness","success_criteria":["tests pass"],"status":"active","progress":"halfway","evidence":[],"blocked_reason":null}}
{"type":"error","text":"provider returned 500"}
{"type":"forked_from","source":"parent-session","at":3}
"#;

    fn parse(input: &str) -> ParsedHistory {
        parse_entries(Cursor::new(input)).expect("fixture must parse")
    }

    fn user_content(message: &Message) -> &str {
        match message {
            Message::User { content, .. } => content,
            other => panic!("expected a user message, got {other:?}"),
        }
    }

    #[test]
    fn current_format_fixture_projects_actual_context() {
        let history = parse(CURRENT_FIXTURE);
        assert_eq!(history.skipped_unknown, 0);
        assert_eq!(history.entries.len(), 12);
        let ContextBundle {
            messages,
            tool_specs,
        } = build_context(history, None).expect("context must build");

        // 1 session-goal message + compaction summary + retained tail +
        // notice + background completion + prompt + assistant + tool.
        assert_eq!(messages.len(), 9, "{messages:#?}");

        // The newest GoalUpdated is projected as a leading system message.
        let Message::System { content } = &messages[0] else {
            panic!(
                "expected the session-goal system message, got {:?}",
                messages[0]
            );
        };
        assert!(content.starts_with("[session goal]\n"), "{content}");
        assert!(
            content.contains("ship the behavior audit harness"),
            "{content}"
        );
        assert!(content.contains("active"), "{content}");

        // The newest compaction summary opens the history projection; the
        // pre-compaction turn is gone from the model context.
        assert_eq!(
            user_content(&messages[1]),
            "[compacted summary of earlier conversation]\nrolled up the build investigation"
        );
        assert_eq!(user_content(&messages[2]), "current question");

        let Message::Assistant(retained_assistant) = &messages[3] else {
            panic!(
                "expected the retained assistant message, got {:?}",
                messages[3]
            );
        };
        assert_eq!(
            retained_assistant.content.as_deref(),
            Some("looking into it")
        );
        assert!(retained_assistant.tool_calls.is_empty());

        // Notice → user message with the persisted text verbatim.
        assert_eq!(
            user_content(&messages[4]),
            "[background task 7 completed] killed by the user"
        );
        // BackgroundCompletion → user message with the id/label header and
        // the full persisted output.
        assert_eq!(
            user_content(&messages[5]),
            "[background task 42 completed: cargo build]\nbuild ok\n"
        );
        assert_eq!(user_content(&messages[6]), "now finish the task");

        let Message::Assistant(assistant) = &messages[7] else {
            panic!("expected an assistant message, got {:?}", messages[7]);
        };
        assert_eq!(assistant.content.as_deref(), Some("running the suite"));
        // Reasoning is persisted history, carried by the internal projection
        // (the provider wire strips it later).
        assert_eq!(assistant.reasoning.as_deref(), Some("plan: run tests"));
        assert_eq!(assistant.tool_calls.len(), 1);
        assert_eq!(assistant.tool_calls[0].id, "call_new");
        assert_eq!(assistant.tool_calls[0].name, "bash");
        assert_eq!(
            assistant.tool_calls[0].arguments,
            "{\"command\":\"cargo test\"}"
        );

        assert!(matches!(
            &messages[8],
            Message::Tool {
                call_id,
                name,
                content,
                is_error: false,
                ..
            } if call_id == "call_new" && name == "bash" && content == "test result: ok"
        ));

        // Audit-only entries never reach the provider projection.
        for message in &messages {
            let text = format!("{message:?}");
            assert!(!text.contains("old question"), "{text}");
            assert!(!text.contains("provider returned 500"), "{text}");
            assert!(!text.contains("forked from"), "{text}");
        }

        // The tool specs are the actual current builtins, with real
        // descriptions/parameters — not a hand-written list.
        let names: Vec<&str> = tool_specs.iter().map(|spec| spec.name.as_str()).collect();
        for expected in [
            "read_file",
            "write_file",
            "edit_file",
            "notes",
            "bash",
            "get_goal",
            "update_goal",
            "request_compaction",
            "get_context_usage",
            "read_output",
            "history",
        ] {
            assert!(
                names.contains(&expected),
                "missing tool `{expected}`: {names:?}"
            );
        }
        for spec in &tool_specs {
            assert!(
                !spec.description.is_empty(),
                "empty description for {}",
                spec.name
            );
            assert!(
                spec.parameters.is_object(),
                "{} has non-object parameters",
                spec.name
            );
        }

        // The emitted tool-spec object is exactly the ToolSpec fields.
        let value = serde_json::to_value(ToolSpecJson::from(&tool_specs[0])).unwrap();
        let mut keys: Vec<&String> = value.as_object().unwrap().keys().collect();
        keys.sort();
        assert_eq!(keys, ["description", "name", "parameters"]);
    }

    #[test]
    fn unknown_future_entry_is_skipped_and_counted() {
        let input = r#"{"type":"message","message":{"User":{"content":"first","images":[]}}}
{"type":"future_entry","payload":{"anything":[1,2,3]}}
{"seq":9,"entry":{"type":"another_future_entry"}}
{"type":"notice","text":"after"}
"#;
        let history = parse(input);
        assert_eq!(history.skipped_unknown, 2);
        assert_eq!(history.entries.len(), 2);
        let messages = build_context(history, None).unwrap().messages;
        assert_eq!(messages.len(), 2, "{messages:#?}");
        assert_eq!(user_content(&messages[0]), "first");
        assert_eq!(user_content(&messages[1]), "after");
    }

    #[test]
    fn seq_envelope_parses_like_a_raw_entry() {
        let input = r#"{"seq":0,"entry":{"type":"message","message":{"User":{"content":"wrapped","images":[]}}}}
{"seq":1,"entry":{"type":"message","message":{"Assistant":{"content":"answer","tool_calls":[]}}}}
"#;
        let history = parse(input);
        assert_eq!(history.skipped_unknown, 0);
        assert_eq!(history.entries.len(), 2);
        let expected: SessionEntry = serde_json::from_value(json!({
            "type": "message",
            "message": {"User": {"content": "wrapped", "images": []}},
        }))
        .unwrap();
        assert_eq!(history.entries[0], expected);
        let messages = build_context(history, None).unwrap().messages;
        assert_eq!(user_content(&messages[0]), "wrapped");
        assert!(matches!(
            &messages[1],
            Message::Assistant(assistant) if assistant.content.as_deref() == Some("answer")
        ));
    }

    #[test]
    fn located_tool_output_is_bounded_but_raw_output_is_full() {
        let long_output = "x".repeat(e_agent::output_receipt::PROJECTION_THRESHOLD + 1000);
        let assistant = |id| {
            json!({"type":"message","message":{"Assistant":{
                "content":null,"tool_calls":[{"id":id,"name":"bash","arguments":"{}"}]
            }}})
        };
        let tool = |id| {
            json!({"type":"message","message":{"Tool":{
                "call_id":id,"name":"bash","content":long_output,"is_error":false
            }}})
        };
        let input = [
            assistant("raw"),
            json!({"seq":10,"entry":{"type":"future_entry"}}),
            tool("raw"),
            json!({"seq":11,"entry":assistant("located")}),
            json!({"type":"future_entry","entry":"not an envelope"}),
            json!({"seq":42,"entry":tool("located")}),
        ]
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
        let history = parse(&input);
        assert_eq!(history.skipped_unknown, 2);
        assert_eq!(history.entries.len(), 4);
        assert!(history.locations[0].is_none());
        assert!(history.locations[1].is_none());
        assert_eq!(history.locations[2].as_ref().unwrap().key.seq(), 11);
        assert_eq!(history.locations[3].as_ref().unwrap().key.seq(), 42);

        let messages = build_context(history, None).unwrap().messages;
        assert_eq!(messages.len(), 4);
        assert!(matches!(&messages[1], Message::Tool { content, .. } if content == &long_output));
        let Message::Tool { content, .. } = &messages[3] else {
            panic!("expected a tool result");
        };
        assert!(content.contains("[truncated: 1000 bytes omitted; read_output ref=eout1.42.t]"));
        assert!(content.len() < long_output.len());
    }

    #[test]
    fn context_prefix_file_precedes_session_goal() {
        let dir = TempWorkspace::create().unwrap();
        let prefix_path = dir.path().join("prefix.txt");
        let input_path = dir.path().join("history.jsonl");
        std::fs::write(&prefix_path, "Main prompt\nAGENTS instructions\n").unwrap();
        std::fs::write(&input_path, CURRENT_FIXTURE).unwrap();
        let args = vec![
            input_path.to_str().unwrap().to_owned(),
            "--context-prefix".into(),
            prefix_path.to_str().unwrap().to_owned(),
        ];
        let mut output = Vec::new();
        run_cli(args, Cursor::new(""), &mut output).unwrap();
        let result: Value = serde_json::from_slice(&output).unwrap();
        let messages: Vec<Message> = serde_json::from_value(result["messages"].clone()).unwrap();
        assert!(matches!(
            &messages[0], Message::System { content } if content == "Main prompt\nAGENTS instructions\n"
        ));
        assert!(matches!(
            &messages[1], Message::System { content } if content.starts_with("[session goal]\n")
                && content.contains("ship the behavior audit harness")
        ));
        assert_eq!(
            user_content(&messages[2]),
            "[compacted summary of earlier conversation]\nrolled up the build investigation"
        );

        // The flag also works with stdin and is absent by default.
        let mut output = Vec::new();
        run_cli(
            [
                "--context-prefix".into(),
                prefix_path.to_str().unwrap().to_owned(),
                "-".into(),
            ],
            Cursor::new(CURRENT_FIXTURE),
            &mut output,
        )
        .unwrap();
        let stdin_result: Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(stdin_result["messages"], result["messages"]);
        let mut output = Vec::new();
        run_cli(Vec::new(), Cursor::new(CURRENT_FIXTURE), &mut output).unwrap();
        let default_result: Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(
            default_result["messages"].as_array().unwrap(),
            &result["messages"].as_array().unwrap()[1..]
        );
    }

    #[test]
    fn context_prefix_cli_reports_missing_or_invalid_file() {
        let mut output = Vec::new();
        let error = run_cli(["--context-prefix".into()], Cursor::new(""), &mut output).unwrap_err();
        assert!(format!("{error:#}").contains("--context-prefix requires a file path"));
        assert!(output.is_empty());

        let dir = TempWorkspace::create().unwrap();
        let prefix_path = dir.path().join("not-utf8.txt");
        std::fs::write(&prefix_path, [0xff]).unwrap();
        let error = run_cli(
            [
                "--context-prefix".into(),
                prefix_path.to_str().unwrap().to_owned(),
            ],
            Cursor::new(""),
            &mut output,
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("cannot read context prefix"));
        assert!(output.is_empty());
    }

    #[test]
    fn envelope_requires_an_integer_sequence() {
        for seq in [Value::Null, json!("7"), json!(1.5)] {
            let input = json!({"seq":seq,"entry":{"type":"notice","text":"ok"}}).to_string();
            let error = parse_entries(Cursor::new(input)).unwrap_err();
            assert!(
                format!("{error:#}")
                    .contains("line 1: envelope `seq` must be a signed 64-bit integer")
            );
        }
        let error =
            parse_entries(Cursor::new(r#"{"entry":{"type":"notice","text":"ok"}}"#)).unwrap_err();
        assert!(format!("{error:#}").contains("line 1: envelope `seq`"));
    }

    #[test]
    fn malformed_known_entry_is_a_hard_error() {
        // A malformed row in the CURRENT format (same shape the session-store
        // tests use): a known variant whose payload is wrong must NOT be
        // silently skipped.
        let input = "{\"type\":\"message\",\"message\":{\"Assistant\":{\"content\":null,\"tool_calls\":\"notanarray\"}}}\n";
        let error = parse_entries(Cursor::new(input)).unwrap_err();
        let text = format!("{error:#}");
        assert!(text.contains("line 1"), "{text}");
        assert!(text.contains("malformed `message` session entry"), "{text}");

        // Invalid JSON and a missing tag fail with clear, line-scoped errors.
        let error = parse_entries(Cursor::new("not json\n")).unwrap_err();
        assert!(format!("{error:#}").contains("line 1: not valid JSON"));

        let error = parse_entries(Cursor::new("{\"message\":{}}\n")).unwrap_err();
        assert!(format!("{error:#}").contains("line 1: malformed session entry"));
    }

    #[test]
    fn real_db_payload_samples_parse() {
        // Hand-copied CURRENT payload-column values (the same `SessionEntry`
        // JSON the JSONL backend writes), including the legacy
        // background-completion shape and the compaction provenance marker.
        let input = r#"{"message":{"User":{"images":[],"content":"variant"}},"type":"message"}
{"type":"compaction","summary":"old summary","retained":[],"no_current_prompt":true}
{"type":"goal_updated","goal":{"id":"g-1","revision":1,"objective":"audit behavior","success_criteria":[],"status":"paused","progress":"","evidence":[],"blocked_reason":null}}
{"type":"background_completion","id":7,"output":"done","label":"build"}
"#;
        let history = parse(input);
        assert_eq!(history.skipped_unknown, 0);
        assert_eq!(history.entries.len(), 4);
        let messages = build_context(history, None).unwrap().messages;
        // goal (system) + compaction summary + background completion
        assert_eq!(messages.len(), 3, "{messages:#?}");
        assert!(matches!(
            &messages[0],
            Message::System { content } if content.contains("audit behavior") && content.contains("paused")
        ));
        assert_eq!(
            user_content(&messages[1]),
            "[compacted summary of earlier conversation]\nold summary"
        );
        assert_eq!(
            user_content(&messages[2]),
            "[background task 7 completed: build]\ndone"
        );
    }

    #[test]
    fn harness_never_calls_the_model_or_executes_tools() {
        // StubModel::complete panics, so a model call would fail this test
        // outright; MODEL_CALLS is the explicit second guard. The bash tool
        // call names a marker path: reaching the assertion proves the tool
        // call was projected as data and never executed.
        let marker = std::env::temp_dir().join(format!(
            "e-agent-behavior-audit-marker-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&marker);
        let tool_arguments = json!({"command": format!("touch {}", marker.display())}).to_string();
        let input = [
            json!({"type":"message","message":{"User":{"content":"run it","images":[]}}}),
            json!({"type":"message","message":{"Assistant":{"content":null,"tool_calls":[
                {"id":"call_x","name":"bash","arguments":tool_arguments}
            ]}}}),
            json!({"type":"message","message":{"Tool":{
                "call_id":"call_x","name":"bash","content":"ok","is_error":false
            }}}),
        ]
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");

        let before = MODEL_CALLS.load(Ordering::SeqCst);
        let history = parse(&input);
        let messages = build_context(history, None).unwrap().messages;
        assert_eq!(MODEL_CALLS.load(Ordering::SeqCst), before);
        assert!(!marker.exists(), "the harness must never execute a tool");
        assert!(
            messages.iter().any(|message| matches!(
                message,
                Message::Assistant(assistant)
                    if assistant.tool_calls.iter().any(|call| call.name == "bash")
            )),
            "{messages:#?}"
        );
    }

    #[test]
    fn tool_spec_json_mirrors_the_actual_spec_fields() {
        let bundle = build_context(parse(""), None).unwrap();
        assert_eq!(bundle.messages.len(), 0, "an empty history has no messages");
        let bash = bundle
            .tool_specs
            .iter()
            .find(|spec| spec.name == "bash")
            .expect("bash must be a builtin");
        let value = serde_json::to_value(ToolSpecJson::from(bash)).unwrap();
        assert_eq!(value["name"], "bash");
        assert_eq!(value["description"], bash.description);
        assert_eq!(&value["parameters"], &bash.parameters);
    }
}
