//! Review tool: strict maintainer review of the current session's work
//! (OMP `pi-review` equivalent).
//!
//! Mirrors pi-review semantics: extract the current conversation (user and
//! assistant text messages; thinking and tool calls are removed), send it to
//! the reviewer model with a maintainer-style prompt, and return findings
//! ranked [P0]-[P3] — or `looks good` when nothing material stands out. An
//! optional `focus` scopes the review (e.g. "release safety and backward
//! compatibility"). The reviewer model comes from `[agents.models] reviewer`;
//! falling back to the default backend when none is configured.

use super::{Tool, ToolContext, ToolOutput};
use anyhow::Result;
use async_trait::async_trait;
use jcode_base::model_router::model_router;
use jcode_base::sidecar::Sidecar;
use jcode_base::session::StoredMessage;
use jcode_message_types::ContentBlock;
use serde::Deserialize;
use serde_json::{Value, json};

/// System prompt for the reviewer model. Stored as a constant so the review
/// tool works without prompt files; `~/.jcode/prompts/review.md` overrides.
const REVIEW_SYSTEM_PROMPT: &str = "You are a strict maintainer reviewing an \
AI coding agent's work in progress. Focus on concrete, high-confidence issues \
in correctness, security, performance, operability, and maintainability. Do \
not nitpick style or invent hypothetical problems. If nothing material stands \
out, reply exactly: looks good

Report findings sorted by priority:
- [P0] severe breakage, data loss, or security issue
- [P1] likely user-facing breakage or major regression
- [P2] limited-scope correctness, performance, or maintainability issue
- [P3] minor but real issue

For each finding include: location, summary, affected behavior/invariant/code \
path, and a specific recommendation.";

/// How much conversation history to include in the review request.
const MAX_REVIEW_CHARS: usize = 30_000;
/// Cap on the number of messages scanned (most recent first).
const MAX_REVIEW_MESSAGES: usize = 60;

/// The review tool. Stateless; registered once per registry.
pub struct ReviewTool;

impl ReviewTool {
    pub fn new() -> Self {
        Self
    }

    /// Build a sidecar pinned to the reviewer model from `[agents.models]`.
    ///
    /// Falls back to the default sidecar (best available backend) when no
    /// reviewer model is configured.
    fn reviewer_sidecar() -> Sidecar {
        let resolved = model_router().resolve("reviewer");
        match resolved.model_key.as_deref() {
            Some(model) => match jcode_base::provider::models::provider_for_model(model) {
                Some("openai") => Sidecar::with_openai_model(model, Some("high".to_string())),
                Some("claude") => Sidecar::with_claude_model(model),
                // OpenRouter or unknown provider: the provider fork dispatches
                // with the user's active model; the name is informational.
                _ => Sidecar::new(),
            },
            None => Sidecar::new(),
        }
    }

    /// Load an optional prompt override from `~/.jcode/prompts/review.md`.
    fn system_prompt() -> String {
        match jcode_base::storage::jcode_dir()
            .map(|d| d.join("prompts").join("review.md"))
        {
            Ok(path) => {
                std::fs::read_to_string(path).unwrap_or_else(|_| REVIEW_SYSTEM_PROMPT.to_string())
            }
            Err(_) => REVIEW_SYSTEM_PROMPT.to_string(),
        }
    }
}

#[derive(Deserialize, Default)]
struct ReviewInput {
    /// Optional focus text scoping the review.
    #[serde(default)]
    focus: Option<String>,
}

#[async_trait]
impl Tool for ReviewTool {
    fn name(&self) -> &str {
        "review"
    }

    fn description(&self) -> &str {
        "Run a strict maintainer review of the work done so far in this \
         session. Serializes the conversation (user and assistant messages; \
         thinking and tool calls are removed) and asks the reviewer model \
         (see [agents.models] reviewer) for findings ranked [P0]-[P3], each \
         with location, summary, affected behavior, and a recommendation. \
         Reports 'looks good' when nothing material stands out. Optional \
         'focus' scopes the review, e.g. 'release safety and backward \
         compatibility'. Call this before declaring a task done."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "intent": super::intent_schema_property(),
                "focus": {
                    "type": "string",
                    "description": "Optional text scoping the review, e.g. 'release safety and backward compatibility'."
                }
            }
        })
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput> {
        if !Sidecar::llm_backend_available() {
            return Ok(ToolOutput::new(
                "Review unavailable: no LLM backend is reachable. Configure a \
                 reviewer model in [agents.models] (reviewer = \"...\") and \
                 make sure credentials are set up.",
            ));
        }

        let params: ReviewInput = serde_json::from_value(input)?;
        let context = load_transcript_excerpt(&ctx.session_id).unwrap_or_else(|| {
            format!(
                "(No transcript found for session {}; include the relevant \
                 context in the 'focus' field.)",
                ctx.session_id
            )
        });

        let sidecar = Self::reviewer_sidecar();
        let system = Self::system_prompt();
        let mut user = format!(
            "Review the work in this session.\n\nWork under review \
             (conversation; thinking and tool calls removed):\n{context}\n\n\
             Reply with findings ranked by priority ([P0]-[P3]) or exactly \
             'looks good' if nothing material stands out."
        );
        if let Some(focus) = params.focus.filter(|f| !f.trim().is_empty()) {
            user.push_str(&format!(
                "\n\nFocus this review on: {focus}"
            ));
        }

        match sidecar.complete(&system, &user).await {
            Ok(review) => Ok(ToolOutput::new(review).with_title("Review findings")),
            Err(e) => Ok(ToolOutput::new(format!(
                "Review error: {e:#}\n\nTroubleshooting: ensure the reviewer \
                 model in [agents.models] is valid and credentials are set up.",
            ))),
        }
    }
}

/// Load the most recent session messages and render a compact transcript
/// with thinking and tool calls removed, mirroring pi-review.
fn load_transcript_excerpt(session_id: &str) -> Option<String> {
    use jcode_base::session::Session;

    let sessions_dir = jcode_base::storage::jcode_dir().ok()?.join("sessions");
    let path = sessions_dir.join(format!("{session_id}.json"));
    if !path.exists() {
        return None;
    }
    let session = Session::load_from_path(&path).ok()?;
    let excerpt = transcript_excerpt(&session.messages);
    if excerpt.trim().is_empty() {
        None
    } else {
        Some(excerpt)
    }
}

/// Render user/assistant text from stored messages, newest first, capped at
/// [`MAX_REVIEW_CHARS`] and [`MAX_REVIEW_MESSAGES`].
fn transcript_excerpt(messages: &[StoredMessage]) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    for msg in messages.iter().rev() {
        if count >= MAX_REVIEW_MESSAGES || out.len() >= MAX_REVIEW_CHARS {
            break;
        }
        let role = match msg.role {
            jcode_base::message::Role::User => "user",
            jcode_base::message::Role::Assistant => "assistant",
        };
        let text = message_plain_text(msg);
        if text.trim().is_empty() {
            continue;
        }
        let line = format!("[{role}] {}\n", truncate(&text, 3000));
        out.insert_str(0, &line);
        count += 1;
    }
    out
}

/// Plain text of a message with thinking and tool blocks removed (pi-review:
/// "thinking and tool calls removed"). Only `Text` content is kept.
fn message_plain_text(msg: &StoredMessage) -> String {
    let mut out = String::new();
    for block in &msg.content {
        if let ContentBlock::Text { text, .. } = block {
            out.push_str(text);
            out.push('\n');
        }
    }
    out
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else {
        let cut: String = s.chars().take(max).collect();
        format!("{cut}…")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jcode_base::message::Role;

    fn text_msg(role: Role, text: &str) -> StoredMessage {
        StoredMessage {
            id: String::new(),
            role,
            content: vec![ContentBlock::Text {
                text: text.to_string(),
                cache_control: None,
            }],
            display_role: None,
            timestamp: None,
            tool_duration_ms: None,
            token_usage: None,
        }
    }

    #[test]
    fn tool_name_and_schema() {
        let tool = ReviewTool::new();
        assert_eq!(tool.name(), "review");
        let schema = tool.parameters_schema();
        assert_eq!(schema["type"], "object");
        assert!(schema["properties"].get("focus").is_some());
    }

    #[test]
    fn transcript_removes_thinking_and_tools() {
        let mut msgs = vec![
            text_msg(Role::User, "Fix the login bug"),
            StoredMessage {
                id: String::new(),
                role: Role::Assistant,
                content: vec![
                    ContentBlock::Reasoning {
                        text: "hidden thinking".to_string(),
                    },
                    ContentBlock::Text {
                        text: "I'll patch auth.rs".to_string(),
                        cache_control: None,
                    },
                    ContentBlock::ToolUse {
                        id: "t1".to_string(),
                        name: "edit".to_string(),
                        input: serde_json::json!({"path": "auth.rs"}),
                        thought_signature: None,
                    },
                    ContentBlock::ToolResult {
                        tool_use_id: "t1".to_string(),
                        content: "done".to_string(),
                        is_error: None,
                    },
                ],
                display_role: None,
                timestamp: None,
                tool_duration_ms: None,
                token_usage: None,
            },
            text_msg(Role::User, "Thanks"),
        ];
        // Stored messages render newest-first; verify order is preserved.
        msgs.reverse();
        let out = transcript_excerpt(&msgs);
        assert!(out.contains("Thanks"));
        assert!(out.contains("I'll patch auth.rs"));
        assert!(!out.contains("hidden thinking"), "thinking removed");
        assert!(!out.contains("<tool"), "tool calls removed");
        assert!(!out.contains("edit"), "tool names removed");
        let thanks = out.find("Thanks").expect("newest present");
        let patch = out.find("auth.rs").expect("older present");
        assert!(thanks < patch, "newest message first");
    }

    #[test]
    fn transcript_caps_length() {
        let long = "x".repeat(MAX_REVIEW_CHARS + 1000);
        let msgs = vec![text_msg(Role::Assistant, &long)];
        let out = transcript_excerpt(&msgs);
        assert!(out.len() <= MAX_REVIEW_CHARS + 64, "output is capped");
        assert!(!out.is_empty());
    }

    #[test]
    fn empty_transcript_is_empty() {
        assert!(transcript_excerpt(&[]).trim().is_empty());
    }
}
