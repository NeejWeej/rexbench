//! Per-pane Unix domain socket IPC and lightweight state-directory helpers.

use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum IpcMsg {
    /// Open a file in an editor pane (reusing tab if already open).
    Open {
        path: String,
        #[serde(default)]
        line: Option<usize>,
        #[serde(default)]
        col: Option<usize>,
        #[serde(default)]
        mode: Option<String>, // "edit" | "diff" | "preview"
        #[serde(default)]
        diff_base: Option<String>,
        #[serde(default)]
        focus: bool,
    },
    /// Reload a file from disk (e.g. after File History restore).
    Reload { path: Option<String> },
    /// Go to definition under cursor in this editor pane.
    GoToDef,
    /// Navigate back in the jump stack.
    GoBack,
    /// Pop current tab out into a new side-by-side editor pane.
    PopOut,
    /// Reveal a file in the sidebar tree.
    Reveal { path: String },
    /// Refresh sidebar (git status / missing panes / focus).
    Refresh,
    /// Notify sidebar of active editor file or missing pane state.
    Notify {
        #[serde(default)]
        active_file: Option<String>,
        #[serde(default)]
        missing_term: Option<bool>,
    },
    /// Set the Git comparison ref (commit SHA or branch name, or None for HEAD) in the sidebar.
    SetCompareRef {
        #[serde(default)]
        git_ref: Option<String>,
        #[serde(default)]
        label: Option<String>,
    },
    /// Notify editor/sidebar that a workspace has been trusted.
    TrustWorkspace { path: String },
    /// Lightweight liveness check.
    Ping,
}

pub fn state_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("REXBENCH_STATE") {
        if !dir.is_empty() {
            return PathBuf::from(dir);
        }
    }
    let base = std::env::var("XDG_STATE_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
            PathBuf::from(home).join(".local/state")
        });
    base.join("rexbench")
}

/// Deterministic Unix socket path for any Rex pane (`block_id`).
pub fn pane_socket(block_id: &str) -> PathBuf {
    let mut h = DefaultHasher::new();
    block_id.hash(&mut h);
    let digest = h.finish();
    std::env::temp_dir().join(format!("rexbench-{digest:016x}.sock"))
}

pub fn window_key(window_id: &str) -> String {
    window_id
        .rsplit(':')
        .next()
        .unwrap_or(window_id)
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect()
}

pub fn write_state_file(subdir: &str, name: &str, content: &str) {
    let dir = state_dir().join(subdir);
    let _ = fs::create_dir_all(&dir);
    let path = dir.join(name);
    let tmp = dir.join(format!(".{name}.tmp"));
    if fs::write(&tmp, content).is_ok() {
        let _ = fs::rename(&tmp, &path);
    }
}

pub fn read_state_file(subdir: &str, name: &str) -> Option<String> {
    fs::read_to_string(state_dir().join(subdir).join(name))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub fn save_tab_root(window_id: &str, root: &Path) {
    write_state_file("root", &window_key(window_id), &format!("{}\n", root.display()));
}

pub fn load_tab_root(window_id: &str) -> Option<PathBuf> {
    read_state_file("root", &window_key(window_id))
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
}

pub fn save_focused_editor(window_id: &str, block_id: &str) {
    write_state_file("focus", &window_key(window_id), &format!("{block_id}\n"));
}

pub fn load_focused_editor(window_id: &str) -> Option<String> {
    read_state_file("focus", &window_key(window_id))
}

pub fn save_current_file(block_id: &str, path: &Path) {
    write_state_file("current", &window_key(block_id), &format!("{}\n", path.display()));
}

pub fn load_current_file(block_id: &str) -> Option<PathBuf> {
    read_state_file("current", &window_key(block_id)).map(PathBuf::from)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default = "default_true")]
    pub show_ignored: bool,
    #[serde(default = "default_true")]
    pub follow_file: bool,
    #[serde(default = "default_true")]
    pub autosave: bool,
    #[serde(default)]
    pub soft_wrap: bool,
    #[serde(default)]
    pub trusted_workspaces: Vec<String>,
    /// Optional custom LSP server commands keyed by file extension (e.g. `{"zig": ["zls"]}`).
    #[serde(default)]
    pub lsp_servers: HashMap<String, Vec<String>>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            show_ignored: true,
            follow_file: true,
            autosave: true,
            soft_wrap: false,
            trusted_workspaces: Vec::new(),
            lsp_servers: HashMap::new(),
        }
    }
}

impl Settings {
    pub fn is_workspace_trusted(&self, root: &Path) -> bool {
        let canon = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        self.trusted_workspaces.iter().any(|t| {
            let tp = Path::new(t);
            canon == tp || canon.starts_with(tp)
        })
    }

    pub fn trust_workspace(&mut self, root: &Path) {
        let canon = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let s = canon.display().to_string();
        if !self.trusted_workspaces.contains(&s) {
            self.trusted_workspaces.push(s);
            save_settings(self);
        }
    }
}

fn default_true() -> bool {
    true
}

pub fn load_settings() -> Settings {
    let path = state_dir().join("settings.json");
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn save_settings(s: &Settings) {
    if let Ok(json) = serde_json::to_string_pretty(s) {
        let dir = state_dir();
        let _ = fs::create_dir_all(&dir);
        let tmp = dir.join(".settings.json.tmp");
        if fs::write(&tmp, json).is_ok() {
            let _ = fs::rename(&tmp, dir.join("settings.json"));
        }
    }
}

/// Start listening on a pane's Unix socket in a background thread.
/// Writes a single byte to `wake_fd` (if >= 0) whenever a message arrives so `poll()` wakes immediately.
pub fn spawn_socket_server(path: PathBuf, tx: Sender<IpcMsg>, wake_fd: Option<i32>) -> io::Result<()> {
    let _ = fs::remove_file(&path);
    let listener = UnixListener::bind(&path)?;
    let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));

    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let reader = BufReader::new(stream);
            for line in reader.lines().map_while(Result::ok) {
                if let Ok(msg) = serde_json::from_str::<IpcMsg>(&line) {
                    if tx.send(msg).is_err() {
                        return;
                    }
                    if let Some(fd) = wake_fd {
                        unsafe {
                            let b = 1u8;
                            libc::write(fd, &b as *const u8 as *const libc::c_void, 1);
                        }
                    }
                }
            }
        }
    });
    Ok(())
}

/// Send one JSON IPC message to a pane socket.
pub fn send_msg(path: &Path, msg: &IpcMsg) -> bool {
    let Ok(mut stream) = UnixStream::connect(path) else {
        return false;
    };
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let Ok(mut line) = serde_json::to_string(msg) else {
        return false;
    };
    line.push('\n');
    stream.write_all(line.as_bytes()).is_ok()
}

/// Retry sending an IPC message up to `timeout` (useful right after spawning a pane).
pub fn send_msg_wait(path: &Path, msg: &IpcMsg, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while !send_msg(path, msg) {
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(60));
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn test_settings_defaults() {
        let s = Settings::default();
        assert!(s.autosave);
        assert!(s.follow_file);
        assert!(s.show_ignored);
        assert!(!s.soft_wrap);
    }

    #[test]
    fn test_unix_socket_roundtrip() {
        let sock = std::env::temp_dir().join(format!("rexbench-test-{}.sock", std::process::id()));
        let (tx, rx) = mpsc::channel();
        spawn_socket_server(sock.clone(), tx, None).unwrap();
        let ok = send_msg_wait(
            &sock,
            &IpcMsg::Open {
                path: "/tmp/demo.rs".into(),
                line: Some(42),
                col: Some(3),
                mode: None,
                diff_base: None,
                focus: true,
            },
            Duration::from_secs(2),
        );
        assert!(ok);
        let got = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        match got {
            IpcMsg::Open { path, line, col, .. } => {
                assert_eq!(path, "/tmp/demo.rs");
                assert_eq!(line, Some(42));
                assert_eq!(col, Some(3));
            }
            other => panic!("unexpected: {other:?}"),
        }
        let _ = fs::remove_file(&sock);
    }
}
