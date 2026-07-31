//! `hashline_read`: line output tagged with 3-character content anchors.
//!
//! Output format is `HASH│content` per line (no line numbers), matching the
//! `pi-hashline-edit-pro` wire format so the model can copy anchors directly
//! into `hashline_replace`.

use super::super::{Tool, ToolContext, ToolOutput};
use super::{SEP, line_hashes, split_lines};
use anyhow::Result;
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::Path;

const DEFAULT_LIMIT: usize = 5000;
const MAX_LINE_LEN: usize = 2000;

#[derive(Deserialize)]
struct HashlineReadInput {
    file_path: String,
    #[serde(default)]
    offset: Option<usize>,
    #[serde(default)]
    limit: Option<usize>,
}

pub struct HashlineReadTool;

impl HashlineReadTool {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Tool for HashlineReadTool {
    fn name(&self) -> &str {
        "hashline_read"
    }

    fn description(&self) -> &str {
        "Read a text file with 3-character hash anchors on every line (HASH│content). \
         Use these anchors as `hash_range_inclusive` values in hashline_replace to \
         edit precisely. Anchors are stable: editing one region does not change the \
         anchors of unrelated lines. Use offset (1-based) and limit to page. Images, \
         PDFs and binary files are not supported here — use `read` for those."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["file_path"],
            "properties": {
                "intent": super::super::intent_schema_property(),
                "file_path": {
                    "type": "string",
                    "description": "Path to the text file to read."
                },
                "offset": {
                    "type": "integer",
                    "description": "1-based line number to start reading from. Default: 1."
                },
                "limit": {
                    "type": "integer",
                    "description": "Maximum number of lines to return. Default: 5000."
                }
            }
        })
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput> {
        let params: HashlineReadInput = serde_json::from_value(input)?;
        let path = ctx.resolve_path(Path::new(&params.file_path));
        let canonical = super::canonical_target(&path);

        if !canonical.exists() {
            return Err(anyhow::anyhow!(
                "File not found: {}. Use `read` to locate the file.",
                params.file_path
            ));
        }
        if canonical.is_dir() {
            return Err(anyhow::anyhow!(
                "hashline_read only reads files; {} is a directory.",
                params.file_path
            ));
        }

        let content = tokio::fs::read_to_string(&canonical).await?;
        let lines = split_lines(&content);

        // Anchors are computed even when paging so they are stable regardless
        // of which window the model happens to read.
        let hashes = line_hashes(&canonical, &content)?;

        let offset = params.offset.unwrap_or(1).saturating_sub(1);
        let limit = params.limit.unwrap_or(DEFAULT_LIMIT).max(1);
        let end = offset.saturating_add(limit).min(lines.len());

        let mut output = String::with_capacity((end - offset) * 40);
        for (index, line) in lines.iter().enumerate().skip(offset).take(end - offset) {
            let hash = hashes.get(index).cloned().unwrap_or_else(|| super::encode(0));
            let rendered = if line.len() > MAX_LINE_LEN {
                crate::util::truncate_str(line, MAX_LINE_LEN).to_string()
            } else {
                (*line).to_string()
            };
            output.push_str(&format!("{hash}{SEP}{rendered}\n"));
        }

        if output.is_empty() {
            // Empty file: a single empty-line anchor, per the read protocol.
            let hash = hashes.first().cloned().unwrap_or_else(|| super::encode(0));
            output = format!("{hash}{SEP}\n");
        }

        let mut title =
            format!("hashline_read: {} (lines {}-{})", params.file_path, offset + 1, end);
        if end < lines.len() {
            title.push_str(&format!(
                " of {}. Use offset={} for the next page",
                lines.len(),
                end + 1
            ));
        }

        Ok(ToolOutput::new(output).with_title(title))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use super::super::super::ToolExecutionMode;
    use super::super::is_valid_anchor;

    fn test_ctx(root: &Path) -> ToolContext {
        ToolContext {
            session_id: "test".to_string(),
            message_id: "test".to_string(),
            tool_call_id: "test".to_string(),
            working_dir: Some(root.to_path_buf()),
            stdin_request_tx: None,
            graceful_shutdown_signal: None,
            execution_mode: ToolExecutionMode::Direct,
        }
    }

    async fn with_isolated_home<F, Fut>(test: F)
    where
        F: FnOnce(PathBuf) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let _guard = crate::storage::lock_test_env();
        let temp = tempfile::TempDir::new().expect("tempdir");
        let prev_home = std::env::var_os("JCODE_HOME");
        crate::env::set_var("JCODE_HOME", temp.path());
        test(temp.path().to_path_buf()).await;
        if let Some(prev) = prev_home {
            crate::env::set_var("JCODE_HOME", prev);
        } else {
            crate::env::remove_var("JCODE_HOME");
        }
    }

    #[tokio::test]
    async fn read_emits_hash_separator_content_lines() {
        with_isolated_home(|root| async move {
            let file = root.join("sample.txt");
            std::fs::write(&file, "alpha\nbeta\ngamma\n").expect("write");
            let ctx = test_ctx(&root);
            let output = HashlineReadTool
                .execute(json!({"file_path": "sample.txt"}), ctx)
                .await
                .expect("read");
            let body = output.output;
            let lines: Vec<&str> = body.lines().collect();
            assert_eq!(lines.len(), 3);
            for line in &lines {
                let hash = &line[..3];
                assert!(is_valid_anchor(hash), "anchor malformed: {line}");
                assert_eq!(line.chars().nth(3), Some('│'));
            }
            assert!(lines[0].ends_with("alpha"));
            assert!(lines[1].ends_with("beta"));
            assert!(lines[2].ends_with("gamma"));
        }).await;
    }

    #[tokio::test]
    async fn read_supports_offset_and_limit() {
        with_isolated_home(|root| async move {
            let file = root.join("sample.txt");
            std::fs::write(&file, "a\nb\nc\nd\ne\n").expect("write");
            let ctx = test_ctx(&root);
            let output = HashlineReadTool
                .execute(json!({"file_path": "sample.txt", "offset": 2, "limit": 2}), ctx)
                .await
                .expect("read");
            let lines: Vec<&str> = output.output.lines().collect();
            assert_eq!(lines.len(), 2);
            assert!(lines[0].ends_with("b"));
            assert!(lines[1].ends_with("c"));
        }).await;
    }

    #[tokio::test]
    async fn read_anchors_are_stable_across_pages() {
        with_isolated_home(|root| async move {
            let file = root.join("sample.txt");
            std::fs::write(&file, "a\nb\nc\nd\n").expect("write");
            let ctx = test_ctx(&root);
            let first = HashlineReadTool
                .execute(json!({"file_path": "sample.txt", "limit": 2}), ctx.clone())
                .await
                .expect("first page");
            let second = HashlineReadTool
                .execute(json!({"file_path": "sample.txt", "offset": 2}), ctx)
                .await
                .expect("second page");
            let first_lines: Vec<&str> = first.output.lines().collect();
            let second_lines: Vec<&str> = second.output.lines().collect();
            assert_eq!(
                first_lines[1][..3], second_lines[0][..3],
                "line b anchor must match across pages"
            );
        }).await;
    }

    #[tokio::test]
    async fn read_empty_file_emits_single_empty_anchor() {
        with_isolated_home(|root| async move {
            let file = root.join("empty.txt");
            std::fs::write(&file, "").expect("write");
            let ctx = test_ctx(&root);
            let output = HashlineReadTool
                .execute(json!({"file_path": "empty.txt"}), ctx)
                .await
                .expect("read");
            let body = output.output.trim_end();
            assert_eq!(body.chars().count(), 4, "expected HASH│ for the empty line");
            assert!(is_valid_anchor(&body[..3]));
        }).await;
    }

    #[tokio::test]
    async fn read_rejects_missing_file() {
        with_isolated_home(|root| async move {
            let ctx = test_ctx(&root);
            let result = HashlineReadTool
                .execute(json!({"file_path": "nope.txt"}), ctx)
                .await;
            assert!(result.is_err());
        }).await;
    }
}
