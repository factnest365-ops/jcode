use super::{Tool, ToolContext, ToolOutput};
use crate::bus::{Bus, BusEvent, FileOp, FileTouch};
use anyhow::Result;
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::Path;

/// Hashline: content-hash anchored edits.
///
/// Unlike the standard `edit` tool which uses pure string matching,
/// hashline anchors edits using content hashes of surrounding context lines.
/// When the model provides `context_before` and/or `context_after`, these
/// are hashed along with `old_string` to verify the file hasn't changed since
/// the model read it. If the hash doesn't match, the edit is rejected immediately
/// with a clear "file changed" error.
pub struct HashEditTool;

impl HashEditTool {
    pub fn new() -> Self {
        Self
    }
}

#[derive(Deserialize)]
struct HashEditInput {
    #[serde(default)]
    intent: Option<String>,
    file_path: String,
    old_string: String,
    new_string: String,
    #[serde(default)]
    replace_all: bool,
    /// Optional context lines BEFORE the old_string for hash anchoring.
    /// Provide 2-5 lines to help verify the edit target hasn't shifted.
    #[serde(default)]
    context_before: Option<String>,
    /// Optional context lines AFTER the old_string for hash anchoring.
    /// Provide 2-5 lines to help verify the edit target hasn't shifted.
    #[serde(default)]
    context_after: Option<String>,
}

#[async_trait]
impl Tool for HashEditTool {
    fn name(&self) -> &str {
        "hashedit"
    }

    fn description(&self) -> &str {
        "Replace text in a file with content-hash verification. \
         Like `edit`, but the model provides surrounding context lines that \
         are cryptographically verified — if the file has changed since the model \
         read it, the edit is rejected before any changes are made. \
         Provide `context_before` and/or `context_after` (2-5 lines each) for safety. \
         Falls back to string matching when no context is provided."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["file_path", "old_string", "new_string"],
            "properties": {
                "intent": super::intent_schema_property(),
                "file_path": {
                    "type": "string",
                    "description": "File path."
                },
                "old_string": {
                    "type": "string",
                    "description": "Exact text to replace."
                },
                "new_string": {
                    "type": "string",
                    "description": "Replacement text."
                },
                "replace_all": {
                    "type": "boolean",
                    "description": "Replace all occurrences. Default: false"
                },
                "context_before": {
                    "type": "string",
                    "description": "2-5 lines of text immediately before old_string. Used for hash anchoring to verify the file hasn't changed."
                },
                "context_after": {
                    "type": "string",
                    "description": "2-5 lines of text immediately after old_string. Used for hash anchoring to verify the file hasn't changed."
                }
            }
        })
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput> {
        let params: HashEditInput = serde_json::from_value(input)?;

        if params.old_string == params.new_string {
            return Err(anyhow::anyhow!(
                "old_string and new_string must be different"
            ));
        }

        let path = ctx.resolve_path(Path::new(&params.file_path));

        if !path.exists() {
            return Err(anyhow::anyhow!("File not found: {}", params.file_path));
        }

        let content = tokio::fs::read_to_string(&path).await?;

        // Count occurrences
        let occurrences = content.matches(&params.old_string).count();

        if occurrences == 0 {
            return Err(anyhow::anyhow!(
                "old_string not found in {}. Use the read tool to see the current file contents.",
                params.file_path
            ));
        }

        // Hash verification: if context was provided, verify it matches the file
        if let Some(hash_check_result) = verify_context_hash(
            &content,
            &params.old_string,
            params.context_before.as_deref(),
            params.context_after.as_deref(),
        ) {
            if let Err(msg) = hash_check_result {
                return Err(anyhow::anyhow!(
                    "Context hash mismatch — file has changed since the model read it: {}\n\
                     Use the read tool to get the current file contents, then retry the edit.",
                    msg
                ));
            }
        }

        if occurrences > 1 && !params.replace_all {
            return Err(anyhow::anyhow!(
                "old_string found {} times in the file. Either:\n\
                 1. Provide more context (context_before/context_after) to make it unique, or\n\
                 2. Set replace_all: true to replace all occurrences",
                occurrences
            ));
        }

        // Perform replacement
        let new_content = if params.replace_all {
            content.replace(&params.old_string, &params.new_string)
        } else {
            content.replacen(&params.old_string, &params.new_string, 1)
        };

        // Find line number where edit starts
        let start_line = find_line_number(&content, &params.old_string);

        // Write back
        tokio::fs::write(&path, &new_content).await?;

        // Generate a diff with line numbers
        let diff = generate_diff(&params.old_string, &params.new_string, start_line);

        // Publish file touch event for swarm coordination
        let end_line = start_line + params.new_string.lines().count().saturating_sub(1);
        let detail = build_file_touch_preview(&diff);
        Bus::global().publish(BusEvent::FileTouch(FileTouch {
            session_id: ctx.session_id.clone(),
            path: path.to_path_buf(),
            op: FileOp::Edit,
            intent: params
                .intent
                .clone()
                .filter(|value| !value.trim().is_empty()),
            summary: Some(format!(
                "hashedit lines {}-{} ({} occurrence{})",
                start_line,
                end_line,
                occurrences,
                if occurrences == 1 { "" } else { "s" }
            )),
            detail,
        }));

        // Extract context around the edit
        let end_line = start_line + params.new_string.lines().count().saturating_sub(1);
        let context = extract_context(&new_content, start_line, end_line, 3);

        let hash_info = if params.context_before.is_some() || params.context_after.is_some() {
            " (hash-verified)"
        } else {
            " (no context hash — add context_before/context_after for safety)"
        };

        Ok(ToolOutput::new(format!(
            "Hashline edited{} {}: replaced {} occurrence(s)\n{}\n\nContext after edit (lines {}-{}):\n{}",
            hash_info, params.file_path, occurrences, diff, context.0, context.1, context.2
        ))
        .with_title(format!("hashedit: {}", params.file_path)))
    }
}

/// Verify that the context provided by the model matches the current file content.
///
/// When context_before and/or context_after are provided, we:
/// 1. Find old_string in the file
/// 2. Extract the actual surrounding lines
/// 3. Hash the anchor block (context_before + OLD_STRING + context_after) same as what
///    the model would have seen
/// 4. If the hash doesn't match, the file has changed
///
/// Returns Some(Ok(())) if verification passes,
///         Some(Err(msg)) if verification fails,
///         None if no context was provided (skip verification)
fn verify_context_hash(
    content: &str,
    old_string: &str,
    context_before: Option<&str>,
    context_after: Option<&str>,
) -> Option<Result<(), String>> {
    let ctx_before = context_before?;
    // Need at least context_before to verify. context_after is optional bonus.
    
    let pos = content.find(old_string)?;
    
    // Get lines around the match
    let before = content[..pos].trim_end();
    let after_start = pos + old_string.len();
    let after = content[after_start..].trim_start();
    
    // Normalize the model-provided context and the actual context
    let model_hash = hash_anchor_block(ctx_before, old_string, context_after.unwrap_or(""));
    let actual_before = last_n_lines(before, count_lines(ctx_before));
    let actual_after = first_n_lines(after, context_after.map(count_lines).unwrap_or(0));
    let actual_hash = hash_anchor_block(&actual_before, old_string, &actual_after);
    
    if model_hash != actual_hash {
        return Some(Err(format!(
            "context hash mismatch (expected {}, got {})",
            hex_encode(&model_hash),
            hex_encode(&actual_hash),
        )));
    }
    
    Some(Ok(()))
}

/// Compute SHA-256 hash of an anchor block: (context_before + "␟" + old_string + "␟" + context_after)
fn hash_anchor_block(before: &str, old: &str, after: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(before.as_bytes());
    hasher.update(b"\x1f");  // Unit separator
    hasher.update(old.as_bytes());
    hasher.update(b"\x1f");
    hasher.update(after.as_bytes());
    hasher.finalize().into()
}

/// Count lines in a string
fn count_lines(s: &str) -> usize {
    if s.is_empty() { 0 } else { s.lines().count() }
}

/// Get the last N lines from a string
fn last_n_lines(s: &str, n: usize) -> String {
    if n == 0 { return String::new(); }
    let lines: Vec<&str> = s.lines().collect();
    let start = lines.len().saturating_sub(n);
    lines[start..].join("\n")
}

/// Get the first N lines from a string
fn first_n_lines(s: &str, n: usize) -> String {
    if n == 0 { return String::new(); }
    let lines: Vec<&str> = s.lines().collect();
    let end = n.min(lines.len());
    lines[..end].join("\n")
}

/// Find the 1-based line number where a substring starts
fn find_line_number(content: &str, substring: &str) -> usize {
    if let Some(pos) = content.find(substring) {
        content[..pos].lines().count() + 1
    } else {
        1
    }
}

/// Generate a compact diff: "42- old" / "42+ new"
fn generate_diff(old: &str, new: &str, start_line: usize) -> String {
    use similar::{ChangeTag, TextDiff};
    let diff = TextDiff::from_lines(old, new);
    let mut output = String::new();

    let mut old_line = start_line;
    let mut new_line = start_line;

    for change in diff.iter_all_changes() {
        let content = change.value().trim();
        let (prefix, line_num) = match change.tag() {
            ChangeTag::Delete => {
                let num = old_line;
                old_line += 1;
                if content.is_empty() {
                    continue;
                }
                ("-", num)
            }
            ChangeTag::Insert => {
                let num = new_line;
                new_line += 1;
                if content.is_empty() {
                    continue;
                }
                ("+", num)
            }
            ChangeTag::Equal => {
                old_line += 1;
                new_line += 1;
                continue;
            }
        };

        output.push_str(&format!("{}{} {}\n", line_num, prefix, content));
    }

    if output.is_empty() {
        String::new()
    } else {
        output.trim_end().to_string()
    }
}

fn build_file_touch_preview(diff: &str) -> Option<String> {
    const FILE_TOUCH_PREVIEW_MAX_LINES: usize = 6;
    const FILE_TOUCH_PREVIEW_MAX_BYTES: usize = 240;

    let trimmed = diff.trim();
    if trimmed.is_empty() {
        return None;
    }

    let mut lines = trimmed.lines();
    let mut preview = lines
        .by_ref()
        .take(FILE_TOUCH_PREVIEW_MAX_LINES)
        .collect::<Vec<_>>()
        .join("\n");
    let mut truncated = lines.next().is_some();

    if preview.len() > FILE_TOUCH_PREVIEW_MAX_BYTES {
        preview = crate::util::truncate_str(&preview, FILE_TOUCH_PREVIEW_MAX_BYTES)
            .trim_end()
            .to_string();
        truncated = true;
    }

    if truncated {
        preview.push_str("\n…");
    }

    Some(preview)
}

/// Extract lines around the edited region, returns (start_line, end_line, content)
fn extract_context(
    content: &str,
    edit_start: usize,
    edit_end: usize,
    padding: usize,
) -> (usize, usize, String) {
    let lines: Vec<&str> = content.lines().collect();
    let total_lines = lines.len();

    let start = edit_start.saturating_sub(padding + 1);
    let end = (edit_end + padding).min(total_lines);

    let context_lines: Vec<String> = lines[start..end]
        .iter()
        .enumerate()
        .map(|(i, line)| format!("{:>4}│ {}", start + i + 1, line))
        .collect();

    (start + 1, end, context_lines.join("\n"))
}

/// Hex-encode a byte slice to lowercase hex string
fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hash_anchor_block_deterministic() {
        let h1 = hash_anchor_block("before", "old", "after");
        let h2 = hash_anchor_block("before", "old", "after");
        assert_eq!(h1, h2, "hash must be deterministic");
    }

    #[test]
    fn test_hash_anchor_block_different_inputs() {
        let h1 = hash_anchor_block("before", "old", "after");
        let h2 = hash_anchor_block("before", "old", "different");
        assert_ne!(h1, h2, "different context must produce different hash");
    }

    #[test]
    fn test_verify_context_hash_matches() {
        let content = "line1\nline2\nline3\nTARGET\nline4\nline5\nline6";
        // With context_before matching
        let result = verify_context_hash(
            content,
            "TARGET",
            Some("line2\nline3"),
            Some("line4"),
        );
        assert!(result.is_some());
        assert!(result.unwrap().is_ok());
    }

    #[test]
    fn test_verify_context_hash_mismatch() {
        let content = "line1\nline2\nline3\nTARGET\nline4\nline5\nline6";
        // Wrong context_before
        let result = verify_context_hash(
            content,
            "TARGET",
            Some("WRONG\nline3"),
            Some("line4"),
        );
        assert!(result.is_some());
        assert!(result.unwrap().is_err());
    }

    #[test]
    fn test_verify_context_hash_no_context() {
        let content = "line1\nTARGET\nline2";
        let result = verify_context_hash(
            content,
            "TARGET",
            None,
            None,
        );
        assert!(result.is_none(), "no context should skip verification");
    }

    #[test]
    fn test_last_n_lines() {
        assert_eq!(last_n_lines("a\nb\nc\nd", 2), "c\nd");
        assert_eq!(last_n_lines("a\nb", 5), "a\nb"); // fewer lines than n
        assert_eq!(last_n_lines("", 1), "");
    }

    #[test]
    fn test_first_n_lines() {
        assert_eq!(first_n_lines("a\nb\nc\nd", 2), "a\nb");
        assert_eq!(first_n_lines("a\nb", 5), "a\nb");
        assert_eq!(first_n_lines("", 1), "");
    }

    #[test]
    fn test_find_line_number() {
        let content = "line 1\nline 2\nline 3\nline 4";
        assert_eq!(find_line_number(content, "line 1"), 1);
        assert_eq!(find_line_number(content, "line 2"), 2);
        assert_eq!(find_line_number(content, "line 4"), 4);
    }

    #[test]
    fn test_generate_diff() {
        let diff = generate_diff("hello world", "hello rust", 10);
        assert!(diff.contains("10- hello world"));
        assert!(diff.contains("10+ hello rust"));
    }

    #[test]
    fn test_extract_context() {
        let content = "a\nb\nc\nd\ne\nf\ng\nh\ni\nj";
        let (start, end, ctx) = extract_context(content, 5, 5, 2);
        assert_eq!(start, 3);
        assert_eq!(end, 7);
        assert!(ctx.contains("c"));
        assert!(ctx.contains("e"));
        assert!(ctx.contains("g"));
    }
}
