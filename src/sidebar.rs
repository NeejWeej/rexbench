//! Sleek, uncramped VS Code + GitLens-style Accordion Sidebar (strictly scoped to this workspace):
//! - Clean 1-row top action bar (`Find`, `Search`, `Git`, `Split`)
//! - Optional VS Code-style Workspace Trust banner (`🔒 Restricted · [ Trust ]`)
//! - Collapsible accordion sections in one smoothly scrollable view:
//!   1. `CHANGED` (GitLens-style flat changed files + `Compare ▾` any commit/branch)
//!   2. `FILES` (compact single-child folder folding, 1-cell indent, strictly inside project root)
//!   3. `COMMITS` (recent commits — click any commit to compare against it!)
//! - Full vertical & horizontal scrolling (batched wheel, Shift+wheel, clickable/draggable
//!   right vertical scrollbar & bottom horizontal scrollbar)
//! - Plain-English footer (`+ New`, `History`, `+ Shell` / `Restore Shell`, `Help`)
//! - Safe inline file operations (`+File`, `+Dir`, `Rename`, `Del` with History backup).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::io::RawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use crate::fuzzy::{fuzzy_match, list_project_files, parse_query};
use crate::git::{
    GitKind, GitRefItem, GitStatus, git_head_fingerprint, recent_commits, run_git_status_msg,
    toplevel,
};
use crate::history::save_snapshot;
use crate::ipc::{
    IpcMsg, Settings, load_current_file, load_focused_editor, load_settings,
    open_target_candidates, pane_socket, save_focused_editor, save_settings, save_sidebar_ratio,
    send_msg_wait, set_sidebar_collapsed, spawn_socket_server,
};
use crate::modals::search::{SearchHit, run_rg_search};
use crate::rex::{
    LABEL_EDITOR, LABEL_TERM, focus_block, new_split, session_view, sidebar_ratio, whoami,
    window_blocks,
};
use crate::term::{
    Event, Key, Modifiers, MouseBtn, MouseKind, RawTerminal, TermSize, drain_stdin,
    parse_events_opts, take_resized,
};
use crate::theme::{
    CursorState, LineInput, Rgb, RowBuf, ScreenDiff, Style, Theme, icon_for, str_width, truncate,
};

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
enum SectionId {
    Changed,
    Files,
    Commits,
}

#[derive(Debug, Clone)]
enum SidebarRow {
    Header {
        section: SectionId,
        title: String,
        expanded: bool,
        right_pill: Option<(String, BtnAction, bool)>,
        reset_pill: Option<BtnAction>,
    },
    ChangedFile {
        path: PathBuf,
        rel: String,
        name: String,
        parent_dir: String,
        kind: GitKind,
        xy: String,
        deleted: bool,
    },
    Tree(TreeRow),
    CommitEntry {
        item: GitRefItem,
        active: bool,
    },
    Hint(String),
}

impl SidebarRow {
    fn key(&self) -> String {
        match self {
            Self::Header { section, .. } => format!("hdr:{section:?}"),
            Self::ChangedFile { rel, .. } => format!("chg:{rel}"),
            Self::Tree(t) => format!("tree:{}", t.rel),
            Self::CommitEntry { item, .. } => format!("cmt:{}", item.git_ref),
            Self::Hint(s) => format!("hint:{s}"),
        }
    }

    fn file_path(&self) -> Option<(&Path, bool, bool)> {
        match self {
            Self::ChangedFile { path, deleted, .. } => Some((path.as_path(), false, *deleted)),
            Self::Tree(t) => Some((t.path.as_path(), t.is_dir, t.deleted)),
            _ => None,
        }
    }

    fn display_width(&self) -> usize {
        match self {
            Self::Header { title, .. } => str_width(title) + 14,
            Self::ChangedFile { name, parent_dir, .. } => {
                6 + str_width(name) + if parent_dir.is_empty() { 0 } else { 2 + str_width(parent_dir) } + 2
            }
            Self::Tree(t) => 1 + t.depth + 2 + 2 + str_width(&t.name) + 4,
            Self::CommitEntry { item, .. } => 12 + str_width(&item.subject) + str_width(&item.when) + 4,
            Self::Hint(s) => str_width(s) + 4,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BtnAction {
    Find,
    Search,
    Git,
    Split,
    Collapse,
    TrustWorkspace,
    ToggleFollow,
    ComparePick,
    CompareReset,
    NewMenu,
    History,
    Terminal,
    Settings,
    Help,
    // Inline sidebar Find & Search actions
    FindBox,
    FindClose,
    SearchBox,
    SearchCase,
    SearchWord,
    SearchRegex,
    SearchExtAll,
    SearchExt(usize),
    SearchClose,
    // Inline sidebar Git Source Control actions
    GitCommitBox,
    GitDoCommit,
    GitStageAll,
    GitFullScreen,
    GitOpenBrowser,
    GitClose,
    GitStageFile(usize),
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
            Self::Find => "Toggle inline fuzzy file finder right here in the sidebar (Cmd+Shift+O for modal)",
            Self::FindBox => "Type file name to fuzzy-find (supports file.rs:42)",
            Self::FindClose => "Close inline Find and return to Explorer (Esc)",
            Self::Search => "Toggle inline project search right here in the sidebar (Cmd+Shift+F for modal)",
            Self::SearchBox => "Type text to search (supports in:dir/, not:dir/, dir:~/other)",
            Self::SearchCase => "Toggle Match Case (Aa)",
            Self::SearchWord => "Toggle Whole Word (ab)",
            Self::SearchRegex => "Toggle Regular Expression (.*)",
            Self::SearchExtAll => "Search all file types",
            Self::SearchExt(_) => "Toggle filtering search results to this file type",
            Self::SearchClose => "Close inline Search and return to Explorer (Esc)",
            Self::Git => "Toggle inline Source Control right here in the sidebar (Cmd+Shift+G for full modal)",
            Self::GitCommitBox => "Write a commit message (Enter to commit)",
            Self::GitDoCommit => "Commit staged changes (stages all if none staged)",
            Self::GitStageAll => "Stage all changes (git add -A)",
            Self::GitFullScreen => "Open full-screen Git modal (side-by-side diff, compare & lazygit)",
            Self::GitOpenBrowser => "Open Git diff (Split & Unified) in your browser via Live Server",
            Self::GitClose => "Close inline Git and return to Explorer (Esc)",
            Self::GitStageFile(_) => "Stage or unstage this file (Space)",
            Self::Split => "Open a second editor pane side by side",
            Self::Collapse => "Collapse sidebar to give full width to the editor (Cmd+Shift+E)",
            Self::TrustWorkspace => "Trust this workspace to enable LSP Go-to-Definition & linters",
            Self::ToggleFollow => "Toggle auto-reveal of active editor file in folder view (f)",
            Self::ComparePick => "Compare working tree against any commit or branch (B)",
            Self::CompareReset => "Reset comparison back to HEAD",
            Self::NewMenu => "Create file/folder, rename, or delete (right-click item, or a/A/R/D)",
            Self::History => "Restore earlier saved versions of current file",
            Self::Terminal => "Open a new integrated terminal tab (Ctrl+T in editor)",
            Self::Settings => "Open Rexbench Settings tab (editor & workspace preferences)",
            Self::Help => "Show mouse & keyboard cheat sheet (?)",
            Self::CtxDiff => "Open git diff for selected file",
            Self::CtxNewFile => "Create a new file in this folder (a)",
            Self::CtxNewDir => "Create a new folder here (A)",
            Self::CtxRename => "Rename selected file or folder (R / F2)",
            Self::CtxDelete => "Delete selected file or folder (D)",
            Self::CtxConfirmDelete => "Confirm delete (files saved to File History first)",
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

#[derive(Debug, Clone)]
enum SearchRow {
    FileHeader {
        rel: String,
        count: usize,
        collapsed: bool,
    },
    Match(SearchHit),
}

struct SidebarFind {
    open: bool,
    query: LineInput,
    input_x0: usize,
    all_files: Vec<String>,
    results: Vec<(String, Vec<usize>)>,
    sel: usize,
    top: usize,
}

impl SidebarFind {
    fn new() -> Self {
        Self {
            open: false,
            query: LineInput::new(String::new()),
            input_x0: 4,
            all_files: Vec::new(),
            results: Vec::new(),
            sel: 0,
            top: 0,
        }
    }

    fn reload_files(&mut self, root: &Path) {
        self.all_files = list_project_files(root);
        self.filter();
    }

    fn filter(&mut self) {
        let (q_part, _, _) = parse_query(self.query.as_str());
        let q_lower = q_part.trim().to_ascii_lowercase();
        if q_lower.is_empty() {
            self.results = self
                .all_files
                .iter()
                .take(200)
                .map(|p| (p.clone(), Vec::new()))
                .collect();
        } else {
            let mut scored: Vec<(i32, String, Vec<usize>)> = self
                .all_files
                .iter()
                .filter_map(|p| fuzzy_match(&q_lower, p).map(|m| (m.score, p.clone(), m.positions)))
                .collect();
            scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.len().cmp(&b.1.len())));
            self.results = scored
                .into_iter()
                .take(200)
                .map(|(_, p, pos)| (p, pos))
                .collect();
        }
        self.sel = 0;
        self.top = 0;
    }
}

struct SidebarSearch {
    open: bool,
    query: LineInput,
    match_case: bool,
    whole_word: bool,
    use_regex: bool,
    top_exts: Vec<String>,
    active_exts: HashSet<String>,
    collapsed_files: HashSet<String>,
    last_hits: Vec<SearchHit>,
    input_x0: usize,
    rows: Vec<SearchRow>,
    match_count: usize,
    sel: usize,
    top: usize,
    pending_at: Option<Instant>,
    searching: bool,
    req_seq: u64,
    tx: Sender<(u64, PathBuf, String, HashSet<String>, bool, bool, bool)>,
    rx: Receiver<(u64, Vec<SearchHit>)>,
}

impl SidebarSearch {
    fn new(wake_fd: RawFd) -> Self {
        let (tx, req_rx) =
            mpsc::channel::<(u64, PathBuf, String, HashSet<String>, bool, bool, bool)>();
        let (res_tx, rx) = mpsc::channel::<(u64, Vec<SearchHit>)>();
        thread::spawn(move || {
            while let Ok(mut job) = req_rx.recv() {
                while let Ok(newer) = req_rx.try_recv() {
                    job = newer;
                }
                let (seq, root, q, exts, mc, ww, rx_flag) = job;
                let hits = if q.trim().is_empty() {
                    Vec::new()
                } else {
                    run_rg_search(&root, &q, &exts, mc, ww, rx_flag)
                };
                if res_tx.send((seq, hits)).is_err() {
                    break;
                }
                wake_pipe(wake_fd);
            }
        });
        Self {
            open: false,
            query: LineInput::new(String::new()),
            match_case: false,
            whole_word: false,
            use_regex: false,
            top_exts: Vec::new(),
            active_exts: HashSet::new(),
            collapsed_files: HashSet::new(),
            last_hits: Vec::new(),
            input_x0: 3,
            rows: Vec::new(),
            match_count: 0,
            sel: 0,
            top: 0,
            pending_at: None,
            searching: false,
            req_seq: 0,
            tx,
            rx,
        }
    }

    fn refresh_exts(&mut self, root: &Path) {
        let mut counts: HashMap<String, usize> = HashMap::new();
        for f in list_project_files(root) {
            if let Some(e) = Path::new(&f).extension().and_then(|s| s.to_str()) {
                if e.len() <= 8 && e.chars().all(|c| c.is_ascii_alphanumeric()) {
                    *counts.entry(e.to_string()).or_insert(0) += 1;
                }
            }
        }
        let mut list: Vec<(String, usize)> = counts.into_iter().collect();
        list.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        self.top_exts = list.into_iter().take(6).map(|(e, _)| e).collect();
    }

    fn schedule(&mut self, root: &Path, immediate: bool) {
        if self.query.as_str().trim().is_empty() {
            self.last_hits.clear();
            self.rows.clear();
            self.match_count = 0;
            self.sel = 0;
            self.top = 0;
            self.pending_at = None;
            self.searching = false;
            self.req_seq += 1;
            return;
        }
        if immediate {
            self.fire(root);
        } else {
            self.pending_at = Some(Instant::now() + Duration::from_millis(85));
        }
    }

    fn fire(&mut self, root: &Path) {
        self.pending_at = None;
        self.req_seq += 1;
        self.searching = true;
        let _ = self.tx.send((
            self.req_seq,
            root.to_path_buf(),
            self.query.text.clone(),
            self.active_exts.clone(),
            self.match_case,
            self.whole_word,
            self.use_regex,
        ));
    }

    fn rebuild_rows(&mut self) {
        let mut grouped: Vec<SearchRow> = Vec::with_capacity(self.last_hits.len() + 16);
        let mut i = 0;
        while i < self.last_hits.len() {
            let file = self.last_hits[i].file.clone();
            let start = i;
            while i < self.last_hits.len() && self.last_hits[i].file == file {
                i += 1;
            }
            let collapsed = self.collapsed_files.contains(&file);
            grouped.push(SearchRow::FileHeader {
                rel: file,
                count: i - start,
                collapsed,
            });
            if !collapsed {
                for h in &self.last_hits[start..i] {
                    grouped.push(SearchRow::Match(h.clone()));
                }
            }
        }
        self.rows = grouped;
        if self.sel >= self.rows.len() {
            self.sel = self.rows.len().saturating_sub(1);
        }
    }

    fn toggle_collapse(&mut self, rel: &str) {
        if !self.collapsed_files.remove(rel) {
            self.collapsed_files.insert(rel.to_string());
        }
        self.rebuild_rows();
    }

    fn apply_hits(&mut self, seq: u64, hits: Vec<SearchHit>) -> bool {
        if seq != self.req_seq {
            return false;
        }
        self.searching = false;
        self.match_count = hits.len();
        self.last_hits = hits;
        self.rebuild_rows();
        self.sel = self
            .rows
            .iter()
            .position(|r| matches!(r, SearchRow::Match(_)))
            .unwrap_or(0);
        self.top = 0;
        true
    }
}

#[derive(Debug, Clone)]
enum GitPanelRow {
    Section { staged: bool, count: usize, collapsed: bool },
    File { rel: String, kind: GitKind, xy: String, staged: bool },
}

struct SidebarGit {
    open: bool,
    commit_msg: LineInput,
    typing_commit: bool,
    commit_x0: usize,
    staged_collapsed: bool,
    changes_collapsed: bool,
    staged_count: usize,
    changes_count: usize,
    rows: Vec<GitPanelRow>,
    sel: usize,
    top: usize,
}

impl SidebarGit {
    fn new() -> Self {
        Self {
            open: false,
            commit_msg: LineInput::new(String::new()),
            typing_commit: false,
            commit_x0: 3,
            staged_collapsed: false,
            changes_collapsed: false,
            staged_count: 0,
            changes_count: 0,
            rows: Vec::new(),
            sel: 0,
            top: 0,
        }
    }

    fn rebuild(&mut self, status: &GitStatus) {
        let mut staged = Vec::new();
        let mut changes = Vec::new();
        for (rel, (kind, xy)) in &status.files {
            if *kind == GitKind::Ignored {
                continue;
            }
            let b = xy.as_bytes();
            let is_staged = b.first().is_some_and(|&c| c != b' ' && c != b'?');
            let is_unstaged = *xy == "??" || b.get(1).is_some_and(|&c| c != b' ');
            if is_staged {
                staged.push((rel.clone(), *kind, xy.clone()));
            }
            if is_unstaged || !is_staged {
                changes.push((rel.clone(), *kind, xy.clone()));
            }
        }
        staged.sort_by(|a, b| a.0.cmp(&b.0));
        changes.sort_by(|a, b| a.0.cmp(&b.0));
        self.staged_count = staged.len();
        self.changes_count = changes.len();

        let mut rows = Vec::with_capacity(staged.len() + changes.len() + 2);
        if !staged.is_empty() {
            rows.push(GitPanelRow::Section {
                staged: true,
                count: staged.len(),
                collapsed: self.staged_collapsed,
            });
            if !self.staged_collapsed {
                for (rel, kind, xy) in staged {
                    rows.push(GitPanelRow::File { rel, kind, xy, staged: true });
                }
            }
        }
        rows.push(GitPanelRow::Section {
            staged: false,
            count: changes.len(),
            collapsed: self.changes_collapsed,
        });
        if !self.changes_collapsed {
            for (rel, kind, xy) in changes {
                rows.push(GitPanelRow::File { rel, kind, xy, staged: false });
            }
        }
        self.rows = rows;
        if self.sel >= self.rows.len() {
            self.sel = self.rows.len().saturating_sub(1);
        }
        if matches!(self.rows.get(self.sel), Some(GitPanelRow::Section { .. })) {
            if let Some(first_file) = self
                .rows
                .iter()
                .position(|r| matches!(r, GitPanelRow::File { .. }))
            {
                self.sel = first_file;
            }
        }
    }
}

struct Sidebar {
    root: PathBuf,
    expanded: HashSet<String>,
    status: GitStatus,
    commits: Vec<GitRefItem>,
    rows: Vec<SidebarRow>,
    sel: usize,
    top: usize,
    scroll_x: usize,
    max_row_w: usize,
    follow_sel: bool,
    // Accordion section states
    sec_changed_open: Option<bool>, // None => auto (open if changes > 0 or comparing)
    sec_files_open: bool,
    sec_commits_open: bool,
    // Compare state
    branch_mode: bool,
    compare_ref: Option<String>,
    // UI state
    hover_row: Option<usize>,
    hover_col: Option<usize>,
    dragging_vscroll: bool,
    dragging_hscroll: bool,
    settings: Settings,
    active_file: Option<PathBuf>,
    missing_term: bool,
    follow_term_block: Option<String>,
    rex_block: String,
    session_id: String,
    window_id: String,
    cached_editor: Option<String>,
    screen: ScreenDiff,
    last_scroll_view: Option<(u8, usize, usize, usize, usize)>,
    theme: Theme,
    term_bg: Option<Rgb>,
    term_fg: Option<Rgb>,
    hits: Vec<HitBox>,
    file_op: Option<FileOp>,
    status_msg: Option<(String, Instant)>,
    last_git_poll: Instant,
    git_poll_interval: Duration,
    git_tx: Sender<(PathBuf, Option<String>, bool)>,
    git_rx: Receiver<(PathBuf, Option<String>, bool, GitStatus, Vec<GitRefItem>)>,
    find: SidebarFind,
    search: SidebarSearch,
    git_panel: SidebarGit,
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

        // Background git status + recent commits worker (caches `git log` by HEAD fingerprint)
        let (git_req_tx, git_req_rx) = mpsc::channel::<(PathBuf, Option<String>, bool)>();
        let (git_res_tx, git_res_rx) =
            mpsc::channel::<(PathBuf, Option<String>, bool, GitStatus, Vec<GitRefItem>)>();
        thread::spawn(move || {
            let mut last_commit_key: Option<(PathBuf, Option<String>)> = None;
            let mut cached_commits: Vec<GitRefItem> = Vec::new();
            while let Ok((mut r, mut cref, mut bm)) = git_req_rx.recv() {
                while let Ok((nr, ncref, nbm)) = git_req_rx.try_recv() {
                    r = nr;
                    cref = ncref;
                    bm = nbm;
                }
                let st = GitStatus::load_against(&r, cref.as_deref(), bm);
                let cmts = if st.is_repo {
                    let fp = git_head_fingerprint(&r);
                    let key = (r.clone(), fp);
                    if last_commit_key.as_ref() != Some(&key) || cached_commits.is_empty() {
                        cached_commits = recent_commits(&r, 20);
                        last_commit_key = Some(key);
                    }
                    cached_commits.clone()
                } else {
                    last_commit_key = None;
                    cached_commits.clear();
                    Vec::new()
                };
                if git_res_tx.send((r, cref, bm, st, cmts)).is_err() {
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
            commits: Vec::new(),
            rows: Vec::new(),
            sel: 0,
            top: 0,
            scroll_x: 0,
            max_row_w: 0,
            follow_sel: true,
            sec_changed_open: None,
            sec_files_open: true,
            sec_commits_open: false,
            branch_mode: false,
            compare_ref: None,
            hover_row: None,
            hover_col: None,
            dragging_vscroll: false,
            dragging_hscroll: false,
            settings,
            active_file: None,
            missing_term: false,
            follow_term_block: follow_term,
            rex_block,
            session_id,
            window_id,
            cached_editor: None,
            screen: ScreenDiff::default(),
            last_scroll_view: None,
            theme: Theme::from_terminal(None, None, None),
            term_bg: None,
            term_fg: None,
            hits: Vec::new(),
            file_op: None,
            status_msg: None,
            last_git_poll: Instant::now(),
            git_poll_interval: Duration::from_secs(4),
            git_tx: git_req_tx,
            git_rx: git_res_rx,
            find: SidebarFind::new(),
            search: SidebarSearch::new(wake_fd),
            git_panel: SidebarGit::new(),
            cwd_rx,
            ipc_rx,
        };
        sb.rebuild_rows();
        if let Some(af) = load_focused_editor(&sb.window_id).and_then(|blk| load_current_file(&blk)) {
            sb.reveal_path(&af);
        }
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
        self.compare_ref = None;
        self.branch_mode = false;
        self.sel = 0;
        self.top = 0;
        self.scroll_x = 0;
        self.search.top_exts.clear();
        self.search.active_exts.clear();
        self.search.collapsed_files.clear();
        self.find.all_files.clear();
        self.rebuild_rows();
        self.request_git_refresh();
    }

    fn is_changed_open(&self) -> bool {
        if let Some(v) = self.sec_changed_open {
            return v;
        }
        !self.status.files.is_empty() || self.compare_ref.is_some() || self.branch_mode
    }

    fn rebuild_rows(&mut self) {
        let prev_key = self.rows.get(self.sel).map(|r| r.key());
        let mut out = Vec::new();

        // 1. CHANGED FILES section (GitLens-style flat list!)
        if self.status.is_repo || self.compare_ref.is_some() || self.branch_mode {
            let changed_count = self.status.files.len();
            let comparing = self.compare_ref.is_some() || self.branch_mode;
            let open = self.is_changed_open();
            let title = if let Some(ref r) = self.compare_ref {
                format!("CHANGED vs {} ({changed_count})", truncate(r, 10))
            } else if self.branch_mode {
                let b = self.status.base_branch.as_deref().unwrap_or("main");
                format!("CHANGED vs {} ({changed_count})", truncate(b, 10))
            } else {
                format!("CHANGED ({changed_count})")
            };
            let right_lbl = if comparing {
                "Pick ▾".to_string()
            } else {
                "Compare ▾".to_string()
            };
            out.push(SidebarRow::Header {
                section: SectionId::Changed,
                title,
                expanded: open,
                right_pill: Some((right_lbl, BtnAction::ComparePick, comparing)),
                reset_pill: if comparing {
                    Some(BtnAction::CompareReset)
                } else {
                    None
                },
            });
            if open {
                if self.status.files.is_empty() {
                    out.push(SidebarRow::Hint("  Working tree clean".into()));
                } else {
                    for (rel, (kind, xy)) in &self.status.files {
                        let (parent_dir, name) = match rel.rsplit_once('/') {
                            Some((p, n)) => (p.to_string(), n.to_string()),
                            None => (String::new(), rel.clone()),
                        };
                        out.push(SidebarRow::ChangedFile {
                            path: self.root.join(rel),
                            rel: rel.clone(),
                            name,
                            parent_dir,
                            kind: *kind,
                            xy: xy.trim().to_string(),
                            deleted: *kind == GitKind::Deleted,
                        });
                    }
                }
            }
        }

        // 2. FILES section (Project Explorer with compact single-child folders)
        let root_name = self
            .root
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("/");
        let files_title = if self.status.is_repo && !self.status.branch.is_empty() {
            format!("FILES · {} ({})", truncate(root_name, 14), truncate(&self.status.branch, 10))
        } else {
            format!("FILES · {}", truncate(root_name, 20))
        };
        out.push(SidebarRow::Header {
            section: SectionId::Files,
            title: files_title,
            expanded: self.sec_files_open,
            right_pill: Some((
                if self.settings.follow_file {
                    "● Follow".to_string()
                } else {
                    "Follow".to_string()
                },
                BtnAction::ToggleFollow,
                self.settings.follow_file,
            )),
            reset_pill: None,
        });
        if self.sec_files_open {
            let mut tree = Vec::new();
            self.collect_dir("", 0, &mut tree);
            if tree.is_empty() {
                out.push(SidebarRow::Hint("  (empty folder)".into()));
            } else {
                for t in tree {
                    out.push(SidebarRow::Tree(t));
                }
            }
        }

        // 3. COMMITS section (mini GitLens commit list — click any commit to compare!)
        if self.status.is_repo {
            out.push(SidebarRow::Header {
                section: SectionId::Commits,
                title: format!("COMMITS ({})", self.commits.len()),
                expanded: self.sec_commits_open,
                right_pill: Some(("All ▾".to_string(), BtnAction::ComparePick, false)),
                reset_pill: None,
            });
            if self.sec_commits_open {
                if self.commits.is_empty() {
                    out.push(SidebarRow::Hint("  No commits yet".into()));
                } else {
                    for c in &self.commits {
                        let active = self.compare_ref.as_deref() == Some(c.git_ref.as_str());
                        out.push(SidebarRow::CommitEntry {
                            item: c.clone(),
                            active,
                        });
                    }
                }
            }
        }

        self.max_row_w = out.iter().map(|r| r.display_width()).max().unwrap_or(0);
        self.rows = out;

        if let Some(k) = prev_key {
            if let Some(pos) = self.rows.iter().position(|r| r.key() == k) {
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
        true
    }

    /// Collect directory entries with VS Code/IntelliJ-style compact single-child folder folding
    /// (e.g. `src/ui/components` on 1 row instead of wasting 3 indent levels).
    fn collect_dir(&self, rel: &str, depth: usize, out: &mut Vec<TreeRow>) {
        if depth > 16 || out.len() > 4000 {
            return;
        }
        let entries = self.read_dir_entries(rel);
        for (name, is_dir, deleted) in entries {
            let mut child_rel = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            let mut display_name = name;
            if !self.visible(&child_rel, is_dir) {
                continue;
            }
            // Compact single-child directory chain (up to 4 levels deep)
            if is_dir && !deleted {
                for _ in 0..4 {
                    let sub = self.read_dir_entries(&child_rel);
                    let visible_sub: Vec<_> = sub
                        .into_iter()
                        .filter(|(n, d, _)| {
                            let r = format!("{child_rel}/{n}");
                            self.visible(&r, *d)
                        })
                        .collect();
                    if visible_sub.len() == 1 && visible_sub[0].1 && !visible_sub[0].2 {
                        let next_name = &visible_sub[0].0;
                        display_name.push('/');
                        display_name.push_str(next_name);
                        child_rel.push('/');
                        child_rel.push_str(next_name);
                    } else {
                        break;
                    }
                }
            }
            let path = self.root.join(&child_rel);
            out.push(TreeRow {
                path,
                rel: child_rel.clone(),
                name: display_name,
                depth,
                is_dir,
                deleted,
            });
            if is_dir && self.expanded.contains(&child_rel) {
                self.collect_dir(&child_rel, depth + 1, out);
            }
        }
    }

    fn read_dir_entries(&self, rel: &str) -> Vec<(String, bool, bool)> {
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
        entries
    }

    fn reveal_path(&mut self, file: &Path) {
        if file.as_os_str().is_empty() {
            self.active_file = None;
            return;
        }
        let canon = fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
        self.active_file = Some(canon.clone());
        if !self.settings.follow_file || !self.sec_files_open {
            return;
        }
        let root_canon = fs::canonicalize(&self.root).unwrap_or_else(|_| self.root.clone());
        let Ok(rel) = canon.strip_prefix(&root_canon) else {
            return;
        };
        let rel_str = rel.to_string_lossy().replace('\\', "/");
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
        if let Some(idx) = self.rows.iter().position(|r| match r {
            SidebarRow::Tree(t) => t.rel == rel_str,
            _ => false,
        }) {
            self.sel = idx;
            self.follow_sel = true;
        }
    }

    fn commit_inline_git(&mut self) {
        let msg = self.git_panel.commit_msg.as_str().trim().to_string();
        if msg.is_empty() {
            self.git_panel.typing_commit = true;
            self.set_msg("Type a commit message first");
            return;
        }
        if self.git_panel.staged_count == 0 {
            let _ = run_git_status_msg(&self.root, &["add", "-A"]);
        }
        match run_git_status_msg(&self.root, &["commit", "-m", &msg]) {
            Ok(_) => {
                self.git_panel.commit_msg.clear();
                self.git_panel.typing_commit = false;
                self.set_msg("✓ Committed!");
            }
            Err(e) => {
                self.set_msg(e);
            }
        }
        self.status = GitStatus::load_against(&self.root, self.compare_ref.as_deref(), self.branch_mode);
        self.git_panel.rebuild(&self.status);
        self.rebuild_rows();
        self.request_git_refresh();
    }

    fn toggle_stage_git_row(&mut self, idx: usize) {
        let Some(GitPanelRow::File { rel, staged, .. }) = self.git_panel.rows.get(idx).cloned() else {
            return;
        };
        let res = if staged {
            run_git_status_msg(&self.root, &["reset", "HEAD", "--", &rel])
        } else {
            run_git_status_msg(&self.root, &["add", "--", &rel])
        };
        if let Err(e) = res {
            self.set_msg(e);
        }
        self.status = GitStatus::load_against(&self.root, self.compare_ref.as_deref(), self.branch_mode);
        self.git_panel.rebuild(&self.status);
        self.rebuild_rows();
        self.request_git_refresh();
    }

    fn toggle_follow(&mut self) {
        self.settings.follow_file = !self.settings.follow_file;
        save_settings(&self.settings);
        if self.settings.follow_file {
            self.set_msg("Follow active file: ON — folder view tracks editor");
            if let Some(af) = self.active_file.clone() {
                self.sec_files_open = true;
                self.reveal_path(&af);
            } else {
                self.rebuild_rows();
            }
        } else {
            self.set_msg("Follow active file: OFF — folder view stays put");
            self.rebuild_rows();
        }
    }

    fn toggle_section(&mut self, section: SectionId) {
        match section {
            SectionId::Changed => {
                let cur = self.is_changed_open();
                self.sec_changed_open = Some(!cur);
            }
            SectionId::Files => self.sec_files_open = !self.sec_files_open,
            SectionId::Commits => self.sec_commits_open = !self.sec_commits_open,
        }
        self.rebuild_rows();
    }

    fn activate_row(&mut self, idx: usize, diff_mode: bool, focus_editor: bool) {
        let Some(row) = self.rows.get(idx).cloned() else {
            return;
        };
        match row {
            SidebarRow::Header { section, .. } => self.toggle_section(section),
            SidebarRow::Tree(t) => {
                if t.is_dir {
                    if self.expanded.contains(&t.rel) {
                        self.expanded.remove(&t.rel);
                    } else {
                        self.expanded.insert(t.rel);
                    }
                    self.rebuild_rows();
                } else {
                    self.open_file_in_editor(&t.path, diff_mode, focus_editor);
                }
            }
            SidebarRow::ChangedFile { path, .. } => {
                self.open_file_in_editor(&path, diff_mode, focus_editor);
            }
            SidebarRow::CommitEntry { item, active } => {
                if active {
                    self.compare_ref = None;
                    self.branch_mode = false;
                    self.set_msg("Comparing against HEAD");
                } else {
                    self.compare_ref = Some(item.git_ref.clone());
                    self.branch_mode = false;
                    self.sec_changed_open = Some(true);
                    self.set_msg(format!("Comparing vs {} ({})", item.label, truncate(&item.subject, 24)));
                }
                self.request_git_refresh();
                self.rebuild_rows();
            }
            SidebarRow::Hint(_) => {}
        }
    }

    fn open_file_at_loc(&mut self, path: &Path, line: Option<usize>, col: Option<usize>, focus_editor: bool) {
        let canon = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        self.active_file = Some(canon.clone());
        let msg = IpcMsg::Open {
            path: canon.display().to_string(),
            line,
            col,
            mode: None,
            diff_base: None,
            anchor: None,
            back_spot: None,
            focus: focus_editor,
        };
        if let Err(e) = self.send_open_to_editor(&canon, None, msg, focus_editor) {
            self.set_msg(e);
        }
    }

    fn open_file_in_editor(&mut self, path: &Path, diff_mode: bool, focus_editor: bool) {
        let canon = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        self.active_file = Some(canon.clone());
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
        let mode_hint = mode.clone();
        let msg = IpcMsg::Open {
            path: canon.display().to_string(),
            line: None,
            col: None,
            mode,
            diff_base,
            anchor: None,
            back_spot: None,
            focus: focus_editor,
        };
        if let Err(e) = self.send_open_to_editor(&canon, mode_hint.as_deref(), msg, focus_editor) {
            self.set_msg(e);
        }
    }

    fn send_open_to_editor(
        &mut self,
        canon: &Path,
        mode: Option<&str>,
        msg: IpcMsg,
        focus: bool,
    ) -> Result<(), String> {
        let mut candidates = open_target_candidates(&self.window_id, canon, mode, None);
        if let Some(ref cached) = self.cached_editor {
            if !candidates.contains(cached) {
                candidates.push(cached.clone());
            }
        }
        for blk in candidates {
            if crate::ipc::send_msg(&pane_socket(&blk), &msg) {
                self.cached_editor = Some(blk.clone());
                save_focused_editor(&self.window_id, &blk);
                if focus {
                    thread::spawn(move || focus_block(&blk));
                }
                return Ok(());
            }
        }
        self.send_to_editor(msg, focus)
    }

    fn send_to_editor(&mut self, msg: IpcMsg, focus: bool) -> Result<(), String> {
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
                0.70,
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
                0.27,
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
            BtnAction::Find => {
                self.find.open = !self.find.open;
                if self.find.open {
                    self.search.open = false;
                    self.git_panel.open = false;
                    self.file_op = None;
                    let root = self.root.clone();
                    self.find.reload_files(&root);
                }
                self.screen.invalidate();
            }
            BtnAction::FindBox => {}
            BtnAction::FindClose => {
                self.find.open = false;
                self.screen.invalidate();
            }
            BtnAction::Search => {
                self.search.open = !self.search.open;
                if self.search.open {
                    self.find.open = false;
                    self.git_panel.open = false;
                    self.file_op = None;
                    let root = self.root.clone();
                    if self.search.top_exts.is_empty() {
                        self.search.refresh_exts(&root);
                    }
                    if !self.search.query.is_empty() && self.search.rows.is_empty() {
                        self.search.schedule(&root, true);
                    }
                }
                self.screen.invalidate();
            }
            BtnAction::SearchBox => {}
            BtnAction::SearchCase => {
                self.search.match_case = !self.search.match_case;
                let root = self.root.clone();
                self.search.schedule(&root, true);
            }
            BtnAction::SearchWord => {
                self.search.whole_word = !self.search.whole_word;
                let root = self.root.clone();
                self.search.schedule(&root, true);
            }
            BtnAction::SearchRegex => {
                self.search.use_regex = !self.search.use_regex;
                let root = self.root.clone();
                self.search.schedule(&root, true);
            }
            BtnAction::SearchExtAll => {
                self.search.active_exts.clear();
                let root = self.root.clone();
                self.search.schedule(&root, true);
            }
            BtnAction::SearchExt(idx) => {
                if let Some(ext) = self.search.top_exts.get(idx).cloned() {
                    if !self.search.active_exts.remove(&ext) {
                        self.search.active_exts.insert(ext);
                    }
                    let root = self.root.clone();
                    self.search.schedule(&root, true);
                }
            }
            BtnAction::SearchClose => {
                self.search.open = false;
                self.screen.invalidate();
            }
            BtnAction::Git => {
                self.git_panel.open = !self.git_panel.open;
                if self.git_panel.open {
                    self.find.open = false;
                    self.search.open = false;
                    self.file_op = None;
                    self.git_panel.typing_commit = false;
                    self.git_panel.rebuild(&self.status);
                    self.request_git_refresh();
                }
                self.screen.invalidate();
            }
            BtnAction::GitCommitBox => {
                self.git_panel.typing_commit = true;
            }
            BtnAction::GitDoCommit => self.commit_inline_git(),
            BtnAction::GitStageAll => {
                match run_git_status_msg(&self.root, &["add", "-A"]) {
                    Ok(_) => self.set_msg("Staged all changes"),
                    Err(e) => self.set_msg(e),
                }
                self.status = GitStatus::load_against(&self.root, self.compare_ref.as_deref(), self.branch_mode);
                self.git_panel.rebuild(&self.status);
                self.rebuild_rows();
                self.request_git_refresh();
            }
            BtnAction::GitFullScreen => self.spawn_cli(&["git"]),
            BtnAction::GitOpenBrowser => {
                let msg = IpcMsg::OpenBrowserDiff {
                    file: None,
                    base: self.compare_ref.clone(),
                };
                match self.send_to_editor(msg, false) {
                    Ok(()) => self.set_msg("Opening Git diff in browser…"),
                    Err(e) => self.set_msg(e),
                }
            }
            BtnAction::GitClose => {
                self.git_panel.open = false;
                self.git_panel.typing_commit = false;
                self.screen.invalidate();
            }
            BtnAction::GitStageFile(idx) => self.toggle_stage_git_row(idx),
            BtnAction::Split => self.spawn_cli(&["split"]),
            BtnAction::Collapse => {
                if !self.session_id.is_empty() && !self.window_id.is_empty() && !self.rex_block.is_empty() {
                    if let Some(view) = session_view(&self.session_id) {
                        if let Some(r) = sidebar_ratio(&view, &self.window_id, &self.rex_block) {
                            save_sidebar_ratio(&self.window_id, r);
                        }
                    }
                }
                set_sidebar_collapsed(&self.window_id, true);
                let _ = self.send_to_editor(IpcMsg::SetSidebarCollapsed { collapsed: true }, false);
            }
            BtnAction::History => self.spawn_cli(&["history"]),
            BtnAction::Terminal => {
                if let Err(e) = self.send_to_editor(IpcMsg::NewTerminal, true) {
                    self.set_msg(e);
                }
            }
            BtnAction::Settings => {
                if let Err(e) = self.send_to_editor(IpcMsg::OpenSettings, true) {
                    self.set_msg(e);
                }
            }
            BtnAction::Help => self.spawn_cli(&["help"]),
            BtnAction::TrustWorkspace => {
                self.settings.trust_workspace(&self.root);
                let msg = IpcMsg::TrustWorkspace {
                    path: self.root.display().to_string(),
                };
                if let Some(blk) = load_focused_editor(&self.window_id)
                    .or_else(|| self.cached_editor.clone())
                {
                    let _ = crate::ipc::send_msg(&pane_socket(&blk), &msg);
                }
                self.set_msg("Workspace trusted · LSP & linters enabled");
            }
            BtnAction::ToggleFollow => self.toggle_follow(),
            BtnAction::ComparePick => self.spawn_cli(&["compare"]),
            BtnAction::CompareReset => {
                self.compare_ref = None;
                self.branch_mode = false;
                self.request_git_refresh();
                self.set_msg("Comparing against HEAD");
            }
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
                self.activate_row(idx, true, true);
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
            if let Some((path, is_dir, _)) = row.file_path() {
                if is_dir {
                    return path.to_path_buf();
                }
                if let Some(p) = path.parent() {
                    return p.to_path_buf();
                }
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
        let Some((path, _, deleted)) = self
            .rows
            .get(self.sel)
            .and_then(|r| r.file_path())
            .map(|(p, d, del)| (p.to_path_buf(), d, del))
        else {
            self.set_msg("Select a file or folder to rename");
            self.file_op = None;
            return;
        };
        if deleted {
            self.set_msg("Cannot rename a deleted file");
            self.file_op = None;
            return;
        }
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        self.file_op = Some(FileOp::Rename {
            target: path,
            input: name,
        });
    }

    fn start_delete(&mut self) {
        let Some((path, is_dir, deleted)) = self
            .rows
            .get(self.sel)
            .and_then(|r| r.file_path())
            .map(|(p, d, del)| (p.to_path_buf(), d, del))
        else {
            self.set_msg("Select a file or folder to delete");
            self.file_op = None;
            return;
        };
        if deleted {
            self.set_msg("Already deleted on disk");
            self.file_op = None;
            return;
        }
        self.file_op = Some(FileOp::ConfirmDelete {
            target: path,
            is_dir,
        });
    }

    fn select_path_in_tree(&mut self, abs: &Path) {
        self.sec_files_open = true;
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
            if let Some(idx) = self.rows.iter().position(|r| match r {
                SidebarRow::Tree(t) => t.rel == rel_s,
                _ => false,
            }) {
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
                    self.open_file_in_editor(&created, false, true);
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
                            format!("Deleted {name} (saved to History)")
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

    fn hscroll_layout(&self, sz: TermSize) -> Option<(usize, usize, usize, usize, usize)> {
        if sz.rows < 6 || sz.cols < 12 || self.file_op.is_some() {
            return None;
        }
        let view_w = sz.cols.saturating_sub(2).max(1);
        let max_x = self.max_row_w.saturating_sub(view_w);
        if max_x == 0 && self.scroll_x == 0 {
            return None;
        }
        let hrow = sz.rows - 3;
        let track_x0 = 2usize;
        let track_x1 = sz.cols.saturating_sub(2).max(track_x0 + 1);
        Some((hrow, track_x0, track_x1, view_w, max_x.max(self.scroll_x)))
    }

    fn body_bounds(&self, sz: TermSize) -> (usize, usize) {
        let start = 2usize;
        let extra_op = if self.file_op.is_some() { 1 } else { 0 };
        let extra_h = if self.hscroll_layout(sz).is_some() { 1 } else { 0 };
        let footer = 2 + extra_op + extra_h;
        (start, sz.rows.saturating_sub(start + footer))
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
                if x0 + str_width(&pill_text) > cols {
                    break;
                }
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
                    hits.push(HitBox { row: row_idx, x0, x1, action });
                }
            }
            rb.finish(bar_bg)
        };

        // Row 0: Clean, roomy 1-row top action bar
        let compact = cols < 36;
        let find_active = self.find.open;
        let search_active = self.search.open;
        let git_active = self.git_panel.open;
        let top_items: Vec<(&str, BtnAction, bool, bool)> = if compact {
            vec![
                ("Find", BtnAction::Find, find_active, false),
                ("Search", BtnAction::Search, search_active, false),
                ("Git", BtnAction::Git, git_active, false),
                ("Split", BtnAction::Split, false, false),
            ]
        } else {
            vec![
                ("\u{f002} Find", BtnAction::Find, find_active, false),
                ("\u{f00e} Search", BtnAction::Search, search_active, false),
                ("\u{e725} Git", BtnAction::Git, git_active, false),
                ("◫ Split", BtnAction::Split, false, false),
            ]
        };
        if rows >= 1 {
            // Leave room on the far right of Row 0 for the 3-cell ` « ` collapse pill!
            let reserve_collapse = if cols >= 16 { 4 } else { 0 };
            let mut rb = RowBuf::new(1, cols, t.fg, t.bar_bg);
            rb.push(" ", Style::new().bg(t.bar_bg));
            let pill_limit = cols.saturating_sub(reserve_collapse);
            for (i, &(label, action, active, highlight)) in top_items.iter().enumerate() {
                if i > 0 {
                    rb.push(" ", Style::new().bg(t.bar_bg));
                }
                let x0 = rb.used;
                let pill_text = format!(" {label} ");
                if x0 + str_width(&pill_text) > pill_limit {
                    break;
                }
                let hovered = hover_row == Some(0)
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
                    new_hits.push(HitBox { row: 0, x0, x1, action });
                }
            }
            if reserve_collapse > 0 {
                let target_x = cols.saturating_sub(3);
                if rb.used < target_x {
                    rb.push_spaces(target_x - rb.used, t.bar_bg);
                }
                let cx0 = rb.used;
                let hov = hover_row == Some(0) && hover_col.is_some_and(|c| c >= cx0 && c < cx0 + 3);
                let st = if hov {
                    Style::new().fg(t.heading_fg).bg(t.pill_hover_bg).bold()
                } else {
                    Style::new().fg(t.muted_fg).bg(t.pill_bg)
                };
                rb.push(" « ", st);
                new_hits.push(HitBox {
                    row: 0,
                    x0: cx0,
                    x1: rb.used,
                    action: BtnAction::Collapse,
                });
            }
            screen_rows.push(rb.finish(t.bar_bg));
        }

        // Row 1: Workspace Trust banner (if untrusted) OR hover tooltip / status toast / hairline
        let trusted = self.settings.is_workspace_trusted(&self.root);
        let tip = self
            .hovered_action()
            .map(|a| a.tooltip().to_string())
            .or_else(|| {
                self.status_msg
                    .as_ref()
                    .filter(|(_, exp)| Instant::now() < *exp)
                    .map(|(m, _)| m.clone())
            });
        if rows >= 2 {
            let mut rb = RowBuf::new(2, cols, t.dim_fg, bg);
            if let Some(msg) = tip {
                rb.push(
                    &format!(" {}", truncate(&msg, cols.saturating_sub(2))),
                    Style::new().fg(t.accent).bg(bg).italic(),
                );
                screen_rows.push(rb.finish(bg));
            } else if !trusted {
                let mut rb = RowBuf::new(2, cols, t.warn_fg, t.warn_bg);
                let pill = " Trust ";
                let pw = str_width(pill) + 1;
                let msg = if compact { " \u{f023} Restricted" } else { " \u{f023} Restricted (LSP off)" };
                let avail = cols.saturating_sub(pw + 1);
                rb.push(&truncate(msg, avail), Style::new().fg(t.warn_fg).bg(t.warn_bg).bold());
                if cols > rb.used + pw {
                    rb.push(&" ".repeat(cols - rb.used - pw), Style::new().bg(t.warn_bg));
                }
                let x0 = rb.used;
                if x0 + str_width(pill) <= cols {
                    rb.push(pill, Style::new().fg(t.accent_fg).bg(t.unsaved_fg).bold());
                    new_hits.push(HitBox {
                        row: 1,
                        x0,
                        x1: rb.used,
                        action: BtnAction::TrustWorkspace,
                    });
                }
                screen_rows.push(rb.finish(t.warn_bg));
            } else {
                rb.push(&"─".repeat(cols), Style::new().fg(t.guide_fg).bg(bg));
                screen_rows.push(rb.finish(bg));
            }
        }

        // VS Code-style Inline Source Control (Git) panel right inside the left sidebar!
        if self.git_panel.open {
            let mut hw_cursor: Option<(usize, usize)> = None;
            let footer_rows = if rows >= 8 { 2 } else { 0 };
            let list_start = 5usize;
            let list_h = rows.saturating_sub(list_start + footer_rows);

            // Row 2: Commit message input box (click or press `c` to type with glowing cursor!)
            if rows >= 3 {
                let mut rb = RowBuf::new(3, cols, t.fg, t.bar_bg);
                let box_bg = if self.git_panel.typing_commit {
                    t.tab_active_bg
                } else {
                    t.pill_bg
                };
                rb.push(" ", Style::new().bg(t.bar_bg));
                let bx0 = rb.used;
                rb.push(
                    " \u{e725} ",
                    Style::new()
                        .fg(if self.git_panel.typing_commit { t.accent } else { t.dim_fg })
                        .bg(box_bg)
                        .bold(),
                );
                self.git_panel.commit_x0 = rb.used;
                let inner_w = cols.saturating_sub(self.git_panel.commit_x0 + 2).max(4);
                self.git_panel.commit_msg.render(
                    &mut rb,
                    inner_w,
                    self.git_panel.typing_commit,
                    "Commit message (c)…",
                    Style::new().fg(t.heading_fg).bg(box_bg).bold(),
                    Style::new().fg(t.dim_fg).bg(box_bg),
                    Style::new().fg(t.accent_fg).bg(t.accent).bold(),
                    Style::new().fg(t.heading_fg).bg(t.sel_bg).bold(),
                    Style::new().fg(t.accent).bg(box_bg),
                );
                let bx1 = cols.saturating_sub(1);
                if rb.used < bx1 {
                    rb.push(&" ".repeat(bx1 - rb.used), Style::new().bg(box_bg));
                }
                new_hits.push(HitBox {
                    row: 2,
                    x0: bx0,
                    x1: bx1,
                    action: BtnAction::GitCommitBox,
                });
                if self.git_panel.typing_commit {
                    let cx = (self.git_panel.commit_x0
                        + self.git_panel.commit_msg.cursor_screen_offset(inner_w))
                        .min(cols.saturating_sub(2));
                    hw_cursor = Some((2, cx));
                }
                screen_rows.push(rb.finish(t.bar_bg));
            }

            // Row 3: Action pills (`Commit`, `+All`, `⤢ Full`, `↗ Web`, `×`)
            if rows >= 4 {
                let mut rb = RowBuf::new(4, cols, t.fg, t.bar_bg);
                rb.push(" ", Style::new().bg(t.bar_bg));
                let has_msg = !self.git_panel.commit_msg.as_str().trim().is_empty();
                let full_lbl = if cols >= 38 { " ⤢ Full " } else { " ⤢ " };
                let web_lbl = if cols >= 36 { " ↗ Web " } else { " ↗ " };
                let pills = [
                    (" Commit ", BtnAction::GitDoCommit, has_msg),
                    (" +All ", BtnAction::GitStageAll, false),
                    (full_lbl, BtnAction::GitFullScreen, false),
                    (web_lbl, BtnAction::GitOpenBrowser, false),
                ];
                for (lbl, act, active) in pills {
                    if rb.used + str_width(lbl) + 4 > cols {
                        break;
                    }
                    let x0 = rb.used;
                    let st = if active {
                        Style::new().fg(t.accent_fg).bg(t.pill_active_bg).bold()
                    } else {
                        Style::new().fg(t.muted_fg).bg(t.pill_bg)
                    };
                    rb.push(lbl, st);
                    new_hits.push(HitBox { row: 3, x0, x1: rb.used, action: act });
                    rb.push(" ", Style::new().bg(t.bar_bg));
                }
                if cols > rb.used + 4 {
                    rb.push(&" ".repeat(cols - rb.used - 4), Style::new().bg(t.bar_bg));
                }
                if rb.used + 3 <= cols {
                    let cx0 = rb.used;
                    rb.push(" × ", Style::new().fg(t.muted_fg).bg(t.pill_bg));
                    new_hits.push(HitBox {
                        row: 3,
                        x0: cx0,
                        x1: rb.used,
                        action: BtnAction::GitClose,
                    });
                }
                screen_rows.push(rb.finish(t.bar_bg));
            }

            // Row 4: Branch summary + hairline
            if rows >= 5 {
                let mut rb = RowBuf::new(5, cols, t.guide_fg, bg);
                let br = if self.status.branch.is_empty() {
                    "not a git repo".to_string()
                } else {
                    format!(
                        " ⎇ {} · {} ",
                        truncate(&self.status.branch, cols.saturating_sub(14).max(6)),
                        self.git_panel.staged_count + self.git_panel.changes_count
                    )
                };
                if cols > str_width(&br) + 2 {
                    rb.push(&br, Style::new().fg(t.dim_fg).bg(bg));
                    rb.push(&"─".repeat(cols - rb.used), Style::new().fg(t.guide_fg).bg(bg));
                } else {
                    rb.push(&"─".repeat(cols), Style::new().fg(t.guide_fg).bg(bg));
                }
                screen_rows.push(rb.finish(bg));
            }

            // Rows 5..: Collapsible STAGED / CHANGES file list (click or Enter -> Git Diff in editor!)
            let total_gr = self.git_panel.rows.len();
            if self.git_panel.sel < self.git_panel.top {
                self.git_panel.top = self.git_panel.sel;
            } else if list_h > 0 && self.git_panel.sel >= self.git_panel.top + list_h {
                self.git_panel.top = self.git_panel.sel + 1 - list_h;
            }
            let content_cols = cols.saturating_sub(1).max(1);
            let thumb_h = if total_gr <= list_h {
                0
            } else {
                ((list_h * list_h) / total_gr).clamp(1, list_h)
            };
            let thumb_y = if total_gr <= list_h || list_h <= thumb_h {
                0
            } else {
                (self.git_panel.top * (list_h - thumb_h)) / (total_gr - list_h).max(1)
            };

            for i in 0..list_h {
                let srow = list_start + i;
                let idx = self.git_panel.top + i;
                let mut rb = RowBuf::new(srow + 1, cols, t.fg, bg);
                let mut row_bg = bg;
                if self.git_panel.staged_count == 0 && self.git_panel.changes_count == 0 {
                    if i == 1 {
                        rb.push(
                            &truncate("  Working tree clean ✓", content_cols),
                            Style::new().fg(t.saved_fg).bg(bg),
                        );
                    }
                } else if let Some(gr) = self.git_panel.rows.get(idx) {
                    let is_sel = idx == self.git_panel.sel && !self.git_panel.typing_commit;
                    let is_hov = self.hover_row == Some(srow);
                    match gr {
                        GitPanelRow::Section {
                            staged,
                            count,
                            collapsed,
                        } => {
                            row_bg = if is_sel { t.row_sel_bg } else { t.bar_bg };
                            let arrow = if *collapsed { " ▸ " } else { " ▾ " };
                            let title = if *staged {
                                format!("STAGED ({count})")
                            } else {
                                format!("CHANGES ({count})")
                            };
                            rb.push(arrow, Style::new().fg(t.accent).bg(row_bg).bold());
                            rb.push(
                                &truncate(&title, content_cols.saturating_sub(4)),
                                Style::new().fg(t.heading_fg).bg(row_bg).bold(),
                            );
                        }
                        GitPanelRow::File {
                            rel,
                            kind,
                            xy,
                            staged,
                        } => {
                            row_bg = if is_sel {
                                t.row_sel_bg
                            } else if is_hov {
                                t.hover_bg
                            } else {
                                bg
                            };
                            let fname = rel.rsplit('/').next().unwrap_or(rel);
                            let (glyph, irgb) = icon_for(fname, false, false, t.light);
                            let gcol = self.git_color(*kind);
                            let tag = xy.trim();
                            let stage_w = 4usize;
                            rb.push(
                                if is_sel { "▎" } else { " " },
                                Style::new().fg(t.accent).bg(row_bg),
                            );
                            rb.push(&format!("{tag:>2} "), Style::new().fg(gcol).bg(row_bg).bold());
                            rb.push(glyph, Style::new().fg(irgb).bg(row_bg));
                            rb.push(" ", Style::new().bg(row_bg));
                            let cap = content_cols.saturating_sub(rb.used + stage_w + 1);
                            rb.push(
                                &truncate(fname, cap),
                                Style::new()
                                    .fg(if is_sel { t.heading_fg } else { gcol })
                                    .bg(row_bg)
                                    .bold(),
                            );
                            if content_cols > stage_w {
                                let pad_to = content_cols - stage_w;
                                if rb.used < pad_to {
                                    rb.push(&" ".repeat(pad_to - rb.used), Style::new().bg(row_bg));
                                }
                                let sx0 = rb.used;
                                let btn_lbl = if *staged { " - " } else { " + " };
                                rb.push(btn_lbl, Style::new().fg(t.muted_fg).bg(t.pill_bg));
                                new_hits.push(HitBox {
                                    row: srow,
                                    x0: sx0,
                                    x1: rb.used,
                                    action: BtnAction::GitStageFile(idx),
                                });
                            }
                        }
                    }
                }
                let on_thumb = thumb_h > 0 && i >= thumb_y && i < thumb_y + thumb_h;
                screen_rows.push(rb.finish_with_scrollbar(row_bg, bg, on_thumb, t.thumb_fg));
            }

            if footer_rows == 2 {
                let sep_row = rows - 2;
                let mut rb = RowBuf::new(sep_row + 1, cols, t.guide_fg, bg);
                rb.push_repeat('─', cols, Style::new().fg(t.guide_fg).bg(bg));
                screen_rows.push(rb.finish(bg));
                let shell_label = if self.missing_term { "Restore Shell" } else { "+ Shell" };
                let bot_items: Vec<(&str, BtnAction, bool, bool)> = if compact {
                    vec![
                        ("+ New", BtnAction::NewMenu, false, false),
                        ("Hist", BtnAction::History, false, false),
                        (shell_label, BtnAction::Terminal, false, self.missing_term),
                        ("⚙", BtnAction::Settings, false, false),
                        ("Help", BtnAction::Help, false, false),
                    ]
                } else {
                    vec![
                        ("+ New", BtnAction::NewMenu, false, false),
                        ("History", BtnAction::History, false, false),
                        (shell_label, BtnAction::Terminal, false, self.missing_term),
                        ("⚙", BtnAction::Settings, false, false),
                        ("Help", BtnAction::Help, false, false),
                    ]
                };
                screen_rows.push(draw_pills(rows - 1, &bot_items, t.bar_bg, &mut new_hits));
            }

            self.hits = new_hits;
            let prefix = self.scroll_region_prefix(1, cols, rows, list_start, list_h, self.git_panel.top, 0);
            let cursor = match hw_cursor {
                Some((cy, cx)) => CursorState::Visible { row: cy, col: cx, shape: 5 },
                None => CursorState::Hidden,
            };
            let packet = self.screen.compose_frame(cols, &prefix, screen_rows, "", cursor);
            let _ = term.write_all(&packet);
            return;
        }

        // Inline Fuzzy File Finder right inside the left sidebar!
        if self.find.open {
            let mut hw_cursor: Option<(usize, usize)> = None;
            let footer_rows = if rows >= 7 { 2 } else { 0 };
            let list_start = 4usize;
            let list_h = rows.saturating_sub(list_start + footer_rows);

            // Row 2: Accented Find input box with glowing hardware cursor + close ×
            if rows >= 3 {
                let mut rb = RowBuf::new(3, cols, t.fg, t.bar_bg);
                let box_bg = t.tab_active_bg;
                rb.push(" ", Style::new().bg(t.bar_bg));
                let bx0 = rb.used;
                rb.push(" \u{f002} ", Style::new().fg(t.accent).bg(box_bg).bold());
                self.find.input_x0 = rb.used;
                let close_reserve = 5usize;
                let inner_w = cols.saturating_sub(self.find.input_x0 + close_reserve).max(4);
                self.find.query.render(
                    &mut rb,
                    inner_w,
                    true,
                    "Find file (name:line)…",
                    Style::new().fg(t.heading_fg).bg(box_bg).bold(),
                    Style::new().fg(t.dim_fg).bg(box_bg),
                    Style::new().fg(t.accent_fg).bg(t.accent).bold(),
                    Style::new().fg(t.heading_fg).bg(t.sel_bg).bold(),
                    Style::new().fg(t.accent).bg(box_bg),
                );
                let bx1 = cols.saturating_sub(close_reserve);
                if rb.used < bx1 {
                    rb.push(&" ".repeat(bx1 - rb.used), Style::new().bg(box_bg));
                }
                new_hits.push(HitBox {
                    row: 2,
                    x0: bx0,
                    x1: bx1,
                    action: BtnAction::FindBox,
                });
                rb.push(" ", Style::new().bg(t.bar_bg));
                if rb.used + 3 <= cols {
                    let cx0 = rb.used;
                    rb.push(" × ", Style::new().fg(t.muted_fg).bg(t.pill_bg));
                    new_hits.push(HitBox {
                        row: 2,
                        x0: cx0,
                        x1: rb.used,
                        action: BtnAction::FindClose,
                    });
                }
                let cx = (self.find.input_x0 + self.find.query.cursor_screen_offset(inner_w))
                    .min(bx1.saturating_sub(1));
                hw_cursor = Some((2, cx));
                screen_rows.push(rb.finish(t.bar_bg));
            }

            // Row 3: Hairline separator with count
            if rows >= 4 {
                let mut rb = RowBuf::new(4, cols, t.guide_fg, bg);
                let cnt = format!(" {} files ", self.find.results.len());
                if cols > cnt.len() + 2 {
                    rb.push(&cnt, Style::new().fg(t.dim_fg).bg(bg));
                    rb.push(&"─".repeat(cols - rb.used), Style::new().fg(t.guide_fg).bg(bg));
                } else {
                    rb.push(&"─".repeat(cols), Style::new().fg(t.guide_fg).bg(bg));
                }
                screen_rows.push(rb.finish(bg));
            }

            // Rows 4..: Fuzzy-matched project files
            let total_f = self.find.results.len();
            if self.find.sel < self.find.top {
                self.find.top = self.find.sel;
            } else if list_h > 0 && self.find.sel >= self.find.top + list_h {
                self.find.top = self.find.sel + 1 - list_h;
            }
            let content_cols = cols.saturating_sub(1).max(1);
            let thumb_h = if total_f <= list_h {
                0
            } else {
                ((list_h * list_h) / total_f).clamp(1, list_h)
            };
            let thumb_y = if total_f <= list_h || list_h <= thumb_h {
                0
            } else {
                (self.find.top * (list_h - thumb_h)) / (total_f - list_h).max(1)
            };

            for i in 0..list_h {
                let srow = list_start + i;
                let idx = self.find.top + i;
                let mut rb = RowBuf::new(srow + 1, cols, t.fg, bg);
                let mut row_bg = bg;
                if total_f == 0 {
                    if i == 1 {
                        rb.push(
                            &truncate("  No matching files", content_cols),
                            Style::new().fg(t.dim_fg).bg(bg),
                        );
                    }
                } else if let Some((rel, positions)) = self.find.results.get(idx) {
                    let is_sel = idx == self.find.sel;
                    let is_hov = self.hover_row == Some(srow);
                    row_bg = if is_sel {
                        t.row_sel_bg
                    } else if is_hov {
                        t.hover_bg
                    } else {
                        bg
                    };
                    let fname = rel.rsplit('/').next().unwrap_or(rel);
                    let (glyph, irgb) = icon_for(fname, false, false, t.light);
                    rb.push(
                        if is_sel { "▎ " } else { "  " },
                        Style::new().fg(t.accent).bg(row_bg),
                    );
                    rb.push(glyph, Style::new().fg(irgb).bg(row_bg));
                    rb.push(" ", Style::new().bg(row_bg));
                    let pos_set: HashSet<usize> = positions.iter().copied().collect();
                    let cap = content_cols.saturating_sub(rb.used + 1);
                    let mut printed = 0usize;
                    let mut tmp = [0u8; 4];
                    for (bi, ch) in rel.char_indices() {
                        if printed + 1 >= cap {
                            rb.push("…", Style::new().fg(t.dim_fg).bg(row_bg));
                            break;
                        }
                        let st = if pos_set.contains(&bi) {
                            Style::new().fg(t.accent).bg(row_bg).bold().underline()
                        } else if is_sel {
                            Style::new().fg(t.heading_fg).bg(row_bg).bold()
                        } else {
                            Style::new().fg(t.fg).bg(row_bg)
                        };
                        rb.push(ch.encode_utf8(&mut tmp), st);
                        printed += 1;
                    }
                }
                let on_thumb = thumb_h > 0 && i >= thumb_y && i < thumb_y + thumb_h;
                screen_rows.push(rb.finish_with_scrollbar(row_bg, bg, on_thumb, t.thumb_fg));
            }

            if footer_rows == 2 {
                let sep_row = rows - 2;
                let mut rb = RowBuf::new(sep_row + 1, cols, t.guide_fg, bg);
                rb.push_repeat('─', cols, Style::new().fg(t.guide_fg).bg(bg));
                screen_rows.push(rb.finish(bg));
                let shell_label = if self.missing_term { "Restore Shell" } else { "+ Shell" };
                let bot_items: Vec<(&str, BtnAction, bool, bool)> = if compact {
                    vec![
                        ("+ New", BtnAction::NewMenu, false, false),
                        ("Hist", BtnAction::History, false, false),
                        (shell_label, BtnAction::Terminal, false, self.missing_term),
                        ("⚙", BtnAction::Settings, false, false),
                        ("Help", BtnAction::Help, false, false),
                    ]
                } else {
                    vec![
                        ("+ New", BtnAction::NewMenu, false, false),
                        ("History", BtnAction::History, false, false),
                        (shell_label, BtnAction::Terminal, false, self.missing_term),
                        ("⚙", BtnAction::Settings, false, false),
                        ("Help", BtnAction::Help, false, false),
                    ]
                };
                screen_rows.push(draw_pills(rows - 1, &bot_items, t.bar_bg, &mut new_hits));
            }

            self.hits = new_hits;
            let prefix = self.scroll_region_prefix(2, cols, rows, list_start, list_h, self.find.top, 0);
            let cursor = match hw_cursor {
                Some((cy, cx)) => CursorState::Visible { row: cy, col: cx, shape: 5 },
                None => CursorState::Hidden,
            };
            let packet = self.screen.compose_frame(cols, &prefix, screen_rows, "", cursor);
            let _ = term.write_all(&packet);
            return;
        }

        // VS Code-style Inline Search Panel right inside the left sidebar!
        if self.search.open {
            let mut hw_cursor: Option<(usize, usize)> = None;
            let footer_rows = if rows >= 8 { 2 } else { 0 };
            let list_start = 6usize;
            let list_h = rows.saturating_sub(list_start + footer_rows);

            // Row 2: Accented Search input box with real glowing/blinking hardware cursor!
            if rows >= 3 {
                let mut rb = RowBuf::new(3, cols, t.fg, t.bar_bg);
                let box_bg = t.tab_active_bg;
                rb.push(" ", Style::new().bg(t.bar_bg));
                let bx0 = rb.used;
                rb.push(" \u{f00e} ", Style::new().fg(t.accent).bg(box_bg).bold());
                self.search.input_x0 = rb.used;
                let inner_w = cols.saturating_sub(self.search.input_x0 + 2).max(4);
                self.search.query.render(
                    &mut rb,
                    inner_w,
                    true,
                    "Search project…",
                    Style::new().fg(t.heading_fg).bg(box_bg).bold(),
                    Style::new().fg(t.dim_fg).bg(box_bg),
                    Style::new().fg(t.accent_fg).bg(t.accent).bold(),
                    Style::new().fg(t.heading_fg).bg(t.sel_bg).bold(),
                    Style::new().fg(t.accent).bg(box_bg),
                );
                let bx1 = cols.saturating_sub(1);
                if rb.used < bx1 {
                    rb.push(&" ".repeat(bx1 - rb.used), Style::new().bg(box_bg));
                }
                new_hits.push(HitBox {
                    row: 2,
                    x0: bx0,
                    x1: bx1,
                    action: BtnAction::SearchBox,
                });
                let cx = (self.search.input_x0 + self.search.query.cursor_screen_offset(inner_w))
                    .min(cols.saturating_sub(2));
                hw_cursor = Some((2, cx));
                screen_rows.push(rb.finish(t.bar_bg));
            }

            // Row 3: Option pills (Aa, ab, .*) + match count + close ×
            if rows >= 4 {
                let mut rb = RowBuf::new(4, cols, t.fg, t.bar_bg);
                rb.push(" ", Style::new().bg(t.bar_bg));
                for (lbl, act, active) in [
                    (" Aa ", BtnAction::SearchCase, self.search.match_case),
                    (" ab ", BtnAction::SearchWord, self.search.whole_word),
                    (" .* ", BtnAction::SearchRegex, self.search.use_regex),
                ] {
                    if rb.used + str_width(lbl) + 4 > cols {
                        break;
                    }
                    let x0 = rb.used;
                    let st = if active {
                        Style::new().fg(t.accent_fg).bg(t.pill_active_bg).bold()
                    } else {
                        Style::new().fg(t.muted_fg).bg(t.pill_bg)
                    };
                    rb.push(lbl, st);
                    new_hits.push(HitBox { row: 3, x0, x1: rb.used, action: act });
                    rb.push(" ", Style::new().bg(t.bar_bg));
                }
                let cnt = if self.search.searching {
                    "… ".to_string()
                } else if self.search.query.is_empty() {
                    String::new()
                } else {
                    format!("{} ", self.search.match_count)
                };
                let close_w = 4usize;
                let right_need = str_width(&cnt) + close_w;
                if cols > rb.used + right_need {
                    rb.push(&" ".repeat(cols - rb.used - right_need), Style::new().bg(t.bar_bg));
                    if !cnt.is_empty() {
                        rb.push(&cnt, Style::new().fg(t.dim_fg).bg(t.bar_bg));
                    }
                }
                if rb.used + 3 <= cols {
                    let cx0 = rb.used;
                    rb.push(" × ", Style::new().fg(t.muted_fg).bg(t.pill_bg));
                    new_hits.push(HitBox {
                        row: 3,
                        x0: cx0,
                        x1: rb.used,
                        action: BtnAction::SearchClose,
                    });
                }
                screen_rows.push(rb.finish(t.bar_bg));
            }

            // Row 4: 1-tap File-Type filter pills (`All`, `.rs`, `.md`, `.html`, …)
            if rows >= 5 {
                let mut rb = RowBuf::new(5, cols, t.fg, t.bar_bg);
                rb.push(" ", Style::new().bg(t.bar_bg));
                let all_active = self.search.active_exts.is_empty();
                let ax0 = rb.used;
                rb.push(
                    " All ",
                    if all_active {
                        Style::new().fg(t.accent_fg).bg(t.pill_active_bg).bold()
                    } else {
                        Style::new().fg(t.muted_fg).bg(t.pill_bg)
                    },
                );
                new_hits.push(HitBox {
                    row: 4,
                    x0: ax0,
                    x1: rb.used,
                    action: BtnAction::SearchExtAll,
                });
                rb.push(" ", Style::new().bg(t.bar_bg));
                for (ei, ext) in self.search.top_exts.iter().enumerate() {
                    let lbl = format!(" .{ext} ");
                    if rb.used + str_width(&lbl) + 1 > cols {
                        break;
                    }
                    let active = self.search.active_exts.contains(ext);
                    let ex0 = rb.used;
                    rb.push(
                        &lbl,
                        if active {
                            Style::new().fg(t.accent_fg).bg(t.pill_active_bg).bold()
                        } else {
                            Style::new().fg(t.muted_fg).bg(t.pill_bg)
                        },
                    );
                    new_hits.push(HitBox {
                        row: 4,
                        x0: ex0,
                        x1: rb.used,
                        action: BtnAction::SearchExt(ei),
                    });
                    rb.push(" ", Style::new().bg(t.bar_bg));
                }
                screen_rows.push(rb.finish(t.bar_bg));
            }

            // Row 5: Hairline separator
            if rows >= 6 {
                let mut rb = RowBuf::new(6, cols, t.guide_fg, bg);
                rb.push(&"─".repeat(cols), Style::new().fg(t.guide_fg).bg(bg));
                screen_rows.push(rb.finish(bg));
            }

            // Rows 6..: Grouped VS Code search results with working ▾/▸ collapse per file!
            let total_sr = self.search.rows.len();
            if self.search.sel < self.search.top {
                self.search.top = self.search.sel;
            } else if list_h > 0 && self.search.sel >= self.search.top + list_h {
                self.search.top = self.search.sel + 1 - list_h;
            }
            let content_cols = cols.saturating_sub(1).max(1);
            let thumb_h = if total_sr <= list_h {
                0
            } else {
                ((list_h * list_h) / total_sr).clamp(1, list_h)
            };
            let thumb_y = if total_sr <= list_h || list_h <= thumb_h {
                0
            } else {
                (self.search.top * (list_h - thumb_h)) / (total_sr - list_h).max(1)
            };

            for i in 0..list_h {
                let srow = list_start + i;
                let idx = self.search.top + i;
                let mut rb = RowBuf::new(srow + 1, cols, t.fg, bg);
                let mut row_bg = bg;
                if self.search.query.is_empty() {
                    if i == 1 {
                        rb.push(
                            &truncate("  Type to search files…", content_cols),
                            Style::new().fg(t.dim_fg).bg(bg),
                        );
                    } else if i == 2 {
                        rb.push(
                            &truncate("  Tap .ext above or in:dir/", content_cols),
                            Style::new().fg(t.gutter_fg).bg(bg),
                        );
                    }
                } else if total_sr == 0 && !self.search.searching {
                    if i == 1 {
                        rb.push(
                            &truncate("  No matches found", content_cols),
                            Style::new().fg(t.dim_fg).bg(bg),
                        );
                    }
                } else if let Some(sr) = self.search.rows.get(idx) {
                    let is_sel = idx == self.search.sel;
                    let is_hov = self.hover_row == Some(srow);
                    row_bg = if is_sel {
                        t.row_sel_bg
                    } else if is_hov {
                        t.hover_bg
                    } else {
                        bg
                    };
                    match sr {
                        SearchRow::FileHeader {
                            rel,
                            count,
                            collapsed,
                        } => {
                            let fname = rel.rsplit('/').next().unwrap_or(rel);
                            let (glyph, irgb) = icon_for(fname, false, false, t.light);
                            let badge = format!(" ({count})");
                            rb.push(
                                if *collapsed { " ▸ " } else { " ▾ " },
                                Style::new().fg(t.accent).bg(row_bg).bold(),
                            );
                            rb.push(glyph, Style::new().fg(irgb).bg(row_bg));
                            rb.push(" ", Style::new().bg(row_bg));
                            let cap = content_cols.saturating_sub(rb.used + badge.len() + 1);
                            rb.push(
                                &truncate(rel, cap),
                                Style::new().fg(t.heading_fg).bg(row_bg).bold(),
                            );
                            rb.push(&badge, Style::new().fg(t.dim_fg).bg(row_bg));
                        }
                        SearchRow::Match(hit) => {
                            rb.push(
                                if is_sel { " ▌" } else { "  " },
                                Style::new().fg(t.accent).bg(row_bg),
                            );
                            let lnum = format!("{}: ", hit.line);
                            rb.push(&lnum, Style::new().fg(t.gutter_fg).bg(row_bg));
                            let cap = content_cols.saturating_sub(rb.used + 1);
                            rb.push(&truncate(&hit.text, cap), Style::new().fg(t.fg).bg(row_bg));
                        }
                    }
                }
                let on_thumb = thumb_h > 0 && i >= thumb_y && i < thumb_y + thumb_h;
                screen_rows.push(rb.finish_with_scrollbar(row_bg, bg, on_thumb, t.thumb_fg));
            }

            if footer_rows == 2 {
                let sep_row = rows - 2;
                let mut rb = RowBuf::new(sep_row + 1, cols, t.guide_fg, bg);
                rb.push_repeat('─', cols, Style::new().fg(t.guide_fg).bg(bg));
                screen_rows.push(rb.finish(bg));
                let shell_label = if self.missing_term { "Restore Shell" } else { "+ Shell" };
                let bot_items: Vec<(&str, BtnAction, bool, bool)> = if compact {
                    vec![
                        ("+ New", BtnAction::NewMenu, false, false),
                        ("Hist", BtnAction::History, false, false),
                        (shell_label, BtnAction::Terminal, false, self.missing_term),
                        ("⚙", BtnAction::Settings, false, false),
                        ("Help", BtnAction::Help, false, false),
                    ]
                } else {
                    vec![
                        ("+ New", BtnAction::NewMenu, false, false),
                        ("History", BtnAction::History, false, false),
                        (shell_label, BtnAction::Terminal, false, self.missing_term),
                        ("⚙", BtnAction::Settings, false, false),
                        ("Help", BtnAction::Help, false, false),
                    ]
                };
                screen_rows.push(draw_pills(rows - 1, &bot_items, t.bar_bg, &mut new_hits));
            }

            self.hits = new_hits;
            let prefix = self.scroll_region_prefix(3, cols, rows, list_start, list_h, self.search.top, 0);
            let cursor = match hw_cursor {
                Some((cy, cx)) => CursorState::Visible { row: cy, col: cx, shape: 5 },
                None => CursorState::Hidden,
            };
            let packet = self.screen.compose_frame(cols, &prefix, screen_rows, "", cursor);
            let _ = term.write_all(&packet);
            return;
        }

        // Accordion viewport
        let hscroll = self.hscroll_layout(sz);
        let (body_start, body_h) = self.body_bounds(sz);
        let total_rows = self.rows.len();

        if self.follow_sel {
            if self.sel < self.top {
                self.top = self.sel;
            } else if body_h > 0 && self.sel >= self.top + body_h {
                self.top = self.sel + 1 - body_h;
            }
        } else {
            let max_top = total_rows.saturating_sub(body_h);
            if self.top > max_top {
                self.top = max_top;
            }
        }

        let content_cols = cols.saturating_sub(1).max(1);
        let max_sx = self.max_row_w.saturating_sub(content_cols.saturating_sub(1).max(1));
        if self.scroll_x > max_sx {
            self.scroll_x = max_sx;
        }

        let thumb_h = if total_rows <= body_h {
            0
        } else {
            ((body_h * body_h) / total_rows).clamp(1, body_h)
        };
        let thumb_y = if total_rows <= body_h || body_h <= thumb_h {
            0
        } else {
            (self.top * (body_h - thumb_h)) / (total_rows - body_h).max(1)
        };

        for i in 0..body_h {
            let screen_row = body_start + i;
            let idx = self.top + i;
            let mut rb = RowBuf::new(screen_row + 1, cols, t.fg, bg);
            let mut row_bg = bg;

            if let Some(item) = self.rows.get(idx) {
                let is_sel = idx == self.sel;
                let is_hover = self.hover_row == Some(screen_row);

                match item {
                    SidebarRow::Header {
                        title,
                        expanded,
                        right_pill,
                        reset_pill,
                        ..
                    } => {
                        row_bg = if is_sel { t.row_sel_bg } else { t.bar_bg };
                        let mut right_w = 0usize;
                        if let Some((lbl, _, _)) = right_pill {
                            right_w += str_width(lbl) + 3;
                        }
                        if reset_pill.is_some() {
                            right_w += 4;
                        }
                        rb.push(
                            if *expanded { " ▾ " } else { " ▸ " },
                            Style::new().fg(t.accent).bg(row_bg).bold(),
                        );
                        let avail = content_cols.saturating_sub(rb.used + right_w);
                        rb.push(
                            &truncate(title, avail),
                            Style::new().fg(t.heading_fg).bg(row_bg).bold(),
                        );
                        if content_cols > rb.used + right_w {
                            rb.push(
                                &" ".repeat(content_cols - rb.used - right_w),
                                Style::new().bg(row_bg),
                            );
                        }
                        if let Some(reset_act) = reset_pill {
                            let x0 = rb.used;
                            let pill = " × ";
                            if x0 + str_width(pill) <= content_cols {
                                rb.push(pill, Style::new().fg(t.muted_fg).bg(t.pill_bg));
                                new_hits.push(HitBox {
                                    row: screen_row,
                                    x0,
                                    x1: rb.used,
                                    action: *reset_act,
                                });
                                rb.push(" ", Style::new().bg(row_bg));
                            }
                        }
                        if let Some((lbl, act, active)) = right_pill {
                            let x0 = rb.used;
                            let pill = format!(" {lbl} ");
                            if x0 + str_width(&pill) <= content_cols {
                                let st = if *active {
                                    Style::new().fg(t.accent_fg).bg(t.pill_active_bg).bold()
                                } else {
                                    Style::new().fg(t.muted_fg).bg(t.pill_bg)
                                };
                                rb.push(&pill, st);
                                new_hits.push(HitBox {
                                    row: screen_row,
                                    x0,
                                    x1: rb.used,
                                    action: *act,
                                });
                                rb.push(" ", Style::new().bg(row_bg));
                            }
                        }
                    }
                    SidebarRow::ChangedFile {
                        path,
                        name,
                        parent_dir,
                        kind,
                        xy,
                        deleted,
                        ..
                    } => {
                        let is_active = self.active_file.as_ref() == Some(path);
                        row_bg = if is_sel {
                            t.row_sel_bg
                        } else if is_hover || is_active {
                            t.hover_bg
                        } else {
                            bg
                        };
                        let fg = self.git_color(*kind);
                        let mut segs: Vec<(String, Style)> = Vec::new();
                        segs.push((
                            if is_active { "▎ ".into() } else { "  ".into() },
                            Style::new().fg(t.accent).bg(row_bg),
                        ));
                        let tag = if xy.is_empty() { "M" } else { xy.as_str() };
                        segs.push((format!("{tag:<2} "), Style::new().fg(fg).bg(row_bg).bold()));
                        let mut nst = Style::new().fg(fg).bg(row_bg);
                        if is_active {
                            nst = nst.bold();
                        }
                        if *deleted {
                            nst = nst.strike();
                        }
                        segs.push((name.clone(), nst));
                        if !parent_dir.is_empty() {
                            segs.push((
                                format!("  {parent_dir}/"),
                                Style::new().fg(t.dim_fg).bg(row_bg),
                            ));
                        }
                        push_scrolled_segs(&mut rb, &segs, self.scroll_x, content_cols);
                    }
                    SidebarRow::Tree(tr) => {
                        let is_active = self.active_file.as_ref() == Some(&tr.path);
                        row_bg = if is_sel {
                            t.row_sel_bg
                        } else if is_hover || is_active {
                            t.hover_bg
                        } else {
                            bg
                        };
                        let open = tr.is_dir && self.expanded.contains(&tr.rel);
                        let (glyph, icon_rgb) = icon_for(&tr.name, tr.is_dir, open, t.light);
                        let git_info = self.status.of(&tr.rel, tr.is_dir);
                        let mut name_st = Style::new().bg(row_bg);
                        let mut badge = "";
                        if let Some((kind, xy)) = git_info {
                            name_st = name_st.fg(self.git_color(kind));
                            if kind == GitKind::Conflict {
                                name_st = name_st.bold();
                            }
                            if tr.deleted {
                                name_st = name_st.strike();
                            }
                            badge = xy.trim();
                        } else {
                            name_st = name_st.fg(if is_sel || is_active { t.heading_fg } else { t.fg });
                        }
                        if is_active {
                            name_st = name_st.bold();
                        }

                        let mut segs: Vec<(String, Style)> = Vec::new();
                        segs.push((
                            if is_active { "▎".into() } else { " ".into() },
                            Style::new().fg(t.accent).bg(row_bg),
                        ));
                        // Crisp 1-cell indent per depth so nested trees stay uncramped!
                        if tr.depth > 0 {
                            segs.push((
                                "│".repeat(tr.depth),
                                Style::new().fg(t.guide_fg).bg(row_bg),
                            ));
                        }
                        segs.push((
                            if tr.is_dir {
                                if open { "▾ ".into() } else { "▸ ".into() }
                            } else {
                                "  ".into()
                            },
                            Style::new().fg(t.dim_fg).bg(row_bg),
                        ));
                        segs.push((format!("{glyph} "), Style::new().fg(icon_rgb).bg(row_bg)));
                        segs.push((tr.name.clone(), name_st));
                        if !badge.is_empty() {
                            let bfg = git_info.map(|(k, _)| self.git_color(k)).unwrap_or(t.dim_fg);
                            segs.push((format!("  {badge}"), Style::new().fg(bfg).bg(row_bg).bold()));
                        }
                        push_scrolled_segs(&mut rb, &segs, self.scroll_x, content_cols);
                    }
                    SidebarRow::CommitEntry { item, active } => {
                        row_bg = if *active {
                            t.pill_active_bg
                        } else if is_sel {
                            t.row_sel_bg
                        } else if is_hover {
                            t.hover_bg
                        } else {
                            bg
                        };
                        let fg_main = if *active { t.accent_fg } else { t.fg };
                        let fg_dim = if *active { t.accent_fg } else { t.dim_fg };
                        let segs = vec![
                            (
                                if *active { "● ".into() } else { "  ".into() },
                                Style::new().fg(if *active { t.accent_fg } else { t.accent }).bg(row_bg),
                            ),
                            (
                                format!("{} ", item.label),
                                Style::new()
                                    .fg(if *active { t.accent_fg } else { t.accent })
                                    .bg(row_bg)
                                    .bold(),
                            ),
                            (item.subject.clone(), Style::new().fg(fg_main).bg(row_bg)),
                            (format!("  {}", item.when), Style::new().fg(fg_dim).bg(row_bg)),
                        ];
                        push_scrolled_segs(&mut rb, &segs, self.scroll_x, content_cols);
                    }
                    SidebarRow::Hint(msg) => {
                        rb.push(
                            &truncate(msg, content_cols),
                            Style::new().fg(t.dim_fg).bg(bg).italic(),
                        );
                    }
                }
            }

            let on_thumb = thumb_h > 0 && i >= thumb_y && i < thumb_y + thumb_h;
            let thumb_fg = if self.dragging_vscroll { t.accent } else { t.thumb_fg };
            screen_rows.push(rb.finish_with_scrollbar(row_bg, bg, on_thumb, thumb_fg));
        }

        // Optional bottom horizontal scrollbar (when long paths overflow sidebar width)
        if let Some((hrow, track_x0, track_x1, view_w, max_x)) = hscroll {
            let scroll_x = self.scroll_x.min(max_x);
            let content_w = self.max_row_w.max(view_w + scroll_x).max(1);
            let track_len = track_x1.saturating_sub(track_x0);
            let mut rb = RowBuf::new(hrow + 1, cols, t.dim_fg, bg);
            rb.push(" ", Style::new().bg(bg));
            rb.push(
                "◂",
                Style::new()
                    .fg(if scroll_x > 0 { t.muted_fg } else { t.guide_fg })
                    .bg(bg),
            );
            if track_len > 0 {
                let thumb_w = ((track_len * view_w) / content_w).clamp(2.min(track_len), track_len);
                let thumb_x = if max_x == 0 || track_len <= thumb_w {
                    0
                } else {
                    (scroll_x * (track_len - thumb_w)) / max_x
                };
                let thumb_fg = if self.dragging_hscroll { t.accent } else { t.thumb_fg };
                if thumb_x > 0 {
                    rb.push(&"─".repeat(thumb_x), Style::new().fg(t.border).bg(bg));
                }
                rb.push(&"━".repeat(thumb_w), Style::new().fg(thumb_fg).bg(bg));
                let after = track_len.saturating_sub(thumb_x + thumb_w);
                if after > 0 {
                    rb.push(&"─".repeat(after), Style::new().fg(t.border).bg(bg));
                }
            }
            rb.push(
                "▸",
                Style::new()
                    .fg(if scroll_x < max_x { t.muted_fg } else { t.guide_fg })
                    .bg(bg),
            );
            screen_rows.push(rb.finish(bg));
        }

        // Optional inline Context Menu / File-Operation prompt row right above footer
        if let Some(ref op) = self.file_op {
            if rows >= body_start + 3 {
                let op_row = rows - 3;
                match op {
                    FileOp::Menu(_) => {
                        let ctx_items: Vec<(&str, BtnAction, bool, bool)> = if compact {
                            vec![
                                ("+File", BtnAction::CtxNewFile, false, false),
                                ("+Dir", BtnAction::CtxNewDir, false, false),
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
                            FileOp::Rename { .. } => " Rename: ",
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
                            format!("Delete {}/?", truncate(name, 10))
                        } else {
                            format!("Delete {}?", truncate(name, 11))
                        };
                        let items = [
                            (lbl.as_str(), BtnAction::CtxConfirmDelete, false, true),
                            ("Cancel", BtnAction::CtxCancel, false, false),
                        ];
                        screen_rows.push(draw_pills(op_row, &items, t.bar_bg, &mut new_hits));
                    }
                }
            }
        }

        // Plain-English Footer (zero cryptic icons or mystery dots!)
        if rows >= body_start + 2 {
            let sep_row = rows - 2;
            let mut rb = RowBuf::new(sep_row + 1, cols, t.guide_fg, bg);
            rb.push(&"─".repeat(cols), Style::new().fg(t.guide_fg).bg(bg));
            screen_rows.push(rb.finish(bg));

            let shell_label = if self.missing_term {
                "Restore Shell"
            } else {
                "+ Shell"
            };
            let bot_items: Vec<(&str, BtnAction, bool, bool)> = if compact {
                vec![
                    ("+ New", BtnAction::NewMenu, self.file_op.is_some(), false),
                    ("Hist", BtnAction::History, false, false),
                    (shell_label, BtnAction::Terminal, false, self.missing_term),
                    ("⚙", BtnAction::Settings, false, false),
                    ("Help", BtnAction::Help, false, false),
                ]
            } else {
                vec![
                    ("+ New", BtnAction::NewMenu, self.file_op.is_some(), false),
                    ("History", BtnAction::History, false, false),
                    (shell_label, BtnAction::Terminal, false, self.missing_term),
                    ("⚙", BtnAction::Settings, false, false),
                    ("Help", BtnAction::Help, false, false),
                ]
            };
            screen_rows.push(draw_pills(rows - 1, &bot_items, t.bar_bg, &mut new_hits));
        }

        self.hits = new_hits;
        let prefix = self.scroll_region_prefix(0, cols, rows, body_start, body_h, self.top, self.scroll_x);
        let packet = self.screen.compose_frame(cols, &prefix, screen_rows, "", CursorState::Hidden);
        let _ = term.write_all(&packet);
    }

    fn scroll_region_prefix(
        &mut self,
        panel: u8,
        cols: usize,
        rows: usize,
        body_start: usize,
        body_h: usize,
        top: usize,
        scroll_x: usize,
    ) -> String {
        let cur = (panel, body_start, body_h, top, scroll_x);
        let out = if let Some((p0, s0, h0, t0, x0)) = self.last_scroll_view {
            if p0 == panel && s0 == body_start && h0 == body_h && x0 == scroll_x && t0 != top && body_h >= 4 {
                let delta = (top as isize) - (t0 as isize);
                self.screen.scroll_region(cols, rows, body_start, body_start + body_h, delta)
            } else {
                String::new()
            }
        } else {
            String::new()
        };
        self.last_scroll_view = Some(cur);
        out
    }

    fn jump_vscroll(&mut self, row: usize, sz: TermSize) {
        let (body_start, body_h) = self.body_bounds(sz);
        if body_h == 0 {
            return;
        }
        let max_top = self.rows.len().saturating_sub(body_h);
        let pos = row.saturating_sub(body_start).min(body_h.saturating_sub(1));
        let frac = pos as f64 / body_h.saturating_sub(1).max(1) as f64;
        self.follow_sel = false;
        self.top = (frac * max_top as f64).round() as usize;
    }

    fn jump_hscroll(&mut self, col: usize, sz: TermSize) {
        let Some((_, track_x0, track_x1, _, max_x)) = self.hscroll_layout(sz) else {
            return;
        };
        let track_len = track_x1.saturating_sub(track_x0).max(1);
        let pos = col.saturating_sub(track_x0).min(track_len.saturating_sub(1));
        let frac = pos as f64 / track_len.saturating_sub(1).max(1) as f64;
        self.scroll_x = (frac * max_x as f64).round() as usize;
    }

    fn scroll_by(&mut self, dy: isize, dx: isize, sz: TermSize) {
        let (_, body_h) = self.body_bounds(sz);
        let max_top = self.rows.len().saturating_sub(body_h);
        if dy != 0 {
            self.follow_sel = false;
            if dy < 0 {
                self.top = self.top.saturating_sub((-dy) as usize);
            } else {
                self.top = self.top.saturating_add(dy as usize).min(max_top);
            }
        }
        if dx != 0 {
            let view_w = sz.cols.saturating_sub(2).max(1);
            let max_x = self.max_row_w.saturating_sub(view_w);
            if dx < 0 {
                self.scroll_x = self.scroll_x.saturating_sub((-dx) as usize);
            } else {
                self.scroll_x = self.scroll_x.saturating_add(dx as usize).min(max_x);
            }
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
            Event::ModifierKey { .. } | Event::Focus(_) => return (true, false),
            Event::Mouse { kind, col, row, mods } => {
                if matches!(kind, MouseKind::Move) {
                    let prev_row = self.hover_row;
                    let prev_act = self.hovered_action();
                    self.hover_row = Some(row);
                    self.hover_col = Some(col);
                    let next_act = self.hovered_action();
                    let changed = prev_row != Some(row) || prev_act != next_act;
                    return (true, changed);
                }
                self.hover_row = Some(row);
                self.hover_col = Some(col);
                match kind {
                    MouseKind::Move => return (true, false),
                    MouseKind::ScrollUp => {
                        if self.git_panel.open {
                            self.git_panel.top = self.git_panel.top.saturating_sub(2);
                            return (true, true);
                        }
                        if self.find.open {
                            self.find.top = self.find.top.saturating_sub(2);
                            return (true, true);
                        }
                        if self.search.open {
                            self.search.top = self.search.top.saturating_sub(2);
                            return (true, true);
                        }
                        let on_hbar = self.hscroll_layout(sz).is_some_and(|(hr, ..)| row == hr);
                        if mods.shift || on_hbar {
                            self.scroll_by(0, -4, sz);
                        } else {
                            self.scroll_by(-2, 0, sz);
                        }
                    }
                    MouseKind::ScrollDown => {
                        if self.git_panel.open {
                            let footer_rows = if sz.rows >= 8 { 2 } else { 0 };
                            let list_h = sz.rows.saturating_sub(5 + footer_rows);
                            let max_top = self.git_panel.rows.len().saturating_sub(list_h);
                            self.git_panel.top = (self.git_panel.top + 2).min(max_top);
                            return (true, true);
                        }
                        if self.find.open {
                            let footer_rows = if sz.rows >= 7 { 2 } else { 0 };
                            let list_h = sz.rows.saturating_sub(4 + footer_rows);
                            let max_top = self.find.results.len().saturating_sub(list_h);
                            self.find.top = (self.find.top + 2).min(max_top);
                            return (true, true);
                        }
                        if self.search.open {
                            let footer_rows = if sz.rows >= 8 { 2 } else { 0 };
                            let list_h = sz.rows.saturating_sub(6 + footer_rows);
                            let max_top = self.search.rows.len().saturating_sub(list_h);
                            self.search.top = (self.search.top + 2).min(max_top);
                            return (true, true);
                        }
                        let on_hbar = self.hscroll_layout(sz).is_some_and(|(hr, ..)| row == hr);
                        if mods.shift || on_hbar {
                            self.scroll_by(0, 4, sz);
                        } else {
                            self.scroll_by(2, 0, sz);
                        }
                    }
                    MouseKind::ScrollLeft => self.scroll_by(0, -4, sz),
                    MouseKind::ScrollRight => self.scroll_by(0, 4, sz),
                    MouseKind::Down(MouseBtn::Left) => {
                        if let Some(hit) = self
                            .hits
                            .iter()
                            .find(|h| h.row == row && col >= h.x0 && col < h.x1)
                            .cloned()
                        {
                            if hit.action == BtnAction::GitCommitBox {
                                self.git_panel.typing_commit = true;
                                let rel = col.saturating_sub(self.git_panel.commit_x0);
                                self.git_panel.commit_msg.click(rel, mods.shift);
                                return (true, true);
                            }
                            if hit.action == BtnAction::FindBox {
                                let rel = col.saturating_sub(self.find.input_x0);
                                self.find.query.click(rel, mods.shift);
                                return (true, true);
                            }
                            if hit.action == BtnAction::SearchBox {
                                let rel = col.saturating_sub(self.search.input_x0);
                                self.search.query.click(rel, mods.shift);
                                return (true, true);
                            }
                            if hit.action == BtnAction::Collapse {
                                self.trigger_action(BtnAction::Collapse);
                                return (false, false);
                            }
                            self.trigger_action(hit.action);
                            return (true, true);
                        }
                        if self.git_panel.open {
                            self.git_panel.typing_commit = false;
                            let footer_rows = if sz.rows >= 8 { 2 } else { 0 };
                            let list_start = 5usize;
                            let list_h = sz.rows.saturating_sub(list_start + footer_rows);
                            if row >= list_start && row < list_start + list_h {
                                let idx = self.git_panel.top + (row - list_start);
                                if let Some(gr) = self.git_panel.rows.get(idx).cloned() {
                                    self.git_panel.sel = idx;
                                    match gr {
                                        GitPanelRow::Section { staged, .. } => {
                                            if staged {
                                                self.git_panel.staged_collapsed = !self.git_panel.staged_collapsed;
                                            } else {
                                                self.git_panel.changes_collapsed = !self.git_panel.changes_collapsed;
                                            }
                                            self.git_panel.rebuild(&self.status);
                                        }
                                        GitPanelRow::File { rel, .. } => {
                                            let path = self.root.join(&rel);
                                            self.open_file_in_editor(&path, true, true);
                                        }
                                    }
                                }
                            }
                            return (true, true);
                        }
                        if self.find.open {
                            let footer_rows = if sz.rows >= 7 { 2 } else { 0 };
                            let list_start = 4usize;
                            let list_h = sz.rows.saturating_sub(list_start + footer_rows);
                            if row >= list_start && row < list_start + list_h {
                                let idx = self.find.top + (row - list_start);
                                if let Some((rel, _)) = self.find.results.get(idx).cloned() {
                                    let (_, q_line, q_col) = parse_query(self.find.query.as_str());
                                    let target = self.root.join(&rel);
                                    self.find.open = false;
                                    self.screen.invalidate();
                                    self.open_file_at_loc(&target, q_line, q_col, true);
                                }
                            }
                            return (true, true);
                        }
                        if self.search.open {
                            let footer_rows = if sz.rows >= 8 { 2 } else { 0 };
                            let list_start = 6usize;
                            let list_h = sz.rows.saturating_sub(list_start + footer_rows);
                            if row >= list_start && row < list_start + list_h {
                                let idx = self.search.top + (row - list_start);
                                if let Some(sr) = self.search.rows.get(idx).cloned() {
                                    self.search.sel = idx;
                                    match sr {
                                        SearchRow::Match(hit) => {
                                            self.open_file_at_loc(
                                                &hit.abs_path,
                                                Some(hit.line),
                                                Some(hit.col),
                                                true,
                                            );
                                        }
                                        SearchRow::FileHeader { rel, .. } => {
                                            // Clicking a file header toggles ▾/▸ collapse just like VS Code!
                                            self.search.toggle_collapse(&rel);
                                        }
                                    }
                                }
                            }
                            return (true, true);
                        }
                        if let Some((hrow, track_x0, track_x1, _, max_x)) = self.hscroll_layout(sz) {
                            if row == hrow {
                                if col < track_x0 {
                                    self.scroll_x = self.scroll_x.saturating_sub(6);
                                } else if col >= track_x1 {
                                    self.scroll_x = (self.scroll_x + 6).min(max_x);
                                } else {
                                    self.jump_hscroll(col, sz);
                                    self.dragging_hscroll = true;
                                }
                                return (true, true);
                            }
                        }
                        let (body_start, body_h) = self.body_bounds(sz);
                        if row >= body_start && row < body_start + body_h {
                            if col + 1 >= sz.cols && self.rows.len() > body_h {
                                self.jump_vscroll(row, sz);
                                self.dragging_vscroll = true;
                                return (true, true);
                            }
                            self.file_op = None;
                            let idx = self.top + (row - body_start);
                            if idx < self.rows.len() {
                                self.sel = idx;
                                self.activate_row(idx, false, true);
                            }
                        }
                    }
                    MouseKind::Drag(MouseBtn::Left) => {
                        if self.dragging_vscroll {
                            self.jump_vscroll(row, sz);
                            return (true, true);
                        }
                        if self.dragging_hscroll {
                            self.jump_hscroll(col, sz);
                            return (true, true);
                        }
                        return (true, false);
                    }
                    MouseKind::Up(MouseBtn::Left) => {
                        let was = self.dragging_vscroll || self.dragging_hscroll;
                        self.dragging_vscroll = false;
                        self.dragging_hscroll = false;
                        return (true, was);
                    }
                    MouseKind::Down(MouseBtn::Right) => {
                        let (body_start, body_h) = self.body_bounds(sz);
                        if row >= body_start && row < body_start + body_h {
                            let idx = self.top + (row - body_start);
                            if idx < self.rows.len() {
                                self.sel = idx;
                                self.file_op = Some(FileOp::Menu(idx));
                            }
                        }
                    }
                    _ => return (true, false),
                }
            }
            Event::Paste(text) => {
                if self.git_panel.open && self.git_panel.typing_commit {
                    self.git_panel.commit_msg.insert_str(&text);
                    return (true, true);
                }
                if self.find.open {
                    if self.find.query.insert_str(&text) {
                        self.find.filter();
                    }
                    return (true, true);
                }
                if self.search.open {
                    if self.search.query.insert_str(&text) {
                        let root = self.root.clone();
                        self.search.schedule(&root, false);
                    }
                    return (true, true);
                }
                if let Some(op) = self.file_op.as_mut() {
                    let clean = text.replace(['\r', '\n'], "");
                    match op {
                        FileOp::NewFile { input, .. }
                        | FileOp::NewDir { input, .. }
                        | FileOp::Rename { input, .. } => input.push_str(&clean),
                        _ => {}
                    }
                }
            }
            Event::Key(key, mods) => {
                if mods.ctrl && key == Key::Char('c') {
                    return (false, false);
                }
                if self.git_panel.open {
                    if self.git_panel.typing_commit {
                        match key {
                            Key::Esc | Key::Down => {
                                self.git_panel.typing_commit = false;
                                return (true, true);
                            }
                            Key::Enter => {
                                self.commit_inline_git();
                                return (true, true);
                            }
                            _ => {
                                let (handled, changed) = self.git_panel.commit_msg.handle_key(key, mods);
                                return (true, handled || changed);
                            }
                        }
                    }
                    match key {
                        Key::Esc => {
                            self.git_panel.open = false;
                            self.screen.invalidate();
                            return (true, true);
                        }
                        Key::Char('c') if mods.none() => {
                            self.git_panel.typing_commit = true;
                            return (true, true);
                        }
                        Key::Char('f') if mods.none() => {
                            self.trigger_action(BtnAction::GitFullScreen);
                            return (true, true);
                        }
                        Key::Down | Key::Char('j') if mods.none() => {
                            if !self.git_panel.rows.is_empty() {
                                self.git_panel.sel =
                                    (self.git_panel.sel + 1).min(self.git_panel.rows.len() - 1);
                            }
                            return (true, true);
                        }
                        Key::Up | Key::Char('k') if mods.none() => {
                            self.git_panel.sel = self.git_panel.sel.saturating_sub(1);
                            return (true, true);
                        }
                        Key::Char(' ') => {
                            self.toggle_stage_git_row(self.git_panel.sel);
                            return (true, true);
                        }
                        Key::Enter => {
                            if let Some(gr) = self.git_panel.rows.get(self.git_panel.sel).cloned() {
                                match gr {
                                    GitPanelRow::Section { staged, .. } => {
                                        if staged {
                                            self.git_panel.staged_collapsed = !self.git_panel.staged_collapsed;
                                        } else {
                                            self.git_panel.changes_collapsed = !self.git_panel.changes_collapsed;
                                        }
                                        self.git_panel.rebuild(&self.status);
                                    }
                                    GitPanelRow::File { rel, .. } => {
                                        let path = self.root.join(&rel);
                                        self.open_file_in_editor(&path, true, true);
                                    }
                                }
                            }
                            return (true, true);
                        }
                        _ => return (true, false),
                    }
                }
                if self.find.open {
                    match key {
                        Key::Esc => {
                            self.find.open = false;
                            self.screen.invalidate();
                            return (true, true);
                        }
                        Key::Down => {
                            if !self.find.results.is_empty() {
                                self.find.sel = (self.find.sel + 1).min(self.find.results.len() - 1);
                            }
                            return (true, true);
                        }
                        Key::Up => {
                            self.find.sel = self.find.sel.saturating_sub(1);
                            return (true, true);
                        }
                        Key::Enter => {
                            if let Some((rel, _)) = self.find.results.get(self.find.sel).cloned() {
                                let (_, q_line, q_col) = parse_query(self.find.query.as_str());
                                let target = self.root.join(&rel);
                                self.find.open = false;
                                self.screen.invalidate();
                                self.open_file_at_loc(&target, q_line, q_col, true);
                            }
                            return (true, true);
                        }
                        _ => {
                            let (handled, changed) = self.find.query.handle_key(key, mods);
                            if changed {
                                self.find.filter();
                            }
                            return (true, handled || changed);
                        }
                    }
                }
                if self.search.open {
                    match key {
                        Key::Esc => {
                            self.search.open = false;
                            self.screen.invalidate();
                            return (true, true);
                        }
                        Key::Down => {
                            if !self.search.rows.is_empty() {
                                self.search.sel = (self.search.sel + 1).min(self.search.rows.len() - 1);
                            }
                            return (true, true);
                        }
                        Key::Up => {
                            self.search.sel = self.search.sel.saturating_sub(1);
                            return (true, true);
                        }
                        Key::Enter => {
                            if let Some(sr) = self.search.rows.get(self.search.sel).cloned() {
                                match sr {
                                    SearchRow::Match(hit) => {
                                        self.open_file_at_loc(
                                            &hit.abs_path,
                                            Some(hit.line),
                                            Some(hit.col),
                                            true,
                                        );
                                    }
                                    SearchRow::FileHeader { rel, .. } => {
                                        self.search.toggle_collapse(&rel);
                                    }
                                }
                            } else if !self.search.query.is_empty() {
                                let root = self.root.clone();
                                self.search.schedule(&root, true);
                            }
                            return (true, true);
                        }
                        _ => {
                            let (handled, changed) = self.search.query.handle_key(key, mods);
                            if changed {
                                let root = self.root.clone();
                                self.search.schedule(&root, false);
                            }
                            return (true, handled || changed);
                        }
                    }
                }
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
                        let (_, body_h) = self.body_bounds(sz);
                        let step = body_h.max(2) / 2;
                        if !self.rows.is_empty() {
                            self.sel = (self.sel + step).min(self.rows.len() - 1);
                            self.follow_sel = true;
                        }
                    }
                    Key::PageUp => {
                        let (_, body_h) = self.body_bounds(sz);
                        let step = body_h.max(2) / 2;
                        self.sel = self.sel.saturating_sub(step);
                        self.follow_sel = true;
                    }
                    Key::Right | Key::Char('l') if mods.none() => {
                        if let Some(row) = self.rows.get(self.sel).cloned() {
                            match row {
                                SidebarRow::Header { section, expanded: false, .. } => {
                                    self.toggle_section(section);
                                }
                                SidebarRow::Tree(t) if t.is_dir => {
                                    if !self.expanded.contains(&t.rel) {
                                        self.expanded.insert(t.rel);
                                        self.rebuild_rows();
                                    } else if self.sel + 1 < self.rows.len() {
                                        self.sel += 1;
                                    }
                                }
                                _ => self.scroll_by(0, 4, sz),
                            }
                        }
                    }
                    Key::Left | Key::Char('h') if mods.none() => {
                        if self.scroll_x > 0 {
                            self.scroll_by(0, -4, sz);
                        } else if let Some(row) = self.rows.get(self.sel).cloned() {
                            match row {
                                SidebarRow::Header { section, expanded: true, .. } => {
                                    self.toggle_section(section);
                                }
                                SidebarRow::Tree(t) if t.is_dir && self.expanded.contains(&t.rel) => {
                                    self.expanded.remove(&t.rel);
                                    self.rebuild_rows();
                                }
                                SidebarRow::Tree(t) => {
                                    if let Some((parent, _)) = t.rel.rsplit_once('/') {
                                        if let Some(pidx) = self.rows.iter().position(|x| match x {
                                            SidebarRow::Tree(pt) => pt.rel == parent,
                                            _ => false,
                                        }) {
                                            self.sel = pidx;
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    Key::Enter => self.activate_row(self.sel, false, true),
                    Key::Char('o') | Key::Char(' ') if mods.none() => {
                        self.activate_row(self.sel, false, false);
                    }
                    Key::Char('a') if mods.none() => self.start_new_file(),
                    Key::Char('A') => self.start_new_dir(),
                    Key::Char('R') | Key::F(2) => self.start_rename(),
                    Key::Char('D') | Key::Delete => self.start_delete(),
                    Key::Char('d') if mods.none() => self.activate_row(self.sel, true, true),
                    Key::Char('/') if mods.none() => self.trigger_action(BtnAction::Find),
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
                    Key::Char('f') if mods.none() => {
                        self.toggle_follow();
                    }
                    Key::Char('r') if mods.none() => {
                        self.request_git_refresh();
                        self.rebuild_rows();
                        self.set_msg("Refreshed");
                    }
                    Key::Char('?') | Key::F(1) => self.trigger_action(BtnAction::Help),
                    _ => return (true, false),
                }
            }
        }
        (true, true)
    }
}

/// Push styled text segments onto a `RowBuf` starting at horizontal offset `scroll_x`, clipped to `max_cols`.
fn push_scrolled_segs(rb: &mut RowBuf, segs: &[(String, Style)], scroll_x: usize, max_cols: usize) {
    let mut vis = 0usize;
    let view_end = scroll_x + max_cols;
    for (text, style) in segs {
        if vis >= view_end {
            break;
        }
        if text.is_ascii() {
            let len = text.len();
            let seg_end = vis + len;
            if seg_end > scroll_x {
                let s0 = scroll_x.saturating_sub(vis);
                let s1 = view_end.saturating_sub(vis).min(len);
                if s0 < s1 {
                    rb.push(&text[s0..s1], *style);
                }
            }
            vis = seg_end;
            continue;
        }
        for ch in text.chars() {
            let cw = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(1);
            if vis + cw > scroll_x && vis < view_end {
                let mut buf = [0u8; 4];
                rb.push(ch.encode_utf8(&mut buf), *style);
            }
            vis += cw;
            if vis >= view_end {
                break;
            }
        }
    }
}

fn wake_pipe(fd: RawFd) {
    unsafe {
        let b = 1u8;
        libc::write(fd, &b as *const u8 as *const libc::c_void, 1);
    }
}

fn follow_terminal_events(block_id: String, tx: Sender<PathBuf>, wake_fd: RawFd) {
    let Ok(mut child) = crate::rex::rex_cmd()
        .args(["events", "-s", &block_id, "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return;
    };
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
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
        if name == "pwd_changed" {
            if let Some(pwd) = payload
                .and_then(|p| p.pointer("/data/pwd"))
                .and_then(|s| s.as_str())
            {
                let path = parse_file_url(pwd);
                if path.is_dir() {
                    let target = toplevel(&path).unwrap_or(path);
                    let _ = tx.send(target);
                    wake_pipe(wake_fd);
                }
            }
        } else if name == "process_changed" {
            if let Some(cwd) = payload
                .and_then(|p| p.pointer("/data/foreground/cwd"))
                .and_then(|s| s.as_str())
            {
                let path = PathBuf::from(cwd);
                if path.is_dir() {
                    let target = toplevel(&path).unwrap_or(path);
                    let _ = tx.send(target);
                    wake_pipe(wake_fd);
                }
            }
        }
    }
    let _ = child.kill();
}

fn parse_file_url(u: &str) -> PathBuf {
    let raw = if let Some(rest) = u.strip_prefix("file://") {
        rest.find('/').map(|i| &rest[i..]).unwrap_or(rest)
    } else {
        u
    };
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
    PathBuf::from(String::from_utf8_lossy(&out).into_owned())
}

pub fn run_sidebar(
    root: PathBuf,
    follow_term: Option<String>,
    open_find: bool,
) -> std::io::Result<()> {
    let mut pipe_fds = [0i32; 2];
    unsafe {
        if libc::pipe(pipe_fds.as_mut_ptr()) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let fl = libc::fcntl(pipe_fds[0], libc::F_GETFL);
        libc::fcntl(pipe_fds[0], libc::F_SETFL, fl | libc::O_NONBLOCK);
        let fd0 = libc::fcntl(pipe_fds[0], libc::F_GETFD);
        if fd0 >= 0 {
            libc::fcntl(pipe_fds[0], libc::F_SETFD, fd0 | libc::FD_CLOEXEC);
        }
        let flw = libc::fcntl(pipe_fds[1], libc::F_GETFL);
        libc::fcntl(pipe_fds[1], libc::F_SETFL, flw | libc::O_NONBLOCK);
        let fd1 = libc::fcntl(pipe_fds[1], libc::F_GETFD);
        if fd1 >= 0 {
            libc::fcntl(pipe_fds[1], libc::F_SETFD, fd1 | libc::FD_CLOEXEC);
        }
    }

    let (ipc_tx, ipc_rx) = mpsc::channel::<IpcMsg>();
    let who = whoami();
    let block_id = std::env::var("REX_BLOCK")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| who.as_ref().map(|w| w.block_id.clone()))
        .unwrap_or_default();

    let sock_path = if !block_id.is_empty() {
        let p = pane_socket(&block_id);
        let _ = spawn_socket_server(p.clone(), ipc_tx, Some(pipe_fds[1]));
        Some(p)
    } else {
        None
    };

    // Enable Kitty keyboard protocol; disable 1003h all-motion tracking for zero idle PTY traffic.
    let term = RawTerminal::enter(true, false)?;
    let mut sz = TermSize::query(libc::STDIN_FILENO);
    let mut sb = Sidebar::new(root, follow_term, ipc_rx, pipe_fds[1]);
    if open_find {
        sb.trigger_action(BtnAction::Find);
    }
    let mut input_buf: Vec<u8> = Vec::new();
    let mut dirty = true;
    let mut last_theme_poll = Instant::now();
    let mut seen_color_scheme = false;
    let mut last_input_at = Instant::now();

    loop {
        while let Ok((r, cref, bm, st, cmts)) = sb.git_rx.try_recv() {
            if r == sb.root && cref == sb.compare_ref && bm == sb.branch_mode {
                let changed = sb.status.branch != st.branch
                    || sb.status.files != st.files
                    || sb.status.dirty_dirs != st.dirty_dirs
                    || sb.status.base_branch != st.base_branch
                    || sb.commits.len() != cmts.len()
                    || sb.commits.first().map(|c| &c.git_ref) != cmts.first().map(|c| &c.git_ref);
                sb.status = st;
                sb.commits = cmts;
                if changed {
                    sb.git_poll_interval = Duration::from_secs(4);
                    sb.rebuild_rows();
                    if sb.git_panel.open {
                        sb.git_panel.rebuild(&sb.status);
                    }
                    dirty = true;
                } else if last_input_at.elapsed() >= Duration::from_secs(8) {
                    // Exponential idle backoff (4s -> 8s -> 16s -> 30s) when repo & user are idle
                    sb.git_poll_interval = (sb.git_poll_interval * 2).min(Duration::from_secs(30));
                }
            }
        }
        while let Ok((seq, hits)) = sb.search.rx.try_recv() {
            if sb.search.apply_hits(seq, hits) {
                dirty = true;
            }
        }
        if let Some(when) = sb.search.pending_at {
            if Instant::now() >= when {
                let root = sb.root.clone();
                sb.search.fire(&root);
                dirty = true;
            }
        }
        while let Ok(new_root) = sb.cwd_rx.try_recv() {
            sb.set_root(new_root);
            dirty = true;
        }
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
                    if let Some(af) = active_file {
                        sb.reveal_path(Path::new(&af));
                    }
                    if let Some(m) = missing_term {
                        sb.missing_term = m;
                    }
                    dirty = true;
                }
                IpcMsg::SetCompareRef { git_ref, label } => {
                    let clean = git_ref.filter(|r| !r.is_empty() && r != "HEAD");
                    sb.branch_mode = false;
                    if let Some(ref r) = clean {
                        sb.sec_changed_open = Some(true);
                        sb.set_msg(format!("Comparing against {}", label.as_deref().unwrap_or(r)));
                    } else {
                        sb.set_msg("Comparing against HEAD");
                    }
                    sb.compare_ref = clean;
                    sb.request_git_refresh();
                    sb.rebuild_rows();
                    dirty = true;
                }
                IpcMsg::TrustWorkspace { .. } => {
                    sb.settings = load_settings();
                    dirty = true;
                }
                IpcMsg::SettingsChanged => {
                    let prev_ignored = sb.settings.show_ignored;
                    sb.settings = load_settings();
                    if sb.settings.show_ignored != prev_ignored {
                        sb.rebuild_rows();
                    }
                    dirty = true;
                }
                IpcMsg::Refresh => {
                    sb.git_poll_interval = Duration::from_secs(4);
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
            sb.last_scroll_view = None;
            dirty = true;
        }
        if sb.last_git_poll.elapsed() >= sb.git_poll_interval {
            sb.request_git_refresh();
        }
        // Only fall back to rare OSC 10/11 polling if the terminal doesn't support CSI ?2031/?997!
        if !seen_color_scheme
            && last_theme_poll.elapsed() >= Duration::from_secs(60)
            && last_input_at.elapsed() >= Duration::from_secs(2)
        {
            last_theme_poll = Instant::now();
            term.query_theme();
        }
        // Clear expired toast status message so footer updates cleanly without extra polling
        if let Some((_, exp)) = sb.status_msg {
            if Instant::now() >= exp {
                sb.status_msg = None;
                dirty = true;
            }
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
        let now = Instant::now();
        let pending_esc = input_buf.as_slice() == b"\x1b";
        let poll_ms: i32 = if pending_esc {
            25
        } else {
            let mut wait_ms = sb
                .git_poll_interval
                .saturating_sub(sb.last_git_poll.elapsed())
                .as_millis()
                .clamp(50, 5000) as i32;
            if let Some(when) = sb.search.pending_at {
                let rem = when.saturating_duration_since(now).as_millis() as i32;
                wait_ms = wait_ms.min(rem.max(10));
            }
            if let Some((_, exp)) = sb.status_msg {
                let rem = exp.saturating_duration_since(now).as_millis() as i32;
                wait_ms = wait_ms.min(rem.max(50));
            }
            wait_ms
        };
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, poll_ms) };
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
                let evs = parse_events_opts(&mut input_buf, true);
                let mut scroll_v: isize = 0;
                let mut scroll_h: isize = 0;
                let hbar_row = sb.hscroll_layout(sz).map(|(hr, ..)| hr);
                for ev in evs {
                    match ev {
                        Event::Mouse { kind: MouseKind::ScrollUp, row, mods, .. } => {
                            if mods.shift || hbar_row == Some(row) {
                                scroll_h -= 1;
                            } else {
                                scroll_v -= 1;
                            }
                            continue;
                        }
                        Event::Mouse { kind: MouseKind::ScrollDown, row, mods, .. } => {
                            if mods.shift || hbar_row == Some(row) {
                                scroll_h += 1;
                            } else {
                                scroll_v += 1;
                            }
                            continue;
                        }
                        Event::Mouse { kind: MouseKind::ScrollLeft, .. } => {
                            scroll_h -= 1;
                            continue;
                        }
                        Event::Mouse { kind: MouseKind::ScrollRight, .. } => {
                            scroll_h += 1;
                            continue;
                        }
                        _ => {}
                    }
                    if matches!(ev, Event::ColorScheme { .. }) {
                        seen_color_scheme = true;
                        term.query_theme();
                    } else if !matches!(ev, Event::ThemeColor { .. }) {
                        sb.git_poll_interval = Duration::from_secs(4);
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
                if scroll_v != 0 || scroll_h != 0 {
                    if sb.git_panel.open {
                        let footer_rows = if sz.rows >= 8 { 2 } else { 0 };
                        let list_h = sz.rows.saturating_sub(5 + footer_rows);
                        let max_top = sb.git_panel.rows.len().saturating_sub(list_h);
                        let prev = sb.git_panel.top;
                        if scroll_v < 0 {
                            sb.git_panel.top = sb.git_panel.top.saturating_sub((-scroll_v as usize) * 2);
                        } else {
                            sb.git_panel.top = (sb.git_panel.top + (scroll_v as usize) * 2).min(max_top);
                        }
                        if sb.git_panel.top != prev {
                            dirty = true;
                        }
                    } else if sb.find.open {
                        let footer_rows = if sz.rows >= 7 { 2 } else { 0 };
                        let list_h = sz.rows.saturating_sub(4 + footer_rows);
                        let max_top = sb.find.results.len().saturating_sub(list_h);
                        let prev = sb.find.top;
                        if scroll_v < 0 {
                            sb.find.top = sb.find.top.saturating_sub((-scroll_v as usize) * 2);
                        } else {
                            sb.find.top = (sb.find.top + (scroll_v as usize) * 2).min(max_top);
                        }
                        if sb.find.top != prev {
                            dirty = true;
                        }
                    } else if sb.search.open {
                        let footer_rows = if sz.rows >= 8 { 2 } else { 0 };
                        let list_h = sz.rows.saturating_sub(6 + footer_rows);
                        let max_top = sb.search.rows.len().saturating_sub(list_h);
                        let prev = sb.search.top;
                        if scroll_v < 0 {
                            sb.search.top = sb.search.top.saturating_sub((-scroll_v as usize) * 2);
                        } else {
                            sb.search.top = (sb.search.top + (scroll_v as usize) * 2).min(max_top);
                        }
                        if sb.search.top != prev {
                            dirty = true;
                        }
                    } else {
                        let prev = (sb.top, sb.scroll_x);
                        let dy = if scroll_v.abs() == 1 {
                            scroll_v * 2
                        } else {
                            scroll_v * 3
                        };
                        sb.scroll_by(dy, scroll_h * 4, sz);
                        if (sb.top, sb.scroll_x) != prev {
                            dirty = true;
                        }
                    }
                }
            }
        }
        if input_buf.as_slice() == b"\x1b" && last_input_at.elapsed() >= Duration::from_millis(25) {
            input_buf.clear();
            let (keep, changed) = sb.handle_event(Event::Key(Key::Esc, Modifiers::default()), sz);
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

        assert!(create_file_in(&root, &root, "").is_err());
        assert!(create_file_in(&root, &root, "../escape.txt").is_err());

        let f = create_file_in(&root, &root, "sub/hello.rs").unwrap();
        assert!(f.is_file());
        assert!(create_file_in(&root, &root, "sub/hello.rs").is_err());

        let d = create_dir_in(&root, &root, "sub/nested").unwrap();
        assert!(d.is_dir());

        let f2 = rename_path_safe(&root, &f, "world.rs").unwrap();
        assert!(f2.is_file() && !f.exists());

        delete_path_safe(&root, &f2).unwrap();
        assert!(!f2.exists());
        delete_path_safe(&root, &d).unwrap();
        assert!(!d.exists());

        assert!(delete_path_safe(&root, &root).is_err());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_compact_folder_folding_and_accordion() {
        let root = std::env::temp_dir().join(format!("rexbench-sb-fold-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("a/b/c")).unwrap();
        fs::write(root.join("a/b/c/leaf.rs"), "fn main() {}\n").unwrap();

        let (_tx, rx) = mpsc::channel::<IpcMsg>();
        let mut sb = Sidebar::new(root.clone(), None, rx, -1);
        sb.rebuild_rows();
        // `a/b/c` should compact into a single folder row!
        let has_compact = sb.rows.iter().any(|r| match r {
            SidebarRow::Tree(t) => t.is_dir && t.name == "a/b/c" && t.rel == "a/b/c",
            _ => false,
        });
        assert!(has_compact, "expected compact single-child folder `a/b/c`");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_reveal_path_respects_follow_toggle() {
        let root = std::env::temp_dir().join(format!("rexbench-sb-follow-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("src")).unwrap();
        let lsp_path = root.join("src/lsp.rs");
        fs::write(&lsp_path, "// lsp\n").unwrap();
        let readme_path = root.join("README.md");
        fs::write(&readme_path, "# hi\n").unwrap();

        let (_tx, rx) = mpsc::channel::<IpcMsg>();
        let mut sb = Sidebar::new(root.clone(), None, rx, -1);
        sb.settings.follow_file = false;
        sb.expanded.remove("src");
        sb.rebuild_rows();
        let prev_sel = sb.sel;

        // With follow_file OFF: active_file updates, but src/ stays collapsed and selection stays put.
        sb.reveal_path(&lsp_path);
        assert_eq!(
            sb.active_file,
            Some(fs::canonicalize(&lsp_path).unwrap())
        );
        assert!(!sb.expanded.contains("src"));
        assert_eq!(sb.sel, prev_sel);

        // With follow_file ON: src/ expands and selection jumps to src/lsp.rs.
        sb.settings.follow_file = true;
        sb.reveal_path(&lsp_path);
        assert!(sb.expanded.contains("src"));
        let selected_rel = match sb.rows.get(sb.sel) {
            Some(SidebarRow::Tree(t)) => t.rel.as_str(),
            _ => "",
        };
        assert_eq!(selected_rel, "src/lsp.rs");

        // Empty path clears active_file.
        sb.reveal_path(Path::new(""));
        assert!(sb.active_file.is_none());

        let _ = fs::remove_dir_all(&root);
    }
}
