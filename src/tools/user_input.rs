use serde_json::{Value, json};

use crate::agent::{Tool, ToolOutput, ToolSpec};

/// Marker tool: the session runner pauses for a human answer (blocking) or
/// registers a process-local question and returns immediately (`async`).
pub(crate) struct RequestUserInput;

#[async_trait::async_trait]
impl Tool for RequestUserInput {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "request_user_input".into(),
            description: "Ask the user one or more questions (up to 8 per call). Blocking mode \
                          (the default) pauses this turn until the user answers EVERY question: \
                          each gets its own card, and the answers come back together, one per \
                          question id. With `async: true` you may ask exactly ONE question: the \
                          call returns immediately with a receipt so you can continue, and the \
                          user's answer arrives later as a user message that quotes the original \
                          question. A question may carry `options`: they are SUGGESTIONS the user \
                          picks from as one click, and an option answer is that option's `id`; the \
                          human may always answer in their own words instead, and such an answer is \
                          its plain text. Without `options` the user types free text."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "questions": {
                        "type": "array",
                        "description": "One question per card the human must answer before the turn resumes. Question ids must be unique.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "id": {"type": "string"},
                                "prompt": {"type": "string"},
                                "options": {
                                    "type": "array",
                                    "description": "Suggested choices, not a closed list: clicking one answers with that option's `id`, and the user may always answer in their own words instead. Absent means the user types free text.",
                                    "items": {
                                        "type": "object",
                                        "properties": {
                                            "id": {"type": "string"},
                                            "label": {"type": "string"},
                                            "description": {"type": "string"}
                                        },
                                        "required": ["id", "label"],
                                        "additionalProperties": false
                                    },
                                    "minItems": 1
                                }
                            },
                            "required": ["id", "prompt"],
                            "additionalProperties": false
                        },
                        "minItems": 1,
                        "maxItems": 8
                    },
                    "async": {
                        "type": "boolean",
                        "description": "Do not pause this turn; the answer arrives later as a user message. An asynchronous call asks exactly one question."
                    }
                },
                "required": ["questions"],
                "additionalProperties": false
            }),
        }
    }

    async fn execute(&self, _: Value) -> Result<ToolOutput, String> {
        Err("request_user_input is executed by the session runner".into())
    }
}

/// One parsed `request_user_input` call: one or more questions plus the
/// blocking/async mode. `async: true` never parks the turn; the runner
/// registers the question in process memory and answers arrive later as a
/// durable user-shaped Notice.
pub(crate) struct ParsedQuestions {
    pub(crate) questions: Vec<crate::runner::UserQuestion>,
    pub(crate) is_async: bool,
}

/// The most questions one blocking call may ask. Every question becomes a card
/// a human must answer before the turn resumes, so a model must not turn one
/// call into a 50-question survey.
pub(crate) const MAX_QUESTIONS: usize = 8;

pub(crate) fn parse_questions(arguments: &str) -> Result<ParsedQuestions, String> {
    let value: Value = serde_json::from_str(arguments)
        .map_err(|_| "request_user_input arguments must be valid JSON".to_owned())?;
    let object = value
        .as_object()
        .ok_or_else(|| "request_user_input arguments must be an object".to_owned())?;
    if object
        .keys()
        .any(|key| key != "questions" && key != "async")
    {
        return Err("request_user_input accepts only `questions` and `async`".into());
    }
    let is_async = match object.get("async") {
        None => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return Err("request_user_input `async` must be a boolean".into()),
    };
    let questions = object
        .get("questions")
        .and_then(Value::as_array)
        .ok_or_else(|| "request_user_input requires `questions`".to_owned())?;
    if questions.is_empty() {
        return Err("request_user_input requires at least one question".into());
    }
    if questions.len() > MAX_QUESTIONS {
        return Err(format!(
            "request_user_input accepts at most {MAX_QUESTIONS} questions per call"
        ));
    }
    // An asynchronous question is answered later by a separate user message
    // that quotes ONE question, so a batch of them would arrive as an
    // unexplainable run of Notices.
    if is_async && questions.len() != 1 {
        return Err("`async` questions must be asked one at a time".into());
    }
    let mut parsed: Vec<crate::runner::UserQuestion> = Vec::with_capacity(questions.len());
    for item in questions {
        let question = parse_question(item)?;
        // An answer is identified by its question id, so ids are an identity:
        // a repeated one would make two cards answer the same question.
        if parsed.iter().any(|parsed| parsed.id == question.id) {
            return Err(format!(
                "request_user_input question ids must be unique: {}",
                question.id
            ));
        }
        parsed.push(question);
    }
    Ok(ParsedQuestions {
        questions: parsed,
        is_async,
    })
}

/// Parse one `questions` entry into a [`crate::runner::UserQuestion`].
fn parse_question(value: &Value) -> Result<crate::runner::UserQuestion, String> {
    let question = value
        .as_object()
        .ok_or_else(|| "request_user_input question must be an object".to_owned())?;
    if question
        .keys()
        .any(|key| key != "id" && key != "prompt" && key != "options")
    {
        return Err("request_user_input question has unsupported fields".into());
    }
    let id = question
        .get("id")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty() && value.chars().all(is_safe_id_char))
        .ok_or_else(|| "request_user_input question id must be a non-empty safe id".to_owned())?;
    let prompt = question
        .get("prompt")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| "request_user_input question prompt must be non-empty".to_owned())?;
    let options = parse_options(question.get("options"))?;
    Ok(crate::runner::UserQuestion {
        id: id.into(),
        prompt: prompt.into(),
        options,
        // A human asked this question may answer in their own words even
        // when options are offered: they are suggestions, not a closed list.
        free_text: true,
    })
}

/// Parse the optional fixed `options` of one question. Absent means today's
/// free-text question; a present list must be non-empty with unique,
/// non-empty ids and non-empty labels.
fn parse_options(value: Option<&Value>) -> Result<Vec<crate::runner::UserOption>, String> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let items = value
        .as_array()
        .ok_or_else(|| "request_user_input `options` must be an array".to_owned())?;
    if items.is_empty() {
        return Err("request_user_input `options` must contain at least one option".into());
    }
    let mut options: Vec<crate::runner::UserOption> = Vec::with_capacity(items.len());
    for item in items {
        let object = item
            .as_object()
            .ok_or_else(|| "request_user_input option must be an object".to_owned())?;
        if object
            .keys()
            .any(|key| key != "id" && key != "label" && key != "description")
        {
            return Err("request_user_input option has unsupported fields".into());
        }
        let id = object
            .get("id")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| "request_user_input option id must be non-empty".to_owned())?;
        let label = object
            .get("label")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| "request_user_input option label must be non-empty".to_owned())?;
        let description = match object.get("description") {
            None => None,
            Some(Value::String(text)) => Some(text.clone()),
            Some(_) => {
                return Err("request_user_input option description must be a string".into());
            }
        };
        if options.iter().any(|option| option.id == id) {
            return Err(format!(
                "request_user_input option ids must be unique: {id}"
            ));
        }
        options.push(crate::runner::UserOption {
            id: id.into(),
            label: label.into(),
            description,
        });
    }
    Ok(options)
}

fn is_safe_id_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-')
}
