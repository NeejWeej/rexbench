//! Lightweight LSP JSON-RPC client (Go to Definition) + instant symbol-definition fallback
//! + Python linter runner (`ruff` + `ty`).
//! Zero async runtime bloat: clean stdio threads on demand + background warmup.

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

#[derive(Debug, Clone)]
pub struct Diagnostic {
    pub line: usize, // 0-based
    pub is_error: bool,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Location {
    pub path: PathBuf,
    pub line: usize, // 1-based
    pub col: usize,  // 1-based
}

/// Resolve an executable, checking `<root>/.venv/bin` first (for Python venvs),
/// then `PATH`, then common user install dirs (`~/.cargo/bin`, `~/.local/bin`, Homebrew).
pub fn find_bin_in(root: Option<&Path>, name: &str) -> Option<PathBuf> {
    if let Some(r) = root {
        for sub in [".venv/bin", "venv/bin", "node_modules/.bin"] {
            let cand = r.join(sub).join(name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    find_bin(name)
}

/// Resolve an executable across `PATH` plus common user install dirs (`~/.cargo/bin`, `~/.local/bin`, Homebrew).
pub fn find_bin(name: &str) -> Option<PathBuf> {
    let p = Path::new(name);
    if p.is_absolute() && p.is_file() {
        return Some(p.to_path_buf());
    }
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let cand = dir.join(name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        for sub in [".cargo/bin", ".local/bin", ".local/share/mise/shims"] {
            let cand = Path::new(&home).join(sub).join(name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    for sys in ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"] {
        let cand = Path::new(sys).join(name);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

/// Resolve the LSP command `(display_label, executable, args)` for `ext`, checking
/// user overrides in `settings.json` (`lsp_servers`) first, then built-in defaults.
pub fn resolve_server_cmd(
    root: &Path,
    ext: &str,
    overrides: &HashMap<String, Vec<String>>,
) -> Option<(String, PathBuf, Vec<String>)> {
    if let Some(cmd) = overrides.get(ext).filter(|c| !c.is_empty()) {
        let bin = find_bin_in(Some(root), &cmd[0])?;
        let label = Path::new(&cmd[0])
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&cmd[0])
            .to_string();
        return Some((label, bin, cmd[1..].to_vec()));
    }
    let (label, bin, args): (&str, PathBuf, &[&str]) = match ext {
        "py" | "pyi" => {
            if let Some(p) = find_bin_in(Some(root), "ty") {
                ("ty", p, &["server"])
            } else if let Some(p) = find_bin_in(Some(root), "basedpyright-langserver") {
                ("basedpyright", p, &["--stdio"])
            } else if let Some(p) = find_bin_in(Some(root), "pyright-langserver") {
                ("pyright", p, &["--stdio"])
            } else if let Some(p) = find_bin_in(Some(root), "pylsp") {
                ("pylsp", p, &[])
            } else if let Some(p) = find_bin("uvx") {
                ("ty", p, &["--quiet", "ty", "server"])
            } else {
                return None;
            }
        }
        "rs" => ("rust-analyzer", find_bin("rust-analyzer")?, &[]),
        "go" => ("gopls", find_bin("gopls")?, &[]),
        "ts" | "tsx" | "js" | "jsx" => (
            "tsserver",
            find_bin_in(Some(root), "typescript-language-server")?,
            &["--stdio"],
        ),
        "c" | "h" | "cc" | "cpp" | "hpp" => ("clangd", find_bin("clangd")?, &[]),
        "lua" => ("lua-ls", find_bin("lua-language-server")?, &[]),
        "zig" => ("zls", find_bin("zls")?, &[]),
        _ => return None,
    };
    Some((
        label.to_string(),
        bin,
        args.iter().map(|s| (*s).to_string()).collect(),
    ))
}

/// Name of the LSP server binary available for `ext`, if any.
pub fn server_label_for(
    root: &Path,
    ext: &str,
    overrides: &HashMap<String, Vec<String>>,
) -> Option<String> {
    resolve_server_cmd(root, ext, overrides).map(|(l, _, _)| l)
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
        if let Some(out) = run_pytool(tool, &args, path.parent()) {
            for line in out.lines() {
                if let Some(d) = parse_concise_diag(line, tool) {
                    diags.push(d);
                }
            }
        }
    }
    diags
}

fn run_pytool(tool: &str, args: &[&str], root: Option<&Path>) -> Option<String> {
    if let Some(bin) = find_bin_in(root, tool) {
        if let Ok(out) = Command::new(bin)
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        {
            return Some(String::from_utf8_lossy(&out.stdout).into_owned());
        }
    }
    let uvx = find_bin("uvx")?;
    let mut uv_args = vec!["--quiet", tool];
    uv_args.extend_from_slice(args);
    let out = Command::new(uvx)
        .args(&uv_args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn parse_concise_diag(line: &str, tool: &str) -> Option<Diagnostic> {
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

/// Minimal stdio JSON-RPC client for Go to Definition.
pub struct LspClient {
    pub label: String,
    _child: Child,
    stdin: Arc<Mutex<ChildStdin>>,
    next_id: i64,
    pending: Arc<Mutex<HashMap<i64, std::sync::mpsc::Sender<Value>>>>,
    opened: HashMap<PathBuf, i64>,
}

impl LspClient {
    pub fn start_for(
        root: &Path,
        ext: &str,
        overrides: &HashMap<String, Vec<String>>,
    ) -> Option<Self> {
        let (label, bin, args) = resolve_server_cmd(root, ext, overrides)?;

        let mut child = Command::new(bin)
            .args(&args)
            .current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;

        let stdin = Arc::new(Mutex::new(child.stdin.take()?));
        let stdout = child.stdout.take()?;
        let pending: Arc<Mutex<HashMap<i64, std::sync::mpsc::Sender<Value>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let pending_reader = Arc::clone(&pending);
        let stdin_reader = Arc::clone(&stdin);

        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut content_len: usize = 0;
                let mut header = String::new();
                loop {
                    header.clear();
                    match reader.read_line(&mut header) {
                        Ok(0) | Err(_) => {
                            if let Ok(mut m) = pending_reader.lock() {
                                m.clear();
                            }
                            return;
                        }
                        Ok(_) => {}
                    }
                    let h = header.trim();
                    if h.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = h.split_once(':') {
                        if k.trim().eq_ignore_ascii_case("content-length") {
                            content_len = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
                if content_len == 0 || content_len > 16 * 1024 * 1024 {
                    continue;
                }
                let mut body = vec![0u8; content_len];
                if reader.read_exact(&mut body).is_err() {
                    if let Ok(mut m) = pending_reader.lock() {
                        m.clear();
                    }
                    return;
                }
                if let Ok(msg) = serde_json::from_slice::<Value>(&body) {
                    let has_method = msg.get("method").is_some();
                    let has_id = msg.get("id").is_some();
                    if has_method && has_id {
                        // Reply to server-initiated requests (e.g. rust-analyzer's registerCapability /
                        // workDoneProgress/create / workspace/configuration) so the server never stalls!
                        let reply = json!({
                            "jsonrpc": "2.0",
                            "id": msg["id"],
                            "result": Value::Null,
                        });
                        if let Ok(s) = serde_json::to_string(&reply) {
                            let frame = format!("Content-Length: {}\r\n\r\n{}", s.len(), s);
                            if let Ok(mut w) = stdin_reader.lock() {
                                let _ = w.write_all(frame.as_bytes());
                                let _ = w.flush();
                            }
                        }
                    } else if let Some(id) = msg.get("id").and_then(|v| v.as_i64()) {
                        if let Some(tx) = pending_reader.lock().ok().and_then(|mut m| m.remove(&id)) {
                            let _ = tx.send(msg);
                        }
                    }
                }
            }
        });

        let mut client = Self {
            label,
            _child: child,
            stdin,
            next_id: 1,
            pending,
            opened: HashMap::new(),
        };

        let root_uri = path_to_uri(root);
        let root_name = root
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("workspace");
        let _ = client.request(
            "initialize",
            json!({
                "processId": std::process::id(),
                "rootUri": root_uri,
                "workspaceFolders": [{ "uri": root_uri, "name": root_name }],
                "capabilities": {
                    "workspace": { "workspaceFolders": true },
                    "textDocument": {
                        "definition": { "linkSupport": true }
                    }
                }
            }),
            Duration::from_secs(15),
        )?;
        client.notify("initialized", json!({}));
        Some(client)
    }

    fn write_msg(&mut self, msg: &Value) -> bool {
        let Ok(body) = serde_json::to_string(msg) else {
            return false;
        };
        let frame = format!("Content-Length: {}\r\n\r\n{}", body.len(), body);
        let Ok(mut w) = self.stdin.lock() else {
            return false;
        };
        w.write_all(frame.as_bytes()).is_ok() && w.flush().is_ok()
    }

    fn notify(&mut self, method: &str, params: Value) {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        let _ = self.write_msg(&msg);
    }

    fn request(&mut self, method: &str, params: Value, timeout: Duration) -> Option<Value> {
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
        rx.recv_timeout(timeout).ok()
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
            Duration::from_secs(3),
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

/// Extract identifier word under `col0` in `line`.
pub fn word_at_col(line: &str, col0: usize) -> Option<String> {
    let chars: Vec<char> = line.chars().collect();
    if chars.is_empty() {
        return None;
    }
    let is_id = |c: char| c.is_alphanumeric() || c == '_';
    let mut i = col0.min(chars.len().saturating_sub(1));
    if !is_id(chars[i]) {
        if i > 0 && is_id(chars[i - 1]) {
            i -= 1;
        } else {
            return None;
        }
    }
    let mut start = i;
    while start > 0 && is_id(chars[start - 1]) {
        start -= 1;
    }
    let mut end = i + 1;
    while end < chars.len() && is_id(chars[end]) {
        end += 1;
    }
    let w: String = chars[start..end].iter().collect();
    if w.len() >= 2 && !w.chars().all(|c| c.is_ascii_digit()) {
        Some(w)
    } else {
        None
    }
}

/// Fast project-wide symbol-definition fallback (used while an LSP is still indexing,
/// or for languages without an installed language server).
pub fn find_symbol_definition(
    root: &Path,
    cur_file: &Path,
    cur_line0: usize,
    symbol: &str,
) -> Option<Location> {
    if symbol.is_empty() {
        return None;
    }
    // Regex matching common declarations across Rust, Python, JS/TS, Go, Lua, C/C++, Java/Kotlin
    let escaped: String = symbol
        .chars()
        .map(|c| {
            if matches!(c, '.' | '+' | '*' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '^' | '$' | '|' | '\\') {
                format!("\\{c}")
            } else {
                c.to_string()
            }
        })
        .collect();
    let pattern = format!(
        r"(^|\s)(pub(\([^)]*\))?\s+)?(async\s+|unsafe\s+|const\s+|export\s+|default\s+|local\s+|static\s+|abstract\s+)*(fn|struct|enum|trait|type|mod|const|static|macro_rules!|def|class|function|interface|func)\s+{escaped}\b"
    );

    // 1. Check current file first (instant)
    if let Ok(text) = fs::read_to_string(cur_file) {
        if let Some(loc) = scan_text_for_def(&text, cur_file, cur_line0, symbol) {
            return Some(loc);
        }
    }

    // 2. Project-wide `rg` search (prefer same file extension, skip docs/markdown)
    if let Some(rg) = find_bin("rg") {
        let mut rg_args: Vec<String> = vec![
            "--line-number".into(),
            "--column".into(),
            "--no-heading".into(),
            "--color=never".into(),
            "--max-count=10".into(),
            "--glob".into(),
            "!.git".into(),
            "--glob".into(),
            "!target".into(),
            "--glob".into(),
            "!node_modules".into(),
            "--glob".into(),
            "!*.md".into(),
            "--glob".into(),
            "!*.txt".into(),
        ];
        if let Some(ext) = cur_file.extension().and_then(|s| s.to_str()) {
            rg_args.push("--glob".into());
            rg_args.push(format!("*.{ext}"));
        }
        rg_args.push("-e".into());
        rg_args.push(pattern.clone());
        if let Ok(out) = Command::new(rg)
            .args(&rg_args)
            .current_dir(root)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        {
            let stdout = String::from_utf8_lossy(&out.stdout);
            for line in stdout.lines() {
                let mut parts = line.splitn(4, ':');
                if let (Some(f), Some(ln), Some(c), Some(_)) =
                    (parts.next(), parts.next(), parts.next(), parts.next())
                {
                    if let (Ok(lnum), Ok(cnum)) = (ln.parse::<usize>(), c.parse::<usize>()) {
                        let abs = fs::canonicalize(root.join(f)).unwrap_or_else(|_| root.join(f));
                        if abs == cur_file && lnum == cur_line0 + 1 {
                            continue;
                        }
                        return Some(Location {
                            path: abs,
                            line: lnum,
                            col: cnum,
                        });
                    }
                }
            }
        }
    }

    // 3. Pure-Rust recursive fallback when `rg` is not installed (or found no hit)
    let want_ext = cur_file.extension().and_then(|s| s.to_str());
    let cur_canon = fs::canonicalize(cur_file).unwrap_or_else(|_| cur_file.to_path_buf());
    let mut visited = 0usize;
    walk_for_def(root, &cur_canon, cur_line0, want_ext, symbol, &mut visited)
}

fn walk_for_def(
    dir: &Path,
    cur_canon: &Path,
    cur_line0: usize,
    want_ext: Option<&str>,
    symbol: &str,
    visited: &mut usize,
) -> Option<Location> {
    if *visited > 2000 {
        return None;
    }
    let Ok(rd) = fs::read_dir(dir) else {
        return None;
    };
    let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    entries.sort();
    for path in entries {
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if matches!(
            name,
            ".git" | "target" | "node_modules" | ".venv" | "venv" | "__pycache__" | "dist" | "build"
        ) {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            if let Some(loc) = walk_for_def(&path, cur_canon, cur_line0, want_ext, symbol, visited) {
                return Some(loc);
            }
            continue;
        }
        if !meta.is_file() || meta.len() > 512 * 1024 {
            continue;
        }
        let ext = path.extension().and_then(|s| s.to_str());
        if matches!(ext, Some("md" | "txt" | "lock" | "svg" | "png" | "jpg")) {
            continue;
        }
        if let Some(we) = want_ext {
            if ext != Some(we) {
                continue;
            }
        }
        *visited += 1;
        let abs = fs::canonicalize(&path).unwrap_or(path);
        let skip = if abs == cur_canon { cur_line0 } else { usize::MAX };
        if let Ok(text) = fs::read_to_string(&abs) {
            if let Some(loc) = scan_text_for_def(&text, &abs, skip, symbol) {
                return Some(loc);
            }
        }
    }
    None
}

fn scan_text_for_def(text: &str, file: &Path, skip_line0: usize, sym: &str) -> Option<Location> {
    let keywords = [
        "fn ", "struct ", "enum ", "trait ", "type ", "mod ", "const ", "static ",
        "def ", "class ", "function ", "interface ", "func ", "macro_rules! ",
    ];
    for (idx, line) in text.lines().enumerate() {
        if idx == skip_line0 {
            continue;
        }
        let trimmed = line.trim_start();
        if trimmed.starts_with("//") || trimmed.starts_with('#') || trimmed.starts_with("--") {
            continue;
        }
        for kw in keywords {
            let needle = format!("{kw}{sym}");
            if let Some(pos) = line.find(&needle) {
                let after = pos + needle.len();
                let ok_end = line[after..]
                    .chars()
                    .next()
                    .is_none_or(|c| !(c.is_alphanumeric() || c == '_'));
                let ok_start = pos == 0
                    || line[..pos]
                        .chars()
                        .next_back()
                        .is_none_or(|c| !(c.is_alphanumeric() || c == '_'));
                if ok_start && ok_end {
                    let col = line[..pos + kw.len()].chars().count() + 1;
                    return Some(Location {
                        path: file.to_path_buf(),
                        line: idx + 1,
                        col,
                    });
                }
            }
        }
    }
    None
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_word_at_col_and_symbol_fallback() {
        assert_eq!(word_at_col("    self.goto_definition();", 12).as_deref(), Some("goto_definition"));
        assert_eq!(word_at_col("let x = Foo::new();", 9).as_deref(), Some("Foo"));
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let main_rs = root.join("src/main.rs");
        let loc = find_symbol_definition(root, &main_rs, 0, "run_editor")
            .expect("expected fallback definition for run_editor");
        assert!(loc.path.ends_with("src/editor.rs"), "got {:?}", loc.path);
        assert!(loc.line > 100);

        // Verify extensible custom `lsp_servers` overrides
        let mut overrides = HashMap::new();
        overrides.insert("custom".to_string(), vec!["sh".to_string(), "-c".to_string()]);
        let (lbl, bin, args) = resolve_server_cmd(root, "custom", &overrides)
            .expect("expected custom LSP override to resolve");
        assert_eq!(lbl, "sh");
        assert!(bin.is_file());
        assert_eq!(args, vec!["-c"]);
    }
}
