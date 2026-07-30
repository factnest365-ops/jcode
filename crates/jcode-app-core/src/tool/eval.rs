use super::{Registry, Tool, ToolContext, ToolOutput};
use anyhow::Result;
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Child;
use tokio::sync::Mutex;

const EVAL_TIMEOUT_MS: u64 = 300_000; // 5 minutes
const MAX_OUTPUT_LEN: usize = 100_000;

#[derive(Hash, Eq, PartialEq, Clone, Debug)]
struct CellKey {
    session_id: String,
    lang: CellLang,
}

#[derive(Clone, Copy, Debug, Hash, Eq, PartialEq)]
enum CellLang {
    Py,
    Js,
}

impl CellLang {
    fn as_str(&self) -> &'static str {
        match self {
            CellLang::Py => "py",
            CellLang::Js => "js",
        }
    }
}

struct CellProcess {
    stdin: tokio::io::BufWriter<tokio::process::ChildStdin>,
    stdout: BufReader<tokio::process::ChildStdout>,
}

pub struct EvalTool {
    registry: Registry,
    active_cells: Arc<Mutex<HashMap<CellKey, CellProcess>>>,
}

#[derive(Deserialize)]
struct EvalInput {
    #[serde(default = "default_cell")]
    cell: String,
    code: String,
    #[serde(default)]
    restart: bool,
}

fn default_cell() -> String {
    "py".to_string()
}

impl EvalTool {
    pub fn new(registry: Registry) -> Self {
        Self {
            registry,
            active_cells: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn spawn_cell(lang: CellLang) -> Result<Child> {
        let (program, boot_script) = match lang {
            CellLang::Py => ("python3", PYTHON_BOOT_SCRIPT),
            CellLang::Js => ("node", JS_BOOT_SCRIPT),
        };

        let mut cmd = tokio::process::Command::new(program);
        cmd.arg("-c")
            .arg(boot_script)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd.spawn().map_err(|e| {
            anyhow::anyhow!(
                "Failed to spawn {} cell: {}. Is '{}' installed?",
                lang.as_str(),
                e,
                program
            )
        })?;

        // Drain stderr in background to prevent pipe deadlocks
        if let Some(stderr) = child.stderr.take() {
            tokio::spawn(async move {
                use tokio::io::AsyncReadExt;
                let mut stderr = stderr;
                let mut buf = [0u8; 4096];
                while stderr.read(&mut buf).await.unwrap_or(0) > 0 {}
            });
        }

        Ok(child)
    }
}

#[async_trait]
impl Tool for EvalTool {
    fn name(&self) -> &str {
        "eval"
    }

    fn description(&self) -> &str {
        "Execute code in a persistent Python (py) or JavaScript (js) runtime cell. \
         Cells maintain state across calls within a session. Use `restart: true` to reset. \
         The cell can call back into jcode tools via the `tool(name, **args)` function."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["code"],
            "properties": {
                "cell": {
                    "type": "string",
                    "enum": ["py", "js"],
                    "description": "Language cell to use. Default 'py'"
                },
                "code": {
                    "type": "string",
                    "description": "Code to execute in the cell"
                },
                "restart": {
                    "type": "boolean",
                    "description": "Kill and restart the cell before executing"
                }
            }
        })
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput> {
        let params: EvalInput = serde_json::from_value(input)?;

        let lang = match params.cell.as_str() {
            "js" => CellLang::Js,
            _ => CellLang::Py,
        };

        let key = CellKey {
            session_id: ctx.session_id.clone(),
            lang,
        };

        let mut cells = self.active_cells.lock().await;

        // Restart if requested or cell doesn't exist
        if params.restart || !cells.contains_key(&key) {
            // Kill existing cell if any
            if let Some(mut old) = cells.remove(&key) {
                let _ = old.stdin.shutdown().await;
            }

            let child = Self::spawn_cell(lang)?;

            let stdin = child.stdin.ok_or_else(|| {
                anyhow::anyhow!("Failed to open stdin for {} cell", lang.as_str())
            })?;

            let stdout = child.stdout.ok_or_else(|| {
                anyhow::anyhow!("Failed to open stdout for {} cell", lang.as_str())
            })?;

            cells.insert(
                key.clone(),
                CellProcess {
                    stdin: tokio::io::BufWriter::new(stdin),
                    stdout: BufReader::new(stdout),
                },
            );
        }

        let cell = cells.get_mut(&key).ok_or_else(|| {
            anyhow::anyhow!("Cell not found after creation")
        })?;

        // Send code to cell
        let request = json!({"code": params.code});
        let request_str = serde_json::to_string(&request)?;
        cell.stdin.write_all(request_str.as_bytes()).await?;
        cell.stdin.write_all(b"\n").await?;
        cell.stdin.flush().await?;

        // Read responses until done=true
        let mut output = String::new();
        let mut line_buf = String::new();
        let overall_timeout = tokio::time::Duration::from_millis(EVAL_TIMEOUT_MS);
        let start = std::time::Instant::now();

        loop {
            let elapsed = start.elapsed();
            if elapsed >= overall_timeout {
                return Err(anyhow::anyhow!(
                    "Cell execution timed out after {}ms",
                    EVAL_TIMEOUT_MS
                ));
            }

            let remaining = overall_timeout.saturating_sub(elapsed);
            line_buf.clear();

            let read_result =
                tokio::time::timeout(remaining, cell.stdout.read_line(&mut line_buf)).await;

            match read_result {
                Ok(Ok(0)) | Ok(Err(_)) => {
                    return Err(anyhow::anyhow!(
                        "Cell process ended unexpectedly. The cell may have crashed."
                    ));
                }
                Ok(Ok(_)) => {}
                Err(_) => {
                    return Err(anyhow::anyhow!(
                        "Cell execution timed out after {}ms",
                        EVAL_TIMEOUT_MS
                    ));
                }
            }

            let line = line_buf.trim();
            if line.is_empty() {
                continue;
            }

            let msg: Value = serde_json::from_str(line).map_err(|e| {
                anyhow::anyhow!(
                    "Failed to parse cell message: {}. Raw: {:.100}",
                    e,
                    line
                )
            })?;

            let msg_type = msg["type"].as_str().unwrap_or("");

            match msg_type {
                "stdout" => {
                    if let Some(text) = msg["text"].as_str() {
                        output.push_str(text);
                        if output.len() > MAX_OUTPUT_LEN {
                            output.truncate(MAX_OUTPUT_LEN);
                            output.push_str("\n... (output truncated)");
                        }
                    }
                }
                "stderr" => {
                    if let Some(text) = msg["text"].as_str() {
                        output.push_str(text);
                    }
                }
                "tool_call" => {
                    let tool_name = msg["tool"].as_str().ok_or_else(|| {
                        anyhow::anyhow!("tool_call missing 'tool' field")
                    })?;
                    let args = msg.get("args").cloned().unwrap_or(json!({}));

                    let sub_ctx = ctx.for_subcall(format!("eval-{}", tool_name));
                    let result = self.registry.execute(tool_name, args, sub_ctx).await;

                    let response = match result {
                        Ok(tool_output) => {
                            json!({"type": "tool_result", "data": tool_output.output})
                        }
                        Err(e) => {
                            json!({"type": "tool_result", "data": null, "error": e.to_string()})
                        }
                    };

                    let resp_str = serde_json::to_string(&response)?;
                    cell.stdin.write_all(resp_str.as_bytes()).await?;
                    cell.stdin.write_all(b"\n").await?;
                    cell.stdin.flush().await?;
                }
                "result" => {
                    let done = msg.get("done").and_then(|v| v.as_bool()).unwrap_or(false);
                    if let Some(error) = msg.get("error").and_then(|v| v.as_str()) {
                        if !error.is_empty() {
                            output.push_str(&format!("\nError: {}", error));
                        }
                    }
                    if done {
                        break;
                    }
                }
                _ => {
                    crate::logging::warn(&format!(
                        "[eval] Unknown cell message type: {}",
                        msg_type
                    ));
                }
            }
        }

        if output.len() > MAX_OUTPUT_LEN {
            output.truncate(MAX_OUTPUT_LEN);
            output.push_str("\n... (output truncated)");
        }

        Ok(ToolOutput::new(output))
    }
}

const PYTHON_BOOT_SCRIPT: &str = r#"import sys, json, io

def _send(msg):
    print(json.dumps(msg), flush=True)

def _read():
    return sys.stdin.readline()

def tool(name, **kwargs):
    _send({"type": "tool_call", "tool": name, "args": kwargs})
    resp = json.loads(_read())
    if resp.get("error"):
        raise Exception(resp["error"])
    return resp.get("data")

while True:
    line = _read()
    if not line:
        break
    msg = json.loads(line)
    code = msg["code"]

    old_stdout = sys.stdout
    sys.stdout = captured = io.StringIO()

    try:
        exec(code, {"tool": tool, "__builtins__": __builtins__})
        out = captured.getvalue()
        _send({"type": "stdout", "text": out})
        _send({"type": "result", "data": None, "done": True})
    except Exception as e:
        import traceback
        _send({"type": "stderr", "text": traceback.format_exc()})
        _send({"type": "result", "data": None, "done": True, "error": str(e)})
    finally:
        sys.stdout = old_stdout
"#;

const JS_BOOT_SCRIPT: &str = r#"const readline = require('readline');
const rl = readline.createInterface({ input: process.stdin, output: process.stdout, terminal: false });

function _send(msg) {
  process.stdout.write(JSON.stringify(msg) + '\n');
}

globalThis.tool = function(name, args) {
  return new Promise((resolve, reject) => {
    _send({ type: 'tool_call', tool: name, args: args || {} });
    rl.once('line', (line) => {
      try {
        const resp = JSON.parse(line);
        if (resp.error) reject(new Error(resp.error));
        else resolve(resp.data);
      } catch (e) {
        reject(e);
      }
    });
  });
};

rl.on('line', async (line) => {
  let msg;
  try {
    msg = JSON.parse(line);
  } catch (e) {
    _send({ type: 'stderr', text: 'Invalid JSON: ' + line + '\n' });
    _send({ type: 'result', data: null, done: true, error: 'Invalid JSON input' });
    return;
  }

  try {
    const result = await eval(msg.code);
    const resultStr = result !== undefined ? String(result) + '\n' : '';
    _send({ type: 'stdout', text: resultStr });
    _send({ type: 'result', data: result !== undefined ? String(result) : null, done: true });
  } catch (e) {
    _send({ type: 'stderr', text: (e.stack || e.message) + '\n' });
    _send({ type: 'result', data: null, done: true, error: e.message });
  }
});
"#;

#[cfg(test)]
#[path = "eval_tests.rs"]
mod eval_tests;
