use super::{Tool, ToolContext, ToolOutput};
use anyhow::Result;
use async_trait::async_trait;
use similar::{ChangeTag, TextDiff};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, broadcast, oneshot, watch};
use tokio::time::Duration;
use url::Url;

const LSP_TOOL_NAME: &str = "lsp";
const LSP_TOOL_DESCRIPTION: &str = concat!(
    "Manage LSP servers and run code intelligence operations. ",
    "Supports: diagnostics, goto (go-to-definition), hover, references, rename, symbols, code_action, apply_fix, restart. ",
    "Languages: rust (rust-analyzer), python (pyright-langserver), typescript/javascript (typescript-language-server), go (gopls)."
);
const LSP_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const LSP_DIAGNOSTICS_TIMEOUT: Duration = Duration::from_secs(15);

/// Writes a JSON-RPC message (request or notification) to the LSP server stdin.
/// Locks the Mutex, writes the message, and flushes.
async fn write_lsp_msg(
    stdin: &Mutex<tokio::process::ChildStdin>,
    value: &Value,
) -> Result<()> {
    let body = serde_json::to_string(value)?;
    let header = format!("Content-Length: {}\r\n\r\n", body.len());
    let mut guard = stdin.lock().await;
    guard.write_all(header.as_bytes()).await?;
    guard.write_all(body.as_bytes()).await?;
    guard.flush().await?;
    Ok(())
}

// ── LSP server shared state ──────────────────────────────────────

struct LspServerShared {
    pending: Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>,
    next_id: AtomicU64,
    /// Server capabilities from the initialize response (diagnosticProvider,
    /// codeActionProvider, ...). Written once in start_server, read by
    /// capability-aware diagnostics and code-action resolution.
    capabilities: tokio::sync::RwLock<Value>,
}

impl LspServerShared {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            capabilities: tokio::sync::RwLock::new(Value::Null),
        })
    }

    /// Register a pending response channel and return the request ID.
    async fn register_pending(&self) -> (u64, oneshot::Receiver<Result<Value>>) {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id, tx);
        (id, rx)
    }
}

// ── Diagnostics notification ─────────────────────────────────────

#[derive(Clone)]
struct DiagnosticsInfo {
    uri: String,
    diagnostics: Value,
}

// ── Server state ─────────────────────────────────────────────────

struct LspServerState {
    stdin: Arc<Mutex<tokio::process::ChildStdin>>,
    shared: Arc<LspServerShared>,
    diagnostics_tx: broadcast::Sender<DiagnosticsInfo>,
    _guard: LspProcessGuard,
}

/// Cheap clones of a server's handles, taken from the map so commands do not
/// hold the shared map lock across I/O.
struct LspServerHandles {
    stdin: Arc<Mutex<tokio::process::ChildStdin>>,
    shared: Arc<LspServerShared>,
    diagnostics_tx: broadcast::Sender<DiagnosticsInfo>,
}

/// Kills the child process and signals the reader to stop on drop.
struct LspProcessGuard {
    child: Option<Child>,
    abort_tx: watch::Sender<bool>,
}

impl Drop for LspProcessGuard {
    fn drop(&mut self) {
        self.abort_tx.send_replace(true);
        if let Some(mut child) = self.child.take() {
            let _ = child.start_kill();
        }
    }
}

// ── Reader task ──────────────────────────────────────────────────

/// Reads LSP frames (Content-Length framing) from stdout, routing
/// responses to pending request channels and diagnostics to the
/// broadcast channel. Server-initiated requests (workspace/configuration,
/// workspace/workspaceFolders, ...) are answered on stdin so servers do not
/// stall waiting for a reply.
fn spawn_reader(
    mut stdout: tokio::process::ChildStdout,
    stdin: Arc<Mutex<tokio::process::ChildStdin>>,
    shared: Arc<LspServerShared>,
    diagnostics_tx: broadcast::Sender<DiagnosticsInfo>,
    mut abort_rx: watch::Receiver<bool>,
    root_uri: String,
) {
    tokio::spawn(async move {
        let mut reader = BufReader::new(&mut stdout);
        let mut line_buf = String::new();

        loop {
            // Check abort signal before blocking I/O
            if *abort_rx.borrow() {
                return;
            }

            // Read LSP headers
            let mut content_length: usize = 0;
            loop {
                line_buf.clear();
                tokio::select! {
                    result = reader.read_line(&mut line_buf) => {
                        match result {
                            Ok(0) => return, // EOF
                            Ok(_) => {
                                let trimmed = line_buf.trim();
                                if trimmed.is_empty() {
                                    break; // end of headers
                                }
                                if let Some(len_str) = trimmed.strip_prefix("Content-Length: ") {
                                    content_length = len_str.trim().parse::<usize>().unwrap_or(0);
                                }
                            }
                            Err(e) => {
                                crate::logging::warn(&format!("LSP reader error: {e}"));
                                return;
                            }
                        }
                    }
                    _ = abort_rx.changed() => {
                        if *abort_rx.borrow() {
                            return;
                        }
                    }
                }
            }

            if content_length == 0 {
                continue;
            }

            // Read JSON body
            let mut body = vec![0u8; content_length];
            if let Err(e) = reader.read_exact(&mut body).await {
                crate::logging::warn(&format!("LSP reader body error: {e}"));
                return;
            }

            let value: Value = match serde_json::from_slice(&body) {
                Ok(v) => v,
                Err(e) => {
                    crate::logging::warn(&format!("LSP reader JSON parse error: {e}"));
                    continue;
                }
            };

            // Route the message. A message with both id and method is a
            // server-initiated request; one with only id is a response.
            let id = value.get("id").and_then(|v| v.as_u64());
            let method = value.get("method").and_then(|v| v.as_str());
            if id.is_some() && method.is_some() {
                handle_server_request(&stdin, &value, &root_uri).await;
            } else if let Some(id) = id {
                // Response to a prior request
                let mut pending = shared.pending.lock().await;
                if let Some(sender) = pending.remove(&id) {
                    let _ = sender.send(Ok(value));
                }
            } else if let Some(method) = method {
                // Server notification
                if method == "textDocument/publishDiagnostics" {
                    let uri = value
                        .pointer("/params/uri")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let diags = value
                        .pointer("/params/diagnostics")
                        .cloned()
                        .unwrap_or(Value::Null);
                    let _ = diagnostics_tx.send(DiagnosticsInfo {
                        uri,
                        diagnostics: diags,
                    });
                }
                // Other notifications (telemetry, window/logMessage, etc.) are silently ignored
            }
        }
    });
}

/// Answers a server-initiated JSON-RPC request. Known methods get a real
/// result; unknown methods get MethodNotFound so the server never hangs.
async fn handle_server_request(
    stdin: &Arc<Mutex<tokio::process::ChildStdin>>,
    request: &Value,
    root_uri: &str,
) {
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    let method = request
        .get("method")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let result = match method {
        "workspace/configuration" => {
            // One value per requested item; null means "no config" per spec.
            let count = request
                .pointer("/params/items")
                .and_then(|v| v.as_array())
                .map(|items| items.len())
                .unwrap_or(0);
            json!(vec![Value::Null; count])
        }
        "workspace/workspaceFolders" => {
            let name = root_uri.rsplit('/').next().unwrap_or("workspace");
            json!([{ "uri": root_uri, "name": name }])
        }
        "client/registerCapability" | "client/unregisterCapability" => Value::Null,
        _ => {
            let _ = write_lsp_msg(
                stdin,
                &json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32601, "message": format!("Method not found: {method}") }
                }),
            )
            .await;
            return;
        }
    };
    let _ = write_lsp_msg(
        stdin,
        &json!({ "jsonrpc": "2.0", "id": id, "result": result }),
    )
    .await;
}

// ── Server lifecycle ─────────────────────────────────────────────

fn server_command(language: &str) -> Option<(&'static str, &'static [&'static str])> {
    match language {
        "rust" => Some(("rust-analyzer", &[])),
        "python" => Some(("pyright-langserver", &["--stdio"])),
        "typescript" | "javascript" => Some(("typescript-language-server", &["--stdio"])),
        "go" => Some(("gopls", &[])),
        _ => None,
    }
}

fn detect_language_from_path(file_path: &str) -> Option<String> {
    let ext = Path::new(file_path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("");
    match ext {
        "rs" => Some("rust".to_string()),
        "py" => Some("python".to_string()),
        "ts" | "tsx" => Some("typescript".to_string()),
        "js" | "jsx" => Some("javascript".to_string()),
        "go" => Some("go".to_string()),
        _ => None,
    }
}

fn language_id_for(language: &str) -> &str {
    match language {
        "rust" => "rust",
        "python" => "python",
        "typescript" => "typescript",
        "javascript" => "javascript",
        "go" => "go",
        _ => language,
    }
}

fn path_to_uri(file_path: &str) -> String {
    // Properly percent-encodes the path (spaces, non-ASCII, ...). Falls back
    // to the naive form for relative paths Url::from_file_path rejects.
    match Url::from_file_path(file_path) {
        Ok(url) => url.to_string(),
        Err(_) => format!("file://{}", file_path),
    }
}

fn uri_to_path(uri: &str) -> String {
    if let Ok(url) = Url::parse(uri)
        && url.scheme() == "file"
        && let Ok(path) = url.to_file_path()
    {
        return path.to_string_lossy().to_string();
    }
    uri.strip_prefix("file://").unwrap_or(uri).to_string()
}

async fn start_server(
    language: &str,
    workspace_root: &Path,
) -> Result<LspServerState> {
    let (cmd, args) = server_command(language)
        .ok_or_else(|| anyhow::anyhow!("Unsupported language: {language}"))?;

    // Check if the binary exists
    let binary_ok = tokio::process::Command::new("which")
        .arg(cmd)
        .output()
        .await
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !binary_ok {
        return Err(anyhow::anyhow!(
            "LSP server '{cmd}' not found in PATH. Install it for {language} support."
        ));
    }

    let mut command = Command::new(cmd);
    command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .current_dir(workspace_root);

    // Set env for rust-analyzer to work without a project
    if language == "rust" {
        command.env("CARGO_MANIFEST_DIR", workspace_root);
    }

    let mut child = command
        .spawn()
        .map_err(|e| anyhow::anyhow!("Failed to spawn {cmd}: {e}"))?;

    let stdin = Arc::new(Mutex::new(
        child
            .stdin
            .take()
            .ok_or_else(|| anyhow::anyhow!("Failed to open stdin for {cmd}"))?,
    ));
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow::anyhow!("Failed to open stdout for {cmd}"))?;

    let shared = LspServerShared::new();
    let (abort_tx, abort_rx) = watch::channel(false);
    let (diagnostics_tx, _diagnostics_rx) = broadcast::channel(256);

    let root_uri = path_to_uri(&workspace_root.to_string_lossy());
    spawn_reader(
        stdout,
        stdin.clone(),
        shared.clone(),
        diagnostics_tx.clone(),
        abort_rx,
        root_uri.clone(),
    );

    // Send initialize request
    let init_params = json!({
        "processId": null,
        "clientInfo": { "name": "jcode", "version": "1.0" },
        "capabilities": {
            "textDocument": {
                "definition": { "dynamicRegistration": false },
                "references": { "dynamicRegistration": false },
                "hover": { "dynamicRegistration": false },
                "rename": { "dynamicRegistration": false },
                "documentSymbol": { "dynamicRegistration": false },
                "codeAction": { "dynamicRegistration": false },
                "diagnostic": { "dynamicRegistration": false }
            }
        },
        "rootUri": root_uri,
        "workspaceFolders": [{
            "uri": root_uri,
            "name": workspace_root.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("root")
        }]
    });

    let (init_id, rx) = shared.register_pending().await;

    let init_req = json!({
        "jsonrpc": "2.0",
        "id": init_id,
        "method": "initialize",
        "params": init_params
    });

    {
        write_lsp_msg(&stdin, &init_req).await?;

        // Wait for initialize result
        let resp = tokio::time::timeout(LSP_REQUEST_TIMEOUT, rx)
            .await
            .map_err(|_| anyhow::anyhow!("LSP initialize timed out"))?
            .map_err(|_| anyhow::anyhow!("LSP reader dropped"))??;

        if let Some(err) = resp.get("error") {
            let msg = err.get("message").and_then(|v| v.as_str()).unwrap_or("init failed");
            return Err(anyhow::anyhow!("LSP initialize error: {msg}"));
        }

        // Remember server capabilities so later calls can choose between pull
        // and push diagnostics and know whether codeAction/resolve is needed.
        if let Some(caps) = resp.get("result").and_then(|r| r.get("capabilities")).cloned() {
            *shared.capabilities.write().await = caps;
        }

        // Send initialized notification
        let init_notif = json!({
            "jsonrpc": "2.0",
            "method": "initialized",
            "params": {}
        });
        write_lsp_msg(&stdin, &init_notif).await?;

        Ok(LspServerState {
            stdin,
            shared,
            diagnostics_tx,
            _guard: LspProcessGuard {
                child: Some(child),
                abort_tx,
            },
        })
    }
}

/// Format a single LSP location as a human-readable string.
fn format_location(value: &Value) -> String {
    let uri = value
        .get("uri")
        .and_then(|v| v.as_str())
        .unwrap_or("?");
    let path = uri_to_path(uri);
    let range = value.get("range").or_else(|| value.get("targetRange"));
    if let Some(range) = range {
        let start_line = range
            .pointer("/start/line")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let start_char = range
            .pointer("/start/character")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let end_line = range
            .pointer("/end/line")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let end_char = range
            .pointer("/end/character")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        format!(
            "{}:{}:{}-{}:{}",
            path, start_line, start_char, end_line, end_char
        )
    } else {
        path.to_string()
    }
}

fn format_diagnostics(diags: &Value) -> String {
    let diags_array = match diags {
        Value::Array(arr) => arr,
        Value::Null => return "  (no diagnostics)".to_string(),
        other => {
            if let Some(arr) = other.get("diagnostics").and_then(|v| v.as_array()) {
                arr
            } else {
                return format!("  (unexpected diagnostics format: {})", other);
            }
        }
    };

    if diags_array.is_empty() {
        return "  (no diagnostics)".to_string();
    }

    let mut out = String::new();
    for d in diags_array {
        let severity = match d.get("severity").and_then(|v| v.as_u64()).unwrap_or(0) {
            1 => "ERROR",
            2 => "WARNING",
            3 => "INFO",
            4 => "HINT",
            _ => "DIAG",
        };
        let range = d.get("range");
        let pos = range
            .and_then(|r| {
                let line = r.get("start").and_then(|s| s.get("line").and_then(|v| v.as_u64()));
                let col = r.get("start").and_then(|s| s.get("character").and_then(|v| v.as_u64()));
                line.zip(col)
            })
            .map(|(l, c)| format!("{}:{}", l, c))
            .unwrap_or_default();
        let message = d
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("(no message)");
        out.push_str(&format!("    [{severity}] {pos}: {message}\n"));
    }
    out
}

fn format_symbols(symbols: &Value) -> String {
    let items = match symbols {
        Value::Array(arr) => arr,
        other => return format!("  (unexpected: {other})"),
    };

    if items.is_empty() {
        return "  (no symbols)".to_string();
    }

    let mut out = String::new();
    for sym in items {
        let name = sym.get("name").and_then(|v| v.as_str()).unwrap_or("?");
        let kind = sym.get("kind").and_then(|v| v.as_u64()).unwrap_or(0);
        let kind_name = match kind {
            1 => "File", 2 => "Module", 3 => "Namespace", 4 => "Package", 5 => "Class",
            6 => "Method", 7 => "Property", 8 => "Field", 9 => "Constructor",
            10 => "Enum", 11 => "Interface", 12 => "Function", 13 => "Variable",
            14 => "Constant", 15 => "String", 16 => "Number", 17 => "Boolean",
            18 => "Array", 19 => "Object", 20 => "Key", 21 => "Null",
            22 => "EnumMember", 23 => "Struct", 24 => "Event", 25 => "Operator",
            26 => "TypeParameter",
            _ => "Other",
        };

        // Handle DocumentSymbol (nested children via `children` field vs flat SymbolInformation via `location`)
        if let Some(range) = sym.get("selectionRange").or_else(|| sym.get("range")) {
            let line = range
                .pointer("/start/line")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let col = range
                .pointer("/start/character")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            out.push_str(&format!("    {kind_name} {name} @ {}:{}\n", line, col));
        } else if let Some(loc) = sym.get("location") {
            let range = loc.get("range");
            let pos_str = range
                .and_then(|r| {
                    let line = r.get("start").and_then(|s| s.get("line").and_then(|v| v.as_u64()));
                    let col = r.get("start").and_then(|s| s.get("character").and_then(|v| v.as_u64()));
                    line.zip(col)
                })
                .map(|(l, c)| format!("{}:{}", l, c))
                .unwrap_or_default();
            out.push_str(&format!("    {kind_name} {name} @ {pos_str}\n"));
        } else {
            out.push_str(&format!("    {kind_name} {name}\n"));
        }

        // Nested children (DocumentSymbol format)
        if let Some(children) = sym.get("children").and_then(|v| v.as_array()) {
            for child in children {
                let cname = child.get("name").and_then(|v| v.as_str()).unwrap_or("?");
                let ckind = child.get("kind").and_then(|v| v.as_u64()).unwrap_or(0);
                let ckind_name = match ckind {
                    6 => "Method", 7 => "Property", 8 => "Field", 12 => "Function",
                    13 => "Variable", 23 => "Struct", 5 => "Class",
                    _ => "Item",
                };
                if let Some(range) = child.get("selectionRange").or_else(|| child.get("range")) {
                    let line = range
                        .pointer("/start/line")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                    out.push_str(&format!("      {ckind_name} {cname} @ {}:0\n", line));
                } else {
                    out.push_str(&format!("      {ckind_name} {cname}\n"));
                }
            }
        }
    }
    out
}

/// A single LSP TextEdit with UTF-16 positions.
#[derive(Debug, Clone)]
struct LspEdit {
    start_line: u64,
    start_char: u64,
    end_line: u64,
    end_char: u64,
    new_text: String,
}

/// LSP positions are UTF-16 code units. Converts a line/character position to
/// an index into the UTF-16 representation of `text`.
fn utf16_offset(text: &str, line: u64, character: u64) -> usize {
    let units: Vec<u16> = text.encode_utf16().collect();
    let mut idx = 0usize;
    let mut current_line = 0u64;
    while idx < units.len() {
        if current_line == line {
            return (idx + character as usize).min(units.len());
        }
        if units[idx] == b'\n' as u16 {
            current_line += 1;
        }
        idx += 1;
    }
    units.len()
}

/// The (line, character) position of the end of the document.
fn doc_end_position(text: &str) -> (u64, u64) {
    let units: Vec<u16> = text.encode_utf16().collect();
    if units.is_empty() {
        return (0, 0);
    }
    let mut line = 0u64;
    let mut last_line_start = 0usize;
    for (i, &u) in units.iter().enumerate() {
        if u == b'\n' as u16 {
            line += 1;
            last_line_start = i + 1;
        }
    }
    (line, (units.len() - last_line_start) as u64)
}

/// Applies LSP text edits to `text`. Edits use UTF-16 positions and are applied
/// from the end of the document backwards so earlier offsets stay valid.
fn apply_edits(text: &str, edits: &[LspEdit]) -> Result<String> {
    if edits.is_empty() {
        return Ok(text.to_string());
    }
    let mut units: Vec<u16> = text.encode_utf16().collect();
    let mut sorted: Vec<&LspEdit> = edits.iter().collect();
    sorted.sort_by_key(|e| (std::cmp::Reverse(e.start_line), std::cmp::Reverse(e.start_char)));

    let mut prev_start = usize::MAX;
    for edit in sorted {
        let start = utf16_offset(text, edit.start_line, edit.start_char);
        let end = utf16_offset(text, edit.end_line, edit.end_char);
        if end < start || start > units.len() {
            return Err(anyhow::anyhow!(
                "LSP edit out of range: {}:{} -> {}:{}",
                edit.start_line,
                edit.start_char,
                edit.end_line,
                edit.end_char
            ));
        }
        if end > prev_start {
            return Err(anyhow::anyhow!(
                "LSP edits overlap and cannot be applied safely"
            ));
        }
        let replacement: Vec<u16> = edit.new_text.encode_utf16().collect();
        units.splice(start..end, replacement);
        prev_start = start;
    }
    Ok(String::from_utf16(&units)?)
}

/// Extracts text edits for `uri` from a WorkspaceEdit (`changes` map or
/// `documentChanges` entries), pushing them into `out`.
fn collect_edits(edit: Option<&Value>, uri: &str, out: &mut Vec<LspEdit>) {
    let Some(edit) = edit else { return };
    if let Some(changes) = edit.get("changes").and_then(|v| v.as_object()) {
        for e in changes
            .get(uri)
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
        {
            if let Some(le) = parse_edit(e) {
                out.push(le);
            }
        }
    }
    if let Some(doc_changes) = edit.get("documentChanges").and_then(|v| v.as_array()) {
        for dc in doc_changes {
            let dc_uri = dc
                .pointer("/textDocument/uri")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if dc_uri != uri {
                continue;
            }
            for e in dc
                .get("edits")
                .and_then(|v| v.as_array())
                .into_iter()
                .flatten()
            {
                if let Some(le) = parse_edit(e) {
                    out.push(le);
                }
            }
        }
    }
}

fn parse_edit(e: &Value) -> Option<LspEdit> {
    Some(LspEdit {
        start_line: e.pointer("/range/start/line")?.as_u64()?,
        start_char: e.pointer("/range/start/character")?.as_u64()?,
        end_line: e.pointer("/range/end/line")?.as_u64()?,
        end_char: e.pointer("/range/end/character")?.as_u64()?,
        new_text: e.get("newText")?.as_str()?.to_string(),
    })
}

/// Compact per-line diff in the same "42- old / 43+ new" style as the edit tool.
fn render_edit_diff(old: &str, new: &str) -> String {
    let diff = TextDiff::from_lines(old, new);
    let mut output = String::new();
    let mut old_line = 1;
    let mut new_line = 1;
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

// ── Tool implementation ──────────────────────────────────────────

pub struct LspTool {
    servers: Arc<Mutex<HashMap<(String, String), LspServerState>>>, // (session_id, language)
}

impl LspTool {
    pub fn new() -> Self {
        Self {
            servers: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    async fn get_or_create_server(
        &self,
        session_id: &str,
        language: &str,
        workspace_root: &Path,
    ) -> Result<Arc<LspServerShared>> {
        let key = (session_id.to_string(), language.to_string());
        {
            // Fast path: an already-running server. Never hold the map lock
            // across awaits; server startup can take seconds.
            let map = self.servers.lock().await;
            if let Some(state) = map.get(&key) {
                return Ok(state.shared.clone());
            }
        }

        crate::logging::info(&format!(
            "LSP: starting {language} server for session {session_id}"
        ));

        let state = start_server(language, workspace_root).await?;
        let mut map = self.servers.lock().await;
        // Re-check after the await: a concurrent call may have started one.
        let shared = match map.get(&key) {
            Some(existing) => existing.shared.clone(),
            None => {
                let shared = state.shared.clone();
                map.insert(key, state);
                shared
            }
        };
        crate::logging::info(&format!("LSP: {language} server ready for session {session_id}"));
        Ok(shared)
    }

    /// Clones cheap handles out of the server map so commands can release the
    /// map lock before doing I/O. Holding the map lock across a 15-30s LSP
    /// request would block every other session using this shared tool.
    async fn get_server_handles(
        &self,
        session_id: &str,
        language: &str,
    ) -> Result<LspServerHandles> {
        let key = (session_id.to_string(), language.to_string());
        let map = self.servers.lock().await;
        let st = map
            .get(&key)
            .ok_or_else(|| anyhow::anyhow!("Server not started for {language}"))?;
        Ok(LspServerHandles {
            stdin: st.stdin.clone(),
            shared: st.shared.clone(),
            diagnostics_tx: st.diagnostics_tx.clone(),
        })
    }

    /// Send a didOpen notification for the given file.
    async fn open_file(
        stdin: &Mutex<tokio::process::ChildStdin>,
        file_path: &str,
        language_id: &str,
    ) -> Result<()> {
        let content = tokio::fs::read_to_string(file_path).await?;
        let uri = path_to_uri(file_path);
        let notif = json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": {
                    "uri": uri,
                    "languageId": language_id,
                    "version": 1,
                    "text": content
                }
            }
        });
        write_lsp_msg(stdin, &notif).await
    }

    /// Send a request and wait for the response.
    async fn send_request(
        stdin: &Mutex<tokio::process::ChildStdin>,
        shared: &LspServerShared,
        method: &str,
        params: Option<&Value>,
    ) -> Result<Value> {
        let (id, rx) = shared.register_pending().await;
        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        });

        write_lsp_msg(stdin, &req).await?;

        let resp = tokio::time::timeout(LSP_REQUEST_TIMEOUT, rx)
            .await
            .map_err(|_| anyhow::anyhow!("LSP request '{method}' timed out after 30s"))?
            .map_err(|_| anyhow::anyhow!("LSP reader task dropped channel"))??;

        if let Some(err) = resp.get("error") {
            let code = err.get("code").and_then(|v| v.as_i64()).unwrap_or(0);
            let msg = err
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown");
            return Err(anyhow::anyhow!("LSP error {}: {}", code, msg));
        }

        resp.get("result")
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("LSP response missing 'result' field"))
    }

    async fn cmd_diagnostics(
        &self,
        file_path: &str,
        language: &str,
        session_id: &str,
        _workspace_root: &Path,
    ) -> Result<ToolOutput> {
        let handles = self.get_server_handles(session_id, language).await?;
        Self::open_file(&handles.stdin, file_path, language_id_for(language)).await?;
        let uri = path_to_uri(file_path);
        let diagnostics = Self::fetch_diagnostics(&handles, &uri).await?;
        Ok(ToolOutput::new(format!(
            "Diagnostics for {}:\n{}",
            file_path,
            format_diagnostics(&diagnostics)
        )))
    }

    /// Fetches diagnostics for an already-open file. Uses the pull model
    /// (textDocument/diagnostic) when the server advertises diagnosticProvider;
    /// otherwise waits for a publishDiagnostics notification. Pull-only servers
    /// (pyright, typescript-language-server, ...) never send push diagnostics,
    /// so the old push-only wait would time out on them.
    async fn fetch_diagnostics(handles: &LspServerHandles, uri: &str) -> Result<Value> {
        let supports_pull = {
            let capabilities = handles.shared.capabilities.read().await;
            capabilities
                .get("diagnosticProvider")
                .map(|v| !v.is_null())
                .unwrap_or(false)
        };

        if supports_pull {
            let params = json!({ "textDocument": { "uri": uri } });
            let result = Self::send_request(
                &handles.stdin,
                &handles.shared,
                "textDocument/diagnostic",
                Some(&params),
            )
            .await?;
            // DocumentDiagnosticReport: { kind, resultId, items }. An
            // "unchanged" report has no items; treat it as clean.
            return Ok(result.get("items").cloned().unwrap_or_else(|| json!([])));
        }

        // Push model: wait for publishDiagnostics for this URI.
        let mut diagnostics_rx = handles.diagnostics_tx.subscribe();
        let deadline = tokio::time::sleep(LSP_DIAGNOSTICS_TIMEOUT);
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                result = diagnostics_rx.recv() => {
                    match result {
                        Ok(info) => {
                            if info.uri == uri {
                                return Ok(info.diagnostics);
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            return Err(anyhow::anyhow!("LSP server closed diagnostics channel"));
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    }
                }
                _ = &mut deadline => {
                    return Err(anyhow::anyhow!(
                        "Timed out waiting for diagnostics from server ({}s). \
                         The server may not support this file, or it may need additional setup.",
                        LSP_DIAGNOSTICS_TIMEOUT.as_secs()
                    ));
                }
            }
        }
    }

    async fn cmd_goto(
        &self,
        file_path: &str,
        line: u64,
        character: u64,
        language: &str,
        session_id: &str,
        _workspace_root: &Path,
    ) -> Result<ToolOutput> {
        let handles = self.get_server_handles(session_id, language).await?;

        Self::open_file(&handles.stdin, file_path, language_id_for(language)).await?;

        let uri = path_to_uri(file_path);
        let params = json!({
            "textDocument": { "uri": uri },
            "position": { "line": line, "character": character }
        });

        let result = Self::send_request(&handles.stdin, &handles.shared, "textDocument/definition", Some(&params)).await?;

        // Result can be a single Location or a Location[] or a LocationLink[]
        let locations = match &result {
            Value::Array(arr) => arr.clone(),
            Value::Null => vec![],
            other => vec![other.clone()],
        };

        if locations.is_empty() {
            return Ok(ToolOutput::new(format!(
                "No definition found at {}:{}:{}",
                file_path, line, character
            )));
        }

        let mut out = String::new();
        for loc in &locations {
            // LocationLink format has targetUri/targetRange
            if let Some(target_uri) = loc.get("targetUri").and_then(|v| v.as_str()) {
                let target_path = uri_to_path(target_uri);
                if let Some(range) = loc.get("targetRange") {
                    let sl = range.pointer("/start/line").and_then(|v| v.as_u64()).unwrap_or(0);
                    let sc = range.pointer("/start/character").and_then(|v| v.as_u64()).unwrap_or(0);
                    out.push_str(&format!("  {}:{}:{}\n", target_path, sl, sc));
                } else {
                    out.push_str(&format!("  {}\n", target_path));
                }
            } else {
                out.push_str(&format!("  {}\n", format_location(loc)));
            }
        }

        Ok(ToolOutput::new(format!(
            "Definition(s) for location {}:{}:{}:\n{}",
            file_path, line, character, out
        )))
    }

    async fn cmd_hover(
        &self,
        file_path: &str,
        line: u64,
        character: u64,
        language: &str,
        session_id: &str,
        _workspace_root: &Path,
    ) -> Result<ToolOutput> {
        let handles = self.get_server_handles(session_id, language).await?;

        Self::open_file(&handles.stdin, file_path, language_id_for(language)).await?;

        let uri = path_to_uri(file_path);
        let params = json!({
            "textDocument": { "uri": uri },
            "position": { "line": line, "character": character }
        });

        let result = Self::send_request(&handles.stdin, &handles.shared, "textDocument/hover", Some(&params)).await?;

        // Extract hover contents
        let contents = result.get("contents");
        let _range_info = result.get("range");

        let mut out = String::new();
        if let Some(contents) = contents {
            match contents {
                Value::String(s) => out.push_str(s),
                Value::Array(items) => {
                    for item in items {
                        let text = match item {
                            Value::String(s) => s.clone(),
                            other => other.get("value").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                        };
                        if !text.is_empty() {
                            out.push_str(&text);
                            out.push('\n');
                        }
                    }
                }
                Value::Object(obj) => {
                    if let Some(_kind) = obj.get("kind").and_then(|v| v.as_str()) {
                        let value = obj.get("value").and_then(|v| v.as_str()).unwrap_or("");
                        out.push_str(&format!("```{}\n{}\n```\n", "", value));
                    } else {
                        out.push_str(&format!("{:?}", obj));
                    }
                }
                _ => {}
            }
        }

        if out.trim().is_empty() {
            return Ok(ToolOutput::new(format!(
                "No hover info at {}:{}:{}",
                file_path, line, character
            )));
        }

        Ok(ToolOutput::new(format!(
            "Hover info at {}:{}:{}:\n{}",
            file_path, line, character, out.trim()
        )))
    }

    async fn cmd_references(
        &self,
        file_path: &str,
        line: u64,
        character: u64,
        language: &str,
        session_id: &str,
        _workspace_root: &Path,
    ) -> Result<ToolOutput> {
        let handles = self.get_server_handles(session_id, language).await?;

        Self::open_file(&handles.stdin, file_path, language_id_for(language)).await?;

        let uri = path_to_uri(file_path);
        let context = json!({ "includeDeclaration": false });
        let params = json!({
            "textDocument": { "uri": uri },
            "position": { "line": line, "character": character },
            "context": context
        });

        let result = Self::send_request(&handles.stdin, &handles.shared, "textDocument/references", Some(&params)).await?;

        let locations = match &result {
            Value::Array(arr) => arr.clone(),
            Value::Null => vec![],
            _ => vec![],
        };

        if locations.is_empty() {
            return Ok(ToolOutput::new(format!(
                "No references found at {}:{}:{}",
                file_path, line, character
            )));
        }

        let mut out = String::new();
        for loc in &locations {
            out.push_str(&format!("  {}\n", format_location(loc)));
        }

        Ok(ToolOutput::new(format!(
            "{} reference(s) for location {}:{}:{}:\n{}",
            locations.len(),
            file_path,
            line,
            character,
            out
        )))
    }

    async fn cmd_rename(
        &self,
        file_path: &str,
        line: u64,
        character: u64,
        new_name: &str,
        language: &str,
        session_id: &str,
        _workspace_root: &Path,
    ) -> Result<ToolOutput> {
        let handles = self.get_server_handles(session_id, language).await?;

        Self::open_file(&handles.stdin, file_path, language_id_for(language)).await?;

        let uri = path_to_uri(file_path);
        let params = json!({
            "textDocument": { "uri": uri },
            "position": { "line": line, "character": character },
            "newName": new_name
        });

        let result = Self::send_request(&handles.stdin, &handles.shared, "textDocument/rename", Some(&params)).await?;

        // WorkspaceEdit: { changes: { uri: TextEdit[] }, documentChanges?: ... }
        let mut out = String::new();
        out.push_str(&format!("Rename '{}' at {}:{}:{}:\n", new_name, file_path, line, character));

        if let Some(changes) = result.get("changes").and_then(|v| v.as_object()) {
            for (uri, edits) in changes {
                let path = uri_to_path(uri);
                if let Some(edits) = edits.as_array() {
                    out.push_str(&format!("  {} ({} changes):\n", path, edits.len()));
                    for (_i, edit) in edits.iter().enumerate().take(10) {
                        let new_text = edit.get("newText").and_then(|v| v.as_str()).unwrap_or("");
                        let range = edit.get("range");
                        let pos = range
                            .and_then(|r| {
                                let line = r.pointer("/start/line").and_then(|v| v.as_u64());
                                let col = r.pointer("/start/character").and_then(|v| v.as_u64());
                                line.zip(col)
                            })
                            .map(|(l, c)| format!("{}:{}", l, c))
                            .unwrap_or_default();
                        out.push_str(&format!("    {}: replace with '{}'\n", pos, new_text));
                    }
                    if edits.len() > 10 {
                        out.push_str(&format!("    ... and {} more edits\n", edits.len() - 10));
                    }
                }
            }
        }

        if let Some(doc_changes) = result.get("documentChanges").and_then(|v| v.as_array()) {
            out.push_str(&format!("  ({} document change(s))\n", doc_changes.len()));
        }

        Ok(ToolOutput::new(out))
    }

    async fn cmd_symbols(
        &self,
        file_path: &str,
        language: &str,
        session_id: &str,
        _workspace_root: &Path,
    ) -> Result<ToolOutput> {
        let handles = self.get_server_handles(session_id, language).await?;

        Self::open_file(&handles.stdin, file_path, language_id_for(language)).await?;

        let uri = path_to_uri(file_path);
        let params = json!({
            "textDocument": { "uri": uri }
        });

        let result = Self::send_request(&handles.stdin, &handles.shared, "textDocument/documentSymbol", Some(&params)).await?;

        let formatted = format_symbols(&result);

        Ok(ToolOutput::new(format!(
            "Symbols in {}:\n{}",
            file_path, formatted
        )))
    }

    async fn cmd_code_action(
        &self,
        file_path: &str,
        line: u64,
        character: u64,
        language: &str,
        session_id: &str,
        _workspace_root: &Path,
    ) -> Result<ToolOutput> {
        let handles = self.get_server_handles(session_id, language).await?;

        Self::open_file(&handles.stdin, file_path, language_id_for(language)).await?;

        let uri = path_to_uri(file_path);
        let params = json!({
            "textDocument": { "uri": uri },
            "range": {
                "start": { "line": line, "character": character },
                "end": { "line": line, "character": character + 1 }
            },
            "context": {
                "diagnostics": [],
                "triggerKind": 1  // Invoked
            }
        });

        let result = Self::send_request(&handles.stdin, &handles.shared, "textDocument/codeAction", Some(&params)).await?;

        let actions = match &result {
            Value::Array(arr) => arr,
            Value::Null => return Ok(ToolOutput::new("No code actions available.".to_string())),
            _ => return Ok(ToolOutput::new(format!("Unexpected response: {}", result))),
        };

        if actions.is_empty() {
            return Ok(ToolOutput::new("No code actions available.".to_string()));
        }

        let mut out = String::new();
        for (i, action) in actions.iter().enumerate() {
            let title = action.get("title").and_then(|v| v.as_str()).unwrap_or("(untitled)");
            let kind = action.get("kind").and_then(|v| v.as_str()).unwrap_or("");
            out.push_str(&format!("  {}. [{}] {}\n", i + 1, kind, title));
        }

        Ok(ToolOutput::new(format!(
            "{} code action(s) at {}:{}:{}:\n{}",
            actions.len(),
            file_path,
            line,
            character,
            out
        )))
    }

    /// Runs a code action (default source.fixAll) for the whole document,
    /// applies the returned workspace edits, and optionally writes the file.
    /// Mirrors the fix pipeline: diagnostics -> codeAction -> resolve -> edits.
    async fn cmd_apply_fix(
        &self,
        file_path: &str,
        kind: &str,
        write: bool,
        language: &str,
        session_id: &str,
    ) -> Result<ToolOutput> {
        let handles = self.get_server_handles(session_id, language).await?;
        let text = tokio::fs::read_to_string(file_path).await?;
        let uri = path_to_uri(file_path);

        Self::open_file(&handles.stdin, file_path, language_id_for(language)).await?;

        let diagnostics = Self::fetch_diagnostics(&handles, &uri).await?;
        let diagnostics = match &diagnostics {
            Value::Array(arr) => arr.clone(),
            other => vec![other.clone()],
        };

        let (end_line, end_char) = doc_end_position(&text);
        let params = json!({
            "textDocument": { "uri": uri },
            "range": {
                "start": { "line": 0, "character": 0 },
                "end": { "line": end_line, "character": end_char }
            },
            "context": { "diagnostics": diagnostics, "only": [kind] }
        });

        let result = Self::send_request(
            &handles.stdin,
            &handles.shared,
            "textDocument/codeAction",
            Some(&params),
        )
        .await?;

        let actions = match &result {
            Value::Array(arr) => arr.clone(),
            Value::Null => Vec::new(),
            other => vec![other.clone()],
        };
        if actions.is_empty() {
            return Ok(ToolOutput::new(format!(
                "No '{kind}' code actions returned for {}.",
                file_path
            )));
        }

        // Resolve actions that carry no edit when the server advertises
        // resolveProvider, exactly like the pull diagnostics capability check.
        let can_resolve = {
            let capabilities = handles.shared.capabilities.read().await;
            matches!(
                capabilities.get("codeActionProvider"),
                Some(Value::Object(o))
                    if o.get("resolveProvider").and_then(|v| v.as_bool()).unwrap_or(false)
            )
        };

        let mut edits: Vec<LspEdit> = Vec::new();
        let mut applied: Vec<String> = Vec::new();
        for action in &actions {
            let title = action
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("(untitled)")
                .to_string();
            let action_kind = action.get("kind").and_then(|v| v.as_str()).unwrap_or("");
            // Only apply actions matching the requested kind (or its subtree).
            if action_kind != kind && !action_kind.starts_with(&format!("{kind}.")) {
                continue;
            }
            if action.get("edit").is_none() && can_resolve {
                let resolved = Self::send_request(
                    &handles.stdin,
                    &handles.shared,
                    "codeAction/resolve",
                    Some(action),
                )
                .await?;
                collect_edits(resolved.get("edit"), &uri, &mut edits);
            } else {
                collect_edits(action.get("edit"), &uri, &mut edits);
            }
            applied.push(title);
        }

        if edits.is_empty() {
            return Ok(ToolOutput::new(format!(
                "Code actions matched but none produced text edits for {}.",
                file_path
            )));
        }

        let new_text = apply_edits(&text, &edits)?;
        if new_text == text {
            return Ok(ToolOutput::new(format!(
                "Applied {} code action(s) to {}, no text changed.",
                applied.len(),
                file_path
            )));
        }

        if write {
            tokio::fs::write(file_path, &new_text).await?;
        }

        let diff = render_edit_diff(&text, &new_text);
        Ok(ToolOutput::new(format!(
            "Applied {} code action(s) to {} ({}):\n{}",
            applied.len(),
            file_path,
            if write { "written" } else { "preview" },
            diff
        )))
    }
}

#[async_trait]
impl Tool for LspTool {
    fn name(&self) -> &str {
        LSP_TOOL_NAME
    }

    fn description(&self) -> &str {
        LSP_TOOL_DESCRIPTION
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["command"],
            "properties": {
                "intent": super::intent_schema_property(),
                "command": {
                    "type": "string",
                    "enum": ["diagnostics", "goto", "references", "rename", "symbols", "hover", "code_action", "apply_fix", "restart"],
                    "description": "LSP operation to perform"
                },
                "file_path": {
                    "type": "string",
                    "description": "Path to the file for the operation"
                },
                "line": {
                    "type": "integer",
                    "description": "Zero-based line number for position-sensitive operations"
                },
                "character": {
                    "type": "integer",
                    "description": "Zero-based character offset for position-sensitive operations"
                },
                "new_name": {
                    "type": "string",
                    "description": "New name for rename operation"
                },
                "query": {
                    "type": "string",
                    "description": "Symbol search query (unused in current commands)"
                },
                "language": {
                    "type": "string",
                    "description": "Force a specific language server: rust, python, typescript, go. Auto-detected from file extension by default."
                },
                "kind": {
                    "type": "string",
                    "description": "Code action kind for apply_fix. Defaults to source.fixAll."
                },
                "write": {
                    "type": "boolean",
                    "description": "For apply_fix: write changes back to the file. Defaults to false (preview only)."
                }
            }
        })
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput> {
        let command = input
            .get("command")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow::anyhow!("Missing required field: command"))?;

        // Handle restart - no file needed
        if command == "restart" {
            let language = input
                .get("language")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow::anyhow!("restart requires 'language' field"))?;

            let key = (ctx.session_id.clone(), language.to_string());
            let mut map = self.servers.lock().await;
            if map.remove(&key).is_some() {
                crate::logging::info(&format!(
                    "LSP: restarted {language} server for session {}",
                    ctx.session_id
                ));
                return Ok(ToolOutput::new(format!(
                    "LSP {language} server restarted. Next operation will start a new instance."
                )));
            }
            return Ok(ToolOutput::new(format!(
                "No LSP {language} server running for this session."
            )));
        }

        // All other commands need file_path
        let file_path = input
            .get("file_path")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow::anyhow!("Missing required field: file_path for command '{command}'"))?;

        let resolved_path = ctx.resolve_path(Path::new(file_path));
        let resolved_str = resolved_path.to_string_lossy().to_string();

        // Detect language
        let language = match input.get("language").and_then(|v| v.as_str()) {
            Some(lang) => lang.to_string(),
            None => detect_language_from_path(file_path)
                .or_else(|| detect_language_from_path(&resolved_str))
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "Could not detect language from '{}'. Specify 'language' field.",
                        file_path
                    )
                })?,
        };

        // Check file exists for non-restart commands
        if !resolved_path.exists() {
            return Err(anyhow::anyhow!("File not found: {}", resolved_str));
        }

        // Determine workspace root (try to find project root)
        let workspace_root = find_workspace_root(&resolved_path, &language);

        // Ensure server is running
        let _shared = self
            .get_or_create_server(&ctx.session_id, &language, &workspace_root)
            .await?;

        let line = input.get("line").and_then(|v| v.as_u64()).unwrap_or(0);
        let character = input.get("character").and_then(|v| v.as_u64()).unwrap_or(0);

        match command {
            "diagnostics" => {
                self.cmd_diagnostics(&resolved_str, &language, &ctx.session_id, &workspace_root)
                    .await
            }
            "goto" => {
                self.cmd_goto(&resolved_str, line, character, &language, &ctx.session_id, &workspace_root)
                    .await
            }
            "hover" => {
                self.cmd_hover(&resolved_str, line, character, &language, &ctx.session_id, &workspace_root)
                    .await
            }
            "references" => {
                self.cmd_references(&resolved_str, line, character, &language, &ctx.session_id, &workspace_root)
                    .await
            }
            "rename" => {
                let new_name = input
                    .get("new_name")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow::anyhow!("rename requires 'new_name' field"))?;
                self.cmd_rename(
                    &resolved_str,
                    line,
                    character,
                    new_name,
                    &language,
                    &ctx.session_id,
                    &workspace_root,
                )
                .await
            }
            "symbols" => {
                self.cmd_symbols(&resolved_str, &language, &ctx.session_id, &workspace_root)
                    .await
            }
            "code_action" => {
                self.cmd_code_action(&resolved_str, line, character, &language, &ctx.session_id, &workspace_root)
                    .await
            }
            "apply_fix" => {
                let kind = input
                    .get("kind")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or("source.fixAll")
                    .to_string();
                let write = input.get("write").and_then(|v| v.as_bool()).unwrap_or(false);
                self.cmd_apply_fix(
                    &resolved_str,
                    &kind,
                    write,
                    &language,
                    &ctx.session_id,
                )
                .await
            }
            _ => Err(anyhow::anyhow!(
                "Unknown LSP command: '{command}'. Supported: diagnostics, goto, hover, references, rename, symbols, code_action, apply_fix, restart"
            )),
        }
    }
}

/// Find a reasonable workspace root by walking up for Cargo.toml, pyproject.toml, package.json, go.mod.
fn find_workspace_root(file_path: &Path, _language: &str) -> std::path::PathBuf {
    let mut current = Some(file_path.parent().unwrap_or(Path::new(".")));
    while let Some(dir) = current {
        for marker in &["Cargo.toml", "pyproject.toml", "package.json", "go.mod"] {
            if dir.join(marker).exists() {
                return dir.to_path_buf();
            }
        }
        current = dir.parent();
    }
    // Fall back to the file's directory
    file_path
        .parent()
        .unwrap_or(Path::new("."))
        .to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_detect_language() {
        assert_eq!(detect_language_from_path("main.rs"), Some("rust".to_string()));
        assert_eq!(detect_language_from_path("main.py"), Some("python".to_string()));
        assert_eq!(detect_language_from_path("main.ts"), Some("typescript".to_string()));
        assert_eq!(detect_language_from_path("main.tsx"), Some("typescript".to_string()));
        assert_eq!(detect_language_from_path("main.js"), Some("javascript".to_string()));
        assert_eq!(detect_language_from_path("main.jsx"), Some("javascript".to_string()));
        assert_eq!(detect_language_from_path("main.go"), Some("go".to_string()));
        assert_eq!(detect_language_from_path("main.rb"), None);
        assert_eq!(detect_language_from_path("main"), None);
    }

    #[test]
    fn test_path_to_uri() {
        let uri = path_to_uri("/home/user/project/main.rs");
        assert_eq!(uri, "file:///home/user/project/main.rs");
    }

    #[test]
    fn test_uri_to_path() {
        assert_eq!(uri_to_path("file:///home/user/main.rs"), "/home/user/main.rs");
        assert_eq!(uri_to_path("/plain/path"), "/plain/path");
    }

    #[test]
    fn test_server_command() {
        assert_eq!(server_command("rust").unwrap().0, "rust-analyzer");
        assert_eq!(server_command("python").unwrap().0, "pyright-langserver");
        assert_eq!(server_command("typescript").unwrap().0, "typescript-language-server");
        assert_eq!(server_command("go").unwrap().0, "gopls");
        assert!(server_command("ruby").is_none());
    }

    #[test]
    fn test_format_diagnostics_empty() {
        assert_eq!(format_diagnostics(&Value::Null), "  (no diagnostics)");
    }

    #[test]
    fn test_format_diagnostics() {
        let diags = json!([
            {
                "severity": 1,
                "range": {
                    "start": { "line": 10, "character": 5 },
                    "end": { "line": 10, "character": 10 }
                },
                "message": "unused variable"
            }
        ]);
        let out = format_diagnostics(&diags);
        assert!(out.contains("ERROR"));
        assert!(out.contains("10:5"));
        assert!(out.contains("unused variable"));
    }

    #[test]
    fn test_format_location() {
        let loc = json!({
            "uri": "file:///home/user/main.rs",
            "range": {
                "start": { "line": 42, "character": 0 },
                "end": { "line": 44, "character": 1 }
            }
        });
        let out = format_location(&loc);
        assert!(out.contains("/home/user/main.rs"));
        assert!(out.contains("42:0"));
        assert!(out.contains("44:1"));
    }

    #[test]
    fn test_find_workspace_root_falls_back_to_parent() {
        // No markers in /tmp, so it falls back to the parent of the file
        let root = find_workspace_root(Path::new("/tmp/test.rs"), "rust");
        assert_eq!(root, Path::new("/tmp"));
    }

    #[test]
    fn test_language_id_for() {
        assert_eq!(language_id_for("rust"), "rust");
        assert_eq!(language_id_for("python"), "python");
        assert_eq!(language_id_for("typescript"), "typescript");
        assert_eq!(language_id_for("unknown-lang"), "unknown-lang");
    }

    #[test]
    fn test_path_to_uri_encodes_spaces() {
        assert_eq!(
            path_to_uri("/home/user/my project/main.rs"),
            "file:///home/user/my%20project/main.rs"
        );
        // Relative paths fall back to the naive form instead of failing.
        assert_eq!(path_to_uri("main.rs"), "file://main.rs");
    }

    #[test]
    fn test_uri_to_path_decodes() {
        assert_eq!(uri_to_path("file:///home/user/my%20project/main.rs"), "/home/user/my project/main.rs");
        assert_eq!(uri_to_path("/plain/path"), "/plain/path");
    }

    #[test]
    fn test_utf16_offset_handles_multibyte() {
        // "héllo\nworld" — é is one UTF-16 unit, but two UTF-8 bytes.
        let text = "héllo\nworld";
        // Index of line 0, character 1 (after 'h') in UTF-16 units.
        assert_eq!(utf16_offset(text, 0, 0), 0);
        assert_eq!(utf16_offset(text, 0, 5), 5);
        assert_eq!(utf16_offset(text, 1, 0), 6); // after the \n
        assert_eq!(utf16_offset(text, 2, 0), 11); // past EOF clamps
    }

    #[test]
    fn test_utf16_offset_emoji() {
        // An emoji is a surrogate pair: 2 UTF-16 units, 4 UTF-8 bytes.
        let text = "a😀b";
        assert_eq!(utf16_offset(text, 0, 0), 0);
        assert_eq!(utf16_offset(text, 0, 1), 1); // after 'a'
        assert_eq!(utf16_offset(text, 0, 3), 3); // after the pair
        assert_eq!(utf16_offset(text, 0, 4), 4); // after 'b'
    }

    #[test]
    fn test_doc_end_position() {
        assert_eq!(doc_end_position(""), (0, 0));
        assert_eq!(doc_end_position("line1"), (0, 5));
        assert_eq!(doc_end_position("line1\nline2"), (1, 5));
        assert_eq!(doc_end_position("line1\n"), (1, 0));
    }

    #[test]
    fn test_apply_edits_basic() {
        let text = "let x = 1;\nlet y = 2;\n";
        // Rename x -> renamed_x on line 0.
        let edits = vec![LspEdit {
            start_line: 0,
            start_char: 4,
            end_line: 0,
            end_char: 5,
            new_text: "renamed_x".to_string(),
        }];
        assert_eq!(apply_edits(text, &edits).unwrap(), "let renamed_x = 1;\nlet y = 2;\n");
    }

    #[test]
    fn test_apply_edits_multiple_reverse_order() {
        let text = "foo\nbar\nbaz\n";
        let edits = vec![
            LspEdit { start_line: 0, start_char: 0, end_line: 0, end_char: 3, new_text: "FOO".to_string() },
            LspEdit { start_line: 2, start_char: 0, end_line: 2, end_char: 3, new_text: "BAZ".to_string() },
        ];
        assert_eq!(apply_edits(text, &edits).unwrap(), "FOO\nbar\nBAZ\n");
    }

    #[test]
    fn test_apply_edits_rejects_overlap() {
        let text = "hello world\n";
        let edits = vec![
            LspEdit { start_line: 0, start_char: 0, end_line: 0, end_char: 5, new_text: "hi".to_string() },
            LspEdit { start_line: 0, start_char: 3, end_line: 0, end_char: 8, new_text: "x".to_string() },
        ];
        assert!(apply_edits(text, &edits).is_err());
    }

    #[test]
    fn test_collect_edits_changes_map() {
        let uri = "file:///main.rs";
        let edit = json!({
            "changes": {
                uri: [{
                    "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 1 } },
                    "newText": "X"
                }],
                "file:///other.rs": [{
                    "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 1 } },
                    "newText": "Y"
                }]
            }
        });
        let mut out = Vec::new();
        collect_edits(Some(&edit), uri, &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].new_text, "X");
    }

    #[test]
    fn test_collect_edits_document_changes() {
        let uri = "file:///main.rs";
        let edit = json!({
            "documentChanges": [{
                "textDocument": { "uri": uri, "version": 1 },
                "edits": [{
                    "range": { "start": { "line": 3, "character": 0 }, "end": { "line": 3, "character": 4 } },
                    "newText": "replaced"
                }]
            }]
        });
        let mut out = Vec::new();
        collect_edits(Some(&edit), uri, &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].start_line, 3);
        assert_eq!(out[0].new_text, "replaced");
    }

    #[test]
    fn test_render_edit_diff_style() {
        let diff = render_edit_diff("old line\nkeep\n", "new line\nkeep\n");
        assert!(diff.contains("1- old line"));
        assert!(diff.contains("1+ new line"));
        assert!(!diff.contains("keep"));
    }
}
