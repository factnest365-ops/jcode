//! `ask_user_question`: structured clarifying questions instead of guessing.
//!
//! Mirrors `@juicesharp/rpiv-ask-user-question` semantics: the model presents
//! 1-4 typed questions, each with 2-4 options (label + description, optional
//! markdown preview, optional multi-select), and the user's answers come back
//! as structured selections. The interactive prompt is routed through jcode's
//! existing stdin request channel, so any client that renders
//! `ServerEvent::StdinRequest` (the desktop overlay today) can answer.
//!
//! Validation errors use the reference error codes (`no_ui`, `no_questions`,
//! `empty_options`, `too_many_questions`, `duplicate_question`,
//! `duplicate_option_label`, `reserved_label`). A decline (empty reply, cancel,
//! timeout, or no UI attached) returns `cancelled: true` with a
//! `DECLINE_MESSAGE` envelope instead of failing the tool, so the model can
//! proceed on a best guess rather than leaving the turn broken.

use super::{Tool, ToolContext, ToolOutput};
use crate::tool::StdinInputRequest;
use anyhow::Result;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::Duration;

/// Returned when the user declines to answer (or no UI is reachable).
const DECLINE_MESSAGE: &str = "The user declined to answer. Proceed with your best guess.";
/// How long to wait for the user's reply before treating the question as
/// declined. Interactive prompts can sit while the user reads a long dialog.
const REPLY_TIMEOUT: Duration = Duration::from_secs(300);

/// Labels that are reserved for runtime UI rows and must never be used as
/// option labels.
const RESERVED_LABELS: &[&str] = &["Other", "Type something.", "Chat about this", "Next →"];

const MAX_QUESTIONS: usize = 4;
const MAX_OPTIONS: usize = 4;
const MIN_OPTIONS: usize = 2;
const MAX_HEADER_LEN: usize = 16;

#[derive(Deserialize)]
struct AskUserInput {
    questions: Vec<QuestionInput>,
}

#[derive(Deserialize)]
struct QuestionInput {
    question: String,
    #[serde(default)]
    header: Option<String>,
    options: Vec<OptionInput>,
    #[serde(default)]
    #[serde(rename = "multiSelect")]
    multi_select: bool,
}

#[derive(Deserialize)]
struct OptionInput {
    label: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    preview: Option<String>,
}

#[derive(Clone, Serialize)]
struct AnswerOutput {
    question_index: usize,
    question: String,
    kind: &'static str,
    answer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    selected: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    notes: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    preview: Option<String>,
}

#[derive(Serialize)]
struct DetailsOutput {
    answers: Vec<AnswerOutput>,
    cancelled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<&'static str>,
}

pub struct AskUserQuestionTool;

impl AskUserQuestionTool {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Tool for AskUserQuestionTool {
    fn name(&self) -> &str {
        "ask_user_question"
    }

    fn description(&self) -> &str {
        "Ask the user 1-4 structured clarifying questions instead of guessing. Each question \
         has 2-4 options with a label, description, optional markdown preview, and optional \
         multi-select. Returns the user's selections plus any free-text notes. Use this when \
         a decision would otherwise be a guess: project conventions, naming, scope, yes/no \
         choices, or preference calls. The user can also decline; when cancelled is true, \
         proceed with your best documented guess."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["questions"],
            "properties": {
                "intent": super::intent_schema_property(),
                "questions": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": 4,
                    "description": "1-4 structured questions.",
                    "items": {
                        "type": "object",
                        "required": ["question", "options"],
                        "properties": {
                            "question": {
                                "type": "string",
                                "description": "Full question text, ending with '?'."
                            },
                            "header": {
                                "type": "string",
                                "maxLength": 16,
                                "description": "Short chip label for the question."
                            },
                            "options": {
                                "type": "array",
                                "minItems": 2,
                                "maxItems": 4,
                                "items": {
                                    "type": "object",
                                    "required": ["label"],
                                    "properties": {
                                        "label": {
                                            "type": "string",
                                            "maxLength": 60,
                                            "description": "1-5 words; the selectable choice."
                                        },
                                        "description": {
                                            "type": "string",
                                            "description": "Explains the choice or its trade-off."
                                        },
                                        "preview": {
                                            "type": "string",
                                            "description": "Optional markdown shown next to the option."
                                        }
                                    }
                                }
                            },
                            "multiSelect": {
                                "type": "boolean",
                                "description": "Allow selecting multiple options. Default false."
                            }
                        }
                    }
                }
            }
        })
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput> {
        let params: AskUserInput = serde_json::from_value(input)?;
        let details = build_details(&params.questions, &ctx).await;
        let body = render_envelope(&details);
        let title = if details.cancelled {
            "ask_user_question: declined".to_string()
        } else {
            format!(
                "ask_user_question: {} answer(s)",
                details.answers.iter().filter(|a| a.answer.is_some()).count()
            )
        };
        Ok(ToolOutput::new(body).with_title(title))
    }
}

fn validate(questions: &[QuestionInput]) -> Option<&'static str> {
    if questions.is_empty() {
        return Some("no_questions");
    }
    if questions.len() > MAX_QUESTIONS {
        return Some("too_many_questions");
    }
    let mut seen_questions = std::collections::HashSet::new();
    for question in questions {
        if !seen_questions.insert(question.question.trim()) {
            return Some("duplicate_question");
        }
        if question.options.len() < MIN_OPTIONS || question.options.len() > MAX_OPTIONS {
            return Some("empty_options");
        }
        let mut seen_labels = std::collections::HashSet::new();
        for option in &question.options {
            if RESERVED_LABELS.contains(&option.label.as_str()) {
                return Some("reserved_label");
            }
            if !seen_labels.insert(option.label.trim()) {
                return Some("duplicate_option_label");
            }
        }
    }
    None
}

async fn build_details(questions: &[QuestionInput], ctx: &ToolContext) -> DetailsOutput {
    if let Some(error) = validate(questions) {
        return DetailsOutput {
            answers: Vec::new(),
            cancelled: true,
            error: Some(error),
        };
    }

    let Some(stdin_tx) = ctx.stdin_request_tx.clone() else {
        // No client is attached that can render an interactive prompt.
        return DetailsOutput {
            answers: Vec::new(),
            cancelled: true,
            error: Some("no_ui"),
        };
    };

    let (response_tx, response_rx) = tokio::sync::oneshot::channel();
    let request = StdinInputRequest {
        request_id: format!("ask-{}-{}", ctx.tool_call_id, ctx.message_id),
        prompt: render_prompt(questions),
        is_password: false,
        response_tx,
    };
    if stdin_tx.send(request).is_err() {
        return DetailsOutput {
            answers: Vec::new(),
            cancelled: true,
            error: Some("no_ui"),
        };
    }

    let reply = tokio::time::timeout(REPLY_TIMEOUT, response_rx)
        .await
        .ok()
        .and_then(|result| result.ok())
        .unwrap_or_default();

    let trimmed = reply.trim();
    if trimmed.is_empty() {
        return DetailsOutput {
            answers: Vec::new(),
            cancelled: true,
            error: None,
        };
    }

    let answers = parse_reply(questions, trimmed);
    DetailsOutput {
        answers,
        cancelled: false,
        error: None,
    }
}

/// Render the questionnaire as a compact, copy-paste-friendly prompt for the
/// free-text stdin overlay.
fn render_prompt(questions: &[QuestionInput]) -> String {
    let mut out = String::new();
    out.push_str("The agent needs your input. Reply with option numbers (comma-separated), \
                  type your own answer, or send empty to decline.\n");
    if questions.len() > 1 {
        out.push_str("For multiple questions, prefix each answer with Q<n>: \
                      (e.g. \"Q1: 1, Q2: 2\").\n");
    }
    for (index, question) in questions.iter().enumerate() {
        let header = question
            .header
            .as_deref()
            .unwrap_or(&question.question)
            .chars()
            .take(MAX_HEADER_LEN)
            .collect::<String>();
        out.push_str(&format!(
            "\nQ{} [{}]: {}\n",
            index + 1,
            header,
            question.question
        ));
        for (option_index, option) in question.options.iter().enumerate() {
            out.push_str(&format!("  {}. {}", option_index + 1, option.label));
            if let Some(description) = &option.description {
                if !description.trim().is_empty() {
                    out.push_str(&format!(" — {description}"));
                }
            }
            if let Some(preview) = &option.preview {
                if !preview.trim().is_empty() {
                    out.push_str(&format!(" [preview: {}]", preview.lines().next().unwrap_or("")));
                }
            }
            out.push('\n');
        }
        if question.multi_select {
            out.push_str("  (multi-select: list all numbers that apply)\n");
        }
    }
    out
}

/// Parse the user's free-text reply into structured answers.
///
/// The reply is split into per-question segments by explicit `Q<n>:` prefixes.
/// Text without a prefix applies to the first question (the common single-
/// question case). Within a segment, numbers select options (commas, `+`, and
/// `lo-hi` ranges are honored for multi-select); anything else is a custom
/// answer. Unanswered questions are omitted.
fn parse_reply(questions: &[QuestionInput], reply: &str) -> Vec<AnswerOutput> {
    let mut answers: Vec<Option<AnswerOutput>> = vec![None; questions.len()];
    for (target, value) in split_segments(reply) {
        if target >= questions.len() || answers[target].is_some() {
            continue;
        }
        answers[target] = pick_for_question(&questions[target], target, &value);
    }
    answers.into_iter().flatten().collect()
}

/// Split a reply like `Q1: 1, Q2: 2` into `(question_index, value)` segments.
/// Text before the first `Q<n>:` prefix (or the whole reply when none exists)
/// applies to the first question.
fn split_segments(reply: &str) -> Vec<(usize, String)> {
    let lower = reply.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut segments: Vec<(usize, String)> = Vec::new();
    let mut current_target = 0usize;
    let mut current = String::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'q' {
            let mut j = i + 1;
            let digits_start = j;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j > digits_start
                && j < bytes.len()
                && (bytes[j] == b':' || bytes[j] == b'=')
            {
                let value = current.trim();
                if !value.is_empty() {
                    segments.push((current_target, value.to_string()));
                }
                current.clear();
                let index = lower[digits_start..j]
                    .parse::<usize>()
                    .unwrap_or(1)
                    .saturating_sub(1);
                current_target = index;
                i = j + 1;
                continue;
            }
        }
        let ch = reply[i..].chars().next().unwrap_or_default();
        current.push(ch);
        i += ch.len_utf8();
    }
    let value = current.trim();
    if !value.is_empty() {
        segments.push((current_target, value.to_string()));
    }
    segments
}

fn pick_for_question(
    question: &QuestionInput,
    index: usize,
    value: &str,
) -> Option<AnswerOutput> {
    match value.parse::<usize>() {
        Ok(n) if n >= 1 && n <= question.options.len() => {
            let label = question.options[n - 1].label.clone();
            if question.multi_select {
                Some(AnswerOutput {
                    question_index: index,
                    question: question.question.clone(),
                    kind: "multi",
                    answer: None,
                    selected: Some(vec![label]),
                    notes: None,
                    preview: None,
                })
            } else {
                Some(AnswerOutput {
                    question_index: index,
                    question: question.question.clone(),
                    kind: "option",
                    answer: Some(label),
                    selected: None,
                    notes: None,
                    preview: None,
                })
            }
        }
        // Multi-select ranges like "1+3" or "1-3" select several options.
        _ => {
            let selected = expand_selection(&value, question.options.len());
            if question.multi_select && !selected.is_empty() {
                Some(AnswerOutput {
                    question_index: index,
                    question: question.question.clone(),
                    kind: "multi",
                    answer: None,
                    selected: Some(
                        selected
                            .iter()
                            .map(|&n| question.options[n - 1].label.clone())
                            .collect(),
                    ),
                    notes: None,
                    preview: None,
                })
            } else if selected.len() == 1 {
                Some(AnswerOutput {
                    question_index: index,
                    question: question.question.clone(),
                    kind: "option",
                    answer: Some(question.options[selected[0] - 1].label.clone()),
                    selected: None,
                    notes: None,
                    preview: None,
                })
            } else {
                Some(AnswerOutput {
                    question_index: index,
                    question: question.question.clone(),
                    kind: "custom",
                    answer: Some(value.to_string()),
                    selected: None,
                    notes: None,
                    preview: None,
                })
            }
        }
    }
}

/// Expand a selection value like `1`, `1,2`, `1-3`, or `1+3` into 1-based
/// option indices. Returns an empty vec when nothing parses as a number
/// range.
fn expand_selection(value: &str, option_count: usize) -> Vec<usize> {
    let mut indices = Vec::new();
    for part in value.split([',', '+']) {
        let token = part.trim();
        if let Some((lo, hi)) = token.split_once('-') {
            if let (Ok(lo), Ok(hi)) = (lo.trim().parse::<usize>(), hi.trim().parse::<usize>()) {
                for n in lo..=hi {
                    if n >= 1 && n <= option_count {
                        indices.push(n);
                    }
                }
            }
        } else if let Ok(n) = token.parse::<usize>() {
            if n >= 1 && n <= option_count {
                indices.push(n);
            }
        }
    }
    indices.dedup();
    indices
}

fn render_envelope(details: &DetailsOutput) -> String {
    let mut out = String::new();
    if details.cancelled {
        out.push_str(DECLINE_MESSAGE);
    } else if details.answers.is_empty() {
        out.push_str("No questions were answered.");
    } else {
        for answer in &details.answers {
            match answer.kind {
                "multi" => {
                    let joined = answer
                        .selected
                        .as_deref()
                        .unwrap_or_default()
                        .join(", ");
                    out.push_str(&format!("Q{}: selected {joined}\n", answer.question_index + 1));
                }
                kind => {
                    let value = answer.answer.as_deref().unwrap_or("");
                    out.push_str(&format!("Q{}: {kind} — {value}\n", answer.question_index + 1));
                }
            }
        }
    }
    let json = serde_json::to_string(details).unwrap_or_else(|_| "{}".to_string());
    out.push_str(&format!("\n\n{json}"));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_rejects_empty_questions() {
        assert_eq!(validate(&[]), Some("no_questions"));
    }

    #[test]
    fn validate_rejects_too_many_questions() {
        let questions: Vec<QuestionInput> = (0..5)
            .map(|i| QuestionInput {
                question: format!("Question {i}?"),
                header: None,
                options: vec![OptionInput {
                    label: format!("Option {i}"),
                    description: None,
                    preview: None,
                }],
                multi_select: false,
            })
            .collect();
        // Only one option per question also trips empty_options first; pad up.
        let mut padded = questions;
        for question in padded.iter_mut() {
            question.options.push(OptionInput {
                label: "Second".to_string(),
                description: None,
                preview: None,
            });
        }
        assert_eq!(validate(&padded), Some("too_many_questions"));
    }

    #[test]
    fn validate_rejects_single_option() {
        let questions = vec![QuestionInput {
            question: "Pick one?".to_string(),
            header: None,
            options: vec![OptionInput {
                label: "Only".to_string(),
                description: None,
                preview: None,
            }],
            multi_select: false,
        }];
        assert_eq!(validate(&questions), Some("empty_options"));
    }

    #[test]
    fn validate_rejects_duplicate_question_text() {
        let questions = vec![
            QuestionInput {
                question: "Same?".to_string(),
                header: None,
                options: vec![
                    OptionInput {
                        label: "A".to_string(),
                        description: None,
                        preview: None,
                    },
                    OptionInput {
                        label: "B".to_string(),
                        description: None,
                        preview: None,
                    },
                ],
                multi_select: false,
            },
            QuestionInput {
                question: "Same?".to_string(),
                header: None,
                options: vec![
                    OptionInput {
                        label: "C".to_string(),
                        description: None,
                        preview: None,
                    },
                    OptionInput {
                        label: "D".to_string(),
                        description: None,
                        preview: None,
                    },
                ],
                multi_select: false,
            },
        ];
        assert_eq!(validate(&questions), Some("duplicate_question"));
    }

    #[test]
    fn validate_rejects_duplicate_option_labels() {
        let questions = vec![QuestionInput {
            question: "Which?".to_string(),
            header: None,
            options: vec![
                OptionInput {
                    label: "Same".to_string(),
                    description: None,
                    preview: None,
                },
                OptionInput {
                    label: "Same".to_string(),
                    description: None,
                    preview: None,
                },
            ],
            multi_select: false,
        }];
        assert_eq!(validate(&questions), Some("duplicate_option_label"));
    }

    #[test]
    fn validate_rejects_reserved_labels() {
        for reserved in RESERVED_LABELS {
            let questions = vec![QuestionInput {
                question: "Which?".to_string(),
                header: None,
                options: vec![
                    OptionInput {
                        label: reserved.to_string(),
                        description: None,
                        preview: None,
                    },
                    OptionInput {
                        label: "Fine".to_string(),
                        description: None,
                        preview: None,
                    },
                ],
                multi_select: false,
            }];
            assert_eq!(validate(&questions), Some("reserved_label"), "{reserved}");
        }
    }

    fn sample_questions() -> Vec<QuestionInput> {
        vec![QuestionInput {
            question: "Which naming convention?".to_string(),
            header: Some("Naming".to_string()),
            options: vec![
                OptionInput {
                    label: "Snake case".to_string(),
                    description: Some("file_names".to_string()),
                    preview: None,
                },
                OptionInput {
                    label: "Kebab case".to_string(),
                    description: Some("file-names".to_string()),
                    preview: None,
                },
            ],
            multi_select: false,
        }]
    }

    #[test]
    fn parse_reply_maps_option_numbers() {
        let answers = parse_reply(&sample_questions(), "2");
        assert_eq!(answers.len(), 1);
        assert_eq!(answers[0].kind, "option");
        assert_eq!(answers[0].answer.as_deref(), Some("Kebab case"));
    }

    #[test]
    fn parse_reply_multi_select() {
        let questions = vec![QuestionInput {
            question: "Pick all?".to_string(),
            header: None,
            options: vec![
                OptionInput {
                    label: "A".to_string(),
                    description: None,
                    preview: None,
                },
                OptionInput {
                    label: "B".to_string(),
                    description: None,
                    preview: None,
                },
                OptionInput {
                    label: "C".to_string(),
                    description: None,
                    preview: None,
                },
            ],
            multi_select: true,
        }];
        let answers = parse_reply(&questions, "1,3");
        assert_eq!(answers.len(), 1);
        assert_eq!(answers[0].kind, "multi");
        assert_eq!(
            answers[0].selected.as_deref().unwrap(),
            &["A".to_string(), "C".to_string()]
        );
    }

    #[test]
    fn parse_reply_falls_back_to_custom() {
        let answers = parse_reply(&sample_questions(), "PascalCase");
        assert_eq!(answers.len(), 1);
        assert_eq!(answers[0].kind, "custom");
        assert_eq!(answers[0].answer.as_deref(), Some("PascalCase"));
    }

    #[test]
    fn parse_reply_multi_question_with_q_prefixes() {
        let questions = vec![
            QuestionInput {
                question: "First?".to_string(),
                header: None,
                options: vec![
                    OptionInput {
                        label: "A".to_string(),
                        description: None,
                        preview: None,
                    },
                    OptionInput {
                        label: "B".to_string(),
                        description: None,
                        preview: None,
                    },
                ],
                multi_select: false,
            },
            QuestionInput {
                question: "Second?".to_string(),
                header: None,
                options: vec![
                    OptionInput {
                        label: "X".to_string(),
                        description: None,
                        preview: None,
                    },
                    OptionInput {
                        label: "Y".to_string(),
                        description: None,
                        preview: None,
                    },
                ],
                multi_select: false,
            },
        ];
        let answers = parse_reply(&questions, "Q1: 2, Q2: 1");
        assert_eq!(answers.len(), 2);
        assert_eq!(answers[0].question_index, 0);
        assert_eq!(answers[0].answer.as_deref(), Some("B"));
        assert_eq!(answers[1].question_index, 1);
        assert_eq!(answers[1].answer.as_deref(), Some("X"));
    }

    #[test]
    fn parse_reply_whole_reply_goes_to_first_question() {
        let answers = parse_reply(&sample_questions(), "1,2");
        assert_eq!(answers.len(), 1);
        assert_eq!(answers[0].kind, "custom");
        assert_eq!(answers[0].answer.as_deref(), Some("1,2"));
    }

    #[tokio::test]
    async fn execute_returns_no_ui_error_without_channel() {
        let ctx = ToolContext {
            session_id: "test".to_string(),
            message_id: "test".to_string(),
            tool_call_id: "test".to_string(),
            working_dir: None,
            stdin_request_tx: None,
            graceful_shutdown_signal: None,
            execution_mode: super::super::ToolExecutionMode::Direct,
        };
        let output = AskUserQuestionTool
            .execute(
                json!({
                    "questions": [{
                        "question": "Proceed?",
                        "options": [{"label": "Yes"}, {"label": "No"}]
                    }]
                }),
                ctx,
            )
            .await
            .expect("no_ui is not a tool failure");
        assert!(output.output.contains("\"error\":\"no_ui\""));
        assert!(output.output.contains(DECLINE_MESSAGE));
    }

    #[tokio::test]
    async fn execute_round_trips_reply_through_channel() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<StdinInputRequest>();
        let ctx = ToolContext {
            session_id: "test".to_string(),
            message_id: "test".to_string(),
            tool_call_id: "test".to_string(),
            working_dir: None,
            stdin_request_tx: Some(tx),
            graceful_shutdown_signal: None,
            execution_mode: super::super::ToolExecutionMode::Direct,
        };
        let tool = AskUserQuestionTool;
        let handle = tokio::spawn(async move {
            tool.execute(
                json!({
                    "questions": [{
                        "question": "Proceed?",
                        "header": "Go",
                        "options": [{"label": "Yes", "description": "go ahead"}, {"label": "No"}]
                    }]
                }),
                ctx,
            )
            .await
            .expect("tool succeeds")
        });
        let request = rx.recv().await.expect("prompt sent");
        assert!(request.prompt.contains("Q1 [Go]: Proceed?"));
        assert!(request.prompt.contains("1. Yes — go ahead"));
        assert!(!request.is_password);
        request
            .response_tx
            .send("2".to_string())
            .expect("reply sent");
        let output = handle.await.expect("join");
        assert!(output.output.contains("\"kind\":\"option\""));
        assert!(output.output.contains("\"answer\":\"No\""));
        assert!(!output.output.contains("\"cancelled\":true"));
    }

    #[tokio::test]
    async fn execute_treats_empty_reply_as_decline() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<StdinInputRequest>();
        let ctx = ToolContext {
            session_id: "test".to_string(),
            message_id: "test".to_string(),
            tool_call_id: "test".to_string(),
            working_dir: None,
            stdin_request_tx: Some(tx),
            graceful_shutdown_signal: None,
            execution_mode: super::super::ToolExecutionMode::Direct,
        };
        let tool = AskUserQuestionTool;
        let handle = tokio::spawn(async move {
            tool.execute(
                json!({
                    "questions": [{
                        "question": "Proceed?",
                        "options": [{"label": "Yes"}, {"label": "No"}]
                    }]
                }),
                ctx,
            )
            .await
            .expect("tool succeeds")
        });
        let request = rx.recv().await.expect("prompt sent");
        request.response_tx.send(String::new()).expect("empty reply");
        let output = handle.await.expect("join");
        assert!(output.output.contains("\"cancelled\":true"));
        assert!(output.output.contains(DECLINE_MESSAGE));
    }
}
