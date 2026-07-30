use super::{Tool, ToolContext, ToolOutput};
use anyhow::Result;
use async_trait::async_trait;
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

const LSP_TOOL_NAME: &str = "lsp";
const LSP_TOOL_DESCRIPTION: &str = concat!(
    "Manage LSP servers and run code intelligence operations. ",
    "Supports: diagnostics, goto (go-to-definition), hover, references, rename, symbols, code_action, restart. ",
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
}

impl LspServerShared {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
        })
    }

    /// Register a pending response channel and return the request ID.
    fn register_pending(&self) -> (u64, oneshot::Receiver<Result<Value>>) {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.pending.blocking_lock().insert(id, tx);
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
    stdin: Mutex<tokio::process::ChildStdin>,
    shared: Arc<LspServerShared>,
    diagnostics_tx: broadcast::Sender<DiagnosticsInfo>,
    _guard: LspProcessGuard,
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
/// broadcast channel.
fn spawn_reader(
    mut stdout: tokio::process::ChildStdout,
    shared: Arc<LspServerShared>,
    diagnostics_tx: broadcast::Sender<DiagnosticsInfo>,
    mut abort_rx: watch::Receiver<bool>,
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

            // Route the message
            if let Some(id_val) = value.get("id") {
                // Response to a prior request
                let id = id_val.as_u64().unwrap_or(0);
                let mut pending = shared.pending.lock().await;
                if let Some(sender) = pending.remove(&id) {
                    let _ = sender.send(Ok(value));
                }
            } else if let Some(method) = value.get("method").and_then(|v| v.as_str()) {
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

fn path_to_uri(file_path: &str) -> String {
    // On Unix, absolute paths start with `/` so file:///path is correct.
    format!("file://{}", file_path)
}

fn uri_to_path(uri: &str) -> &str {
    uri.strip_prefix("file://").unwrap_or(uri)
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

    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow::anyhow!("Failed to open stdin for {cmd}"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow::anyhow!("Failed to open stdout for {cmd}"))?;

    let shared = LspServerShared::new();
    let (abort_tx, abort_rx) = watch::channel(false);
    let (diagnostics_tx, _diagnostics_rx) = broadcast::channel(256);

    spawn_reader(stdout, shared.clone(), diagnostics_tx.clone(), abort_rx);

    let root_uri = path_to_uri(&workspace_root.to_string_lossy());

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

    let stdin = Mutex::new(stdin);

    let init_id = shared.next_id.fetch_add(1, Ordering::SeqCst);
    let (tx, rx) = oneshot::channel();
    shared.pending.lock().await.insert(init_id, tx);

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
        let mut map = self.servers.lock().await;

        // Return existing server
        if let Some(state) = map.get(&key) {
            return Ok(state.shared.clone());
        }

        crate::logging::info(&format!(
            "LSP: starting {language} server for session {session_id}"
        ));

        let state = start_server(language, workspace_root).await?;
        let shared = state.shared.clone();
        map.insert(key, state);
        crate::logging::info(&format!("LSP: {language} server ready for session {session_id}"));
        Ok(shared)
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
        let (id, rx) = shared.register_pending();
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
        let key = (session_id.to_string(), language.to_string());

        // Lock the map once and get what we need.
        // tokio::Mutex allows holding the guard across await points.
        let map = self.servers.lock().await;
        let st = map
            .get(&key)
            .ok_or_else(|| anyhow::anyhow!("Server not started for {language}"))?;

        let mut diagnostics_rx = st.diagnostics_tx.subscribe();
        // We'll work with &st.stdin while the lock is held.
        // (All subsequent I/O is through write_lsp_msg which only needs
        // write + flush on the underlying &mut ChildStdin.)

        let language_id = match language {
            "rust" => "rust",
            "python" => "python",
            "typescript" => "typescript",
            "javascript" => "javascript",
            "go" => "go",
            _ => language,
        };

        Self::open_file(&st.stdin, file_path, language_id).await?;

        let uri = path_to_uri(file_path);

        // Wait for publishDiagnostics notification
        let deadline = tokio::time::sleep(LSP_DIAGNOSTICS_TIMEOUT);
        tokio::pin!(deadline);

        loop {
            tokio::select! {
                result = diagnostics_rx.recv() => {
                    match result {
                        Ok(info) => {
                            if info.uri == uri {
                                let formatted = format_diagnostics(&info.diagnostics);
                                return Ok(ToolOutput::new(format!(
                                    "Diagnostics for {}:\n{}",
                                    file_path, formatted
                                )));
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
                        "Timed out waiting for diagnostics from {language} server ({}s). \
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
        let key = (session_id.to_string(), language.to_string());
        let map = self.servers.lock().await;
        let st = map.get(&key).ok_or_else(|| anyhow::anyhow!("Server not started"))?;

        let language_id = match language {
            "rust" => "rust",
            "python" => "python",
            "typescript" => "typescript",
            "javascript" => "javascript",
            "go" => "go",
            _ => language,
        };

        Self::open_file(&st.stdin, file_path, language_id).await?;

        let uri = path_to_uri(file_path);
        let params = json!({
            "textDocument": { "uri": uri },
            "position": { "line": line, "character": character }
        });

        let result = Self::send_request(&st.stdin, &st.shared, "textDocument/definition", Some(&params)).await?;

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
        let key = (session_id.to_string(), language.to_string());
        let map = self.servers.lock().await;
        let st = map.get(&key).ok_or_else(|| anyhow::anyhow!("Server not started"))?;

        let language_id = match language {
            "rust" => "rust",
            "python" => "python",
            "typescript" => "typescript",
            "javascript" => "javascript",
            "go" => "go",
            _ => language,
        };

        Self::open_file(&st.stdin, file_path, language_id).await?;

        let uri = path_to_uri(file_path);
        let params = json!({
            "textDocument": { "uri": uri },
            "position": { "line": line, "character": character }
        });

        let result = Self::send_request(&st.stdin, &st.shared, "textDocument/hover", Some(&params)).await?;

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
        let key = (session_id.to_string(), language.to_string());
        let map = self.servers.lock().await;
        let st = map.get(&key).ok_or_else(|| anyhow::anyhow!("Server not started"))?;

        let language_id = match language {
            "rust" => "rust",
            "python" => "python",
            "typescript" => "typescript",
            "javascript" => "javascript",
            "go" => "go",
            _ => language,
        };

        Self::open_file(&st.stdin, file_path, language_id).await?;

        let uri = path_to_uri(file_path);
        let context = json!({ "includeDeclaration": false });
        let params = json!({
            "textDocument": { "uri": uri },
            "position": { "line": line, "character": character },
            "context": context
        });

        let result = Self::send_request(&st.stdin, &st.shared, "textDocument/references", Some(&params)).await?;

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
        let key = (session_id.to_string(), language.to_string());
        let map = self.servers.lock().await;
        let st = map.get(&key).ok_or_else(|| anyhow::anyhow!("Server not started"))?;

        let language_id = match language {
            "rust" => "rust",
            "python" => "python",
            "typescript" => "typescript",
            "javascript" => "javascript",
            "go" => "go",
            _ => language,
        };

        Self::open_file(&st.stdin, file_path, language_id).await?;

        let uri = path_to_uri(file_path);
        let params = json!({
            "textDocument": { "uri": uri },
            "position": { "line": line, "character": character },
            "newName": new_name
        });

        let result = Self::send_request(&st.stdin, &st.shared, "textDocument/rename", Some(&params)).await?;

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
        let key = (session_id.to_string(), language.to_string());
        let map = self.servers.lock().await;
        let st = map.get(&key).ok_or_else(|| anyhow::anyhow!("Server not started"))?;

        let language_id = match language {
            "rust" => "rust",
            "python" => "python",
            "typescript" => "typescript",
            "javascript" => "javascript",
            "go" => "go",
            _ => language,
        };

        Self::open_file(&st.stdin, file_path, language_id).await?;

        let uri = path_to_uri(file_path);
        let params = json!({
            "textDocument": { "uri": uri }
        });

        let result = Self::send_request(&st.stdin, &st.shared, "textDocument/documentSymbol", Some(&params)).await?;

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
        let key = (session_id.to_string(), language.to_string());
        let map = self.servers.lock().await;
        let st = map.get(&key).ok_or_else(|| anyhow::anyhow!("Server not started"))?;

        let language_id = match language {
            "rust" => "rust",
            "python" => "python",
            "typescript" => "typescript",
            "javascript" => "javascript",
            "go" => "go",
            _ => language,
        };

        Self::open_file(&st.stdin, file_path, language_id).await?;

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

        let result = Self::send_request(&st.stdin, &st.shared, "textDocument/codeAction", Some(&params)).await?;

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
                    "enum": ["diagnostics", "goto", "references", "rename", "symbols", "hover", "code_action", "restart"],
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
            _ => Err(anyhow::anyhow!(
                "Unknown LSP command: '{command}'. Supported: diagnostics, goto, hover, references, rename, symbols, code_action, restart"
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
}
