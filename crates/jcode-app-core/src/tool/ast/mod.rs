//! `ast`: structural code queries over tree-sitter grammars.
//!
//! Mirrors `pi-tree-sitter` symbol-tool semantics: parse code with tree-sitter
//! on demand (no caching) and answer questions about code structure that grep
//! handles poorly. Three modes:
//!
//! * `symbols` — list functions, classes, methods, structs, enums, traits,
//!   impls, types, modules, namespaces, constants and variables in a file or
//!   across a project.
//! * `definition` — locate where a named symbol is defined.
//! * `body` — extract the full source of a named symbol by byte range.
//!
//! Languages: Rust, Python, TypeScript/JSX/JS, Go, Java, C, C++, Bash, Ruby,
//! PHP, C#.

use super::{Tool, ToolContext, ToolOutput};
use crate::tool::hashline::canonical_target;
use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

mod language;
mod project;

use language::{Kind, LanguageId, Symbol, collect_symbols};

#[derive(Deserialize)]
struct AstInput {
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

pub struct AstTool;

impl AstTool {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Tool for AstTool {
    fn name(&self) -> &str {
        "ast"
    }

    fn description(&self) -> &str {
        "Structural code queries via tree-sitter: list_symbols (functions, classes, methods, \
         structs, enums, traits, types, modules, constants, variables in a file or project), \
         find_definition (where a named symbol is defined), and get_symbol_body (full source of \
         a named symbol). Use this instead of grep when you need code structure. Languages: \
         Rust, Python, TypeScript/JS, Go, Java, C, C++, Bash, Ruby, PHP, C#."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "intent": super::intent_schema_property(),
                "mode": {
                    "type": "string",
                    "enum": ["symbols", "definition", "body"],
                    "description": "symbols: list symbols (kind filter optional). definition: find where a named symbol is defined. body: extract the full source of a named symbol from a file."
                },
                "path": {
                    "type": "string",
                    "description": "File or directory to query. Defaults to the working directory. For body, a file path is required."
                },
                "kind": {
                    "type": "string",
                    "description": "Optional kind filter for symbols mode: function, method, class, struct, interface, enum, trait, impl, type, module, namespace, const, static, var, record."
                },
                "name": {
                    "type": "string",
                    "description": "Symbol name for definition and body modes."
                },
                "limit": {
                    "type": "integer",
                    "description": "Cap on returned symbols (default 500)."
                }
            }
        })
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput> {
        let params: AstInput = serde_json::from_value(input)?;
        let mode = params.mode.as_deref().unwrap_or("symbols");
        let base = resolve_base(&params, &ctx)?;

        let title = match mode {
            "symbols" => {
                let symbols = query_symbols(&base, params.kind.as_deref(), params.limit)?;
                let output = render_symbols(&base, &symbols);
                ToolOutput::new(output).with_title(format!(
                    "ast: {} symbol(s)",
                    symbols.iter().map(|(_, v)| v.len()).sum::<usize>()
                ))
            }
            "definition" => {
                let name = params
                    .name
                    .as_deref()
                    .ok_or_else(|| anyhow!("ast definition requires a 'name' parameter"))?;
                let hits = find_definition(&base, name)?;
                let output = render_definitions(&base, name, &hits);
                ToolOutput::new(output).with_title(format!("ast: definition of {name}"))
            }
            "body" => {
                let name = params
                    .name
                    .as_deref()
                    .ok_or_else(|| anyhow!("ast body requires a 'name' parameter"))?;
                let output = get_symbol_body(&base, name)?;
                ToolOutput::new(output).with_title(format!("ast: body of {name}"))
            }
            other => return Err(anyhow!("unknown ast mode '{other}' (expected symbols, definition, or body)")),
        };
        Ok(title)
    }
}

/// Resolve the query root: a file or directory that exists on disk.
fn resolve_base(params: &AstInput, ctx: &ToolContext) -> Result<PathBuf> {
    let raw = params
        .path
        .as_deref()
        .map(Path::new)
        .unwrap_or_else(|| Path::new("."));
    let path = ctx.resolve_path(raw);
    let canonical = canonical_target(&path);
    if !canonical.exists() {
        return Err(anyhow!("ast: path does not exist: {}", params.path.as_deref().unwrap_or(".")));
    }
    Ok(canonical)
}

/// Parse one file and return its symbols, or an error explaining why not.
fn parse_file(path: &Path) -> Result<Vec<Symbol>> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .ok_or_else(|| anyhow!("ast: unsupported file (no extension): {}", path.display()))?;
    let lang = LanguageId::from_extension(ext).ok_or_else(|| {
        anyhow!(
            "ast: no grammar for .{ext} (supported: {})",
            supported_languages()
        )
    })?;
    let source = std::fs::read_to_string(path)
        .with_context(|| format!("ast: failed to read {}", path.display()))?;
    Ok(collect_symbols(lang, &source))
}

fn supported_languages() -> String {
    let mut exts: Vec<&str> = LanguageId::ALL_LANGUAGES
        .iter()
        .flat_map(|l| l.extensions().iter().copied())
        .collect();
    exts.sort_unstable();
    exts.join(", ")
}

/// symbols mode: list symbols from a file or across a project.
fn query_symbols(base: &Path, kind_filter: Option<&str>, limit: Option<usize>) -> Result<Vec<(PathBuf, Vec<Symbol>)>> {
    let filter = kind_filter.and_then(Kind::parse);
    let limit = limit.unwrap_or(500).max(1);
    let mut out: Vec<(PathBuf, Vec<Symbol>)> = Vec::new();
    if base.is_file() {
        let mut symbols = parse_file(base)?;
        if let Some(filter) = filter {
            symbols.retain(|s| s.kind == filter);
        }
        symbols.truncate(limit);
        if !symbols.is_empty() {
            out.push((base.to_path_buf(), symbols));
        }
        return Ok(out);
    }
    let mut total = 0usize;
    for file in project::discover_source_files(base) {
        if total >= limit {
            break;
        }
        let full = base.join(&file);
        let Ok(mut symbols) = parse_file(&full) else {
            continue;
        };
        if let Some(filter) = filter {
            symbols.retain(|s| s.kind == filter);
        }
        if symbols.is_empty() {
            continue;
        }
        let take = (limit - total).min(symbols.len());
        symbols.truncate(take);
        total += take;
        out.push((file, symbols));
    }
    Ok(out)
}

/// definition mode: find every symbol named `name` under `base`.
fn find_definition(base: &Path, name: &str) -> Result<Vec<(PathBuf, Symbol)>> {
    let mut hits = Vec::new();
    if base.is_file() {
        for symbol in parse_file(base)? {
            if symbol.name == name {
                hits.push((base.to_path_buf(), symbol));
            }
        }
        return Ok(hits);
    }
    for file in project::discover_source_files(base) {
        let full = base.join(&file);
        let Ok(symbols) = parse_file(&full) else {
            continue;
        };
        for symbol in symbols {
            if symbol.name == name {
                hits.push((file.clone(), symbol));
                if hits.len() >= 20 {
                    return Ok(hits);
                }
            }
        }
    }
    Ok(hits)
}

/// body mode: extract the full source of a symbol named `name` from a file.
fn get_symbol_body(base: &Path, name: &str) -> Result<String> {
    let path = if base.is_file() {
        base.to_path_buf()
    } else {
        // A file path is required for body extraction; fall back to a
        // project-wide lookup when only a directory was given.
        let hits = find_definition(base, name)?;
        if hits.is_empty() {
            return Err(anyhow!(
                "ast: no symbol named '{name}' found under {}",
                base.display()
            ));
        }
        if hits.len() > 1 {
            let mut msg = format!(
                "ast: multiple definitions of '{name}', pass a file path:\n"
            );
            for (file, symbol) in &hits {
                msg.push_str(&format!(
                    "  {}:{}:{} {}\n",
                    file.display(),
                    symbol.start_line,
                    symbol.kind.as_str(),
                    symbol.name
                ));
            }
            return Err(anyhow!(msg.trim_end().to_string()));
        }
        base.join(&hits[0].0)
    };

    let symbols = parse_file(&path)?;
    let matches: Vec<&Symbol> = symbols.iter().filter(|s| s.name == name).collect();
    if matches.is_empty() {
        return Err(anyhow!(
            "ast: no symbol named '{name}' in {}",
            path.display()
        ));
    }
    let symbol = matches[0];
    let source = std::fs::read_to_string(&path)
        .with_context(|| format!("ast: failed to read {}", path.display()))?;
    let body = &source[symbol.start_byte..symbol.end_byte.min(source.len())];
    let mut out = String::new();
    out.push_str(&format!(
        "{} {} ({}:{}-{})\n",
        symbol.kind.as_str(),
        symbol.name,
        path.display(),
        symbol.start_line,
        symbol.end_line
    ));
    out.push_str("```\n");
    out.push_str(body);
    out.push_str("\n```\n");
    Ok(out)
}

fn render_symbols(base: &Path, groups: &[(PathBuf, Vec<Symbol>)]) -> String {
    let single = base.is_file();
    let mut out = String::new();
    for (file, symbols) in groups {
        if !single {
            out.push_str(&format!("{}:\n", file.display()));
        }
        for symbol in symbols {
            out.push_str(&format!(
                "  {} {} {}-{}\n",
                symbol.kind.as_str(),
                symbol.name,
                symbol.start_line,
                symbol.end_line
            ));
        }
    }
    if out.is_empty() {
        out.push_str("(no symbols found)\n");
    }
    out
}

fn render_definitions(base: &Path, name: &str, hits: &[(PathBuf, Symbol)]) -> String {
    let mut out = String::new();
    if hits.is_empty() {
        out.push_str(&format!(
            "ast: no definition of '{name}' under {}\n",
            base.display()
        ));
        return out;
    }
    out.push_str(&format!("{} definition(s) of '{name}':\n", hits.len()));
    for (file, symbol) in hits {
        out.push_str(&format!(
            "  {}:{} {} {}\n",
            file.display(),
            symbol.start_line,
            symbol.kind.as_str(),
            symbol.name
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_with(files: &[(&str, &str)]) -> tempfile::TempDir {
        let temp = tempfile::TempDir::new().expect("tempdir");
        for (name, content) in files {
            let path = temp.path().join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        temp
    }

    #[tokio::test]
    async fn list_symbols_single_file() {
        let temp = temp_with(&[("main.rs", "fn main() {}\nstruct C {}\n")]);
        let ctx = ToolContext {
            session_id: "test".into(),
            message_id: "test".into(),
            tool_call_id: "test".into(),
            working_dir: Some(temp.path().to_path_buf()),
            stdin_request_tx: None,
            graceful_shutdown_signal: None,
            execution_mode: super::super::ToolExecutionMode::Direct,
        };
        let out = AstTool
            .execute(
                json!({"mode": "symbols", "path": "main.rs"}),
                ctx,
            )
            .await
            .expect("tool succeeds");
        assert!(out.output.contains("function main"));
        assert!(out.output.contains("struct C"));
    }

    #[tokio::test]
    async fn list_symbols_project_wide() {
        let temp = temp_with(&[
            ("src/a.rs", "fn alpha() {}\n"),
            ("src/b.py", "def beta():\n    pass\n"),
            ("target/skip.rs", "fn hidden() {}\n"),
        ]);
        let ctx = ToolContext {
            session_id: "test".into(),
            message_id: "test".into(),
            tool_call_id: "test".into(),
            working_dir: Some(temp.path().to_path_buf()),
            stdin_request_tx: None,
            graceful_shutdown_signal: None,
            execution_mode: super::super::ToolExecutionMode::Direct,
        };
        let out = AstTool
            .execute(json!({"mode": "symbols"}), ctx)
            .await
            .expect("tool succeeds");
        assert!(out.output.contains("alpha"));
        assert!(out.output.contains("beta"));
        assert!(!out.output.contains("hidden"));
    }

    #[tokio::test]
    async fn kind_filter() {
        let temp = temp_with(&[("a.rs", "fn run() {}\nstruct C {}\n")]);
        let ctx = ToolContext {
            session_id: "test".into(),
            message_id: "test".into(),
            tool_call_id: "test".into(),
            working_dir: Some(temp.path().to_path_buf()),
            stdin_request_tx: None,
            graceful_shutdown_signal: None,
            execution_mode: super::super::ToolExecutionMode::Direct,
        };
        let out = AstTool
            .execute(json!({"mode": "symbols", "path": "a.rs", "kind": "function"}), ctx)
            .await
            .expect("tool succeeds");
        assert!(out.output.contains("run"));
        assert!(!out.output.contains("struct C"));
    }

    #[tokio::test]
    async fn find_definition_returns_file_and_line() {
        let temp = temp_with(&[("lib.rs", "pub fn helper() {}\n")]);
        let ctx = ToolContext {
            session_id: "test".into(),
            message_id: "test".into(),
            tool_call_id: "test".into(),
            working_dir: Some(temp.path().to_path_buf()),
            stdin_request_tx: None,
            graceful_shutdown_signal: None,
            execution_mode: super::super::ToolExecutionMode::Direct,
        };
        let out = AstTool
            .execute(json!({"mode": "definition", "name": "helper"}), ctx)
            .await
            .expect("tool succeeds");
        assert!(out.output.contains("lib.rs:1"));
        assert!(out.output.contains("function helper"));
    }

    #[tokio::test]
    async fn get_symbol_body_extracts_source() {
        let temp = temp_with(&[(
            "app.py",
            "def greet(name):\n    return f\"hi {name}\"\n\nclass X:\n    pass\n",
        )]);
        let ctx = ToolContext {
            session_id: "test".into(),
            message_id: "test".into(),
            tool_call_id: "test".into(),
            working_dir: Some(temp.path().to_path_buf()),
            stdin_request_tx: None,
            graceful_shutdown_signal: None,
            execution_mode: super::super::ToolExecutionMode::Direct,
        };
        let out = AstTool
            .execute(json!({"mode": "body", "path": "app.py", "name": "greet"}), ctx)
            .await
            .expect("tool succeeds");
        assert!(out.output.contains("def greet(name):"));
        assert!(out.output.contains("return f\"hi {name}\""));
        assert!(!out.output.contains("class X"));
    }

    #[tokio::test]
    async fn unsupported_extension_is_clear_error() {
        let temp = temp_with(&[("data.txt", "hello\n")]);
        let ctx = ToolContext {
            session_id: "test".into(),
            message_id: "test".into(),
            tool_call_id: "test".into(),
            working_dir: Some(temp.path().to_path_buf()),
            stdin_request_tx: None,
            graceful_shutdown_signal: None,
            execution_mode: super::super::ToolExecutionMode::Direct,
        };
        let err = AstTool
            .execute(json!({"mode": "symbols", "path": "data.txt"}), ctx)
            .await
            .expect_err("unsupported extension fails");
        assert!(err.to_string().contains("no grammar for .txt"));
    }

    #[tokio::test]
    async fn unknown_mode_fails() {
        let temp = temp_with(&[("a.rs", "fn f() {}\n")]);
        let ctx = ToolContext {
            session_id: "test".into(),
            message_id: "test".into(),
            tool_call_id: "test".into(),
            working_dir: Some(temp.path().to_path_buf()),
            stdin_request_tx: None,
            graceful_shutdown_signal: None,
            execution_mode: super::super::ToolExecutionMode::Direct,
        };
        let err = AstTool
            .execute(json!({"mode": "nope", "path": "a.rs"}), ctx)
            .await
            .expect_err("unknown mode fails");
        assert!(err.to_string().contains("unknown ast mode"));
    }
}
