//! Per-pane Unix domain socket IPC and lightweight state-directory helpers.

use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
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
    /// Start, open, or stop the built-in Live Server in this editor pane.
    ToggleLiveServer {
        #[serde(default)]
        path: Option<String>,
        #[serde(default)]
        stop_only: bool,
    },
    /// Open the read-only Git Diff viewer in the user's browser via Live Server.
    OpenBrowserDiff {
        #[serde(default)]
        file: Option<String>,
        #[serde(default)]
        base: Option<String>,
    },
    /// Open a new embedded integrated terminal tab inside this editor pane.
    NewTerminal,
    /// Toggle bottom stacked embedded terminal split inside this editor pane.
    ToggleSplitTerm,
    /// Notify editor pane whether the left sidebar is currently collapsed.
    SetSidebarCollapsed { collapsed: bool },
    /// Refresh integrated terminal tabs (legacy no-op for compatibility).
    RefreshTerms,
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

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn ensure_private_dir(dir: &Path) {
    let _ = fs::create_dir_all(dir);
    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
}

fn is_safe_owned_private_dir(dir: &Path, uid: u32) -> bool {
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return false;
    };
    !meta.file_type().is_symlink()
        && meta.is_dir()
        && meta.uid() == uid
        && (meta.mode() & 0o077) == 0
}

fn socket_dir() -> PathBuf {
    let preferred = state_dir().join("sock");
    // Keep Unix socket path safely under macOS 104-byte SUN_LEN limit.
    if preferred.to_string_lossy().len() <= 64 {
        ensure_private_dir(&preferred);
        return preferred;
    }
    let uid = unsafe { libc::geteuid() };
    let candidate = std::env::temp_dir().join(format!("rexbench-u{uid}"));
    ensure_private_dir(&candidate);
    if is_safe_owned_private_dir(&candidate, uid) {
        return candidate;
    }
    // Fallback if `/tmp/rexbench-u{uid}` was squatted by another user or symlinked.
    let fallback = std::env::temp_dir().join(format!("rexbench-u{uid}-{}", std::process::id()));
    ensure_private_dir(&fallback);
    fallback
}

/// Deterministic Unix socket path for any Rex pane (`block_id`), placed inside a `0o700`
/// user-private directory to prevent local multi-user squatting in `/tmp`.
pub fn pane_socket(block_id: &str) -> PathBuf {
    let mut h = DefaultHasher::new();
    block_id.hash(&mut h);
    let digest = h.finish();
    socket_dir().join(format!("rb-{digest:016x}.sock"))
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
    ensure_private_dir(&dir);
    let path = dir.join(name);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".{name}.{}.{seq}.tmp", std::process::id()));
    if fs::write(&tmp, content).is_ok() {
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
        let _ = fs::rename(&tmp, &path);
    } else {
        let _ = fs::remove_file(&tmp);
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

pub fn set_sidebar_collapsed(window_id: &str, collapsed: bool) {
    set_sidebar_collapsed_in(&state_dir(), window_id, collapsed);
}

pub fn is_sidebar_collapsed(window_id: &str) -> bool {
    is_sidebar_collapsed_in(&state_dir(), window_id)
}

fn set_sidebar_collapsed_in(base: &Path, window_id: &str, collapsed: bool) {
    if window_id.is_empty() {
        return;
    }
    let dir = base.join("sb_collapsed");
    let key = window_key(window_id);
    if collapsed {
        ensure_private_dir(&dir);
        let path = dir.join(&key);
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = dir.join(format!(".{key}.{}.{seq}.tmp", std::process::id()));
        if fs::write(&tmp, "1\n").is_ok() {
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
            let _ = fs::rename(&tmp, &path);
        } else {
            let _ = fs::remove_file(&tmp);
        }
    } else {
        let _ = fs::remove_file(dir.join(key));
    }
}

fn is_sidebar_collapsed_in(base: &Path, window_id: &str) -> bool {
    if window_id.is_empty() {
        return false;
    }
    fs::read_to_string(base.join("sb_collapsed").join(window_key(window_id)))
        .ok()
        .is_some_and(|s| s.trim() == "1")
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
        ensure_private_dir(&dir);
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = dir.join(format!(".settings.json.{}.{seq}.tmp", std::process::id()));
        if fs::write(&tmp, json).is_ok() {
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
            let _ = fs::rename(&tmp, dir.join("settings.json"));
        } else {
            let _ = fs::remove_file(&tmp);
        }
    }
}

const MAX_IPC_LINE_BYTES: u64 = 64 * 1024;

/// Start listening on a pane's Unix socket in a background thread.
/// Writes a single byte to `wake_fd` (if >= 0) whenever a message arrives so `poll()` wakes immediately.
pub fn spawn_socket_server(path: PathBuf, tx: Sender<IpcMsg>, wake_fd: Option<i32>) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent);
    }
    let _ = fs::remove_file(&path);
    let listener = UnixListener::bind(&path)?;
    let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));

    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut reader = BufReader::new(stream.take(MAX_IPC_LINE_BYTES));
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                if let Ok(msg) = serde_json::from_str::<IpcMsg>(line.trim()) {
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
                line.clear();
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

    #[test]
    fn test_sidebar_collapsed_state_roundtrip() {
        let base = std::env::temp_dir().join(format!("rexbench-sb-state-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let win = "test-win-collapse";
        set_sidebar_collapsed_in(&base, win, false);
        assert!(!is_sidebar_collapsed_in(&base, win));
        set_sidebar_collapsed_in(&base, win, true);
        assert!(is_sidebar_collapsed_in(&base, win));
        set_sidebar_collapsed_in(&base, win, false);
        assert!(!is_sidebar_collapsed_in(&base, win));
        let _ = fs::remove_dir_all(&base);

        let json = serde_json::to_string(&IpcMsg::SetSidebarCollapsed { collapsed: true }).unwrap();
        let parsed: IpcMsg = serde_json::from_str(&json).unwrap();
        assert!(matches!(parsed, IpcMsg::SetSidebarCollapsed { collapsed: true }));
    }
}
