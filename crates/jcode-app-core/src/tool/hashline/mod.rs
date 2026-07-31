//! Hashline: 3-character content-hash anchors for line-precise edits.
//!
//! Modeled on `pi-hashline-edit-pro`'s strict semantics:
//!
//! * Every line of a file carries a 3-character hash from the URL-safe
//!   base64 alphabet (`A-Za-z0-9-_`, 18 bits of entropy).
//! * Hashes are assigned per-file with perfect hashing (a 262,144-bit
//!   bitset plus a hint cursor), so two byte-identical lines always get
//!   distinct anchors instead of colliding.
//! * A persistent JSON store (`~/.jcode/hashline-store/`, keyed by
//!   canonical path) preserves hashes for unchanged lines across edits, so
//!   editing one region of a file does not churn anchors elsewhere.
//!
//! The `hashline_read` tool prints `HASH│content` lines; the
//! `hashline_replace` tool targets those anchors with
//! `hash_range_inclusive` + `content_lines` (bulk and flat modes) and
//! rejects stale or malformed references instead of silently relocating.

pub mod read;
pub mod replace;

use crate::storage;
use anyhow::Result;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// URL-safe base64 alphabet: 64 characters, 6 bits each. Includes case and
/// digits — the consumer is an LLM that tokenizes, not a human squinting at
/// glyphs, so maximum entropy per character wins over readability heuristics.
const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// Hash body length in characters (3 chars x 6 bits = 18 bits of entropy).
pub const HASH_LEN: usize = 3;

/// Size of the hash space: 2^18 = 262,144 distinct anchors.
pub const HASH_SPACE: usize = 1 << 18;

/// The `│` separator between hash and content in `hashline_read` output.
pub const SEP: char = '│';

/// Normalize a line before hashing: strip carriage returns and trailing
/// whitespace. This keeps anchors stable across editor-save cycles that add
/// or remove trailing whitespace (pi's `canon()`).
pub fn canon(line: &str) -> &str {
    line.trim_end_matches(['\r', '\n', ' ', '\t'])
}

/// Base 18-bit hash of a normalized line: the first 18 bits of SHA-256.
/// Collisions are resolved by the perfect-hashing pass, so this is only a
/// starting bucket, not the final anchor.
fn base_hash(line: &str) -> usize {
    let digest = Sha256::digest(line.as_bytes());
    let bits = u32::from_be_bytes([digest[0], digest[1], digest[2], 0]);
    (bits & (HASH_SPACE as u32 - 1)) as usize
}

/// Encode an 18-bit bucket index as a 3-character anchor.
pub fn encode(index: usize) -> String {
    debug_assert!(index < HASH_SPACE);
    let mut out = String::with_capacity(HASH_LEN);
    out.push(ALPHABET[index & 63] as char);
    out.push(ALPHABET[(index >> 6) & 63] as char);
    out.push(ALPHABET[(index >> 12) & 63] as char);
    out
}

/// Decode a 3-character anchor back to its bucket index. Returns `None` for
/// any string that is not exactly `HASH_LEN` characters from the alphabet.
pub fn decode(anchor: &str) -> Option<usize> {
    if anchor.len() != HASH_LEN {
        return None;
    }
    let bytes = anchor.as_bytes();
    let mut index = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        let value = match ALPHABET.iter().position(|&c| c == b) {
            Some(v) => v,
            None => return None,
        };
        index |= value << (6 * i);
    }
    Some(index)
}

/// Is this string a well-formed 3-character hashline anchor?
pub fn is_valid_anchor(anchor: &str) -> bool {
    decode(anchor).is_some()
}

/// Split file content into lines, treating an empty file as one empty line so
/// it still gets a single `HASH│` anchor (matching the read protocol).
pub fn split_lines(content: &str) -> Vec<&str> {
    if content.is_empty() {
        vec![""]
    } else {
        content.lines().collect()
    }
}

/// 64-bit content checksum (first 8 bytes of SHA-256). Used by the store to
/// decide whether a snapshot still matches the file on disk.
pub fn content_checksum(content: &str) -> u64 {
    let digest = Sha256::digest(content.as_bytes());
    u64::from_be_bytes([
        digest[0], digest[1], digest[2], digest[3], digest[4], digest[5], digest[6], digest[7],
    ])
}

/// Assign a unique anchor to every line via perfect hashing. Each line's base
/// hash is taken from the 18-bit bucket; on collision the next free bucket is
/// found from a hint cursor (O(1) amortized). Deterministic given the line
/// sequence, so the same file always gets the same anchors.
pub fn assign_hashes(lines: &[&str]) -> Vec<String> {
    assign_hashes_seeded(lines, &[])
}

/// Like [`assign_hashes`], but pre-marks `preused` buckets as taken (used for
/// carrying anchors of unchanged lines across an edit).
fn assign_hashes_seeded(lines: &[&str], preused: &[usize]) -> Vec<String> {
    let mut used = vec![0u64; HASH_SPACE / 64];
    for &index in preused {
        used[index >> 6] |= 1u64 << (index & 63);
    }
    let mut hint = preused
        .iter()
        .copied()
        .max()
        .map(|max| (max + 1) % HASH_SPACE)
        .unwrap_or(0);
    let mut hashes = Vec::with_capacity(lines.len());
    for line in lines {
        let base = base_hash(canon(line));
        let assigned = if used[base >> 6] & (1u64 << (base & 63)) != 0 {
            // Collision: scan forward from the hint cursor for a free bucket.
            let mut candidate = hint;
            while used[candidate >> 6] & (1u64 << (candidate & 63)) != 0 {
                candidate = (candidate + 1) % HASH_SPACE;
            }
            candidate
        } else {
            base
        };
        used[assigned >> 6] |= 1u64 << (assigned & 63);
        hint = (assigned + 1) % HASH_SPACE;
        hashes.push(encode(assigned));
    }
    hashes
}

/// Compute hashes for `new_content`, carrying the anchors of lines that are
/// unchanged from `old_content` to their new positions (line-level diff). This
/// is what keeps anchors for untouched regions valid across edits.
pub fn carry_hashes(old_content: &str, old_hashes: &[String], new_content: &str) -> Vec<String> {
    use similar::{ChangeTag, TextDiff};

    let old_lines = split_lines(old_content);
    let new_lines = split_lines(new_content);
    if old_lines.len() != old_hashes.len() {
        // Defensive: without a matching anchor array, fall back to a fresh
        // perfect-hash assignment rather than misaligning lines.
        return assign_hashes(&new_lines);
    }

    let mut carried: Vec<Option<String>> = vec![None; new_lines.len()];
    let mut old_index = 0usize;
    let mut new_index = 0usize;
    for change in TextDiff::from_lines(old_content, new_content).iter_all_changes() {
        match change.tag() {
            ChangeTag::Equal => {
                if let Some(carried_hash) = carried.get_mut(new_index) {
                    *carried_hash = Some(old_hashes[old_index].clone());
                }
                old_index += 1;
                new_index += 1;
            }
            ChangeTag::Delete => {
                old_index += 1;
            }
            ChangeTag::Insert => {
                new_index += 1;
            }
        }
    }

    // Fresh-assign anchors for inserted/changed lines, avoiding any bucket
    // already held by a carried anchor.
    let preused: Vec<usize> = carried
        .iter()
        .flatten()
        .filter_map(|hash| decode(hash))
        .collect();
    let mut used = vec![0u64; HASH_SPACE / 64];
    for &index in &preused {
        used[index >> 6] |= 1u64 << (index & 63);
    }
    let mut hint = preused
        .iter()
        .copied()
        .max()
        .map(|max| (max + 1) % HASH_SPACE)
        .unwrap_or(0);

    let mut result = Vec::with_capacity(new_lines.len());
    for (index, line) in new_lines.iter().enumerate() {
        if let Some(hash) = carried[index].clone() {
            result.push(hash);
            continue;
        }
        let base = base_hash(canon(line));
        let assigned = if used[base >> 6] & (1u64 << (base & 63)) != 0 {
            let mut candidate = hint;
            while used[candidate >> 6] & (1u64 << (candidate & 63)) != 0 {
                candidate = (candidate + 1) % HASH_SPACE;
            }
            candidate
        } else {
            base
        };
        used[assigned >> 6] |= 1u64 << (assigned & 63);
        hint = (assigned + 1) % HASH_SPACE;
        result.push(encode(assigned));
    }
    result
}

/// A stored per-file snapshot: content checksum plus the anchor array.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct HashlineSnapshot {
    pub checksum: u64,
    pub hashes: Vec<String>,
    pub updated_at_unix_ms: u64,
}

/// Directory holding the persistent anchor store (`~/.jcode/hashline-store`).
fn store_dir() -> Result<PathBuf> {
    Ok(crate::storage::jcode_dir()?.join("hashline-store"))
}

/// A readable, collision-resistant file name for a canonical path: sanitized
/// path (max 80 chars) plus a 16-hex-char suffix derived from the full path.
fn store_key(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let sanitized: String = raw
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let head: String = sanitized.chars().take(80).collect();
    let digest = Sha256::digest(raw.as_bytes());
    let suffix: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    format!("{head}-{suffix}")
}

fn snapshot_path(path: &Path) -> Result<PathBuf> {
    Ok(store_dir()?.join(format!("{}.json", store_key(path))))
}

fn load_snapshot(path: &Path) -> Option<HashlineSnapshot> {
    let file_path = snapshot_path(path).ok()?;
    storage::read_json::<HashlineSnapshot>(&file_path).ok()
}

fn save_snapshot(path: &Path, snapshot: &HashlineSnapshot) -> Result<()> {
    let dir = store_dir()?;
    storage::ensure_dir(&dir)?;
    storage::write_json_fast(&snapshot_path(path)?, snapshot)
}

fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Resolve the canonical target of a path that exists on disk (follows
/// symlinks) so atomic temp+rename writes hit the real file and never replace
/// a symlink with a regular file. Falls back to the given path if
/// canonicalization fails.
pub fn canonical_target(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

/// Current per-line anchors for a file. When the file content matches a
/// stored snapshot, the stored anchors are reused (stable across edits);
/// otherwise fresh anchors are computed and the snapshot is updated.
pub fn line_hashes(path: &Path, content: &str) -> Result<Vec<String>> {
    let checksum = content_checksum(content);
    if let Some(snapshot) = load_snapshot(path) {
        if snapshot.checksum == checksum && snapshot.hashes.len() == split_lines(content).len() {
            return Ok(snapshot.hashes);
        }
    }
    let lines = split_lines(content);
    let hashes = assign_hashes(&lines);
    if let Err(error) = save_snapshot(
        path,
        &HashlineSnapshot {
            checksum,
            hashes: hashes.clone(),
            updated_at_unix_ms: now_unix_ms(),
        },
    ) {
        // A failed store write must not fail the edit itself; fresh anchors
        // are still correct, they just won't be stable across the next call.
        crate::logging::warn(&format!(
            "hashline store: failed to persist anchors for {}: {error}",
            path.display()
        ));
    }
    Ok(hashes)
}

/// Persist a new snapshot after an edit, carrying anchors for unchanged lines
/// so unrelated regions keep their anchors. Falls back to a fresh assignment
/// if the carry cannot be computed.
pub fn store_after_edit(
    path: &Path,
    old_content: &str,
    old_hashes: &[String],
    new_content: &str,
) -> Result<()> {
    let new_hashes = carry_hashes(old_content, old_hashes, new_content);
    save_snapshot(
        path,
        &HashlineSnapshot {
            checksum: content_checksum(new_content),
            hashes: new_hashes,
            updated_at_unix_ms: now_unix_ms(),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canon_strips_cr_and_trailing_whitespace() {
        assert_eq!(canon("hello world  "), "hello world");
        assert_eq!(canon("hello\r"), "hello");
        assert_eq!(canon("  indented  \t"), "  indented");
        assert_eq!(canon("\t tabbed "), "\t tabbed");
    }

    #[test]
    fn encode_decode_round_trips() {
        for index in [0usize, 1, 63, 64, 4095, 262_143, 123_456] {
            let anchor = encode(index);
            assert_eq!(anchor.len(), 3);
            assert_eq!(decode(&anchor), Some(index));
        }
    }

    #[test]
    fn decode_rejects_malformed_anchors() {
        assert_eq!(decode(""), None);
        assert_eq!(decode("a"), None);
        assert_eq!(decode("ab"), None);
        assert_eq!(decode("abcd"), None);
        assert_eq!(decode("a!b"), None);
        assert_eq!(decode("aB3"), Some(decode("aB3").unwrap()));
    }

    #[test]
    fn assign_hashes_are_unique_for_identical_lines() {
        // Repeated closing braces are the classic collision case.
        let lines = vec!["}", "}", "}", "import", "import", "}"];
        let hashes = assign_hashes(&lines);
        let unique: std::collections::HashSet<&String> = hashes.iter().collect();
        assert_eq!(unique.len(), hashes.len(), "every line needs a unique anchor");
    }

    #[test]
    fn assign_hashes_is_deterministic() {
        let content = "fn a() {}\nfn b() {}\n  let x = 1;\n}\n";
        let lines = split_lines(content);
        let first = assign_hashes(&lines);
        let second = assign_hashes(&lines);
        assert_eq!(first, second);
    }

    #[test]
    fn carry_hashes_preserves_unchanged_line_anchors() {
        let old = "a\nb\nc\nd\n";
        let old_hashes = assign_hashes(&split_lines(old));
        // Replace line "c" (index 2) with a new line.
        let new = "a\nb\nX\nd\n";
        let new_hashes = carry_hashes(old, &old_hashes, new);
        assert_eq!(new_hashes.len(), 4);
        assert_eq!(new_hashes[0], old_hashes[0], "line a keeps its anchor");
        assert_eq!(new_hashes[1], old_hashes[1], "line b keeps its anchor");
        assert_ne!(new_hashes[2], old_hashes[2], "changed line gets a new anchor");
        assert_eq!(new_hashes[3], old_hashes[3], "line d keeps its anchor");
    }

    #[test]
    fn carry_hashes_preserves_anchors_across_insertion() {
        let old = "a\nb\nc\n";
        let old_hashes = assign_hashes(&split_lines(old));
        let new = "a\nX\nb\nc\n";
        let new_hashes = carry_hashes(old, &old_hashes, new);
        assert_eq!(new_hashes.len(), 4);
        assert_eq!(new_hashes[0], old_hashes[0]);
        assert_eq!(new_hashes[2], old_hashes[1], "b moved down but keeps anchor");
        assert_eq!(new_hashes[3], old_hashes[2], "c moved down but keeps anchor");
        // Fresh anchor for the inserted line must not collide with carried ones.
        let unique: std::collections::HashSet<&String> = new_hashes.iter().collect();
        assert_eq!(unique.len(), new_hashes.len());
    }

    #[test]
    fn carry_hashes_falls_back_on_length_mismatch() {
        let new_hashes = carry_hashes("a\nb\n", &["aaa".to_string()], "a\nb\n");
        assert_eq!(new_hashes.len(), 2);
        let unique: std::collections::HashSet<&String> = new_hashes.iter().collect();
        assert_eq!(unique.len(), 2);
    }

    #[test]
    fn store_round_trips_and_checksum_gates() {
        let _guard = crate::storage::lock_test_env();
        let temp = tempfile::TempDir::new().expect("tempdir");
        let prev_home = std::env::var_os("JCODE_HOME");
        crate::env::set_var("JCODE_HOME", temp.path());
        let path = temp.path().join("file.rs");
        std::fs::write(&path, "a\nb\n").expect("write file");

        let content = "a\nb\n";
        let first = line_hashes(&path, content).expect("first hashes");
        let second = line_hashes(&path, content).expect("second hashes");
        assert_eq!(first, second, "unchanged content reuses the stored snapshot");

        let changed = line_hashes(&path, "a\nb\nc\n").expect("changed hashes");
        assert_ne!(changed, first);

        if let Some(prev) = prev_home {
            crate::env::set_var("JCODE_HOME", prev);
        } else {
            crate::env::remove_var("JCODE_HOME");
        }
    }

    #[test]
    fn store_after_edit_persists_carried_anchors() {
        let _guard = crate::storage::lock_test_env();
        let temp = tempfile::TempDir::new().expect("tempdir");
        let prev_home = std::env::var_os("JCODE_HOME");
        crate::env::set_var("JCODE_HOME", temp.path());
        let path = temp.path().join("file.rs");
        let old = "a\nb\nc\n";
        let new = "a\nB\nc\n";
        std::fs::write(&path, old).expect("write file");
        let old_hashes = line_hashes(&path, old).expect("old hashes");
        std::fs::write(&path, new).expect("write new");

        store_after_edit(&path, old, &old_hashes, new).expect("store after edit");
        let reloaded = line_hashes(&path, new).expect("reload");
        assert_eq!(reloaded[0], old_hashes[0]);
        assert_ne!(reloaded[1], old_hashes[1]);
        assert_eq!(reloaded[2], old_hashes[2]);

        if let Some(prev) = prev_home {
            crate::env::set_var("JCODE_HOME", prev);
        } else {
            crate::env::remove_var("JCODE_HOME");
        }
    }
}
