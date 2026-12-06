//! Lightweight LSP JSON-RPC client (Go to Definition) and Python linter runner (`ruff` + `ty`).
//! Zero async runtime bloat: one clean request/response thread per server on demand.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;

use serde_json::{Value, json};

#[derive(Debug, Clone)]
pub struct Diagnostic {
    pub line: usize, // 0-based
    pub is_error: bool,
    pub message: String,
}

#[derive(Debug, Clone)]
pub struct Location {
    pub path: PathBuf,
    pub line: usize, // 1-based
    pub col: usize,  // 1-based
}

/// Run `ruff` and `ty` (or `uvx` fallback) on a Python file and return line diagnostics.
pub fn lint_python_file(path: &Path) -> Vec<Diagnostic> {
    let mut diags = Vec::new();
    if path.extension().and_then(|s| s.to_str()) != Some("py") {
        return diags;
    }
    let path_str = path.display().to_string();
    for (tool, args) in [
        ("ruff", vec!["check", "--quiet", "--output-format=concise", "--", &path_str]),
        ("ty", vec!["check", "--output-format=concise", &path_str]),
    ] {
        if let Some(out) = run_pytool(tool, &args) {
            for line in out.lines() {
                if let Some(d) = parse_concise_diag(line, tool) {
                    diags.push(d);
                }
            }
        }
    }
    diags
}

fn run_pytool(tool: &str, args: &[&str]) -> Option<String> {
    let direct = Command::new(tool)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    if let Ok(out) = direct {
        return Some(String::from_utf8_lossy(&out.stdout).into_owned());
    }
    let mut uv_args = vec!["--quiet", tool];
    uv_args.extend_from_slice(args);
    let out = Command::new("uvx")
        .args(&uv_args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn parse_concise_diag(line: &str, tool: &str) -> Option<Diagnostic> {
    // Format: path/to/file.py:12:5: E123 message
    let rest = line.split_once(".py:")?.1;
    let (line_s, after_line) = rest.split_once(':')?;
    let line_num = line_s.trim().parse::<usize>().ok()?.saturating_sub(1);
    let msg = after_line
        .split_once(':')
        .map(|(_, m)| m.trim())
        .unwrap_or(after_line.trim());
    if msg.is_empty() {
        return None;
    }
    let is_error = msg.contains("error") || msg.starts_with('E') || msg.starts_with('F');
    Some(Diagnostic {
        line: line_num,
        is_error,
        message: format!("[{tool}] {msg}"),
    })
}

/// Minimal stdio JSON-RPC client for Go to Definition (supports Python `ty server` and `rust-analyzer`).
pub struct LspClient {
    _child: Child,
    stdin: ChildStdin,
    next_id: i64,
    pending: Arc<Mutex<HashMap<i64, std::sync::mpsc::Sender<Value>>>>,
    opened: HashMap<PathBuf, i64>,
}

impl LspClient {
    pub fn start_for(root: &Path, ext: &str) -> Option<Self> {
        let (bin, args): (&str, Vec<&str>) = match ext {
            "py" => {
                if which("ty") {
                    ("ty", vec!["server"])
                } else if which("pyright-langserver") {
                    ("pyright-langserver", vec!["--stdio"])
                } else if which("uvx") {
                    ("uvx", vec!["--quiet", "ty", "server"])
                } else {
                    return None;
                }
            }
            "rs" => {
                if which("rust-analyzer") {
                    ("rust-analyzer", vec![])
                } else {
                    return None;
                }
            }
            "go" => {
                if which("gopls") {
                    ("gopls", vec![])
                } else {
                    return None;
                }
            }
            "ts" | "tsx" | "js" | "jsx" => {
                if which("typescript-language-server") {
                    ("typescript-language-server", vec!["--stdio"])
                } else {
                    return None;
                }
            }
            _ => return None,
        };

        let mut child = Command::new(bin)
            .args(&args)
            .current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;

        let stdin = child.stdin.take()?;
        let stdout = child.stdout.take()?;
        let pending: Arc<Mutex<HashMap<i64, std::sync::mpsc::Sender<Value>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let pending_reader = Arc::clone(&pending);

        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut content_len: usize = 0;
                let mut header = String::new();
                loop {
                    header.clear();
                    match reader.read_line(&mut header) {
                        Ok(0) | Err(_) => return,
                        Ok(_) => {}
                    }
                    let h = header.trim();
                    if h.is_empty() {
                        break;
                    }
                    if let Some(v) = h.strip_prefix("Content-Length:") {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
                if content_len == 0 || content_len > 16 * 1024 * 1024 {
                    continue;
                }
                let mut body = vec![0u8; content_len];
                if reader.read_exact(&mut body).is_err() {
                    return;
                }
                if let Ok(msg) = serde_json::from_slice::<Value>(&body) {
                    if let Some(id) = msg.get("id").and_then(|v| v.as_i64()) {
                        if let Some(tx) = pending_reader.lock().ok().and_then(|mut m| m.remove(&id)) {
                            let _ = tx.send(msg);
                        }
                    }
                }
            }
        });

        let mut client = Self {
            _child: child,
            stdin,
            next_id: 1,
            pending,
            opened: HashMap::new(),
        };

        let root_uri = path_to_uri(root);
        let _ = client.request(
            "initialize",
            json!({
                "processId": std::process::id(),
                "rootUri": root_uri,
                "capabilities": {
                    "textDocument": {
                        "definition": { "linkSupport": true }
                    }
                }
            }),
        );
        client.notify("initialized", json!({}));
        Some(client)
    }

    fn write_msg(&mut self, msg: &Value) -> bool {
        let Ok(body) = serde_json::to_string(msg) else {
            return false;
        };
        let frame = format!("Content-Length: {}\r\n\r\n{}", body.len(), body);
        self.stdin.write_all(frame.as_bytes()).is_ok() && self.stdin.flush().is_ok()
    }

    fn notify(&mut self, method: &str, params: Value) {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        let _ = self.write_msg(&msg);
    }

    fn request(&mut self, method: &str, params: Value) -> Option<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let (tx, rx) = std::sync::mpsc::channel();
        self.pending.lock().ok()?.insert(id, tx);
        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        if !self.write_msg(&msg) {
            return None;
        }
        rx.recv_timeout(std::time::Duration::from_secs(3)).ok()
    }

    pub fn sync_doc(&mut self, path: &Path, lang_id: &str, text: &str) {
        let uri = path_to_uri(path);
        if let Some(ver) = self.opened.get_mut(path) {
            *ver += 1;
            let v = *ver;
            self.notify(
                "textDocument/didChange",
                json!({
                    "textDocument": { "uri": uri, "version": v },
                    "contentChanges": [{ "text": text }]
                }),
            );
        } else {
            self.opened.insert(path.to_path_buf(), 1);
            self.notify(
                "textDocument/didOpen",
                json!({
                    "textDocument": {
                        "uri": uri,
                        "languageId": lang_id,
                        "version": 1,
                        "text": text
                    }
                }),
            );
        }
    }

    pub fn goto_definition(&mut self, path: &Path, line0: usize, col0: usize) -> Option<Location> {
        let resp = self.request(
            "textDocument/definition",
            json!({
                "textDocument": { "uri": path_to_uri(path) },
                "position": { "line": line0, "character": col0 }
            }),
        )?;
        let res = resp.get("result")?;
        let loc = if let Some(arr) = res.as_array() {
            arr.first()?
        } else {
            res
        };
        let uri = loc
            .get("targetUri")
            .or_else(|| loc.get("uri"))
            .and_then(|s| s.as_str())?;
        let range = loc
            .get("targetSelectionRange")
            .or_else(|| loc.get("targetRange"))
            .or_else(|| loc.get("range"))?;
        let start = range.get("start")?;
        let line = start.get("line")?.as_u64()? as usize + 1;
        let col = start.get("character")?.as_u64()? as usize + 1;
        Some(Location {
            path: uri_to_path(uri)?,
            line,
            col,
        })
    }
}

fn which(bin: &str) -> bool {
    Command::new("sh")
        .args(["-c", &format!("command -v {bin} >/dev/null 2>&1")])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn path_to_uri(path: &Path) -> String {
    format!("file://{}", path.display())
}

fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let raw = uri.strip_prefix("file://")?;
    let mut out = Vec::with_capacity(raw.len());
    let b = raw.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(hex) = std::str::from_utf8(&b[i + 1..i + 3]) {
                if let Ok(v) = u8::from_str_radix(hex, 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(b[i]);
        i += 1;
    }
    Some(PathBuf::from(String::from_utf8_lossy(&out).into_owned()))
}
