//! `hashline_replace`: hash-anchored line replacement with strict semantics.
//!
//! Mirrors `pi-hashline-edit-pro`:
//!
//! * `hash_range_inclusive: [start_hash, end_hash]` targets an inclusive line
//!   range by the anchors printed by `hashline_read`.
//! * `content_lines` is the literal replacement, one string per line (`[]`
//!   deletes the range).
//! * Bulk mode (`changes` array, multiple edits in one call) validates every
//!   edit against the same pre-edit snapshot and applies bottom-up. Flat mode
//!   puts `hash_range_inclusive`/`content_lines` at the top level.
//! * No fallback relocation: a stale or malformed anchor is rejected with a
//!   specific error code, never silently moved.

use crate::bus::{Bus, BusEvent, FileOp, FileTouch};
use super::super::{Tool, ToolContext, ToolOutput};
use super::{SEP, canonical_target, is_valid_anchor, line_hashes, split_lines, store_after_edit};
use anyhow::Result;
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::Path;

/// Error codes matching the reference implementation's strict semantics.
const E_BAD_SHAPE: &str = "[E_BAD_SHAPE]";
const E_BAD_REF: &str = "[E_BAD_REF]";
const E_LEGACY_SHAPE: &str = "[E_LEGACY_SHAPE]";
const E_INVALID_PATCH: &str = "[E_INVALID_PATCH]";
const E_BARE_HASH_PREFIX: &str = "[E_BARE_HASH_PREFIX]";

#[derive(Deserialize)]
#[serde(untagged)]
enum ReplaceInput {
    Bulk {
        #[serde(default)]
        intent: Option<String>,
        path: String,
        changes: Vec<ReplaceChange>,
    },
    Flat {
        #[serde(default)]
        intent: Option<String>,
        path: String,
        hash_range_inclusive: [String; 2],
        content_lines: Vec<String>,
    },
}

#[derive(Deserialize)]
struct ReplaceChange {
    hash_range_inclusive: [String; 2],
    content_lines: Vec<String>,
}

/// A validated edit against the pre-edit snapshot.
struct ResolvedChange {
    start_index: usize,
    end_index: usize,
    content_lines: Vec<String>,
}

pub struct HashlineReplaceTool;

impl HashlineReplaceTool {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Tool for HashlineReplaceTool {
    fn name(&self) -> &str {
        "hashline_replace"
    }

    fn description(&self) -> &str {
        "Replace an inclusive line range in a text file, anchored by the 3-character \
         hashes printed by hashline_read. Bulk mode: {\"path\": ..., \"changes\": \
         [{\"hash_range_inclusive\": [\"START\", \"END\"], \"content_lines\": [...]}]} \
         for multiple edits in one call. Flat mode: the same two fields at the top \
         level for a single edit. Use [] for content_lines to delete the range. \
         Anchors are strict: a stale or malformed anchor is rejected, never \
         silently relocated. Call hashline_read after editing for fresh anchors."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "intent": super::super::intent_schema_property(),
                "path": {
                    "type": "string",
                    "description": "Path to the file to edit."
                },
                "changes": {
                    "type": "array",
                    "description": "Bulk mode: multiple edits applied atomically against the pre-edit snapshot.",
                    "items": {
                        "type": "object",
                        "required": ["hash_range_inclusive", "content_lines"],
                        "properties": {
                            "hash_range_inclusive": {
                                "type": "array",
                                "minItems": 2,
                                "maxItems": 2,
                                "items": {"type": "string"},
                                "description": "Inclusive [start_hash, end_hash] anchor range from hashline_read."
                            },
                            "content_lines": {
                                "type": "array",
                                "items": {"type": "string"},
                                "description": "Literal replacement lines; [] deletes the range."
                            }
                        }
                    }
                },
                "hash_range_inclusive": {
                    "type": "array",
                    "minItems": 2,
                    "maxItems": 2,
                    "items": {"type": "string"},
                    "description": "Flat mode: inclusive [start_hash, end_hash] anchor range."
                },
                "content_lines": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Flat mode: literal replacement lines; [] deletes the range."
                }
            }
        })
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput> {
        let parsed = parse_input(&input)?;
        let intent = parsed.intent;
        let path = ctx.resolve_path(Path::new(&parsed.path));
        let canonical = canonical_target(&path);

        if !canonical.exists() {
            return Err(anyhow::anyhow!(
                "{E_BAD_SHAPE} file not found: {}. Use `read` to locate the file.",
                parsed.path
            ));
        }
        if !canonical.is_file() {
            return Err(anyhow::anyhow!(
                "{E_BAD_SHAPE} path is not a file: {}",
                parsed.path
            ));
        }

        let content = tokio::fs::read_to_string(&canonical).await?;
        let lines = split_lines(&content);
        let hashes = line_hashes(&canonical, &content)?;

        // Resolve every change against the same pre-edit snapshot. Any failure
        // rejects the whole batch — nothing is written.
        let mut resolved: Vec<ResolvedChange> = Vec::with_capacity(parsed.changes.len());
        for change in &parsed.changes {
            let (start_hash, end_hash) = (&change.hash_range_inclusive[0], &change.hash_range_inclusive[1]);
            if !is_valid_anchor(start_hash) || !is_valid_anchor(end_hash) {
                return Err(anyhow::anyhow!(
                    "{E_BAD_SHAPE} malformed anchor in hash_range_inclusive: {:?} (expected 3 chars from A-Za-z0-9-_)",
                    change.hash_range_inclusive
                ));
            }
            validate_content_lines(&change.content_lines, &hashes)?;

            let start_index = hashes.iter().position(|h| h == start_hash).ok_or_else(|| {
                stale_anchor_error(start_hash, &parsed.path)
            })?;
            let end_index = hashes.iter().position(|h| h == end_hash).ok_or_else(|| {
                stale_anchor_error(end_hash, &parsed.path)
            })?;
            if start_index > end_index {
                return Err(anyhow::anyhow!(
                    "{E_BAD_REF} hash range is inverted in {}: start {} (line {}) comes after end {} (line {}). Use hash_range_inclusive: [\"<START>\", \"<END>\"] with start at or before end.",
                    parsed.path,
                    start_hash,
                    start_index + 1,
                    end_hash,
                    end_index + 1
                ));
            }
            for other in &resolved {
                let overlap = start_index <= other.end_index && other.start_index <= end_index;
                if overlap {
                    return Err(anyhow::anyhow!(
                        "{E_BAD_REF} overlapping edit ranges in {}: {:?} overlaps {:?}. Read the file and split the edits into disjoint ranges.",
                        parsed.path,
                        (start_index + 1, end_index + 1),
                        (other.start_index + 1, other.end_index + 1)
                    ));
                }
            }

            let mut content_lines = change.content_lines.clone();
            // The boundary-duplication auto-fix compares against the line that
            // will survive the whole batch. Skip it when that neighbor is itself
            // replaced by another change in this batch — otherwise a fix computed
            // from the original snapshot could drop a line the model intended to
            // keep.
            let next_is_replaced = resolved
                .iter()
                .any(|other| other.start_index == end_index + 1);
            let prev_is_replaced = resolved
                .iter()
                .any(|other| other.end_index + 1 == start_index);
            if !next_is_replaced && !prev_is_replaced {
                fix_boundary_duplicates(&lines, start_index, end_index, &mut content_lines);
            }
            resolved.push(ResolvedChange {
                start_index,
                end_index,
                content_lines,
            });
        }

        // Apply bottom-up so indices from the original snapshot stay valid.
        resolved.sort_by_key(|change| std::cmp::Reverse(change.start_index));
        let old_content = content.clone();
        let mut new_lines: Vec<&str> = lines.clone();
        let mut added_total = 0usize;
        let mut removed_total = 0usize;
        for change in &resolved {
            let removed = change.end_index + 1 - change.start_index;
            let added = change.content_lines.len();
            new_lines.splice(change.start_index..=change.end_index, change.content_lines.iter().map(String::as_str));
            added_total += added;
            removed_total += removed;
        }
        let mut new_content = new_lines.join("\n");
        if old_content.ends_with('\n') {
            new_content.push('\n');
        }

        if new_content == old_content {
            return Err(anyhow::anyhow!(
                "{E_BAD_REF} replacement produced no change in {}. The range and content_lines already match the file.",
                parsed.path
            ));
        }

        atomic_write(&canonical, &new_content).await?;
        if let Err(error) = store_after_edit(&canonical, &old_content, &hashes, &new_content) {
            crate::logging::warn(&format!(
                "hashline_replace: could not persist anchors for {}: {error}",
                canonical.display()
            ));
        }

        let diff = render_diff(&old_content, &new_content);
        let start_line = resolved
            .last()
            .map(|c| c.start_index + 1)
            .unwrap_or(1);
        let end_line = resolved
            .first()
            .map(|c| c.end_index + 1)
            .unwrap_or(start_line);
        Bus::global().publish(BusEvent::FileTouch(FileTouch {
            session_id: ctx.session_id.clone(),
            path: canonical.clone(),
            op: FileOp::Edit,
            intent: intent
                .clone()
                .filter(|value| !value.trim().is_empty()),
            summary: Some(format!(
                "hashline_replace lines {start_line}-{end_line} (added {added_total}, removed {removed_total})"
            )),
            detail: (!diff.is_empty()).then(|| diff.clone()),
        }));

        let mut output = format!(
            "Successfully replaced in {}. Added {} line(s), removed {} line(s).\n",
            parsed.path, added_total, removed_total
        );
        if !diff.is_empty() {
            output.push_str(&format!("\n{diff}\n"));
        }
        output.push_str("\nCall hashline_read for fresh anchors before the next edit.");
        Ok(ToolOutput::new(output).with_title(format!("hashline_replace: {}", parsed.path)))
    }
}

/// Reject the legacy `oldText`/`newText` dialect before generic shape checks so
/// the model gets the actionable error instead of a generic parse failure.
fn detect_legacy_shape(input: &Value) -> bool {
    [
        "oldText",
        "newText",
        "old_text",
        "new_text",
        "old_string",
        "new_string",
    ]
    .iter()
    .any(|key| input.get(key).is_some())
}

fn parse_input(input: &Value) -> Result<ParsedInput> {
    if detect_legacy_shape(input) {
        return Err(anyhow::anyhow!(
            "{E_LEGACY_SHAPE} the oldText/newText dialect is not supported by hashline_replace. \
             Call hashline_read first, then send {{\"content_lines\": [...], \
             \"hash_range_inclusive\": [\"<START>\", \"<END>\"]}} with the anchors from the read output."
        ));
    }
    let parsed: ReplaceInput = serde_json::from_value(input.clone()).map_err(|error| {
        anyhow::anyhow!(
            "{E_BAD_SHAPE} invalid replace request: {error}. Expected {{\"path\": ..., \
             \"changes\": [{{\"hash_range_inclusive\": [\"<START>\", \"<END>\"], \"content_lines\": [...]}}]}} \
             (bulk) or the same fields at the top level (flat)."
        )
    })?;
    let unknown: Vec<&str> = input
        .as_object()
        .map(|map| {
            map.keys()
                .filter(|key| {
                    !matches!(
                        key.as_str(),
                        "intent" | "path" | "changes" | "hash_range_inclusive" | "content_lines"
                    )
                })
                .map(String::as_str)
                .collect()
        })
        .unwrap_or_default();
    if !unknown.is_empty() {
        return Err(anyhow::anyhow!(
            "{E_BAD_SHAPE} unknown field(s): {}. Supported fields: intent, path, changes (bulk) or hash_range_inclusive + content_lines (flat).",
            unknown.join(", ")
        ));
    }
    match parsed {
        ReplaceInput::Bulk { intent, path, changes } => {
            if changes.is_empty() {
                return Err(anyhow::anyhow!(
                    "{E_BAD_SHAPE} bulk mode requires a non-empty changes array."
                ));
            }
            Ok(ParsedInput { intent, path, changes })
        }
        ReplaceInput::Flat { intent, path, hash_range_inclusive, content_lines } => Ok(ParsedInput {
            intent,
            path,
            changes: vec![ReplaceChange {
                hash_range_inclusive,
                content_lines,
            }],
        }),
    }
}

struct ParsedInput {
    intent: Option<String>,
    path: String,
    changes: Vec<ReplaceChange>,
}

fn stale_anchor_error(anchor: &str, path: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "{E_BAD_REF} anchor '{anchor}' not found in {path} — the file changed since the last \
         hashline_read (or the anchor was copied incorrectly). Call hashline_read for fresh \
         anchors, then retry with the new HASH values."
    )
}

/// Strict content validation: rejects rows that look like the tool's own
/// display output pasted back as content.
fn validate_content_lines(content_lines: &[String], file_hashes: &[String]) -> Result<()> {
    for line in content_lines {
        // `+HASH│` display rows (e.g. from a diff preview) are not content.
        if let Some(rest) = line.strip_prefix('+') {
            if rest.len() >= 4 && is_valid_anchor(&rest[..3]) && rest[3..].starts_with(SEP) {
                return Err(anyhow::anyhow!(
                    "{E_INVALID_PATCH} content_lines contains a '+HASH│' diff row: {line:?}. \
                     Send literal replacement content, not the tool's diff-preview rows."
                ));
            }
        }
        // `-N` numbered deletion rows are not content.
        if line.starts_with('-') && line[1..].chars().all(|c| c.is_ascii_digit()) && line.len() > 1 {
            return Err(anyhow::anyhow!(
                "{E_INVALID_PATCH} content_lines contains a '-N' numbered deletion row: {line:?}. \
                 Send literal replacement content, not the tool's diff-preview rows."
            ));
        }
        // A bare `HASH│` prefix means the model pasted an anchor from the read
        // output into the content. When the prefix matches a real file-line
        // anchor, that is strong evidence of the mistake.
        let trimmed = line.trim_start();
        if trimmed.len() >= 4 && is_valid_anchor(&trimmed[..3]) && trimmed[3..].starts_with(SEP) {
            let matched_real_anchor = file_hashes.iter().any(|h| h == &trimmed[..3]);
            let hint = if matched_real_anchor {
                " This prefix matches a real anchor in the file — strong evidence the model copied a hashline_read line into content_lines."
            } else {
                ""
            };
            return Err(anyhow::anyhow!(
                "{E_BARE_HASH_PREFIX} content_lines entry {line:?} starts with a hash prefix.{hint} \
                 Strip the HASH│ prefix and send the raw content."
            ));
        }
    }
    Ok(())
}

/// The boundary-duplication auto-fix from the reference: when the last
/// replacement line equals the next surviving line (or the first equals the
/// preceding one), drop the duplicate. Raw comparison, never trimmed.
fn fix_boundary_duplicates(
    lines: &[&str],
    start_index: usize,
    end_index: usize,
    content_lines: &mut Vec<String>,
) {
    if let Some(&next) = lines.get(end_index + 1) {
        if content_lines.last().is_some_and(|last| last == next) {
            content_lines.pop();
        }
    }
    if start_index > 0 {
        if let Some(&prev) = lines.get(start_index - 1) {
            if content_lines.first().is_some_and(|first| first == prev) {
                content_lines.remove(0);
            }
        }
    }
}

/// Atomic write: temp file in the same directory, preserve permissions, then
/// rename. The target is already canonicalized, so a symlink is updated in
/// place instead of being replaced.
async fn atomic_write(path: &Path, content: &str) -> Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("file");
    let temp = dir.join(format!(".{file_name}.hashline.tmp{}", std::process::id()));
    let permissions = tokio::fs::metadata(path).await.ok().map(|meta| meta.permissions());
    tokio::fs::write(&temp, content).await?;
    if let Some(perms) = permissions {
        tokio::fs::set_permissions(&temp, perms).await?;
    }
    tokio::fs::rename(&temp, path).await?;
    Ok(())
}

/// Compact `N- old` / `N+ new` diff in the same style as the `hashedit` tool.
fn render_diff(old: &str, new: &str) -> String {
    use similar::{ChangeTag, TextDiff};
    let mut output = String::new();
    let mut old_line = 0usize;
    let mut new_line = 0usize;
    for change in TextDiff::from_lines(old, new).iter_all_changes() {
        let content = change.value().trim_end();
        match change.tag() {
            ChangeTag::Equal => {
                old_line += 1;
                new_line += 1;
            }
            ChangeTag::Delete => {
                old_line += 1;
                if !content.is_empty() {
                    output.push_str(&format!("{old_line}- {content}\n"));
                }
            }
            ChangeTag::Insert => {
                new_line += 1;
                if !content.is_empty() {
                    output.push_str(&format!("{new_line}+ {content}\n"));
                }
            }
        }
    }
    output.trim_end().to_string()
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

    /// Anchors of every line in a file, via the same store the tools use.
    fn anchors(root: &Path, rel: &str) -> Vec<String> {
        let file = root.join(rel);
        let content = std::fs::read_to_string(&file).expect("read file");
        line_hashes(&file, &content).expect("anchors")
    }

    #[tokio::test]
    async fn flat_replace_by_anchor() {
        with_isolated_home(|root| async move {
            let file = root.join("sample.txt");
            std::fs::write(&file, "alpha\nbeta\ngamma\ndelta\n").expect("write");
            let hashes = anchors(&root, "sample.txt");
            let ctx = test_ctx(&root);
            let output = HashlineReplaceTool
                .execute(
                    json!({
                        "path": "sample.txt",
                        "hash_range_inclusive": [hashes[1], hashes[1]],
                        "content_lines": ["BETA"]
                    }),
                    ctx,
                )
                .await
                .expect("replace");
            assert!(output.output.contains("Successfully replaced in sample.txt. Added 1 line(s), removed 1 line(s)."));
            let content = std::fs::read_to_string(&file).expect("read back");
            assert_eq!(content, "alpha\nBETA\ngamma\ndelta\n");
        }).await;
    }

    #[tokio::test]
    async fn bulk_replace_applies_bottom_up() {
        with_isolated_home(|root| async move {
            let file = root.join("sample.txt");
            std::fs::write(&file, "a\nb\nc\nd\ne\n").expect("write");
            let hashes = anchors(&root, "sample.txt");
            let ctx = test_ctx(&root);
            let output = HashlineReplaceTool
                .execute(
                    json!({
                        "path": "sample.txt",
                        "changes": [
                            {"hash_range_inclusive": [hashes[0], hashes[0]], "content_lines": ["A"]},
                            {"hash_range_inclusive": [hashes[2], hashes[2]], "content_lines": ["C"]},
                            {"hash_range_inclusive": [hashes[4], hashes[4]], "content_lines": ["E"]}
                        ]
                    }),
                    ctx,
                )
                .await
                .expect("bulk replace");
            assert!(output.output.contains("Added 3 line(s), removed 3 line(s)."));
            let content = std::fs::read_to_string(&file).expect("read back");
            assert_eq!(content, "A\nb\nC\nd\nE\n");
        }).await;
    }

    #[tokio::test]
    async fn delete_range_with_empty_content_lines() {
        with_isolated_home(|root| async move {
            let file = root.join("sample.txt");
            std::fs::write(&file, "keep1\nremove\nme\nkeep2\n").expect("write");
            let hashes = anchors(&root, "sample.txt");
            let ctx = test_ctx(&root);
            HashlineReplaceTool
                .execute(
                    json!({
                        "path": "sample.txt",
                        "hash_range_inclusive": [hashes[1], hashes[2]],
                        "content_lines": []
                    }),
                    ctx,
                )
                .await
                .expect("delete");
            let content = std::fs::read_to_string(&file).expect("read back");
            assert_eq!(content, "keep1\nkeep2\n");
        }).await;
    }

    #[tokio::test]
    async fn stale_anchor_is_rejected_with_e_bad_ref() {
        with_isolated_home(|root| async move {
            let file = root.join("sample.txt");
            std::fs::write(&file, "alpha\nbeta\n").expect("write");
            let ctx = test_ctx(&root);
            let error = HashlineReplaceTool
                .execute(
                    json!({
                        "path": "sample.txt",
                        "hash_range_inclusive": ["zzz", "zzz"],
                        "content_lines": ["x"]
                    }),
                    ctx,
                )
                .await
                .expect_err("stale anchor must fail");
            assert!(error.to_string().contains(E_BAD_REF), "got: {error}");
            assert!(error.to_string().contains("hashline_read"));
        }).await;
    }

    #[tokio::test]
    async fn legacy_dialect_is_rejected_with_e_legacy_shape() {
        with_isolated_home(|root| async move {
            let file = root.join("sample.txt");
            std::fs::write(&file, "alpha\n").expect("write");
            let ctx = test_ctx(&root);
            let error = HashlineReplaceTool
                .execute(
                    json!({"path": "sample.txt", "oldText": "alpha", "newText": "beta"}),
                    ctx,
                )
                .await
                .expect_err("legacy dialect must fail");
            assert!(error.to_string().contains(E_LEGACY_SHAPE), "got: {error}");
        }).await;
    }

    #[tokio::test]
    async fn bare_hash_prefix_is_rejected() {
        with_isolated_home(|root| async move {
            let file = root.join("sample.txt");
            std::fs::write(&file, "alpha\nbeta\n").expect("write");
            let hashes = anchors(&root, "sample.txt");
            let ctx = test_ctx(&root);
            let pasted = format!("{}│alpha", hashes[0]);
            let error = HashlineReplaceTool
                .execute(
                    json!({
                        "path": "sample.txt",
                        "hash_range_inclusive": [hashes[0], hashes[0]],
                        "content_lines": [pasted]
                    }),
                    ctx,
                )
                .await
                .expect_err("bare hash prefix must fail");
            assert!(error.to_string().contains(E_BARE_HASH_PREFIX), "got: {error}");
        }).await;
    }

    #[tokio::test]
    async fn patch_rows_are_rejected() {
        with_isolated_home(|root| async move {
            let file = root.join("sample.txt");
            std::fs::write(&file, "alpha\nbeta\n").expect("write");
            let hashes = anchors(&root, "sample.txt");
            let ctx = test_ctx(&root);
            let row = format!("+{}│alpha", hashes[1]);
            let error = HashlineReplaceTool
                .execute(
                    json!({
                        "path": "sample.txt",
                        "hash_range_inclusive": [hashes[0], hashes[0]],
                        "content_lines": [row]
                    }),
                    ctx,
                )
                .await
                .expect_err("patch row must fail");
            assert!(error.to_string().contains(E_INVALID_PATCH), "got: {error}");
        }).await;
    }

    #[tokio::test]
    async fn boundary_duplicate_is_auto_removed() {
        with_isolated_home(|root| async move {
            let file = root.join("sample.txt");
            std::fs::write(&file, "fn a() {\n  x();\n}\nfn b() {\n  y();\n}\n").expect("write");
            let hashes = anchors(&root, "sample.txt");
            let ctx = test_ctx(&root);
            // Replace the body of fn a; the model accidentally includes the
            // closing brace that survives as the next line.
            HashlineReplaceTool
                .execute(
                    json!({
                        "path": "sample.txt",
                        "hash_range_inclusive": [hashes[1], hashes[1]],
                        "content_lines": ["  z();", "}"]
                    }),
                    ctx,
                )
                .await
                .expect("replace with duplicate boundary");
            let content = std::fs::read_to_string(&file).expect("read back");
            assert_eq!(content, "fn a() {\n  z();\n}\nfn b() {\n  y();\n}\n");
        }).await;
    }

    #[tokio::test]
    async fn anchors_remain_stable_for_unrelated_lines() {
        with_isolated_home(|root| async move {
            let file = root.join("sample.txt");
            std::fs::write(&file, "a\nb\nc\nd\n").expect("write");
            let before = anchors(&root, "sample.txt");
            let ctx = test_ctx(&root);
            HashlineReplaceTool
                .execute(
                    json!({
                        "path": "sample.txt",
                        "hash_range_inclusive": [before[1], before[1]],
                        "content_lines": ["B"]
                    }),
                    ctx,
                )
                .await
                .expect("replace");
            let after = anchors(&root, "sample.txt");
            assert_eq!(after[0], before[0], "line a keeps its anchor");
            assert_ne!(after[1], before[1], "line b gets a new anchor");
            assert_eq!(after[2], before[2], "line c keeps its anchor");
            assert_eq!(after[3], before[3], "line d keeps its anchor");
        }).await;
    }

    #[tokio::test]
    async fn malformed_anchor_is_rejected_with_e_bad_shape() {
        with_isolated_home(|root| async move {
            let file = root.join("sample.txt");
            std::fs::write(&file, "alpha\n").expect("write");
            let ctx = test_ctx(&root);
            let error = HashlineReplaceTool
                .execute(
                    json!({
                        "path": "sample.txt",
                        "hash_range_inclusive": ["a!", "b@c"],
                        "content_lines": ["x"]
                    }),
                    ctx,
                )
                .await
                .expect_err("malformed anchor must fail");
            assert!(error.to_string().contains(E_BAD_SHAPE), "got: {error}");
        }).await;
    }

    #[test]
    fn boundary_fix_matches_raw_lines() {
        let lines = vec!["a", "}", "b"];
        // Replacement ["x", "b"] where "b" also survives as the next line:
        // the duplicated boundary "b" must be dropped, raw comparison only.
        let mut content = vec!["x".to_string(), "b".to_string()];
        fix_boundary_duplicates(&lines, 1, 1, &mut content);
        assert_eq!(content, vec!["x".to_string()]);
        // No neighbor match, nothing dropped.
        let mut unchanged = vec!["x".to_string(), "y".to_string()];
        fix_boundary_duplicates(&lines, 1, 1, &mut unchanged);
        assert_eq!(unchanged, vec!["x".to_string(), "y".to_string()]);
    }
}
