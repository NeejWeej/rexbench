//! Single sleek Sidebar pane: clickable top/bottom action pills + IntelliJ/VS Code
//! collapsible git-colored project tree with Nerd Font icons, `Changed` & `vs main`
//! modes, mouse hover tooltips, and live terminal/editor following.

use std::collections::HashSet;
use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::io::RawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use crate::git::{GitKind, GitStatus, toplevel};
use crate::history::save_snapshot;
use crate::ipc::{
    IpcMsg, Settings, load_focused_editor, load_settings, pane_socket, save_settings,
    send_msg_wait, spawn_socket_server,
};
use crate::rex::{
    LABEL_EDITOR, LABEL_TERM, focus_block, new_split, session_view, whoami, window_blocks,
};
use crate::term::{
    Event, Key, MouseBtn, MouseKind, RawTerminal, TermSize, drain_stdin, parse_events, take_resized,
};
use crate::theme::{Rgb, RowBuf, ScreenDiff, Style, Theme, icon_for, str_width, truncate};

const HIDDEN: &[&str] = &[".git", ".DS_Store"];

#[derive(Debug, Clone)]
pub struct TreeRow {
    pub path: PathBuf,
    pub rel: String,
    pub name: String,
    pub depth: usize,
    pub is_dir: bool,
    pub deleted: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BtnAction {
    Find,
    Search,
    Git,
    Split,
    FilterAll,
    FilterChanged,
    FilterBranch,
    ComparePick,
    NewMenu,
    History,
    Terminal,
    Follow,
    Help,
    // Inline context-menu / file-operation actions
    CtxDiff,
    CtxNewFile,
    CtxNewDir,
    CtxRename,
    CtxDelete,
    CtxConfirmDelete,
    CtxCancel,
}

#[derive(Debug, Clone)]
enum FileOp {
    Menu(usize),
    NewFile { dir: PathBuf, input: String },
    NewDir { dir: PathBuf, input: String },
    Rename { target: PathBuf, input: String },
    ConfirmDelete { target: PathBuf, is_dir: bool },
}

impl BtnAction {
    fn tooltip(self) -> &'static str {
        match self {
            Self::Find => "Open file or command (Cmd+Shift+O / Ctrl+P)",
            Self::Search => "Search text across project (Cmd+Shift+F)",
            Self::Git => "Git changes, diffs & commit (Cmd+Shift+G)",
            Self::Split => "Open a second editor side by side",
            Self::FilterAll => "Show all project files",
            Self::FilterChanged => "Show only modified/untracked files",
            Self::FilterBranch => "Compare branch against main (PR view)",
            Self::ComparePick => "Compare working tree against any commit or branch (B)",
            Self::NewMenu => "New file / folder, rename, or delete (right-click item, or a / A / R / D)",
            Self::History => "Earlier saved versions of current file",
            Self::Terminal => "Open or bring back terminal pane",
            Self::Follow => "Toggle tree following active editor file",
            Self::Help => "Show mouse & keyboard cheat sheet (?)",
            Self::CtxDiff => "Open git diff for selected file",
            Self::CtxNewFile => "Create a new file in this folder (a)",
            Self::CtxNewDir => "Create a new folder here (A)",
            Self::CtxRename => "Rename selected file or folder (R / F2)",
            Self::CtxDelete => "Delete selected file or folder (D)",
            Self::CtxConfirmDelete => "Confirm permanent delete (files saved to History first)",
            Self::CtxCancel => "Cancel (Esc)",
        }
    }
}

#[derive(Debug, Clone)]
struct HitBox {
    row: usize,
    x0: usize,
    x1: usize,
    action: BtnAction,
}

struct Sidebar {
    root: PathBuf,
    expanded: HashSet<String>,
    status: GitStatus,
    rows: Vec<TreeRow>,
    sel: usize,
    top: usize,
    follow_sel: bool,
    hover_row: Option<usize>,
    hover_col: Option<usize>,
    changes_only: bool,
    branch_mode: bool,
    compare_ref: Option<String>,
    settings: Settings,
    active_file: Option<PathBuf>,
    missing_term: bool,
    follow_term_block: Option<String>,
    rex_block: String,
    session_id: String,
    window_id: String,
    cached_editor: Option<String>,
    screen: ScreenDiff,
    theme: Theme,
    term_bg: Option<Rgb>,
    term_fg: Option<Rgb>,
    hits: Vec<HitBox>,
    file_op: Option<FileOp>,
    status_msg: Option<(String, Instant)>,
    last_git_poll: Instant,
    git_tx: Sender<(PathBuf, Option<String>, bool)>,
    git_rx: Receiver<(PathBuf, Option<String>, bool, GitStatus)>,
    cwd_rx: Receiver<PathBuf>,
    ipc_rx: Receiver<IpcMsg>,
}

impl Sidebar {
    fn new(
        root: PathBuf,
        follow_term: Option<String>,
        ipc_rx: Receiver<IpcMsg>,
        wake_fd: RawFd,
    ) -> Self {
        let root = fs::canonicalize(&root).unwrap_or(root);
        let settings = load_settings();
        let who = whoami();
        let rex_block = std::env::var("REX_BLOCK")
            .ok()
            .filter(|s| !s.is_empty())
            .or_else(|| who.as_ref().map(|w| w.block_id.clone()))
            .unwrap_or_default();
        let session_id = who.as_ref().map(|w| w.session_id.clone()).unwrap_or_default();
        let window_id = who.as_ref().map(|w| w.window_id.clone()).unwrap_or_default();

        // Background git status worker
        let (git_req_tx, git_req_rx) = mpsc::channel::<(PathBuf, Option<String>, bool)>();
        let (git_res_tx, git_res_rx) = mpsc::channel::<(PathBuf, Option<String>, bool, GitStatus)>();
        thread::spawn(move || {
            while let Ok((mut r, mut cref, mut bm)) = git_req_rx.recv() {
                // Coalesce rapid requests
                while let Ok((nr, ncref, nbm)) = git_req_rx.try_recv() {
                    r = nr;
                    cref = ncref;
                    bm = nbm;
                }
                let st = GitStatus::load_against(&r, cref.as_deref(), bm);
                if git_res_tx.send((r, cref, bm, st)).is_err() {
                    break;
                }
                wake_pipe(wake_fd);
            }
        });
        let _ = git_req_tx.send((root.clone(), None, false));

        // Background terminal cwd follower (for Cmd+Shift+E attach mode)
        let (cwd_tx, cwd_rx) = mpsc::channel::<PathBuf>();
        if let Some(ref term_blk) = follow_term {
            let blk = term_blk.clone();
            thread::spawn(move || follow_terminal_events(blk, cwd_tx, wake_fd));
        }

        let mut expanded = HashSet::new();
        expanded.insert(String::new());

        let mut sb = Self {
            root,
            expanded,
            status: GitStatus::default(),
            rows: Vec::new(),
            sel: 0,
            top: 0,
            follow_sel: true,
            hover_row: None,
            hover_col: None,
            changes_only: false,
            branch_mode: false,
            compare_ref: None,
            settings,
            active_file: None,
            missing_term: false,
            follow_term_block: follow_term,
            rex_block,
            session_id,
            window_id,
            cached_editor: None,
            screen: ScreenDiff::default(),
            theme: Theme::from_terminal(None, None, None),
            term_bg: None,
            term_fg: None,
            hits: Vec::new(),
            file_op: None,
            status_msg: None,
            last_git_poll: Instant::now(),
            git_tx: git_req_tx,
            git_rx: git_res_rx,
            cwd_rx,
            ipc_rx,
        };
        sb.rebuild_rows();
        sb
    }

    fn set_msg(&mut self, msg: impl Into<String>) {
        self.status_msg = Some((msg.into(), Instant::now() + Duration::from_secs(4)));
    }

    fn request_git_refresh(&mut self) {
        self.last_git_poll = Instant::now();
        let _ = self
            .git_tx
            .send((self.root.clone(), self.compare_ref.clone(), self.branch_mode));
    }

    fn set_root(&mut self, new_root: PathBuf) {
        let canon = fs::canonicalize(&new_root).unwrap_or(new_root);
        if canon == self.root {
            return;
        }
        self.root = canon;
        self.expanded.clear();
        self.expanded.insert(String::new());
        self.sel = 0;
        self.top = 0;
        self.rebuild_rows();
        self.request_git_refresh();
    }

    fn rebuild_rows(&mut self) {
        let prev_rel = self.rows.get(self.sel).map(|r| r.rel.clone());
        let mut out = Vec::new();
        self.collect_dir("", 0, &mut out);
        self.rows = out;
        if let Some(rel) = prev_rel {
            if let Some(pos) = self.rows.iter().position(|r| r.rel == rel) {
                self.sel = pos;
            }
        }
        if self.sel >= self.rows.len() {
            self.sel = self.rows.len().saturating_sub(1);
        }
    }

    fn visible(&self, rel: &str, is_dir: bool) -> bool {
        let kind = self.status.of(rel, is_dir).map(|(k, _)| k);
        if kind == Some(GitKind::Ignored) && !self.settings.show_ignored {
            return false;
        }
        if self.changes_only {
            return !matches!(kind, None | Some(GitKind::Ignored));
        }
        true
    }

    fn collect_dir(&self, rel: &str, depth: usize, out: &mut Vec<TreeRow>) {
        if depth > 16 || out.len() > 4000 {
            return;
        }
        let full = if rel.is_empty() {
            self.root.clone()
        } else {
            self.root.join(rel)
        };
        let mut entries: Vec<(String, bool, bool)> = Vec::new();
        let mut seen = HashSet::new();

        if let Ok(rd) = fs::read_dir(&full) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if HIDDEN.contains(&name.as_str()) {
                    continue;
                }
                let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
                seen.insert(name.clone());
                entries.push((name, is_dir, false));
            }
        }

        // Deleted uncommitted files (still shown as grey ghosts in git repos)
        let prefix = if rel.is_empty() {
            String::new()
        } else {
            format!("{rel}/")
        };
        for (p, (k, _)) in &self.status.files {
            if *k == GitKind::Deleted && p.starts_with(&prefix) {
                let rest = &p[prefix.len()..];
                let (name, is_dir) = match rest.split_once('/') {
                    Some((d, _)) => (d.to_string(), true),
                    None => (rest.to_string(), false),
                };
                if seen.insert(name.clone()) {
                    entries.push((name, is_dir, !is_dir));
                }
            }
        }

        entries.sort_by(|a, b| {
            b.1.cmp(&a.1)
                .then_with(|| a.0.to_ascii_lowercase().cmp(&b.0.to_ascii_lowercase()))
        });

        for (name, is_dir, deleted) in entries {
            let child_rel = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            if !self.visible(&child_rel, is_dir) {
                continue;
            }
            let path = self.root.join(&child_rel);
            out.push(TreeRow {
                path,
                rel: child_rel.clone(),
                name,
                depth,
                is_dir,
                deleted,
            });
            if is_dir && self.expanded.contains(&child_rel) {
                self.collect_dir(&child_rel, depth + 1, out);
            }
        }
    }

    fn reveal_path(&mut self, file: &Path) {
        self.active_file = Some(file.to_path_buf());
        if !self.settings.follow_file {
            return;
        }
        let Ok(rel) = file.strip_prefix(&self.root) else {
            return;
        };
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        // Expand all ancestor directories
        let mut cur = String::new();
        let parts: Vec<&str> = rel_str.split('/').collect();
        for p in parts.iter().take(parts.len().saturating_sub(1)) {
            if !cur.is_empty() {
                cur.push('/');
            }
            cur.push_str(p);
            self.expanded.insert(cur.clone());
        }
        self.rebuild_rows();
        if let Some(idx) = self.rows.iter().position(|r| r.rel == rel_str) {
            self.sel = idx;
            self.follow_sel = true;
        }
    }

    fn open_row(&mut self, idx: usize, diff_mode: bool, focus_editor: bool) {
        let Some(row) = self.rows.get(idx).cloned() else {
            return;
        };
        if row.is_dir {
            if self.expanded.contains(&row.rel) {
                self.expanded.remove(&row.rel);
            } else {
                self.expanded.insert(row.rel);
            }
            self.rebuild_rows();
            return;
        }
        self.active_file = Some(row.path.clone());
        let mode = if diff_mode {
            Some("diff".to_string())
        } else {
            None
        };
        let diff_base = if let Some(ref r) = self.compare_ref {
            Some(r.clone())
        } else if self.branch_mode {
            self.status.merge_base.clone()
        } else {
            None
        };
        let msg = IpcMsg::Open {
            path: row.path.display().to_string(),
            line: None,
            col: None,
            mode,
            diff_base,
            focus: focus_editor,
        };
        if let Err(e) = self.send_to_editor(msg, focus_editor) {
            self.set_msg(e);
        }
    }

    fn send_to_editor(&mut self, msg: IpcMsg, focus: bool) -> Result<(), String> {
        // Fast path: try the last-focused or cached editor socket directly (< 0.1ms, no `rex` fork!)
        let fast_target = load_focused_editor(&self.window_id)
            .or_else(|| self.cached_editor.clone());
        if let Some(ref blk) = fast_target {
            if crate::ipc::send_msg(&pane_socket(blk), &msg) {
                self.cached_editor = Some(blk.clone());
                if focus {
                    let b = blk.clone();
                    thread::spawn(move || focus_block(&b));
                }
                return Ok(());
            }
        }

        let target = self.find_or_spawn_editor()?;
        self.cached_editor = Some(target.clone());
        let sock = pane_socket(&target);
        if !send_msg_wait(&sock, &msg, Duration::from_secs(4)) {
            return Err("Editor pane did not respond".into());
        }
        if focus {
            thread::spawn(move || focus_block(&target));
        }
        Ok(())
    }

    fn find_or_spawn_editor(&self) -> Result<String, String> {
        let view = session_view(&self.session_id).ok_or("cannot reach Rex")?;
        let blocks = window_blocks(&view, &self.window_id);
        let editors: Vec<&str> = blocks
            .iter()
            .filter(|b| b.label == LABEL_EDITOR && b.placement == "placed")
            .map(|b| b.block_id.as_str())
            .collect();

        if !editors.is_empty() {
            if let Some(last) = load_focused_editor(&self.window_id) {
                if editors.contains(&last.as_str()) {
                    return Ok(last);
                }
            }
            return Ok(editors[0].to_string());
        }

        // No editor yet in this tab (e.g. attached via Cmd+Shift+E next to Claude Code):
        // Spawn an editor pane above the terminal (or to the right of the sidebar).
        let self_bin = std::env::current_exe()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| "rexbench".into());
        let env = vec![
            ("REXBENCH_ROOT", self.root.display().to_string()),
            ("PATH", std::env::var("PATH").unwrap_or_default()),
        ];
        let cmd = vec![self_bin, "_editor".to_string(), self.root.display().to_string()];

        let term_anchor = self
            .follow_term_block
            .as_deref()
            .filter(|id| blocks.iter().any(|b| b.block_id == *id && b.placement == "placed"))
            .or_else(|| {
                blocks
                    .iter()
                    .find(|b| b.label == LABEL_TERM && b.placement == "placed")
                    .map(|b| b.block_id.as_str())
            })
            .or_else(|| {
                blocks
                    .iter()
                    .find(|b| b.block_id != self.rex_block && b.placement == "placed" && b.layer_kind == "tiled")
                    .map(|b| b.block_id.as_str())
            });

        let spawned = if let Some(anchor) = term_anchor {
            new_split(
                &self.session_id,
                anchor,
                "vertical",
                "before",
                0.65,
                LABEL_EDITOR,
                &self.root,
                &env,
                Some(&cmd),
                true,
            )
        } else {
            new_split(
                &self.session_id,
                &self.rex_block,
                "horizontal",
                "after",
                0.76,
                LABEL_EDITOR,
                &self.root,
                &env,
                Some(&cmd),
                true,
            )
        };
        spawned.ok_or_else(|| "failed to open editor pane".into())
    }

    fn spawn_cli(&self, args: &[&str]) {
        let bin = std::env::current_exe()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| "rexbench".into());
        let _ = Command::new(bin)
            .args(args)
            .env("REX_BLOCK", &self.rex_block)
            .env("REXBENCH_ROOT", &self.root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }

    fn trigger_action(&mut self, action: BtnAction) {
        match action {
            BtnAction::Find => self.spawn_cli(&["palette"]),
            BtnAction::Search => self.spawn_cli(&["grep"]),
            BtnAction::Git => self.spawn_cli(&["git"]),
            BtnAction::Split => self.spawn_cli(&["split"]),
            BtnAction::History => self.spawn_cli(&["history"]),
            BtnAction::Terminal => {
                if self.missing_term {
                    self.spawn_cli(&["fix"]);
                } else {
                    self.spawn_cli(&["term"]);
                }
            }
            BtnAction::Help => self.spawn_cli(&["help"]),
            BtnAction::Follow => {
                self.settings.follow_file = !self.settings.follow_file;
                save_settings(&self.settings);
                self.set_msg(if self.settings.follow_file {
                    "Tree follows active file: ON"
                } else {
                    "Tree follows active file: OFF"
                });
            }
            BtnAction::FilterAll => {
                self.changes_only = false;
                self.branch_mode = false;
                self.compare_ref = None;
                self.rebuild_rows();
                self.request_git_refresh();
            }
            BtnAction::FilterChanged => {
                self.changes_only = true;
                self.branch_mode = false;
                self.compare_ref = None;
                self.rebuild_rows();
                self.request_git_refresh();
            }
            BtnAction::FilterBranch => {
                if self.compare_ref.is_some() {
                    self.compare_ref = None;
                    self.branch_mode = false;
                    self.changes_only = false;
                } else {
                    self.branch_mode = !self.branch_mode;
                    self.changes_only = self.branch_mode;
                }
                self.request_git_refresh();
            }
            BtnAction::ComparePick => self.spawn_cli(&["compare"]),
            BtnAction::NewMenu => {
                if self.file_op.is_some() {
                    self.file_op = None;
                } else {
                    self.file_op = Some(FileOp::Menu(self.sel));
                }
            }
            BtnAction::CtxDiff => {
                let idx = match self.file_op {
                    Some(FileOp::Menu(i)) => i,
                    _ => self.sel,
                };
                self.file_op = None;
                self.open_row(idx, true, true);
            }
            BtnAction::CtxNewFile => self.start_new_file(),
            BtnAction::CtxNewDir => self.start_new_dir(),
            BtnAction::CtxRename => self.start_rename(),
            BtnAction::CtxDelete => self.start_delete(),
            BtnAction::CtxConfirmDelete => self.commit_file_op(),
            BtnAction::CtxCancel => self.file_op = None,
        }
    }

    fn target_dir_for_sel(&self) -> PathBuf {
        if let Some(row) = self.rows.get(self.sel) {
            if row.is_dir {
                return row.path.clone();
            }
            if let Some(p) = row.path.parent() {
                return p.to_path_buf();
            }
        }
        self.root.clone()
    }

    fn start_new_file(&mut self) {
        let dir = self.target_dir_for_sel();
        self.file_op = Some(FileOp::NewFile {
            dir,
            input: String::new(),
        });
    }

    fn start_new_dir(&mut self) {
        let dir = self.target_dir_for_sel();
        self.file_op = Some(FileOp::NewDir {
            dir,
            input: String::new(),
        });
    }

    fn start_rename(&mut self) {
        let Some(row) = self.rows.get(self.sel).cloned() else {
            return;
        };
        if row.deleted {
            self.set_msg("Cannot rename a deleted file");
            self.file_op = None;
            return;
        }
        self.file_op = Some(FileOp::Rename {
            target: row.path,
            input: row.name,
        });
    }

    fn start_delete(&mut self) {
        let Some(row) = self.rows.get(self.sel).cloned() else {
            return;
        };
        if row.deleted {
            self.set_msg("Already deleted on disk");
            self.file_op = None;
            return;
        }
        self.file_op = Some(FileOp::ConfirmDelete {
            target: row.path,
            is_dir: row.is_dir,
        });
    }

    fn select_path_in_tree(&mut self, abs: &Path) {
        if let Ok(rel) = abs.strip_prefix(&self.root) {
            let rel_s = rel.to_string_lossy().replace('\\', "/");
            let parts: Vec<&str> = rel_s.split('/').collect();
            let mut acc = String::new();
            for p in &parts[..parts.len().saturating_sub(1)] {
                if !acc.is_empty() {
                    acc.push('/');
                }
                acc.push_str(p);
                self.expanded.insert(acc.clone());
            }
            self.rebuild_rows();
            if let Some(idx) = self.rows.iter().position(|r| r.rel == rel_s) {
                self.sel = idx;
                self.follow_sel = true;
            }
        } else {
            self.rebuild_rows();
        }
    }

    fn commit_file_op(&mut self) {
        let Some(op) = self.file_op.take() else {
            return;
        };
        match op {
            FileOp::Menu(_) => {}
            FileOp::NewFile { dir, input } => match create_file_in(&self.root, &dir, &input) {
                Ok(created) => {
                    let name = created
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("file")
                        .to_string();
                    self.select_path_in_tree(&created);
                    self.request_git_refresh();
                    self.set_msg(format!("Created {name}"));
                    if let Some(idx) = self.rows.iter().position(|r| r.path == created) {
                        self.open_row(idx, false, true);
                    }
                }
                Err(e) => self.set_msg(e),
            },
            FileOp::NewDir { dir, input } => match create_dir_in(&self.root, &dir, &input) {
                Ok(created) => {
                    let name = created
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("folder")
                        .to_string();
                    self.select_path_in_tree(&created);
                    self.request_git_refresh();
                    self.set_msg(format!("Created {name}/"));
                }
                Err(e) => self.set_msg(e),
            },
            FileOp::Rename { target, input } => match rename_path_safe(&self.root, &target, &input) {
                Ok(dest) => {
                    let name = dest
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("item")
                        .to_string();
                    self.select_path_in_tree(&dest);
                    self.request_git_refresh();
                    self.set_msg(format!("Renamed to {name}"));
                }
                Err(e) => self.set_msg(e),
            },
            FileOp::ConfirmDelete { target, is_dir } => {
                if !is_dir {
                    let _ = save_snapshot(&target, None);
                }
                let name = target
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("item")
                    .to_string();
                match delete_path_safe(&self.root, &target) {
                    Ok(()) => {
                        self.rebuild_rows();
                        if !self.rows.is_empty() {
                            self.sel = self.sel.min(self.rows.len() - 1);
                        }
                        self.request_git_refresh();
                        self.set_msg(if is_dir {
                            format!("Deleted {name}/")
                        } else {
                            format!("Deleted {name} (snapshot saved)")
                        });
                    }
                    Err(e) => self.set_msg(e),
                }
            }
        }
    }

    fn git_color(&self, kind: GitKind) -> Rgb {
        match kind {
            GitKind::Added => self.theme.git_added,
            GitKind::Modified | GitKind::Renamed | GitKind::DirtyDir => self.theme.git_modified,
            GitKind::Untracked => self.theme.git_untracked,
            GitKind::Deleted => self.theme.git_deleted,
            GitKind::Conflict => self.theme.git_conflict,
            GitKind::Ignored => self.theme.git_ignored,
        }
    }

    fn hovered_action(&self) -> Option<BtnAction> {
        let (hr, hc) = (self.hover_row?, self.hover_col?);
        self.hits
            .iter()
            .find(|h| h.row == hr && hc >= h.x0 && hc < h.x1)
            .map(|h| h.action)
    }

    fn draw(&mut self, term: &RawTerminal, sz: TermSize) {
        let cols = sz.cols;
        let rows = sz.rows;
        let t = self.theme.clone();
        let bg = t.sidebar_bg;
        let mut screen_rows: Vec<String> = Vec::with_capacity(rows);
        let hover_row = self.hover_row;
        let hover_col = self.hover_col;
        let mut new_hits = Vec::new();

        // Helper to render sleek, airy clickable pills onto a RowBuf
        let draw_pills = |row_idx: usize,
                          items: &[(&str, BtnAction, bool, bool)],
                          bar_bg: Rgb,
                          hits: &mut Vec<HitBox>|
         -> String {
            let mut rb = RowBuf::new(row_idx + 1, cols, t.fg, bar_bg);
            rb.push(" ", Style::new().bg(bar_bg));
            for (i, &(label, action, active, highlight)) in items.iter().enumerate() {
                if i > 0 {
                    rb.push(" ", Style::new().bg(bar_bg));
                }
                let x0 = rb.used;
                let pill_text = format!(" {label} ");
                let hovered = hover_row == Some(row_idx)
                    && hover_col.is_some_and(|c| c >= x0 && c < x0 + str_width(&pill_text));
                let st = if active {
                    Style::new().fg(t.accent_fg).bg(t.pill_active_bg).bold()
                } else if highlight {
                    Style::new().fg(t.accent_fg).bg(t.unsaved_fg).bold()
                } else if hovered {
                    Style::new().fg(t.heading_fg).bg(t.pill_hover_bg).bold()
                } else {
                    Style::new().fg(t.muted_fg).bg(t.pill_bg)
                };
                rb.push(&pill_text, st);
                let x1 = rb.used;
                if x1 > x0 {
                    hits.push(HitBox {
                        row: row_idx,
                        x0,
                        x1,
                        action,
                    });
                }
            }
            rb.finish(bar_bg)
        };

        // Row 0: Primary action pills (crisp monochrome Nerd Font glyphs, no noisy emojis)
        let compact = cols < 33;
        let top_items: Vec<(&str, BtnAction, bool, bool)> = if compact {
            vec![
                ("Find", BtnAction::Find, false, false),
                ("Search", BtnAction::Search, false, false),
                ("Git", BtnAction::Git, false, false),
                ("◫", BtnAction::Split, false, false),
            ]
        } else {
            vec![
                ("\u{f002} Find", BtnAction::Find, false, false),
                ("\u{f00e} Search", BtnAction::Search, false, false),
                ("\u{e725} Git", BtnAction::Git, false, false),
                ("◫ Split", BtnAction::Split, false, false),
            ]
        };
        if rows >= 1 {
            screen_rows.push(draw_pills(0, &top_items, t.bar_bg, &mut new_hits));
        }

        // Row 1: Segmented filter strip (All · Changed · vs <ref> · ▾ Pick commit/branch)
        let comparing = self.branch_mode || self.compare_ref.is_some();
        let branch_label = if let Some(ref r) = self.compare_ref {
            format!("vs {}", truncate(r, 9))
        } else if let Some(ref b) = self.status.base_branch {
            format!("vs {}", truncate(b, 9))
        } else {
            "vs main".to_string()
        };
        let filter_items = [
            ("All", BtnAction::FilterAll, !self.changes_only && !comparing, false),
            ("Changed", BtnAction::FilterChanged, self.changes_only && !comparing, false),
            (branch_label.as_str(), BtnAction::FilterBranch, comparing, false),
            ("▾", BtnAction::ComparePick, false, false),
        ];
        if rows >= 2 {
            screen_rows.push(draw_pills(1, &filter_items, t.bar_bg, &mut new_hits));
        }

        // Row 2: Project folder + branch + quiet change counts
        if rows >= 3 {
            let mut rb = RowBuf::new(3, cols, t.fg, bg);
            let root_name = self
                .root
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("/");
            rb.push(" ", Style::new().bg(bg));
            rb.push(
                &truncate(root_name, cols.saturating_sub(14)),
                Style::new().fg(t.heading_fg).bg(bg).bold(),
            );
            if self.status.is_repo && !self.status.branch.is_empty() {
                rb.push("  ", Style::new().bg(bg));
                rb.push(
                    &format!("\u{e725} {}", self.status.branch),
                    Style::new().fg(t.dim_fg).bg(bg),
                );
                let (m, u) = self.status.summary_counts();
                if m > 0 {
                    rb.push(&format!(" ~{m}"), Style::new().fg(t.git_modified).bg(bg));
                }
                if u > 0 {
                    rb.push(&format!(" ?{u}"), Style::new().fg(t.git_untracked).bg(bg));
                }
            }
            screen_rows.push(rb.finish(bg));
        }

        // Row 3: Subtle hairline separator (or hover tooltip / notice)
        let tip = self
            .hovered_action()
            .map(|a| a.tooltip().to_string())
            .or_else(|| {
                self.status_msg
                    .as_ref()
                    .filter(|(_, exp)| Instant::now() < *exp)
                    .map(|(m, _)| m.clone())
            });
        if rows >= 4 {
            let mut rb = RowBuf::new(4, cols, t.dim_fg, bg);
            if let Some(msg) = tip {
                rb.push(
                    &format!(" {}", truncate(&msg, cols.saturating_sub(2))),
                    Style::new().fg(t.accent).bg(bg).italic(),
                );
            } else {
                rb.push(&"─".repeat(cols), Style::new().fg(t.guide_fg).bg(bg));
            }
            screen_rows.push(rb.finish(bg));
        }

        // Tree viewport: rows 4 .. rows - footer_rows
        let tree_start = 4usize;
        let has_op_bar = self.file_op.is_some();
        let footer_rows = 2usize + if has_op_bar { 1 } else { 0 };
        let tree_h = rows.saturating_sub(tree_start + footer_rows);

        if self.follow_sel {
            if self.sel < self.top {
                self.top = self.sel;
            } else if tree_h > 0 && self.sel >= self.top + tree_h {
                self.top = self.sel + 1 - tree_h;
            }
        } else {
            let max_top = self.rows.len().saturating_sub(tree_h);
            if self.top > max_top {
                self.top = max_top;
            }
        }

        for i in 0..tree_h {
            let screen_row = tree_start + i;
            let idx = self.top + i;
            let mut rb = RowBuf::new(screen_row + 1, cols, t.fg, bg);

            if let Some(item) = self.rows.get(idx) {
                let is_sel = idx == self.sel;
                let is_active = self.active_file.as_ref() == Some(&item.path);
                let is_hover = self.hover_row == Some(screen_row);
                let row_bg = if is_sel {
                    t.row_sel_bg
                } else if is_hover {
                    t.hover_bg
                } else {
                    bg
                };

                // Subtle active-file accent bar
                if is_active {
                    rb.push("▎", Style::new().fg(t.accent).bg(row_bg));
                } else {
                    rb.push(" ", Style::new().bg(row_bg));
                }

                // Barely-there indent guides
                for _ in 0..item.depth {
                    rb.push("│ ", Style::new().fg(t.guide_fg).bg(row_bg));
                }

                // Disclosure chevron
                if item.is_dir {
                    let open = self.expanded.contains(&item.rel);
                    rb.push(
                        if open { "▾ " } else { "▸ " },
                        Style::new().fg(t.dim_fg).bg(row_bg),
                    );
                } else {
                    rb.push("  ", Style::new().bg(row_bg));
                }

                // Nerd Font icon
                let open = item.is_dir && self.expanded.contains(&item.rel);
                let (glyph, icon_rgb) = icon_for(&item.name, item.is_dir, open, t.light);
                rb.push(glyph, Style::new().fg(icon_rgb).bg(row_bg));
                rb.push(" ", Style::new().bg(row_bg));

                // Git status & filename color
                let git_info = self.status.of(&item.rel, item.is_dir);
                let mut name_st = Style::new().bg(row_bg);
                let mut badge = "";
                if let Some((kind, xy)) = git_info {
                    name_st = name_st.fg(self.git_color(kind));
                    if kind == GitKind::Conflict {
                        name_st = name_st.bold();
                    }
                    if item.deleted {
                        name_st = name_st.strike();
                    }
                    badge = xy.trim();
                } else {
                    name_st = name_st.fg(if is_sel || is_active { t.heading_fg } else { t.fg });
                }
                if is_active {
                    name_st = name_st.bold();
                }

                let badge_w = if badge.is_empty() { 0 } else { badge.len() + 2 };
                let avail = cols.saturating_sub(rb.used + badge_w + 1);
                rb.push(&truncate(&item.name, avail), name_st);

                if !badge.is_empty() && cols > rb.used + badge_w {
                    let pad = cols - rb.used - badge_w;
                    rb.push(&" ".repeat(pad), Style::new().bg(row_bg));
                    let badge_fg = git_info.map(|(k, _)| self.git_color(k)).unwrap_or(t.dim_fg);
                    rb.push(badge, Style::new().fg(badge_fg).bg(row_bg).bold());
                    rb.push(" ", Style::new().bg(row_bg));
                }

                screen_rows.push(rb.finish(row_bg));
            } else {
                if i == 1 && self.rows.is_empty() {
                    let empty_msg = if self.changes_only {
                        "  No changed files"
                    } else {
                        "  (empty folder)"
                    };
                    rb.push(empty_msg, Style::new().fg(t.dim_fg).bg(bg).italic());
                }
                screen_rows.push(rb.finish(bg));
            }
        }

        // Optional inline Context Menu / File-Operation prompt row right above the footer
        if let Some(ref op) = self.file_op {
            if rows >= tree_start + 3 {
                let op_row = rows - 3;
                match op {
                    FileOp::Menu(_) => {
                        let ctx_items: Vec<(&str, BtnAction, bool, bool)> = if compact {
                            vec![
                                ("+F", BtnAction::CtxNewFile, false, false),
                                ("+D", BtnAction::CtxNewDir, false, false),
                                ("Ren", BtnAction::CtxRename, false, false),
                                ("Del", BtnAction::CtxDelete, false, true),
                                ("Diff", BtnAction::CtxDiff, false, false),
                                ("×", BtnAction::CtxCancel, false, false),
                            ]
                        } else {
                            vec![
                                ("+File", BtnAction::CtxNewFile, false, false),
                                ("+Dir", BtnAction::CtxNewDir, false, false),
                                ("Rename", BtnAction::CtxRename, false, false),
                                ("Del", BtnAction::CtxDelete, false, true),
                                ("Diff", BtnAction::CtxDiff, false, false),
                                ("×", BtnAction::CtxCancel, false, false),
                            ]
                        };
                        screen_rows.push(draw_pills(op_row, &ctx_items, t.bar_bg, &mut new_hits));
                    }
                    FileOp::NewFile { input, .. }
                    | FileOp::NewDir { input, .. }
                    | FileOp::Rename { input, .. } => {
                        let prompt = match op {
                            FileOp::NewFile { .. } => " +File: ",
                            FileOp::NewDir { .. } => " +Dir: ",
                            FileOp::Rename { .. } => " Ren: ",
                            _ => " ",
                        };
                        let mut rb = RowBuf::new(op_row + 1, cols, t.fg, t.tab_active_bg);
                        rb.push(prompt, Style::new().fg(t.accent).bg(t.tab_active_bg).bold());
                        let avail = cols.saturating_sub(rb.used + 2);
                        let shown = if input.len() > avail {
                            &input[input.len() - avail..]
                        } else {
                            input.as_str()
                        };
                        rb.push(shown, Style::new().fg(t.heading_fg).bg(t.tab_active_bg));
                        rb.push("▏", Style::new().fg(t.accent).bg(t.tab_active_bg));
                        screen_rows.push(rb.finish(t.tab_active_bg));
                    }
                    FileOp::ConfirmDelete { target, is_dir } => {
                        let name = target.file_name().and_then(|s| s.to_str()).unwrap_or("item");
                        let lbl = if *is_dir {
                            format!("Del {}/?", truncate(name, 10))
                        } else {
                            format!("Del {}?", truncate(name, 11))
                        };
                        let items = [
                            (lbl.as_str(), BtnAction::CtxConfirmDelete, false, true),
                            ("No", BtnAction::CtxCancel, false, false),
                        ];
                        screen_rows.push(draw_pills(op_row, &items, t.bar_bg, &mut new_hits));
                    }
                }
            }
        }

        // Footer separator + bottom utility pills
        if rows >= tree_start + 2 {
            let sep_row = rows - 2;
            let mut rb = RowBuf::new(sep_row + 1, cols, t.guide_fg, bg);
            rb.push(&"─".repeat(cols), Style::new().fg(t.guide_fg).bg(bg));
            screen_rows.push(rb.finish(bg));

            let term_label = if self.missing_term {
                "+ Term"
            } else if compact {
                "Term"
            } else {
                "▸_ Term"
            };
            let follow_label = if self.settings.follow_file { "◉" } else { "○" };
            let bot_items = [
                ("+", BtnAction::NewMenu, self.file_op.is_some(), false),
                (if compact { "Hist" } else { "History" }, BtnAction::History, false, false),
                (term_label, BtnAction::Terminal, false, self.missing_term),
                (follow_label, BtnAction::Follow, self.settings.follow_file, false),
                ("?", BtnAction::Help, false, false),
            ];
            screen_rows.push(draw_pills(rows - 1, &bot_items, t.bar_bg, &mut new_hits));
        }

        self.hits = new_hits;
        let diff_frame = self.screen.diff(cols, screen_rows);
        if !diff_frame.is_empty() {
            let _ = term.write_all(&diff_frame);
        }
    }

    fn handle_event(&mut self, ev: Event, sz: TermSize) -> (bool, bool) {
        match ev {
            Event::ThemeColor { is_bg, rgb } => {
                let prev = (self.term_bg, self.term_fg);
                if is_bg {
                    self.term_bg = Some(rgb);
                } else {
                    self.term_fg = Some(rgb);
                }
                if (self.term_bg, self.term_fg) == prev {
                    return (true, false);
                }
                self.theme = Theme::from_terminal(self.term_bg, self.term_fg, None);
                self.screen.invalidate();
            }
            Event::ColorScheme { light } => {
                self.term_bg = None;
                self.term_fg = None;
                self.theme = Theme::from_terminal(None, None, Some(light));
                self.screen.invalidate();
            }
            Event::Mouse { kind, col, row, .. } => {
                if matches!(kind, MouseKind::Move) {
                    let prev_row = self.hover_row;
                    let prev_act = self.hovered_action();
                    self.hover_row = Some(row);
                    self.hover_col = Some(col);
                    let next_act = self.hovered_action();
                    // Only redraw if hovered row or hovered toolbar pill actually changed!
                    let changed = prev_row != Some(row) || prev_act != next_act;
                    return (true, changed);
                }
                self.hover_row = Some(row);
                self.hover_col = Some(col);
                match kind {
                    MouseKind::Move => return (true, false),
                    MouseKind::ScrollUp => {
                        self.follow_sel = false;
                        self.top = self.top.saturating_sub(1);
                    }
                    MouseKind::ScrollDown => {
                        self.follow_sel = false;
                        let tree_h = sz.rows.saturating_sub(6);
                        let max_top = self.rows.len().saturating_sub(tree_h);
                        self.top = (self.top + 1).min(max_top);
                    }
                    MouseKind::Down(MouseBtn::Left) => {
                        if let Some(hit) = self
                            .hits
                            .iter()
                            .find(|h| h.row == row && col >= h.x0 && col < h.x1)
                            .cloned()
                        {
                            self.trigger_action(hit.action);
                            return (true, true);
                        }
                        let footer_rows = 2 + if self.file_op.is_some() { 1 } else { 0 };
                        if row >= 4 && row + footer_rows < sz.rows {
                            self.file_op = None;
                            let idx = self.top + (row - 4);
                            if idx < self.rows.len() {
                                self.sel = idx;
                                self.open_row(idx, false, true);
                            }
                        }
                    }
                    MouseKind::Down(MouseBtn::Right) => {
                        let footer_rows = 2 + if self.file_op.is_some() { 1 } else { 0 };
                        if row >= 4 && row + footer_rows < sz.rows {
                            let idx = self.top + (row - 4);
                            if idx < self.rows.len() {
                                self.sel = idx;
                                self.file_op = Some(FileOp::Menu(idx));
                            }
                        }
                    }
                    _ => return (true, false),
                }
            }
            Event::Key(key, mods) => {
                if mods.ctrl && key == Key::Char('c') {
                    return (false, false);
                }
                // Handle active inline file-operation prompt/confirmation first
                if let Some(op) = self.file_op.as_mut() {
                    match op {
                        FileOp::NewFile { input, .. }
                        | FileOp::NewDir { input, .. }
                        | FileOp::Rename { input, .. } => {
                            match key {
                                Key::Esc => self.file_op = None,
                                Key::Enter => self.commit_file_op(),
                                Key::Backspace => {
                                    input.pop();
                                }
                                Key::Char(c) if !mods.ctrl && !mods.cmd && !mods.alt => {
                                    input.push(c);
                                }
                                _ => {}
                            }
                            return (true, true);
                        }
                        FileOp::ConfirmDelete { .. } => {
                            match key {
                                Key::Enter | Key::Char('y') | Key::Char('Y') => self.commit_file_op(),
                                Key::Esc | Key::Char('n') | Key::Char('N') => self.file_op = None,
                                _ => {}
                            }
                            return (true, true);
                        }
                        FileOp::Menu(_) => {
                            if key == Key::Esc {
                                self.file_op = None;
                                return (true, true);
                            }
                        }
                    }
                }
                if (mods.ctrl || mods.cmd) && key == Key::Char('p') {
                    self.trigger_action(BtnAction::Find);
                    return (true, true);
                }
                match key {
                    Key::Char('q') if mods.none() => return (false, false),
                    Key::Down | Key::Char('j') if mods.none() => {
                        if !self.rows.is_empty() {
                            self.sel = (self.sel + 1).min(self.rows.len() - 1);
                            self.follow_sel = true;
                        }
                    }
                    Key::Up | Key::Char('k') if mods.none() => {
                        self.sel = self.sel.saturating_sub(1);
                        self.follow_sel = true;
                    }
                    Key::Home | Key::Char('g') if mods.none() => {
                        self.sel = 0;
                        self.follow_sel = true;
                    }
                    Key::End | Key::Char('G') => {
                        self.sel = self.rows.len().saturating_sub(1);
                        self.follow_sel = true;
                    }
                    Key::PageDown => {
                        let step = sz.rows.saturating_sub(6).max(1) / 2;
                        if !self.rows.is_empty() {
                            self.sel = (self.sel + step).min(self.rows.len() - 1);
                            self.follow_sel = true;
                        }
                    }
                    Key::PageUp => {
                        let step = sz.rows.saturating_sub(6).max(1) / 2;
                        self.sel = self.sel.saturating_sub(step);
                        self.follow_sel = true;
                    }
                    Key::Right | Key::Char('l') if mods.none() => {
                        if let Some(r) = self.rows.get(self.sel).cloned() {
                            if r.is_dir {
                                if !self.expanded.contains(&r.rel) {
                                    self.expanded.insert(r.rel);
                                    self.rebuild_rows();
                                } else if self.sel + 1 < self.rows.len() {
                                    self.sel += 1;
                                }
                            }
                        }
                    }
                    Key::Left | Key::Char('h') if mods.none() => {
                        if let Some(r) = self.rows.get(self.sel).cloned() {
                            if r.is_dir && self.expanded.contains(&r.rel) {
                                self.expanded.remove(&r.rel);
                                self.rebuild_rows();
                            } else if let Some((parent, _)) = r.rel.rsplit_once('/') {
                                if let Some(pidx) = self.rows.iter().position(|x| x.rel == parent) {
                                    self.sel = pidx;
                                }
                            }
                        }
                    }
                    Key::Enter => self.open_row(self.sel, false, true),
                    Key::Char('o') | Key::Char(' ') if mods.none() => {
                        self.open_row(self.sel, false, false);
                    }
                    Key::Char('a') if mods.none() => self.start_new_file(),
                    Key::Char('A') => self.start_new_dir(),
                    Key::Char('R') | Key::F(2) => self.start_rename(),
                    Key::Char('D') | Key::Delete => self.start_delete(),
                    Key::Char('d') if mods.none() => self.open_row(self.sel, true, true),
                    Key::Char('/') if mods.none() => self.trigger_action(BtnAction::Find),
                    Key::Char('c') if mods.none() => {
                        self.changes_only = !self.changes_only;
                        self.rebuild_rows();
                    }
                    Key::Char('b') if mods.none() => self.trigger_action(BtnAction::FilterBranch),
                    Key::Char('B') => self.trigger_action(BtnAction::ComparePick),
                    Key::Char('i') if mods.none() => {
                        self.settings.show_ignored = !self.settings.show_ignored;
                        save_settings(&self.settings);
                        self.rebuild_rows();
                        self.set_msg(if self.settings.show_ignored {
                            "Showing ignored files"
                        } else {
                            "Hiding ignored files"
                        });
                    }
                    Key::Char('f') if mods.none() => self.trigger_action(BtnAction::Follow),
                    Key::Char('r') if mods.none() => {
                        self.request_git_refresh();
                        self.rebuild_rows();
                        self.set_msg("Refreshed");
                    }
                    Key::Char('?') | Key::F(1) => self.trigger_action(BtnAction::Help),
                    _ => return (true, false),
                }
            }
            _ => return (true, false),
        }
        (true, true)
    }
}

fn wake_pipe(fd: RawFd) {
    unsafe {
        let b = 1u8;
        libc::write(fd, &b as *const u8 as *const libc::c_void, 1);
    }
}

fn follow_terminal_events(block_id: String, tx: Sender<PathBuf>, wake_fd: RawFd) {
    let Ok(mut child) = Command::new("rex")
        .args(["events", "-s", &block_id, "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return;
    };
    let Some(stdout) = child.stdout.take() else {
        return;
    };
    for line in BufReader::new(stdout).lines().map_while(Result::ok) {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        let Some(ev) = v.pointer("/payload/event") else {
            continue;
        };
        let ev_type = ev.get("type").and_then(|s| s.as_str()).unwrap_or("");
        let payload = ev.get("payload");
        if ev_type == "block_closed"
            && payload.and_then(|p| p.get("block_id")).and_then(|s| s.as_str())
                == Some(block_id.as_str())
        {
            break;
        }
        if ev_type != "block_event"
            || payload.and_then(|p| p.get("block_id")).and_then(|s| s.as_str())
                != Some(block_id.as_str())
        {
            continue;
        }
        let name = payload.and_then(|p| p.get("name")).and_then(|s| s.as_str()).unwrap_or("");
        let data = payload.and_then(|p| p.get("payload"));
        let cwd = if name == "pwd_changed" {
            data.and_then(|d| d.get("pwd"))
                .and_then(|s| s.as_str())
                .map(|u| u.strip_prefix("file://").unwrap_or(u))
                .map(|u| {
                    // Strip optional hostname before first /
                    if let Some(pos) = u.find('/') {
                        &u[pos..]
                    } else {
                        u
                    }
                })
                .map(percent_decode)
        } else if name == "process_changed" {
            data.and_then(|d| d.pointer("/foreground/cwd"))
                .and_then(|s| s.as_str())
                .map(String::from)
        } else {
            None
        };
        if let Some(dir) = cwd {
            let p = PathBuf::from(dir);
            if p.is_dir() {
                let target = toplevel(&p).unwrap_or(p);
                let _ = tx.send(target);
                wake_pipe(wake_fd);
            }
        }
    }
    let _ = child.kill();
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(v) = u8::from_str_radix(hex, 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn run_sidebar(root: PathBuf, follow_term: Option<String>, open_finder: bool) -> std::io::Result<()> {
    // Self-pipe to wake poll() cleanly when IPC/git/cwd threads have updates
    let mut pipe_fds = [0i32; 2];
    unsafe {
        libc::pipe(pipe_fds.as_mut_ptr());
        libc::fcntl(pipe_fds[0], libc::F_SETFL, libc::O_NONBLOCK);
        libc::fcntl(pipe_fds[1], libc::F_SETFL, libc::O_NONBLOCK);
    }

    let (ipc_tx, ipc_rx) = mpsc::channel();
    let rex_block = std::env::var("REX_BLOCK")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| whoami().map(|w| w.block_id))
        .unwrap_or_default();
    let sock_path = if !rex_block.is_empty() {
        let p = pane_socket(&rex_block);
        let _ = spawn_socket_server(p.clone(), ipc_tx, Some(pipe_fds[1]));
        Some(p)
    } else {
        None
    };

    // Disable 1003h mouse-move spam across the remote Rex link for zero-lag snappiness
    let term = RawTerminal::enter(false, false)?;
    let mut sb = Sidebar::new(root, follow_term, ipc_rx, pipe_fds[1]);
    if open_finder {
        sb.trigger_action(BtnAction::Find);
    }

    let mut sz = TermSize::query(libc::STDIN_FILENO);
    let mut input_buf = Vec::new();
    let mut dirty = true;
    let mut last_theme_poll = Instant::now();
    let mut last_input_at = Instant::now();

    loop {
        // Drain background git updates (only redraw if status actually changed!)
        while let Ok((r, cref, bm, st)) = sb.git_rx.try_recv() {
            if r == sb.root && cref == sb.compare_ref && bm == sb.branch_mode {
                let changed = st.branch != sb.status.branch
                    || st.base_branch != sb.status.base_branch
                    || st.base_error != sb.status.base_error
                    || st.files != sb.status.files
                    || st.dirs != sb.status.dirs;
                if let Some(ref err) = st.base_error {
                    sb.set_msg(err.clone());
                    sb.branch_mode = false;
                    sb.compare_ref = None;
                }
                sb.status = st;
                if changed {
                    sb.rebuild_rows();
                    dirty = true;
                }
            }
        }
        // Drain terminal cwd updates
        while let Ok(new_root) = sb.cwd_rx.try_recv() {
            sb.set_root(new_root);
            dirty = true;
        }
        // Drain IPC messages (reveal active file, missing terminal notice, refresh)
        while let Ok(msg) = sb.ipc_rx.try_recv() {
            match msg {
                IpcMsg::Reveal { path } => {
                    sb.reveal_path(Path::new(&path));
                    dirty = true;
                }
                IpcMsg::Notify {
                    active_file,
                    missing_term,
                } => {
                    if let Some(f) = active_file {
                        sb.reveal_path(Path::new(&f));
                    }
                    if let Some(m) = missing_term {
                        sb.missing_term = m;
                    }
                    dirty = true;
                }
                IpcMsg::SetCompareRef { git_ref, label } => {
                    let clean = git_ref.filter(|r| !r.is_empty() && r != "HEAD");
                    sb.branch_mode = false;
                    sb.changes_only = clean.is_some();
                    if let Some(ref r) = clean {
                        sb.set_msg(format!("Comparing against {}", label.as_deref().unwrap_or(r)));
                    } else {
                        sb.set_msg("Comparing against HEAD");
                    }
                    sb.compare_ref = clean;
                    sb.request_git_refresh();
                    dirty = true;
                }
                IpcMsg::Refresh => {
                    sb.request_git_refresh();
                    sb.rebuild_rows();
                    dirty = true;
                }
                _ => {}
            }
        }

        let cur_sz = TermSize::query(libc::STDIN_FILENO);
        if take_resized() || cur_sz != sz {
            sz = cur_sz;
            sb.screen.invalidate();
            dirty = true;
        }
        if sb.last_git_poll.elapsed() >= Duration::from_secs(3) {
            sb.request_git_refresh();
        }
        if last_theme_poll.elapsed() >= Duration::from_secs(3)
            && last_input_at.elapsed() >= Duration::from_millis(500)
        {
            last_theme_poll = Instant::now();
            term.query_theme();
        }
        if dirty {
            sb.draw(&term, sz);
            dirty = false;
        }

        let mut fds = [
            libc::pollfd {
                fd: libc::STDIN_FILENO,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: pipe_fds[0],
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, 500) };
        if rc > 0 {
            if (fds[1].revents & libc::POLLIN) != 0 {
                let mut sink = [0u8; 64];
                while unsafe { libc::read(pipe_fds[0], sink.as_mut_ptr() as *mut _, 64) } > 0 {}
            }
            if (fds[0].revents & (libc::POLLHUP | libc::POLLERR)) != 0 {
                break;
            }
            if (fds[0].revents & libc::POLLIN) != 0 {
                match drain_stdin(&mut input_buf) {
                    Ok(true) => {}
                    _ => break,
                }
                last_input_at = Instant::now();
                for ev in parse_events(&mut input_buf) {
                    if matches!(ev, Event::ColorScheme { .. }) {
                        term.query_theme();
                    }
                    let (keep, changed) = sb.handle_event(ev, sz);
                    if !keep {
                        if let Some(p) = sock_path {
                            let _ = fs::remove_file(p);
                        }
                        unsafe {
                            libc::close(pipe_fds[0]);
                            libc::close(pipe_fds[1]);
                        }
                        return Ok(());
                    }
                    if changed {
                        dirty = true;
                    }
                }
            }
        }
    }

    if let Some(p) = sock_path {
        let _ = fs::remove_file(p);
    }
    unsafe {
        libc::close(pipe_fds[0]);
        libc::close(pipe_fds[1]);
    }
    Ok(())
}

fn validate_rel_name(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_matches('/');
    if trimmed.is_empty() {
        return Err("Name cannot be empty".into());
    }
    for part in trimmed.split('/') {
        if part.is_empty() || part == "." || part == ".." || part.contains('\0') {
            return Err(format!("Invalid path segment: {trimmed}"));
        }
    }
    Ok(trimmed.to_string())
}

fn ensure_within_root(root: &Path, path: &Path) -> Result<(), String> {
    let canon_root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let check_base = if path.exists() {
        fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
    } else if let Some(parent) = path.parent() {
        let cp = fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
        cp.join(path.file_name().unwrap_or_default())
    } else {
        path.to_path_buf()
    };
    if !check_base.starts_with(&canon_root) || check_base == canon_root {
        return Err("Refusing operation outside project root".into());
    }
    Ok(())
}

fn create_file_in(root: &Path, dir: &Path, raw: &str) -> Result<PathBuf, String> {
    let rel = validate_rel_name(raw)?;
    let dest = dir.join(&rel);
    if dest.exists() {
        return Err(format!("Already exists: {rel}"));
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Failed creating folder: {e}"))?;
    }
    ensure_within_root(root, &dest)?;
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&dest)
        .map_err(|e| format!("Failed creating file: {e}"))?;
    Ok(dest)
}

fn create_dir_in(root: &Path, dir: &Path, raw: &str) -> Result<PathBuf, String> {
    let rel = validate_rel_name(raw)?;
    let dest = dir.join(&rel);
    if dest.exists() {
        return Err(format!("Already exists: {rel}"));
    }
    fs::create_dir_all(&dest).map_err(|e| format!("Failed creating folder: {e}"))?;
    ensure_within_root(root, &dest)?;
    Ok(dest)
}

fn rename_path_safe(root: &Path, target: &Path, raw: &str) -> Result<PathBuf, String> {
    let rel = validate_rel_name(raw)?;
    ensure_within_root(root, target)?;
    let parent = target.parent().ok_or_else(|| "Invalid parent".to_string())?;
    let dest = parent.join(&rel);
    if dest == target {
        return Ok(dest);
    }
    if dest.exists() {
        return Err(format!("Already exists: {rel}"));
    }
    if let Some(dp) = dest.parent() {
        fs::create_dir_all(dp).map_err(|e| format!("Failed creating folder: {e}"))?;
    }
    ensure_within_root(root, &dest)?;
    fs::rename(target, &dest).map_err(|e| format!("Rename failed: {e}"))?;
    Ok(dest)
}

fn delete_path_safe(root: &Path, target: &Path) -> Result<(), String> {
    ensure_within_root(root, target)?;
    if target.is_dir() {
        fs::remove_dir_all(target).map_err(|e| format!("Delete folder failed: {e}"))?;
    } else {
        fs::remove_file(target).map_err(|e| format!("Delete file failed: {e}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sidebar_file_ops_create_rename_delete() {
        let root = std::env::temp_dir().join(format!("rexbench-sb-ops-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        // Reject traversal & empty names
        assert!(create_file_in(&root, &root, "").is_err());
        assert!(create_file_in(&root, &root, "../escape.txt").is_err());

        // Create nested file
        let f = create_file_in(&root, &root, "sub/hello.rs").unwrap();
        assert!(f.is_file());
        // Refuse overwrite
        assert!(create_file_in(&root, &root, "sub/hello.rs").is_err());

        // Create folder
        let d = create_dir_in(&root, &root, "sub/nested").unwrap();
        assert!(d.is_dir());

        // Rename file
        let f2 = rename_path_safe(&root, &f, "world.rs").unwrap();
        assert!(f2.is_file() && !f.exists());

        // Delete file and folder
        delete_path_safe(&root, &f2).unwrap();
        assert!(!f2.exists());
        delete_path_safe(&root, &d).unwrap();
        assert!(!d.exists());

        // Never allow deleting project root
        assert!(delete_path_safe(&root, &root).is_err());

        let _ = fs::remove_dir_all(&root);
    }
}
