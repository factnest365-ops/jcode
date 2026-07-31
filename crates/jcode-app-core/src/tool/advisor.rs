//! Advisor tool: zero-parameter review agent (OMP `rpiv-advisor` equivalent).
//!
//! The advisor serializes the current conversation branch (task, recent tool
//! calls, results) and sends it to a configurable *reviewer* model — typically
//! different from the executor model. The reviewer returns a plan, correction,
//! or stop signal. The result is returned as the tool output; the executor
//! model reads it and decides what to do next. This keeps the reviewer out of
//! the transcript while still providing independent oversight.

use super::{Tool, ToolContext, ToolOutput};
use anyhow::Result;
use async_trait::async_trait;
use jcode_base::model_router::model_router;
use jcode_base::sidecar::Sidecar;
use serde_json::{Value, json};

/// System prompt for the reviewer model. Stored as a constant here so the
/// advisor works without needing prompt files; the prompt file at
/// `~/.jcode/prompts/advisor.md` (if present) overrides this.
const ADVISOR_SYSTEM_PROMPT: &str = "You are reviewing an AI agent's work. \
The agent is working on a task and requests your review. Analyze the approach, \
check for errors, edge cases, and suggest improvements. Be concise. \
If there are critical errors, start your reply with STOP. If it looks good but \
needs minor fixes, start with APPROVE_WITH_FIXES and list them. If it is \
correct and complete, start with APPROVE.";

/// How much recent history to include in the advisor request.
const MAX_ADVISOR_CHARS: usize = 24_000;

/// The advisor tool itself. It is registered per-session and carries no state.
pub struct AdvisorTool;

impl AdvisorTool {
    pub fn new() -> Self {
        Self
    }

    /// Build a sidecar pinned to the reviewer model from `[agents.models]`.
    ///
    /// Falls back to the default sidecar (which picks the best available
    /// backend automatically) when no reviewer model is configured.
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

    /// Load an optional prompt override from `~/.jcode/prompts/advisor.md`.
    fn system_prompt() -> String {
        let base = jcode_base::storage::jcode_dir()
            .map(|d| d.join("prompts").join("advisor.md"))
            .ok();
        match base {
            Some(path) => {
                std::fs::read_to_string(&path).unwrap_or_else(|_| ADVISOR_SYSTEM_PROMPT.to_string())
            }
            None => ADVISOR_SYSTEM_PROMPT.to_string(),
        }
    }
}

#[async_trait]
impl Tool for AdvisorTool {
    fn name(&self) -> &str {
        "advisor"
    }

    fn description(&self) -> &str {
        "Request an independent review of your work so far from a reviewer \
         model. Takes no arguments: it serializes the current task and recent \
         actions and asks the configured reviewer model (see [agents.models] \
         reviewer) for a verdict. The reviewer replies with APPROVE, \
         APPROVE_WITH_FIXES + list, or STOP. Call this before declaring a task \
         done, when stuck, or when the change is risky."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": [],
            "properties": {
                "intent": super::intent_schema_property()
            }
        })
    }

    async fn execute(&self, _input: Value, ctx: ToolContext) -> Result<ToolOutput> {
        if !jcode_base::sidecar::Sidecar::llm_backend_available() {
            return Ok(ToolOutput::new(
                "Advisor unavailable: no LLM backend is reachable. Configure a \
                 reviewer model in [agents.models] (reviewer = \"...\") and \
                 make sure credentials are set up.",
            ));
        }

        // Serialize conversation context: try the session transcript, else a
        // minimal fallback.
        let context = serialize_context(&ctx).await;

        let sidecar = Self::reviewer_sidecar();
        let system = Self::system_prompt();
        let user = format!(
            "Review the agent's current work.\n\nTask and context:\n{context}\n\n\
             Reply with one of:\n\
             - APPROVE (work is correct and complete)\n\
             - APPROVE_WITH_FIXES then a numbered list of fixes\n\
             - STOP then the reason (critical error)\n\
             - Otherwise, a short concrete plan of what to do next.",
        );

        match sidecar.complete(&system, &user).await {
            Ok(review) => Ok(ToolOutput::new(review).with_title("Advisor review")),
            Err(e) => Ok(ToolOutput::new(format!(
                "Advisor error: {e:#}\n\nTroubleshooting: ensure the reviewer \
                 model in [agents.models] is valid and credentials are set up.",
            ))),
        }
    }
}

/// Build a compact serialization of the current session context.
async fn serialize_context(ctx: &ToolContext) -> String {
    // Try the session transcript through the persisted session store.
    if let Some(text) = session_transcript_excerpt(&ctx.session_id) {
        if !text.trim().is_empty() {
            return text;
        }
    }

    // Fallback: minimal context with what we know.
    let dir = ctx
        .working_dir
        .as_deref()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "<unknown>".to_string());
    format!(
        "Session {}\nWorking directory: {}\n\n(Full transcript unavailable; \
         the advisor saw a minimal context. Consider including relevant task \
         details in your request.)",
        ctx.session_id, dir
    )
}

/// Pull the most recent text from the session's stored messages.
fn session_transcript_excerpt(session_id: &str) -> Option<String> {
    use jcode_base::session::Session;

    let sessions_dir = jcode_base::storage::jcode_dir().ok()?.join("sessions");
    let exact = sessions_dir.join(format!("{}.json", session_id));
    if !exact.exists() {
        return None;
    }
    let session = Session::load_from_path(&exact).ok()?;
    let mut out = String::new();
    let mut count = 0usize;
    for msg in session.messages.iter().rev() {
        if out.len() >= MAX_ADVISOR_CHARS {
            break;
        }
        let role = match msg.role {
            jcode_base::message::Role::User => "user",
            jcode_base::message::Role::Assistant => "assistant",
        };
        // Skip system reminders and internal messages to keep the review
        // focused on the actual work.
        let text = stored_message_plain_text(msg);
        if text.is_empty() {
            continue;
        }
        let line = format!("[{}] {}\n", role, truncate(&text, 2000));
        out.insert_str(0, &line);
        count += 1;
        if count >= 30 {
            break;
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

/// Extract plain text from a stored message (role + content blocks).
fn stored_message_plain_text(msg: &jcode_base::session::StoredMessage) -> String {
    let mut out = String::new();
    for block in &msg.content {
        match block {
            jcode_base::message::ContentBlock::Text { text, .. } => out.push_str(text),
            jcode_base::message::ContentBlock::ToolUse { name, .. } => {
                out.push_str(&format!("<tool:{}>", name));
            }
            jcode_base::message::ContentBlock::ToolResult { content, .. } => {
                out.push_str(&truncate(content, 800));
            }
            jcode_base::message::ContentBlock::Reasoning { text, .. } => out.push_str(text),
            jcode_base::message::ContentBlock::ReasoningTrace { text, .. } => out.push_str(text),
            _ => {}
        }
        out.push('\n');
    }
    out
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else {
        let cut: String = s.chars().take(max).collect();
        format!("{}…", cut)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_advisor_tool_name() {
        assert_eq!(AdvisorTool::new().name(), "advisor");
    }

    #[test]
    fn test_advisor_description() {
        let tool = AdvisorTool::new();
        let desc = tool.description();
        assert!(desc.contains("reviewer"), "description should mention reviewer");
        assert!(desc.contains("APPROVE"), "description should mention verdicts");
    }

    #[test]
    fn test_advisor_schema_empty_required() {
        let schema = AdvisorTool::new().parameters_schema();
        assert_eq!(schema["required"], json!([]));
        assert!(schema["properties"]["intent"].is_object());
    }

    #[test]
    fn test_truncate_short_and_long() {
        assert_eq!(truncate("hello", 10), "hello");
        let long = "x".repeat(5000);
        let cut = truncate(&long, 100);
        assert_eq!(cut.chars().count(), 101); // 100 chars + ellipsis
        assert!(cut.ends_with('…'));
    }
}
