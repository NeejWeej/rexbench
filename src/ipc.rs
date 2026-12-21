//! Per-pane Unix domain socket IPC and lightweight state-directory helpers.

use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DropZone {
    TopTabs,
    BottomSplit,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferDocPayload {
    pub path: String,
    pub text: String,
    pub dirty: bool,
    pub read_only: bool,
    pub row: usize,
    pub col: usize,
    pub scroll_y: usize,
    pub scroll_x: usize,
    pub mode: String, // "edit" | "diff" | "preview" | "image" | "binary"
    #[serde(default)]
    pub diff_base: Option<String>,
    #[serde(default)]
    pub crlf: bool,
    #[serde(default)]
    pub final_nl: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferTermPayload {
    pub label: String,
    pub child_pid: i32,
    pub snapshot: crate::vterm::VTermSnapshot,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalTermInfo {
    pub block_id: String,
    pub name: String,
    /// `"docked"` | `"floating"` | `"minimized"`
    pub placement: String,
    /// `"blocked"` | `"working"` | `"error"` | `"done"` | `"idle"`
    pub status: String,
    #[serde(default)]
    pub layer_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackSpotPayload {
    pub block_id: String,
    pub path: String,
    pub line: usize,
    pub col: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenTabEntry {
    pub path: String,
    /// `"edit"` | `"preview"` | `"diff"` | `"image"` | `"binary"`
    pub mode: String,
    pub active: bool,
}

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
        anchor: Option<String>,
        #[serde(default)]
        back_spot: Option<BackSpotPayload>,
        #[serde(default)]
        focus: bool,
    },
    /// Reload a file from disk (e.g. after File History restore or sibling save).
    Reload { path: Option<String> },
    /// Go to definition under cursor in this editor pane.
    GoToDef,
    /// Navigate back in the jump stack.
    GoBack,
    /// Pop current tab out into a new side-by-side editor pane.
    PopOut,
    /// Open a duplicate view of the active file in a new split pane (`"horizontal"` | `"vertical"`).
    DuplicateSplit {
        #[serde(default = "default_horizontal")]
        direction: String,
    },
    /// Sync the tab's placed `rb-editor` block IDs from guard into each editor pane.
    SyncEditors {
        #[serde(default)]
        editor_ids: Vec<String>,
    },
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
    /// Sync wrapped external terminal (`rb-term`) state & live OSC 7501 status into `rb-editor`.
    SyncExternalTerms {
        #[serde(default)]
        terms: Vec<ExternalTermInfo>,
    },
    /// Broadcast by a source `rb-editor` pane to light up drop zones on sibling `rb-editor` panes.
    MoveOffer {
        source_block: String,
        tab_count: usize,
        single_label: String,
        all_tabs: bool,
        #[serde(default = "default_true")]
        whole_pane: bool,
        term_count: usize,
    },
    /// Clear active cross-pane drop zones / cancel pending move.
    MoveCancel { source_block: String },
    /// Sent by a target `rb-editor` pane back to the source when user clicks a drop zone.
    MoveAccept {
        target_block: String,
        zone: DropZone,
    },
    /// Transfer file tabs and live embedded terminals (PTY FDs via `SCM_RIGHTS`) into this pane.
    TransferTabs {
        source_block: String,
        zone: DropZone,
        #[serde(default)]
        docs: Vec<TransferDocPayload>,
        #[serde(default)]
        terms: Vec<TransferTermPayload>,
        #[serde(default)]
        focus: bool,
        #[serde(default)]
        close_source: bool,
    },
    /// Smart-survivor reverse merge: target sends its own tabs into source (which keeps its live
    /// terminals in place so `$REX_BLOCK` stays live) and then closes target.
    SmartMergeFromTarget {
        target_block: String,
        zone: DropZone,
        #[serde(default)]
        docs: Vec<TransferDocPayload>,
        #[serde(default)]
        terms: Vec<TransferTermPayload>,
        #[serde(default)]
        active_doc_idx: Option<usize>,
        #[serde(default)]
        active_term_idx: Option<usize>,
    },
    /// Ask this `rb-editor` pane to exit cleanly after all its tabs have been safely transferred.
    ClosePane,
    /// Open or focus the interactive `⚙ Settings` tab inside this editor pane.
    OpenSettings,
    /// Notify sibling editor/sidebar panes that `settings.json` was updated.
    SettingsChanged,
    /// Refresh integrated terminal tabs (legacy no-op for compatibility).
    RefreshTerms,
    /// Lightweight liveness check.
    Ping,
}

#[cfg(test)]
pub static TEST_STATE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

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
    let uid = unsafe { libc::geteuid() };
    let preferred = state_dir().join("sock");
    // Keep Unix socket path safely under macOS 104-byte SUN_LEN limit.
    if preferred.to_string_lossy().len() <= 64 {
        ensure_private_dir(&preferred);
        if is_safe_owned_private_dir(&preferred, uid) {
            return preferred;
        }
    }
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

pub fn save_open_tabs(block_id: &str, entries: &[OpenTabEntry]) {
    save_open_tabs_in(&state_dir(), block_id, entries);
}

pub fn clear_open_tabs(block_id: &str) {
    clear_open_tabs_in(&state_dir(), block_id);
}

fn save_open_tabs_in(base: &Path, block_id: &str, entries: &[OpenTabEntry]) {
    if block_id.is_empty() {
        return;
    }
    let dir = base.join("open_tabs");
    ensure_private_dir(&dir);
    let key = window_key(block_id);
    let path = dir.join(&key);
    let Ok(body) = serde_json::to_string(entries) else {
        return;
    };
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".{key}.{}.{seq}.tmp", std::process::id()));
    if fs::write(&tmp, body).is_ok() {
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
        let _ = fs::rename(&tmp, &path);
    } else {
        let _ = fs::remove_file(&tmp);
    }
}

fn clear_open_tabs_in(base: &Path, block_id: &str) {
    if block_id.is_empty() {
        return;
    }
    let _ = fs::remove_file(base.join("open_tabs").join(window_key(block_id)));
}

fn load_open_tabs_in(base: &Path, block_id: &str) -> Vec<OpenTabEntry> {
    if block_id.is_empty() {
        return Vec::new();
    }
    fs::read_to_string(base.join("open_tabs").join(window_key(block_id)))
        .ok()
        .and_then(|s| serde_json::from_str::<Vec<OpenTabEntry>>(&s).ok())
        .unwrap_or_default()
}

pub fn save_window_editors(window_id: &str, editor_ids: &[String]) {
    save_window_editors_in(&state_dir(), window_id, editor_ids);
}

pub fn load_window_editors(window_id: &str) -> Vec<String> {
    load_window_editors_in(&state_dir(), window_id)
}

pub fn clear_window_editors(window_id: &str) {
    clear_window_editors_in(&state_dir(), window_id);
}

pub fn register_window_editor(window_id: &str, block_id: &str) {
    register_window_editor_in(&state_dir(), window_id, block_id);
}

pub fn unregister_window_editor(window_id: &str, block_id: &str) {
    unregister_window_editor_in(&state_dir(), window_id, block_id);
}

fn save_window_editors_in(base: &Path, window_id: &str, editor_ids: &[String]) {
    if window_id.is_empty() {
        return;
    }
    let dir = base.join("editors");
    ensure_private_dir(&dir);
    let key = window_key(window_id);
    let path = dir.join(&key);
    let mut body = String::new();
    for id in editor_ids {
        if !id.is_empty() {
            body.push_str(id);
            body.push('\n');
        }
    }
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".{key}.{}.{seq}.tmp", std::process::id()));
    if fs::write(&tmp, body).is_ok() {
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
        let _ = fs::rename(&tmp, &path);
    } else {
        let _ = fs::remove_file(&tmp);
    }
}

fn load_window_editors_in(base: &Path, window_id: &str) -> Vec<String> {
    if window_id.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    if let Ok(raw) = fs::read_to_string(base.join("editors").join(window_key(window_id))) {
        for line in raw.lines() {
            let s = line.trim();
            if !s.is_empty() && !out.iter().any(|e| e == s) {
                out.push(s.to_string());
            }
        }
    }
    out
}

fn clear_window_editors_in(base: &Path, window_id: &str) {
    if window_id.is_empty() {
        return;
    }
    let _ = fs::remove_file(base.join("editors").join(window_key(window_id)));
}

fn register_window_editor_in(base: &Path, window_id: &str, block_id: &str) {
    if window_id.is_empty() || block_id.is_empty() {
        return;
    }
    let mut ids = load_window_editors_in(base, window_id);
    if !ids.iter().any(|id| id == block_id) {
        ids.push(block_id.to_string());
        ids.sort();
        save_window_editors_in(base, window_id, &ids);
    }
}

fn unregister_window_editor_in(base: &Path, window_id: &str, block_id: &str) {
    if window_id.is_empty() || block_id.is_empty() {
        return;
    }
    let mut ids = load_window_editors_in(base, window_id);
    let before = ids.len();
    ids.retain(|id| id != block_id);
    if ids.len() != before {
        if ids.is_empty() {
            clear_window_editors_in(base, window_id);
        } else {
            save_window_editors_in(base, window_id, &ids);
        }
    }
}

/// Rank candidate editor panes that already have `canon_path` open, ordered best-first:
/// mode match (+4) > active/visible tab (+2) > currently focused pane (+1).
pub fn rank_panes_with_open_file(
    editors: &[String],
    exclude_block: Option<&str>,
    canon_path: &Path,
    preferred_mode: Option<&str>,
    focused_block: Option<&str>,
) -> Vec<String> {
    rank_panes_with_open_file_in(
        &state_dir(),
        editors,
        exclude_block,
        canon_path,
        preferred_mode,
        focused_block,
    )
}

fn rank_panes_with_open_file_in(
    base: &Path,
    editors: &[String],
    exclude_block: Option<&str>,
    canon_path: &Path,
    preferred_mode: Option<&str>,
    focused_block: Option<&str>,
) -> Vec<String> {
    let mut scored: Vec<(u8, usize, String)> = Vec::new();
    for (idx, blk) in editors.iter().enumerate() {
        if exclude_block == Some(blk.as_str()) {
            continue;
        }
        let entries = load_open_tabs_in(base, blk);
        let Some(entry) = entries.iter().find(|e| Path::new(&e.path) == canon_path) else {
            continue;
        };
        let mut score: u8 = 0;
        if preferred_mode.is_some_and(|m| entry.mode == m) {
            score += 4;
        }
        if entry.active {
            score += 2;
        }
        if focused_block == Some(blk.as_str()) {
            score += 1;
        }
        scored.push((score, idx, blk.clone()));
    }
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored.into_iter().map(|(_, _, blk)| blk).collect()
}

/// Return all sibling editor panes (excluding `exclude_block`) that have `canon_path` open.
pub fn find_sibling_panes_with_file(
    editors: &[String],
    exclude_block: &str,
    canon_path: &Path,
) -> Vec<String> {
    rank_panes_with_open_file_in(
        &state_dir(),
        editors,
        Some(exclude_block),
        canon_path,
        None,
        None,
    )
}

/// Preferred mode hint for routing an open of `canon_path` across panes.
pub fn preferred_open_mode(canon_path: &Path, explicit_mode: Option<&str>) -> Option<&'static str> {
    match explicit_mode {
        Some("edit") => Some("edit"),
        Some("diff") => Some("diff"),
        Some("preview") => Some("preview"),
        _ => {
            let ext = canon_path
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if matches!(ext.as_str(), "md" | "markdown" | "mdx" | "mmd" | "mermaid") {
                Some("preview")
            } else {
                None
            }
        }
    }
}

/// Return ordered candidate `rb-editor` block IDs for opening `canon_path` in `window_id`.
/// When `reuse_open_tab` is enabled in `Settings`, panes that already hold `canon_path` come first.
pub fn open_target_candidates(
    window_id: &str,
    canon_path: &Path,
    explicit_mode: Option<&str>,
    editors_override: Option<&[String]>,
) -> Vec<String> {
    let focused = load_focused_editor(window_id);
    let mut editors: Vec<String> = match editors_override {
        Some(list) => list.to_vec(),
        None => load_window_editors(window_id),
    };
    if let Some(ref f) = focused {
        if !editors.iter().any(|e| e == f) {
            editors.push(f.clone());
        }
    }
    let mut out = Vec::new();
    if load_settings().reuse_open_tab && !editors.is_empty() {
        let pref = preferred_open_mode(canon_path, explicit_mode);
        for blk in rank_panes_with_open_file(
            &editors,
            None,
            canon_path,
            pref,
            focused.as_deref(),
        ) {
            if !out.contains(&blk) {
                out.push(blk);
            }
        }
    }
    if let Some(f) = focused {
        if editors.contains(&f) && !out.contains(&f) {
            out.push(f);
        }
    }
    for blk in editors {
        if !out.contains(&blk) {
            out.push(blk);
        }
    }
    out
}

pub fn set_sidebar_collapsed(window_id: &str, collapsed: bool) {
    set_sidebar_collapsed_in(&state_dir(), window_id, collapsed);
}

pub fn is_sidebar_collapsed(window_id: &str) -> bool {
    is_sidebar_collapsed_in(&state_dir(), window_id)
}

pub fn save_sidebar_ratio(window_id: &str, ratio: f64) {
    save_sidebar_ratio_in(&state_dir(), window_id, ratio);
}

pub fn load_sidebar_ratio(window_id: &str) -> Option<f64> {
    load_sidebar_ratio_in(&state_dir(), window_id)
}

pub fn clear_sidebar_ratio(window_id: &str) {
    clear_sidebar_ratio_in(&state_dir(), window_id);
}

fn save_sidebar_ratio_in(base: &Path, window_id: &str, ratio: f64) {
    if window_id.is_empty() || !ratio.is_finite() {
        return;
    }
    let clamped = ratio.clamp(0.10, 0.60);
    let dir = base.join("sb_ratio");
    ensure_private_dir(&dir);
    let body = format!("{clamped:.4}\n");
    for key in [window_key(window_id), "default".to_string()] {
        let path = dir.join(&key);
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = dir.join(format!(".{key}.{}.{seq}.tmp", std::process::id()));
        if fs::write(&tmp, &body).is_ok() {
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
            let _ = fs::rename(&tmp, &path);
        } else {
            let _ = fs::remove_file(&tmp);
        }
    }
}

fn load_sidebar_ratio_in(base: &Path, window_id: &str) -> Option<f64> {
    let dir = base.join("sb_ratio");
    let read_key = |key: &str| -> Option<f64> {
        fs::read_to_string(dir.join(key))
            .ok()
            .and_then(|s| s.trim().parse::<f64>().ok())
            .filter(|r| r.is_finite())
            .map(|r| r.clamp(0.10, 0.60))
    };
    if !window_id.is_empty() {
        if let Some(r) = read_key(&window_key(window_id)) {
            return Some(r);
        }
    }
    read_key("default")
}

fn clear_sidebar_ratio_in(base: &Path, window_id: &str) {
    if window_id.is_empty() {
        return;
    }
    let _ = fs::remove_file(base.join("sb_ratio").join(window_key(window_id)));
}

pub fn save_block_orig_label(block_id: &str, label: &str) {
    save_block_orig_label_in(&state_dir(), block_id, label);
}

pub fn take_block_orig_label(block_id: &str) -> Option<String> {
    take_block_orig_label_in(&state_dir(), block_id)
}

fn save_block_orig_label_in(base: &Path, block_id: &str, label: &str) {
    if block_id.is_empty() || label.is_empty() {
        return;
    }
    let dir = base.join("orig_label");
    ensure_private_dir(&dir);
    let key = window_key(block_id);
    let path = dir.join(&key);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".{key}.{}.{seq}.tmp", std::process::id()));
    if fs::write(&tmp, format!("{label}\n")).is_ok() {
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
        let _ = fs::rename(&tmp, &path);
    } else {
        let _ = fs::remove_file(&tmp);
    }
}

fn take_block_orig_label_in(base: &Path, block_id: &str) -> Option<String> {
    if block_id.is_empty() {
        return None;
    }
    let path = base.join("orig_label").join(window_key(block_id));
    let val = fs::read_to_string(&path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let _ = fs::remove_file(&path);
    val
}

pub fn set_inplace_editor(block_id: &str, active: bool) {
    set_inplace_editor_in(&state_dir(), block_id, active);
}

pub fn is_inplace_editor(block_id: &str) -> bool {
    is_inplace_editor_in(&state_dir(), block_id)
}

fn set_inplace_editor_in(base: &Path, block_id: &str, active: bool) {
    if block_id.is_empty() {
        return;
    }
    let dir = base.join("inplace");
    let key = window_key(block_id);
    if active {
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

fn is_inplace_editor_in(base: &Path, block_id: &str) -> bool {
    if block_id.is_empty() {
        return false;
    }
    fs::read_to_string(base.join("inplace").join(window_key(block_id)))
        .ok()
        .is_some_and(|s| s.trim() == "1")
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
    #[serde(default = "default_true")]
    pub scroll_beyond_last_line: bool,
    #[serde(default = "default_true")]
    pub auto_close_pairs: bool,
    #[serde(default = "default_true")]
    pub continue_comments: bool,
    #[serde(default = "default_true")]
    pub align_multiline_comments: bool,
    #[serde(default)]
    pub subword_navigation: bool,
    #[serde(default = "default_true")]
    pub macos_readline_keys: bool,
    #[serde(default = "default_true")]
    pub reuse_open_tab: bool,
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
            scroll_beyond_last_line: true,
            auto_close_pairs: true,
            continue_comments: true,
            align_multiline_comments: true,
            subword_navigation: false,
            macos_readline_keys: true,
            reuse_open_tab: true,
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

    pub fn untrust_workspace(&mut self, root: &Path) {
        let canon = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let before = self.trusted_workspaces.len();
        self.trusted_workspaces.retain(|t| {
            let tp = Path::new(t);
            canon != tp && !canon.starts_with(tp)
        });
        if self.trusted_workspaces.len() != before {
            save_settings(self);
        }
    }
}

pub fn settings_path() -> PathBuf {
    state_dir().join("settings.json")
}

fn default_true() -> bool {
    true
}

fn default_horizontal() -> String {
    "horizontal".to_string()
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
const MAX_IPC_TRANSFER_BYTES: usize = 16 * 1024 * 1024;
const MAX_SCM_FDS: usize = 32;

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

/// Cross-platform `SCM_RIGHTS` socket server supporting both plain JSON IPC messages and
/// large transfer payloads carrying live PTY file descriptors (Linux & macOS).
pub fn spawn_socket_server_with_fds(
    path: PathBuf,
    tx: Sender<(IpcMsg, Vec<OwnedFd>)>,
    wake_fd: Option<i32>,
) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent);
    }
    let _ = fs::remove_file(&path);
    let listener = UnixListener::bind(&path)?;
    let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));

    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut buf: Vec<u8> = Vec::new();
            let mut fds: Vec<OwnedFd> = Vec::new();
            let raw = stream.as_raw_fd();
            let mut chunk = [0u8; 8192];
            loop {
                match recv_with_fds(raw, &mut chunk, &mut fds) {
                    Ok(0) => break,
                    Ok(n) => {
                        if buf.len().saturating_add(n) > MAX_IPC_TRANSFER_BYTES {
                            buf.clear();
                            break;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        // Fast path: deliver as soon as we see a complete newline-terminated line
                        // when no more bytes are expected on single-message connections.
                        while let Some(nl) = buf.iter().position(|&b| b == b'\n') {
                            let line_bytes: Vec<u8> = buf.drain(..=nl).collect();
                            if let Ok(line_str) = std::str::from_utf8(&line_bytes) {
                                if let Ok(msg) = serde_json::from_str::<IpcMsg>(line_str.trim()) {
                                    let msg_fds = std::mem::take(&mut fds);
                                    if tx.send((msg, msg_fds)).is_err() {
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
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            if !buf.is_empty() {
                if let Ok(line_str) = std::str::from_utf8(&buf) {
                    if let Ok(msg) = serde_json::from_str::<IpcMsg>(line_str.trim()) {
                        let msg_fds = std::mem::take(&mut fds);
                        if tx.send((msg, msg_fds)).is_err() {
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
        }
    });
    Ok(())
}

fn recv_with_fds(sock: RawFd, buf: &mut [u8], fds_out: &mut Vec<OwnedFd>) -> io::Result<usize> {
    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr() as *mut libc::c_void,
        iov_len: buf.len(),
    };
    let cmsg_cap = unsafe { libc::CMSG_SPACE((MAX_SCM_FDS * std::mem::size_of::<RawFd>()) as u32) } as usize;
    let mut cmsg_buf = vec![0u8; cmsg_cap.max(64)];
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cmsg_buf.as_mut_ptr() as *mut libc::c_void;
    msg.msg_controllen = cmsg_buf.len() as _;

    let n = unsafe { libc::recvmsg(sock, &mut msg, 0) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }

    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                let data = libc::CMSG_DATA(cmsg);
                let hdr_len = libc::CMSG_LEN(0) as usize;
                let total_len = (*cmsg).cmsg_len as usize;
                if total_len > hdr_len {
                    let count = (total_len - hdr_len) / std::mem::size_of::<RawFd>();
                    for i in 0..count {
                        let mut fd: RawFd = -1;
                        std::ptr::copy_nonoverlapping(
                            data.add(i * std::mem::size_of::<RawFd>()),
                            &mut fd as *mut RawFd as *mut u8,
                            std::mem::size_of::<RawFd>(),
                        );
                        if fd >= 0 {
                            let flags = libc::fcntl(fd, libc::F_GETFD);
                            if flags >= 0 {
                                libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
                            }
                            fds_out.push(OwnedFd::from_raw_fd(fd));
                        }
                    }
                }
            }
            cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
        }
    }
    Ok(n as usize)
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

/// Send one JSON IPC message along with optional Unix file descriptors (`SCM_RIGHTS`).
pub fn send_msg_with_fds(path: &Path, msg: &IpcMsg, fds: &[RawFd]) -> bool {
    if fds.is_empty() {
        return send_msg(path, msg);
    }
    if fds.len() > MAX_SCM_FDS {
        return false;
    }
    let Ok(mut stream) = UnixStream::connect(path) else {
        return false;
    };
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let Ok(mut line) = serde_json::to_string(msg) else {
        return false;
    };
    line.push('\n');
    let bytes = line.as_bytes();
    let first_len = bytes.len().min(4096);

    let mut iov = libc::iovec {
        iov_base: bytes.as_ptr() as *mut libc::c_void,
        iov_len: first_len,
    };
    let fd_bytes = fds.len() * std::mem::size_of::<RawFd>();
    let cmsg_space = unsafe { libc::CMSG_SPACE(fd_bytes as u32) } as usize;
    let mut cmsg_buf = vec![0u8; cmsg_space];

    let mut msghdr: libc::msghdr = unsafe { std::mem::zeroed() };
    msghdr.msg_iov = &mut iov;
    msghdr.msg_iovlen = 1;
    msghdr.msg_control = cmsg_buf.as_mut_ptr() as *mut libc::c_void;
    msghdr.msg_controllen = cmsg_space as _;

    unsafe {
        let cmsg = libc::CMSG_FIRSTHDR(&msghdr);
        if cmsg.is_null() {
            return false;
        }
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = libc::CMSG_LEN(fd_bytes as u32) as _;
        let data = libc::CMSG_DATA(cmsg);
        std::ptr::copy_nonoverlapping(fds.as_ptr() as *const u8, data, fd_bytes);
    }

    #[cfg(target_os = "linux")]
    let send_flags = libc::MSG_NOSIGNAL;
    #[cfg(not(target_os = "linux"))]
    let send_flags = 0;

    let sent = loop {
        let n = unsafe { libc::sendmsg(stream.as_raw_fd(), &msghdr, send_flags) };
        if n < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return false;
        }
        break n as usize;
    };
    if sent < bytes.len() && stream.write_all(&bytes[sent..]).is_err() {
        return false;
    }
    true
}

/// Retry sending an IPC message with FDs up to `timeout` (useful right after spawning a split pane).
pub fn send_msg_with_fds_wait(path: &Path, msg: &IpcMsg, fds: &[RawFd], timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while !send_msg_with_fds(path, msg, fds) {
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(60));
    }
    true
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
        assert!(s.scroll_beyond_last_line);
        assert!(s.auto_close_pairs);
        assert!(s.continue_comments);
        assert!(s.align_multiline_comments);
        assert!(!s.subword_navigation);
        assert!(s.macos_readline_keys);
        assert!(s.reuse_open_tab);

        // Older settings.json without the new editor preference fields deserializes with defaults
        let old: Settings = serde_json::from_str(r#"{"soft_wrap": true}"#).unwrap();
        assert!(old.soft_wrap);
        assert!(old.auto_close_pairs);
        assert!(old.continue_comments);
        assert!(old.align_multiline_comments);
        assert!(!old.subword_navigation);
        assert!(old.reuse_open_tab);

        // Workspace trust / untrust roundtrip
        let tmp = std::env::temp_dir().join(format!("rexbench-trust-{}", std::process::id()));
        let _ = fs::create_dir_all(&tmp);
        let mut s2 = Settings::default();
        assert!(!s2.is_workspace_trusted(&tmp));
        s2.trusted_workspaces
            .push(fs::canonicalize(&tmp).unwrap().display().to_string());
        assert!(s2.is_workspace_trusted(&tmp));
        s2.untrust_workspace(&tmp);
        assert!(!s2.is_workspace_trusted(&tmp));
        let _ = fs::remove_dir_all(&tmp);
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
                anchor: Some("intro".into()),
                back_spot: Some(BackSpotPayload {
                    block_id: "blk-src".into(),
                    path: "/tmp/origin.md".into(),
                    line: 10,
                    col: 2,
                }),
                focus: true,
            },
            Duration::from_secs(2),
        );
        assert!(ok);
        let got = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        match got {
            IpcMsg::Open {
                path,
                line,
                col,
                anchor,
                back_spot,
                ..
            } => {
                assert_eq!(path, "/tmp/demo.rs");
                assert_eq!(line, Some(42));
                assert_eq!(col, Some(3));
                assert_eq!(anchor.as_deref(), Some("intro"));
                assert_eq!(back_spot.as_ref().map(|b| b.block_id.as_str()), Some("blk-src"));
            }
            other => panic!("unexpected: {other:?}"),
        }
        let _ = fs::remove_file(&sock);
    }

    #[test]
    fn test_open_tabs_manifest_and_pane_ranking() {
        let base = std::env::temp_dir().join(format!("rexbench-opentabs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let win = "win-1";
        register_window_editor_in(&base, win, "blk-a");
        register_window_editor_in(&base, win, "blk-b");
        register_window_editor_in(&base, win, "blk-c");
        assert_eq!(
            load_window_editors_in(&base, win),
            vec!["blk-a".to_string(), "blk-b".to_string(), "blk-c".to_string()]
        );

        let md = Path::new("/repo/docs/guide.md");
        let rs = Path::new("/repo/src/lib.rs");
        save_open_tabs_in(
            &base,
            "blk-a",
            &[
                OpenTabEntry {
                    path: md.display().to_string(),
                    mode: "edit".into(),
                    active: true,
                },
                OpenTabEntry {
                    path: rs.display().to_string(),
                    mode: "edit".into(),
                    active: false,
                },
            ],
        );
        save_open_tabs_in(
            &base,
            "blk-b",
            &[OpenTabEntry {
                path: md.display().to_string(),
                mode: "preview".into(),
                active: true,
            }],
        );
        save_open_tabs_in(
            &base,
            "blk-c",
            &[OpenTabEntry {
                path: rs.display().to_string(),
                mode: "edit".into(),
                active: true,
            }],
        );

        let editors = load_window_editors_in(&base, win);
        // Markdown link prefers Preview pane (blk-b) over Edit pane (blk-a)
        assert_eq!(
            rank_panes_with_open_file_in(&base, &editors, None, md, Some("preview"), Some("blk-a")),
            vec!["blk-b".to_string(), "blk-a".to_string()]
        );
        // Go-to-def / explicit Edit prefers Edit pane (blk-a) over Preview pane (blk-b)
        assert_eq!(
            rank_panes_with_open_file_in(&base, &editors, None, md, Some("edit"), Some("blk-b")),
            vec!["blk-a".to_string(), "blk-b".to_string()]
        );
        // Active visible tab (blk-c) beats background tab in focused pane (blk-a)
        assert_eq!(
            rank_panes_with_open_file_in(&base, &editors, None, rs, None, Some("blk-a")),
            vec!["blk-c".to_string(), "blk-a".to_string()]
        );
        // Excluding blk-a leaves only blk-c
        assert_eq!(
            rank_panes_with_open_file_in(&base, &editors, Some("blk-a"), rs, None, None),
            vec!["blk-c".to_string()]
        );

        clear_open_tabs_in(&base, "blk-b");
        unregister_window_editor_in(&base, win, "blk-b");
        assert!(load_open_tabs_in(&base, "blk-b").is_empty());
        assert_eq!(
            load_window_editors_in(&base, win),
            vec!["blk-a".to_string(), "blk-c".to_string()]
        );
        clear_window_editors_in(&base, win);
        assert!(load_window_editors_in(&base, win).is_empty());
        let _ = fs::remove_dir_all(&base);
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
        assert_eq!(load_sidebar_ratio_in(&base, win), None);
        save_sidebar_ratio_in(&base, win, 0.175);
        let got = load_sidebar_ratio_in(&base, win).unwrap();
        assert!((got - 0.175).abs() < 1e-4);
        save_sidebar_ratio_in(&base, win, 0.95);
        assert!((load_sidebar_ratio_in(&base, win).unwrap() - 0.60).abs() < 1e-4);
        clear_sidebar_ratio_in(&base, win);
        // Per-tab clear still falls back to global default saved width for new tabs
        assert!((load_sidebar_ratio_in(&base, win).unwrap() - 0.60).abs() < 1e-4);
        assert!((load_sidebar_ratio_in(&base, "other-win").unwrap() - 0.60).abs() < 1e-4);
        let _ = fs::remove_dir_all(&base);

        let json = serde_json::to_string(&IpcMsg::SetSidebarCollapsed { collapsed: true }).unwrap();
        let parsed: IpcMsg = serde_json::from_str(&json).unwrap();
        assert!(matches!(parsed, IpcMsg::SetSidebarCollapsed { collapsed: true }));
    }

    #[test]
    fn test_unix_socket_fd_passing_roundtrip() {
        let sock = std::env::temp_dir().join(format!("rexbench-fd-test-{}.sock", std::process::id()));
        let (tx, rx) = mpsc::channel();
        spawn_socket_server_with_fds(sock.clone(), tx, None).unwrap();

        // Create a real OS pipe and pass its read end over the Unix socket via SCM_RIGHTS
        let mut p = [0 as libc::c_int; 2];
        assert_eq!(unsafe { libc::pipe(p.as_mut_ptr()) }, 0);
        let rd = unsafe { OwnedFd::from_raw_fd(p[0]) };
        let wr = unsafe { OwnedFd::from_raw_fd(p[1]) };
        let payload = b"SCM_RIGHTS_OK";
        assert_eq!(
            unsafe {
                libc::write(
                    wr.as_raw_fd(),
                    payload.as_ptr() as *const libc::c_void,
                    payload.len(),
                )
            },
            payload.len() as isize
        );

        let ok = send_msg_with_fds_wait(
            &sock,
            &IpcMsg::TransferTabs {
                source_block: "blk-src".into(),
                zone: DropZone::BottomSplit,
                docs: Vec::new(),
                terms: Vec::new(),
                focus: true,
                close_source: false,
            },
            &[rd.as_raw_fd()],
            Duration::from_secs(2),
        );
        assert!(ok);
        drop(rd);
        drop(wr);

        let (msg, mut fds) = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(matches!(
            msg,
            IpcMsg::TransferTabs {
                zone: DropZone::BottomSplit,
                ..
            }
        ));
        assert_eq!(fds.len(), 1);
        let recv_fd = fds.pop().unwrap();
        let mut out = [0u8; 32];
        let n = unsafe {
            libc::read(
                recv_fd.as_raw_fd(),
                out.as_mut_ptr() as *mut libc::c_void,
                out.len(),
            )
        };
        assert_eq!(&out[..n as usize], payload);
        let _ = fs::remove_file(&sock);
    }

    #[test]
    fn test_orig_label_and_inplace_state_roundtrip() {
        let base = std::env::temp_dir().join(format!("rexbench-lbl-state-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let blk = "block:test-1234";
        assert_eq!(take_block_orig_label_in(&base, blk), None);
        save_block_orig_label_in(&base, blk, "agent-pane");
        assert_eq!(
            take_block_orig_label_in(&base, blk).as_deref(),
            Some("agent-pane")
        );
        // Taking removes the saved label
        assert_eq!(take_block_orig_label_in(&base, blk), None);

        assert!(!is_inplace_editor_in(&base, blk));
        set_inplace_editor_in(&base, blk, true);
        assert!(is_inplace_editor_in(&base, blk));
        set_inplace_editor_in(&base, blk, false);
        assert!(!is_inplace_editor_in(&base, blk));
        let _ = fs::remove_dir_all(&base);

        let info = ExternalTermInfo {
            block_id: blk.into(),
            name: "claude".into(),
            placement: "minimized".into(),
            status: "blocked".into(),
            layer_id: "layer:1".into(),
        };
        let msg = IpcMsg::SyncExternalTerms {
            terms: vec![info.clone()],
        };
        let raw = serde_json::to_string(&msg).unwrap();
        let parsed: IpcMsg = serde_json::from_str(&raw).unwrap();
        match parsed {
            IpcMsg::SyncExternalTerms { terms } => assert_eq!(terms, vec![info]),
            other => panic!("unexpected: {other:?}"),
        }
    }
}
