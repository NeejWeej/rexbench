//! Unified Editor & Viewer pane:
//! - Ropey-backed editing with undo/redo, selection, auto-indent, bracket pairing,
//!   autosave + File History snapshots, live git gutter, and inline diagnostics.
//! - Native rendered Markdown (`pulldown-cmark`), unified Git diff view, and Kitty
//!   inline images all inside the same sleek tabbed pane.
//! - Clickable tab bar (`×` close, `◀ Back`, `Preview/Edit`, `Diff`, `◫ Split`),
//!   plain-English saved status, full mouse + Kitty-protocol `Cmd` shortcuts, and
//!   per-pane Unix socket IPC.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use ropey::Rope;
use unicode_width::UnicodeWidthChar;

use crate::git::{
    DiffHunk, GutterMark, compute_gutter_marks, file_at_ref, file_diff, hunk_at_line, list_hunks,
    toplevel,
};
use crate::history::{format_time_hms, save_snapshot};
use crate::image::{PreparedImage, is_image_path, prepare_image, render_kitty_image};
use crate::ipc::{
    BackSpotPayload, DropZone, ExternalTermInfo, IpcMsg, OpenTabEntry, Settings,
    TransferDocPayload, TransferTermPayload, clear_open_tabs, find_sibling_panes_with_file,
    is_inplace_editor, is_sidebar_collapsed, load_focused_editor, load_settings,
    load_window_editors, pane_socket, preferred_open_mode, rank_panes_with_open_file,
    register_window_editor, save_current_file, save_focused_editor, save_open_tabs, save_settings,
    send_msg, send_msg_wait, send_msg_with_fds, send_msg_with_fds_wait, settings_path,
    spawn_socket_server_with_fds, unregister_window_editor,
};
use crate::keymap::{
    CompatAction, KEYBOARD_REFERENCE_SECTIONS, is_extend_selection_click, is_goto_def_click,
    resolve_editor_compat,
};
use crate::liveserver::LiveServer;
use crate::lsp::{
    Diagnostic, LspClient, find_symbol_definition, lint_python_file, server_label_for, word_at_col,
};
use crate::markdown::{RenderedLine, render_markdown, slugify_heading};
use crate::rex::{
    LABEL_EDITOR, LABEL_SIDEBAR, are_direct_siblings, close_block, focus_block, move_block,
    new_split, open_url, query_external_terms, session_view, sibling_editors, swap_blocks, whoami,
    window_blocks,
};
use crate::syntax::{
    Lang, LexState, Span, advance_lex_state, highlight_line, highlight_line_with_state,
};
use crate::term::{
    Event, Key, ModKey, Modifiers, MouseBtn, MouseKind, RawTerminal, TermSize, clipboard_get,
    clipboard_set, drain_stdin, parse_events_opts, take_resized,
};
use crate::theme::{
    CursorState, LineInput, Rgb, RowBuf, ScreenDiff, Style, Theme, icon_for, str_width, truncate,
    word_left_col, word_right_col,
};
use crate::vterm::{EmbeddedTerm, TransferredTerm, encode_key, encode_mouse_sgr};

const MAX_EDIT_BYTES: u64 = 4 * 1024 * 1024;
const AUTOSAVE_DELAY: Duration = Duration::from_millis(1000);
const HISTORY_THROTTLE: Duration = Duration::from_secs(120);
const SETTINGS_ITEM_COUNT: usize = 12;
const SETTINGS_TOTAL_LINES: usize = 59;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocMode {
    Edit,
    MarkdownPreview,
    Diff,
    Image,
    Binary,
    Settings,
}

#[derive(Debug, Clone)]
struct UndoSnap {
    text: String,
    row: usize,
    col: usize,
    group_typing: bool,
}

#[derive(Debug, Clone)]
struct BackSpot {
    block_id: Option<String>,
    path: PathBuf,
    line: usize,
    col: usize,
}

#[derive(Debug, Clone)]
struct ClosedTab {
    path: PathBuf,
    row: usize,
    col: usize,
    scroll_y: usize,
    mode: DocMode,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TabHit {
    SelectDoc(u64),
    CloseDoc(u64),
    ReopenTab,
    GoBack,
    ToggleWrap,
    TogglePreview,
    ToggleDiff,
    TrustWorkspace,
    UnlockEdit,
    PopOut,
    ToggleSplitMenu,
    SplitMenuCancel,
    DuplicateSplitRight,
    DuplicateSplitBelow,
    NewEmptySplit,
    WelcomeFind,
    WelcomeSearch,
    WelcomeGit,
    WelcomeSettings,
    WelcomeHelp,
    OpenSettings,
    SettingsSubTab(u8),
    SettingsToggle(usize),
    SettingsOpenJson,
    MarkdownLink { doc_idx: usize, target: String },
    // Inline Find & Replace bar pills
    FindBox,
    ReplaceBox,
    FindPrev,
    FindNext,
    FindToggleCase,
    FindToggleReplace,
    ReplaceOne,
    ReplaceAll,
    FindClose,
    // Inline Git Gutter Hunk Peek & Hunk Navigation pills
    HunkPrev,
    HunkNext,
    HunkRevert,
    HunkCopyOld,
    HunkClose,
    // Diagnostic & LSP Hover Info Peek pills
    DiagInspect,
    DiagPrev,
    DiagNext,
    InfoClose,
    // Built-in Live Server pills
    LiveStartOrOpen,
    LiveStop,
    OpenDiffBrowser,
    CopyExtLink,
    DismissExtLink,
    // Unified Row 0 Tabs (files + embedded terminals) & General Bottom Split Panel
    ToggleSidebar,
    TabScrollLeft,
    TabScrollRight,
    TermSelect(u64),
    TermClose(u64),
    TermNew,
    TermToggleSplit,
    SplitSelect(UnifiedTab),
    SplitCloseTab(UnifiedTab),
    SplitTermNew,
    SplitGrow,
    SplitShrink,
    SplitClose,
    // Cross-pane Pick & Drop / Move & Merge actions
    ToggleMoveMode,
    ToggleBottomMoveMode,
    MoveScopeAll,
    MoveScopeSingle,
    MoveCancel,
    MoveSingleDock,
    MoveSingleSplitRight,
    MoveSingleSplitLeft,
    MoveSingleSplitBelow,
    MoveSingleDuplicateRight,
    MoveCloseEmptyPane,
    DropAccept(DropZone),
    DropPaneMove(&'static str),
    DropCancel,
    // Wrapped external terminal / coding agent (`rb-term`) live drawer pill & inline action bar
    AgentToggle(String),
    AgentMenu(String),
    AgentAction(String, &'static str),
    AgentMenuCancel,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct EditorLaunchOpts {
    pub init_term: bool,
    pub inplace: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MoveBarOrigin {
    Top,
    Bottom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnifiedTab {
    Doc(u64),
    Term(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DragSourceBar {
    Top,
    Bottom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IntraDropHint {
    DockBottom,
    PromoteTop,
    SplitLeft,
    SplitRight,
}

#[derive(Debug, Clone)]
struct TabDrag {
    item: UnifiedTab,
    source_bar: DragSourceBar,
    start_row: usize,
    start_col: usize,
    cur_row: usize,
    cur_col: usize,
    active: bool,
}

#[derive(Debug, Clone)]
struct OutgoingMove {
    origin: MoveBarOrigin,
    all_tabs: bool,
    single_item: Option<UnifiedTab>,
    siblings: Vec<String>,
    expires_at: Instant,
}

#[derive(Debug, Clone)]
struct IncomingOffer {
    source_block: String,
    tab_count: usize,
    single_label: String,
    all_tabs: bool,
    whole_pane: bool,
    term_count: usize,
    expires_at: Instant,
}

#[derive(Debug, Clone)]
struct FindBar {
    query: LineInput,
    replace: LineInput,
    show_replace: bool,
    focus_replace: bool,
    case_sensitive: bool,
    find_x0: usize,
    repl_x0: usize,
    dragging: bool,
}

#[derive(Debug, Clone)]
struct HunkPeek {
    doc_path: PathBuf,
    base_label: String,
    hunk: DiffHunk,
}

#[derive(Debug, Clone)]
struct InfoPeek {
    doc_path: PathBuf,
    title: String,
    is_error: bool,
    has_diags: bool,
    lines: Vec<String>,
}

#[derive(Debug, Clone)]
struct HitBox {
    row: usize,
    x0: usize,
    x1: usize,
    action: TabHit,
}

pub struct Doc {
    pub id: u64,
    pub path: PathBuf,
    pub lang: Lang,
    pub mode: DocMode,
    pub rope: Rope,
    pub row: usize,
    pub col: usize,
    pub anchor: Option<(usize, usize)>,
    pub scroll_y: usize,
    pub scroll_x: usize,
    pub max_line_w: usize,
    pub follow_cursor: bool,
    pub dirty: bool,
    pub external: bool,
    pub read_only: bool,
    pub last_edit: Option<Instant>,
    pub last_saved_at: Option<SystemTime>,
    pub disk_mtime: Option<SystemTime>,
    pub disk_conflict: bool,
    pub crlf: bool,
    pub final_nl: bool,
    pub indent_unit: String,
    undo: Vec<UndoSnap>,
    redo: Vec<UndoSnap>,
    pub head_text: Option<String>,
    pub gutter_marks: HashMap<usize, GutterMark>,
    pub gutter_dirty: bool,
    pub diff_lines: Vec<String>,
    pub diff_base: Option<String>,
    pub md_cache: Option<(usize, Rgb, Rgb, Vec<RenderedLine>)>,
    pub syn_cache: HashMap<usize, Vec<Span>>,
    pub syn_states: Vec<LexState>,
    pub syn_theme_key: (Rgb, Rgb),
    pub image: Option<PreparedImage>,
    pub diagnostics: Vec<Diagnostic>,
    pub last_disk_check: Instant,
    pub last_history_snap: Option<Instant>,
    pub edit_rev: u64,
}

fn is_mermaid_path(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase())
            .as_deref(),
        Some("mmd" | "mermaid")
    )
}

impl Doc {
    pub fn open(path: PathBuf, root: &Path, req_mode: Option<&str>, diff_base: Option<String>) -> Self {
        let canon = fs::canonicalize(&path).unwrap_or(path);
        let canon_root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let external = canon_root.is_dir() && !canon.starts_with(&canon_root);
        let read_only = external;
        let lang = Lang::from_path(&canon);
        let meta = fs::metadata(&canon).ok();
        let disk_mtime = meta.as_ref().and_then(|m| m.modified().ok());
        let file_len = meta.as_ref().map(|m| m.len()).unwrap_or(0);

        let mut mode = if is_image_path(&canon) {
            DocMode::Image
        } else if req_mode == Some("diff") {
            DocMode::Diff
        } else if (lang == Lang::Markdown || is_mermaid_path(&canon)) && req_mode != Some("edit") {
            DocMode::MarkdownPreview
        } else {
            DocMode::Edit
        };

        let image = if mode == DocMode::Image {
            prepare_image(&canon)
        } else {
            None
        };

        let (raw_text, crlf, final_nl, is_binary) = if mode == DocMode::Image {
            (String::new(), false, true, false)
        } else if file_len > MAX_EDIT_BYTES {
            (
                format!("File is too large to edit in-place ({:.1} MB).", file_len as f64 / 1_048_576.0),
                false,
                true,
                true,
            )
        } else {
            match fs::read(&canon) {
                Ok(bytes) => {
                    if bytes.iter().take(4096).any(|&b| b == 0) {
                        (format!("Binary file ({} bytes).", bytes.len()), false, true, true)
                    } else {
                        let s = String::from_utf8_lossy(&bytes).into_owned();
                        let crlf = s.contains("\r\n");
                        let final_nl = s.ends_with('\n');
                        let norm = if crlf { s.replace("\r\n", "\n") } else { s };
                        (norm, crlf, final_nl, false)
                    }
                }
                Err(_) => (String::new(), false, true, false),
            }
        };

        if is_binary {
            mode = DocMode::Binary;
        }

        let indent_unit = detect_indent(&raw_text);
        let rope = Rope::from_str(&raw_text);
        let max_line_w = compute_max_line_w(&rope);

        // Zero synchronous git forks on open! Loaded asynchronously by EditorApp's git worker
        // so clicking any file in the sidebar renders in < 1 ms.
        let head_text = None;
        let gutter_marks = HashMap::new();
        let diff_lines = if mode == DocMode::Diff {
            vec!["Loading diff…".to_string()]
        } else {
            Vec::new()
        };

        let diagnostics = Vec::new();

        Self {
            id: 0,
            path: canon,
            lang,
            mode,
            rope,
            row: 0,
            col: 0,
            anchor: None,
            scroll_y: 0,
            scroll_x: 0,
            max_line_w,
            follow_cursor: true,
            dirty: false,
            external,
            read_only,
            last_edit: None,
            last_saved_at: disk_mtime,
            disk_mtime,
            disk_conflict: false,
            crlf,
            final_nl,
            indent_unit,
            undo: Vec::new(),
            redo: Vec::new(),
            head_text,
            gutter_marks,
            gutter_dirty: false,
            diff_lines,
            diff_base,
            md_cache: None,
            syn_cache: HashMap::new(),
            syn_states: Vec::new(),
            syn_theme_key: (Rgb(0, 0, 0), Rgb(0, 0, 0)),
            image,
            diagnostics,
            last_disk_check: Instant::now(),
            last_history_snap: None,
            edit_rev: 0,
        }
    }

    pub fn new_settings() -> Self {
        Self {
            id: 0,
            path: PathBuf::from("Settings"),
            rope: Rope::new(),
            lang: Lang::Plain,
            mode: DocMode::Settings,
            diff_base: None,
            diff_lines: Vec::new(),
            gutter_marks: HashMap::new(),
            head_text: None,
            gutter_dirty: false,
            row: 0,
            col: 0,
            anchor: None,
            scroll_y: 0,
            scroll_x: 0,
            max_line_w: 0,
            follow_cursor: false,
            dirty: false,
            external: false,
            read_only: true,
            crlf: false,
            final_nl: false,
            indent_unit: "    ".to_string(),
            last_edit: None,
            disk_mtime: None,
            last_saved_at: None,
            disk_conflict: false,
            undo: Vec::new(),
            redo: Vec::new(),
            md_cache: None,
            syn_cache: HashMap::new(),
            syn_states: Vec::new(),
            syn_theme_key: (Rgb(0, 0, 0), Rgb(0, 0, 0)),
            image: None,
            diagnostics: Vec::new(),
            last_disk_check: Instant::now(),
            last_history_snap: None,
            edit_rev: 0,
        }
    }

    pub fn to_transfer_payload(&self) -> TransferDocPayload {
        let mode = match self.mode {
            DocMode::Edit => "edit",
            DocMode::MarkdownPreview => "preview",
            DocMode::Diff => "diff",
            DocMode::Image => "image",
            DocMode::Binary => "binary",
            DocMode::Settings => "settings",
        };
        TransferDocPayload {
            path: self.path.display().to_string(),
            text: if matches!(self.mode, DocMode::Image | DocMode::Binary | DocMode::Settings) {
                String::new()
            } else {
                self.rope.to_string()
            },
            dirty: self.dirty,
            read_only: self.read_only,
            row: self.row,
            col: self.col,
            scroll_y: self.scroll_y,
            scroll_x: self.scroll_x,
            mode: mode.to_string(),
            diff_base: self.diff_base.clone(),
            crlf: self.crlf,
            final_nl: self.final_nl,
        }
    }

    pub fn from_transfer_payload(p: TransferDocPayload, root: &Path) -> Self {
        if p.mode == "settings" {
            let mut doc = Self::new_settings();
            doc.scroll_y = p.scroll_y;
            return doc;
        }
        let req_mode = match p.mode.as_str() {
            "edit" | "diff" | "preview" => Some(p.mode.as_str()),
            _ => None,
        };
        let mut doc = Self::open(PathBuf::from(&p.path), root, req_mode, p.diff_base.clone());
        if !matches!(doc.mode, DocMode::Image | DocMode::Binary | DocMode::Settings)
            && (p.dirty || !p.text.is_empty())
        {
            doc.rope = Rope::from_str(&p.text);
            doc.max_line_w = compute_max_line_w(&doc.rope);
            doc.dirty = p.dirty;
            doc.crlf = p.crlf;
            doc.final_nl = p.final_nl;
            doc.syn_cache.clear();
            doc.syn_states.clear();
            doc.md_cache = None;
        }
        doc.read_only = p.read_only;
        doc.row = p.row.min(doc.line_count().saturating_sub(1));
        doc.col = p.col.min(doc.line_len_chars(doc.row));
        doc.scroll_y = p.scroll_y.min(doc.line_count().saturating_sub(1));
        doc.scroll_x = p.scroll_x;
        doc.follow_cursor = false;
        doc
    }

    pub fn line_count(&self) -> usize {
        self.rope.len_lines().max(1)
    }

    pub fn line_str(&self, row: usize) -> String {
        if row >= self.rope.len_lines() {
            return String::new();
        }
        let s = self.rope.line(row).to_string();
        s.trim_end_matches(['\r', '\n']).to_string()
    }

    pub fn line_len_chars(&self, row: usize) -> usize {
        self.line_str(row).chars().count()
    }

    fn pos_to_char_idx(&self, row: usize, col: usize) -> usize {
        let r = row.min(self.rope.len_lines().saturating_sub(1));
        let line_start = self.rope.line_to_char(r);
        let max_col = self.line_len_chars(r);
        line_start + col.min(max_col)
    }

    fn char_idx_to_pos(&self, idx: usize) -> (usize, usize) {
        let clamped = idx.min(self.rope.len_chars());
        let r = self.rope.char_to_line(clamped);
        let c = clamped.saturating_sub(self.rope.line_to_char(r));
        (r, c.min(self.line_len_chars(r)))
    }

    pub fn selection_ordered(&self) -> Option<((usize, usize), (usize, usize))> {
        let a = self.anchor?;
        let b = (self.row, self.col);
        if a == b {
            None
        } else if a < b {
            Some((a, b))
        } else {
            Some((b, a))
        }
    }

    pub fn selected_text(&self) -> Option<String> {
        let (a, b) = self.selection_ordered()?;
        let i0 = self.pos_to_char_idx(a.0, a.1);
        let i1 = self.pos_to_char_idx(b.0, b.1);
        Some(self.rope.slice(i0..i1).to_string())
    }

    fn before_mutate(&mut self, group_typing: bool) {
        // Save a File History snapshot just before first edit (throttled every 2 minutes)
        if !self.dirty {
            let allow = self
                .last_history_snap
                .is_none_or(|t| t.elapsed() >= HISTORY_THROTTLE);
            if allow && save_snapshot(&self.path, None) {
                self.last_history_snap = Some(Instant::now());
            }
        }
        let merge = group_typing
            && self.undo.last().is_some_and(|u| u.group_typing)
            && self.last_edit.is_some_and(|t| t.elapsed() < Duration::from_millis(800));
        if !merge {
            self.undo.push(UndoSnap {
                text: self.rope.to_string(),
                row: self.row,
                col: self.col,
                group_typing,
            });
            if self.undo.len() > 200 {
                self.undo.remove(0);
            }
        }
        self.redo.clear();
    }

    fn after_mutate(&mut self) {
        self.edit_rev = self.edit_rev.wrapping_add(1);
        self.dirty = true;
        self.follow_cursor = true;
        self.last_edit = Some(Instant::now());
        self.md_cache = None;
        self.syn_cache.clear();
        self.syn_states.truncate(self.row.min(self.syn_states.len()));
        let lw = vis_line_width(&self.line_str(self.row));
        if lw > self.max_line_w {
            self.max_line_w = lw;
        }
        if self.head_text.is_some() {
            self.gutter_dirty = true;
        }
    }

    pub fn lex_state_at(&mut self, line_idx: usize) -> LexState {
        if self.syn_states.is_empty() {
            self.syn_states.push(LexState::Normal);
        }
        let max_line = self.line_count();
        let target = line_idx.min(max_line);
        while self.syn_states.len() <= target {
            let prev_idx = self.syn_states.len() - 1;
            let prev_st = self.syn_states[prev_idx];
            let line = self.line_str(prev_idx);
            let next_st = advance_lex_state(&line, self.lang, prev_st);
            self.syn_states.push(next_st);
        }
        self.syn_states.get(line_idx).copied().unwrap_or(LexState::Normal)
    }

    /// Replace all occurrences of `query` with `replacement` in a single undoable edit.
    pub fn replace_all_matches(&mut self, query: &str, replacement: &str, case_sensitive: bool) -> usize {
        if query.is_empty() {
            return 0;
        }
        let full = self.rope.to_string();
        let mut out = String::with_capacity(full.len());
        let mut count = 0usize;
        if case_sensitive {
            let mut rest = full.as_str();
            while let Some(pos) = rest.find(query) {
                out.push_str(&rest[..pos]);
                out.push_str(replacement);
                rest = &rest[pos + query.len()..];
                count += 1;
            }
            out.push_str(rest);
        } else {
            let q_chars: Vec<char> = query.chars().map(|c| c.to_ascii_lowercase()).collect();
            let q_len = q_chars.len();
            let src: Vec<char> = full.chars().collect();
            let mut i = 0usize;
            while i < src.len() {
                if i + q_len <= src.len()
                    && (0..q_len).all(|k| src[i + k].to_ascii_lowercase() == q_chars[k])
                {
                    out.push_str(replacement);
                    i += q_len;
                    count += 1;
                } else {
                    out.push(src[i]);
                    i += 1;
                }
            }
        }
        if count == 0 {
            return 0;
        }
        self.before_mutate(false);
        self.rope = Rope::from_str(&out);
        self.row = self.row.min(self.line_count().saturating_sub(1));
        self.col = self.col.min(self.line_len_chars(self.row));
        self.anchor = None;
        self.max_line_w = compute_max_line_w(&self.rope);
        self.after_mutate();
        self.syn_states.clear();
        count
    }

    /// Revert a single git diff hunk back to `hunk.old_lines` in one undoable edit.
    pub fn revert_hunk(&mut self, hunk: &DiffHunk) -> bool {
        let total = self.rope.len_lines();
        let start_line = hunk.new_start.min(total);
        let end_line = hunk.new_end.min(total);
        let char_start = if start_line < total {
            self.rope.line_to_char(start_line)
        } else {
            self.rope.len_chars()
        };
        let char_end = if end_line < total {
            self.rope.line_to_char(end_line)
        } else {
            self.rope.len_chars()
        };

        let mut repl = String::new();
        for (i, l) in hunk.old_lines.iter().enumerate() {
            repl.push_str(l);
            if i + 1 < hunk.old_lines.len() || end_line < total || self.final_nl {
                repl.push('\n');
            }
        }
        // If inserting at EOF after a line without trailing newline, prepend newline
        if start_line == total && !repl.is_empty() && char_start > 0 {
            if self.rope.char(char_start - 1) != '\n' {
                repl.insert(0, '\n');
            }
        }

        self.before_mutate(false);
        if char_end > char_start {
            self.rope.remove(char_start..char_end);
        }
        if !repl.is_empty() {
            self.rope.insert(char_start, &repl);
        }
        self.row = start_line.min(self.line_count().saturating_sub(1));
        self.col = 0;
        self.anchor = None;
        self.max_line_w = compute_max_line_w(&self.rope);
        self.after_mutate();
        self.syn_states.clear();
        true
    }

    fn refresh_gutter_if_due(&mut self) -> bool {
        if !self.gutter_dirty {
            return false;
        }
        if self.last_edit.is_some_and(|t| t.elapsed() < Duration::from_millis(180)) {
            return false;
        }
        self.gutter_dirty = false;
        if let Some(ref head) = self.head_text {
            self.gutter_marks = compute_gutter_marks(head, &self.rope.to_string());
            return true;
        }
        false
    }

    fn delete_selection_raw(&mut self) -> bool {
        let Some((a, b)) = self.selection_ordered() else {
            self.anchor = None;
            return false;
        };
        let i0 = self.pos_to_char_idx(a.0, a.1);
        let i1 = self.pos_to_char_idx(b.0, b.1);
        self.rope.remove(i0..i1);
        self.row = a.0;
        self.col = a.1;
        self.anchor = None;
        true
    }

    pub fn insert_char_smart(&mut self, ch: char, auto_close_pairs: bool) {
        let pair_close = |c: char| -> Option<char> {
            match c {
                '(' => Some(')'),
                '[' => Some(']'),
                '{' => Some('}'),
                '"' => Some('"'),
                '\'' => Some('\''),
                '`' => Some('`'),
                _ => None,
            }
        };
        let is_quote = matches!(ch, '"' | '\'' | '`');
        let is_closing_bracket = matches!(ch, ')' | ']' | '}');

        if auto_close_pairs {
            // 1. Typing an opener or quote with text selected wraps the selection!
            if let Some(close) = pair_close(ch) {
                if let Some((a, b)) = self.selection_ordered() {
                    let i0 = self.pos_to_char_idx(a.0, a.1);
                    let i1 = self.pos_to_char_idx(b.0, b.1);
                    let sel_text: String = self.rope.slice(i0..i1).chars().collect();
                    let sel_len = sel_text.chars().count();
                    self.before_mutate(false);
                    self.rope.remove(i0..i1);
                    let wrapped = format!("{ch}{sel_text}{close}");
                    self.rope.insert(i0, &wrapped);
                    // Keep the inner wrapped text selected (VS Code convention)
                    let (ar, ac) = self.char_idx_to_pos(i0 + 1);
                    let (er, ec) = self.char_idx_to_pos(i0 + 1 + sel_len);
                    self.anchor = Some((ar, ac));
                    self.row = er;
                    self.col = ec;
                    self.after_mutate();
                    return;
                }
            }

            // 2. Skip over an existing matching closing char right under the cursor
            let line = self.line_str(self.row);
            let chars: Vec<char> = line.chars().collect();
            let col = self.col.min(chars.len());
            let prev = if col > 0 { Some(chars[col - 1]) } else { None };
            let next = chars.get(col).copied();
            let escaped = {
                let mut bs = 0usize;
                let mut k = col;
                while k > 0 && chars[k - 1] == '\\' {
                    bs += 1;
                    k -= 1;
                }
                bs % 2 == 1
            };

            if (is_closing_bracket || (is_quote && !escaped)) && next == Some(ch) {
                self.col = col + 1;
                self.anchor = None;
                self.follow_cursor = true;
                return;
            }

            // 3. Auto-insert matching closer when context is clean
            if let Some(close) = pair_close(ch) {
                let should_close = if is_quote {
                    let prev_ok = !escaped
                        && !prev.is_some_and(|p| p.is_alphanumeric() || p == '_' || p == ch)
                        && !(ch == '\''
                            && self.lang == Lang::Rust
                            && matches!(prev, Some('&' | '<')));
                    let next_ok = !next.is_some_and(|n| n.is_alphanumeric() || n == '_' || n == ch);
                    prev_ok && next_ok
                } else {
                    match next {
                        None => true,
                        Some(n) => {
                            n.is_whitespace() || matches!(n, ')' | ']' | '}' | ',' | ';' | ':' | '.')
                        }
                    }
                };
                if should_close {
                    self.before_mutate(false);
                    let idx = self.pos_to_char_idx(self.row, self.col);
                    let pair = format!("{ch}{close}");
                    self.rope.insert(idx, &pair);
                    let (r, c) = self.char_idx_to_pos(idx + 1);
                    self.row = r;
                    self.col = c;
                    self.after_mutate();
                    return;
                }
            }
        }

        self.before_mutate(!ch.is_whitespace());
        self.delete_selection_raw();
        let idx = self.pos_to_char_idx(self.row, self.col);
        self.rope.insert_char(idx, ch);
        let (r, c) = self.char_idx_to_pos(idx + 1);
        self.row = r;
        self.col = c;
        self.after_mutate();
    }

    pub fn insert_str(&mut self, s: &str) {
        if s.is_empty() {
            return;
        }
        self.before_mutate(false);
        self.delete_selection_raw();
        let idx = self.pos_to_char_idx(self.row, self.col);
        self.rope.insert(idx, s);
        let (r, c) = self.char_idx_to_pos(idx + s.chars().count());
        self.row = r;
        self.col = c;
        self.after_mutate();
    }

    #[cfg(test)]
    pub fn newline_smart(&mut self) {
        self.newline_smart_opts(true);
    }

    pub fn newline_smart_opts(&mut self, continue_comments: bool) {
        self.before_mutate(false);
        self.delete_selection_raw();
        let line = self.line_str(self.row);
        let chars: Vec<char> = line.chars().collect();
        let col = self.col.min(chars.len());
        let leading: String = chars.iter().take_while(|c| **c == ' ' || **c == '\t').collect();
        let before: String = chars[..col].iter().collect();
        let after: String = chars[col..].iter().collect();
        let btrim = before.trim_end();
        let atrim = after.trim_start();

        // Comment continuation on Enter (with clean exit on empty comment line)
        if continue_comments {
            if let Some(marker) = self.lang.line_comment() {
                let trimmed_before = before.trim_start();
                if trimmed_before.starts_with(marker) {
                    let effective = if marker == "//" && trimmed_before.starts_with("///") {
                        "///"
                    } else if marker == "//" && trimmed_before.starts_with("//!") {
                        "//!"
                    } else {
                        marker
                    };
                    if trimmed_before.trim() == effective && atrim.is_empty() {
                        // Pressing Enter on an empty `// ` / `# ` line cleanly exits the comment
                        let line_start = self.rope.line_to_char(self.row);
                        let line_end = line_start + chars.len();
                        let lead_chars = leading.chars().count();
                        self.rope.remove(line_start + lead_chars..line_end);
                        self.col = lead_chars;
                        self.after_mutate();
                        return;
                    }
                    let cont = format!("{leading}{effective} ");
                    let idx = self.pos_to_char_idx(self.row, self.col);
                    self.rope.insert(idx, &format!("\n{cont}"));
                    self.row += 1;
                    self.col = cont.chars().count();
                    self.after_mutate();
                    return;
                }
            }
        }

        let opens_block = btrim.ends_with('{')
            || btrim.ends_with('[')
            || btrim.ends_with('(')
            || (self.lang.uses_colon_indent() && btrim.ends_with(':'));
        let between_brackets = (btrim.ends_with('{') && atrim.starts_with('}'))
            || (btrim.ends_with('[') && atrim.starts_with(']'))
            || (btrim.ends_with('(') && atrim.starts_with(')'));

        let idx = self.pos_to_char_idx(self.row, self.col);
        if between_brackets {
            let inner = format!("{leading}{}", self.indent_unit);
            let insert = format!("\n{inner}\n{leading}");
            self.rope.insert(idx, &insert);
            self.row += 1;
            self.col = inner.chars().count();
        } else {
            let indent = if opens_block {
                format!("{leading}{}", self.indent_unit)
            } else {
                leading
            };
            let insert = format!("\n{indent}");
            self.rope.insert(idx, &insert);
            self.row += 1;
            self.col = indent.chars().count();
        }
        self.after_mutate();
    }

    pub fn backspace_opts(&mut self, auto_close_pairs: bool) {
        if self.selection_ordered().is_some() {
            self.before_mutate(false);
            self.delete_selection_raw();
            self.after_mutate();
            return;
        }
        if self.row == 0 && self.col == 0 {
            return;
        }
        self.before_mutate(false);
        let line = self.line_str(self.row);
        let chars: Vec<char> = line.chars().collect();
        let col = self.col.min(chars.len());
        // Delete both sides of an empty auto-closed pair: `(|)`, `[|]`, `{|}`, `"|"`, `'|'`, `` `|` ``
        if auto_close_pairs && col > 0 && col < chars.len() {
            let is_pair = matches!(
                (chars[col - 1], chars[col]),
                ('(', ')') | ('[', ']') | ('{', '}') | ('"', '"') | ('\'', '\'') | ('`', '`')
            );
            if is_pair {
                let idx = self.pos_to_char_idx(self.row, col);
                self.rope.remove(idx - 1..idx + 1);
                self.col = col - 1;
                self.after_mutate();
                return;
            }
        }
        // Smart dedent if cursor is in leading spaces
        let before: String = chars[..col].iter().collect();
        let step = self.indent_unit.chars().count();
        if !before.is_empty()
            && self.indent_unit != "\t"
            && before.chars().all(|c| c == ' ')
            && before.len() >= step
        {
            let del = if before.len() % step == 0 {
                step
            } else {
                before.len() % step
            };
            let idx = self.pos_to_char_idx(self.row, col);
            self.rope.remove(idx - del..idx);
            self.col = col - del;
        } else {
            let idx = self.pos_to_char_idx(self.row, col);
            if idx > 0 {
                self.rope.remove(idx - 1..idx);
                let (r, c) = self.char_idx_to_pos(idx - 1);
                self.row = r;
                self.col = c;
            }
        }
        self.after_mutate();
    }

    pub fn delete_word_left(&mut self, subword: bool) {
        if self.selection_ordered().is_some() {
            self.before_mutate(false);
            self.delete_selection_raw();
            self.after_mutate();
            return;
        }
        if self.row == 0 && self.col == 0 {
            return;
        }
        self.before_mutate(false);
        let idx1 = self.pos_to_char_idx(self.row, self.col);
        if self.col == 0 {
            // Join with previous line (delete the newline)
            self.rope.remove(idx1 - 1..idx1);
            let (r, c) = self.char_idx_to_pos(idx1 - 1);
            self.row = r;
            self.col = c;
        } else {
            let chars: Vec<char> = self.line_str(self.row).chars().collect();
            let target = word_left_col(&chars, self.col, subword);
            let idx0 = self.pos_to_char_idx(self.row, target);
            self.rope.remove(idx0..idx1);
            self.col = target;
        }
        self.after_mutate();
    }

    pub fn delete_word_right(&mut self, subword: bool) {
        if self.selection_ordered().is_some() {
            self.before_mutate(false);
            self.delete_selection_raw();
            self.after_mutate();
            return;
        }
        let idx0 = self.pos_to_char_idx(self.row, self.col);
        if idx0 >= self.rope.len_chars() {
            return;
        }
        self.before_mutate(false);
        let chars: Vec<char> = self.line_str(self.row).chars().collect();
        if self.col >= chars.len() {
            // Join with next line (delete the newline)
            self.rope.remove(idx0..idx0 + 1);
        } else {
            let target = word_right_col(&chars, self.col, subword);
            let idx1 = self.pos_to_char_idx(self.row, target);
            self.rope.remove(idx0..idx1);
        }
        self.after_mutate();
    }

    pub fn delete_to_line_start(&mut self) {
        if self.selection_ordered().is_some() {
            self.before_mutate(false);
            self.delete_selection_raw();
            self.after_mutate();
            return;
        }
        if self.col == 0 {
            self.backspace_opts(false);
            return;
        }
        self.before_mutate(false);
        let idx0 = self.pos_to_char_idx(self.row, 0);
        let idx1 = self.pos_to_char_idx(self.row, self.col);
        self.rope.remove(idx0..idx1);
        self.col = 0;
        self.after_mutate();
    }

    pub fn delete_to_line_end(&mut self) {
        if self.selection_ordered().is_some() {
            self.before_mutate(false);
            self.delete_selection_raw();
            self.after_mutate();
            return;
        }
        let len = self.line_len_chars(self.row);
        if self.col >= len {
            self.delete_fwd();
            return;
        }
        self.before_mutate(false);
        let idx0 = self.pos_to_char_idx(self.row, self.col);
        let idx1 = self.pos_to_char_idx(self.row, len);
        self.rope.remove(idx0..idx1);
        self.after_mutate();
    }

    fn active_line_range(&self) -> (usize, usize) {
        match self.selection_ordered() {
            Some((a, b)) => {
                let end_r = if b.0 > a.0 && b.1 == 0 { b.0 - 1 } else { b.0 };
                (a.0, end_r)
            }
            None => (self.row, self.row),
        }
    }

    pub fn delete_lines(&mut self) {
        let (r0, r1) = self.active_line_range();
        self.before_mutate(false);
        if r1 + 1 < self.line_count() {
            let start = self.rope.line_to_char(r0);
            let end = self.rope.line_to_char(r1 + 1);
            self.rope.remove(start..end);
            self.row = r0;
        } else if r0 > 0 {
            let start = self.pos_to_char_idx(r0 - 1, self.line_len_chars(r0 - 1));
            self.rope.remove(start..self.rope.len_chars());
            self.row = r0 - 1;
        } else {
            self.rope.remove(0..self.rope.len_chars());
            self.row = 0;
        }
        self.anchor = None;
        self.col = self.col.min(self.line_len_chars(self.row));
        self.after_mutate();
    }

    pub fn insert_line_below(&mut self) {
        self.before_mutate(false);
        self.anchor = None;
        let line = self.line_str(self.row);
        let lead: String = line.chars().take_while(|c| *c == ' ' || *c == '\t').collect();
        let eol = self.pos_to_char_idx(self.row, self.line_len_chars(self.row));
        self.rope.insert(eol, &format!("\n{lead}"));
        self.row += 1;
        self.col = lead.chars().count();
        self.after_mutate();
    }

    pub fn insert_line_above(&mut self) {
        self.before_mutate(false);
        self.anchor = None;
        let line = self.line_str(self.row);
        let lead: String = line.chars().take_while(|c| *c == ' ' || *c == '\t').collect();
        let bol = self.rope.line_to_char(self.row);
        self.rope.insert(bol, &format!("{lead}\n"));
        self.col = lead.chars().count();
        self.after_mutate();
    }

    pub fn move_lines(&mut self, dir: isize) {
        let (r0, r1) = self.active_line_range();
        let total = self.line_count();
        if dir < 0 {
            if r0 == 0 {
                return;
            }
            self.before_mutate(false);
            let mut lines: Vec<String> = (r0 - 1..=r1).map(|r| self.line_str(r)).collect();
            let first = lines.remove(0);
            lines.push(first);
            let start = self.rope.line_to_char(r0 - 1);
            let end = self.pos_to_char_idx(r1, self.line_len_chars(r1));
            self.rope.remove(start..end);
            self.rope.insert(start, &lines.join("\n"));
            self.row = self.row.saturating_sub(1);
            if let Some((ar, ac)) = self.anchor {
                self.anchor = Some((ar.saturating_sub(1), ac));
            }
            self.after_mutate();
        } else if dir > 0 {
            if r1 + 1 >= total {
                return;
            }
            self.before_mutate(false);
            let mut lines: Vec<String> = (r0..=r1 + 1).map(|r| self.line_str(r)).collect();
            let last = lines.pop().unwrap();
            lines.insert(0, last);
            let start = self.rope.line_to_char(r0);
            let end = self.pos_to_char_idx(r1 + 1, self.line_len_chars(r1 + 1));
            self.rope.remove(start..end);
            self.rope.insert(start, &lines.join("\n"));
            self.row += 1;
            if let Some((ar, ac)) = self.anchor {
                self.anchor = Some((ar + 1, ac));
            }
            self.after_mutate();
        }
    }

    pub fn copy_lines(&mut self, dir: isize) {
        let (r0, r1) = self.active_line_range();
        let count = r1 - r0 + 1;
        let block = (r0..=r1)
            .map(|r| self.line_str(r))
            .collect::<Vec<_>>()
            .join("\n");
        self.before_mutate(false);
        let eol = self.pos_to_char_idx(r1, self.line_len_chars(r1));
        self.rope.insert(eol, &format!("\n{block}"));
        if dir > 0 {
            self.row += count;
            if let Some((ar, ac)) = self.anchor {
                self.anchor = Some((ar + count, ac));
            }
        }
        self.after_mutate();
    }

    pub fn delete_fwd(&mut self) {
        if self.selection_ordered().is_some() {
            self.before_mutate(false);
            self.delete_selection_raw();
            self.after_mutate();
            return;
        }
        let idx = self.pos_to_char_idx(self.row, self.col);
        if idx < self.rope.len_chars() {
            self.before_mutate(false);
            self.rope.remove(idx..idx + 1);
            self.after_mutate();
        }
    }

    pub fn indent(&mut self, outdent: bool) {
        let sel = self.selection_ordered();
        if !outdent && sel.is_none() {
            self.insert_str(&self.indent_unit.clone());
            return;
        }
        let (r0, r1) = match sel {
            Some((a, b)) => {
                // Exclude trailing line when selection ends right at column 0 (standard VS Code block select)
                let end_r = if b.0 > a.0 && b.1 == 0 { b.0 - 1 } else { b.0 };
                (a.0, end_r)
            }
            None => (self.row, self.row),
        };
        self.before_mutate(false);
        let unit = self.indent_unit.clone();
        let ulen = unit.chars().count();
        for r in (r0..=r1).rev() {
            let line = self.line_str(r);
            let start = self.rope.line_to_char(r);
            if outdent {
                let rem = if line.starts_with(&unit) {
                    ulen
                } else if line.starts_with('\t') {
                    1
                } else {
                    line.chars()
                        .take(ulen)
                        .take_while(|&c| c == ' ')
                        .count()
                };
                if rem > 0 {
                    self.rope.remove(start..start + rem);
                    if r == self.row {
                        self.col = self.col.saturating_sub(rem);
                    }
                    if let Some((ar, ac)) = self.anchor {
                        if r == ar {
                            self.anchor = Some((ar, ac.saturating_sub(rem)));
                        }
                    }
                }
            } else {
                // Skip empty lines when indenting a multi-line selection (unless single line)
                if r1 > r0 && line.is_empty() {
                    continue;
                }
                self.rope.insert(start, &unit);
                if r == self.row {
                    self.col += ulen;
                }
                if let Some((ar, ac)) = self.anchor {
                    if r == ar {
                        self.anchor = Some((ar, ac + ulen));
                    }
                }
            }
        }
        self.after_mutate();
    }

    #[cfg(test)]
    pub fn toggle_comment(&mut self) {
        self.toggle_comment_opts(true);
    }

    pub fn toggle_comment_opts(&mut self, align_multiline: bool) {
        let (prefix, suffix) = self.lang.comment_delimiters();
        let trimmed_prefix = prefix.trim_end();
        let trimmed_suffix = suffix.trim_start();
        let plen = prefix.chars().count();
        let (r0, r1) = self.active_line_range();

        let any_non_empty = (r0..=r1).any(|r| !self.line_str(r).trim().is_empty());

        // Single empty/whitespace-only line (or selection of only empty lines):
        // always insert comment at existing indentation and place cursor right after prefix!
        if !any_non_empty {
            self.before_mutate(false);
            for r in (r0..=r1).rev() {
                let l = self.line_str(r);
                let lead = l.chars().take_while(|c| c.is_whitespace()).count();
                let start = self.rope.line_to_char(r) + lead;
                let ins = if suffix.is_empty() {
                    prefix.to_string()
                } else {
                    format!("{prefix}{suffix}")
                };
                self.rope.insert(start, &ins);
                if r == self.row {
                    self.col = lead + plen;
                }
                if let Some((ar, ac)) = self.anchor {
                    if r == ar && ac >= lead {
                        self.anchor = Some((ar, ac + plen));
                    }
                }
            }
            self.after_mutate();
            return;
        }

        let all_commented = (r0..=r1).all(|r| {
            let l = self.line_str(r);
            let t = l.trim();
            if t.is_empty() {
                true
            } else if suffix.is_empty() {
                t.starts_with(trimmed_prefix)
            } else {
                t.starts_with(trimmed_prefix) && t.ends_with(trimmed_suffix)
            }
        });

        let aligned_lead = if !all_commented && align_multiline && r1 > r0 {
            (r0..=r1)
                .filter_map(|r| {
                    let l = self.line_str(r);
                    if l.trim().is_empty() {
                        None
                    } else {
                        Some(l.chars().take_while(|c| c.is_whitespace()).count())
                    }
                })
                .min()
        } else {
            None
        };

        self.before_mutate(false);
        for r in (r0..=r1).rev() {
            let l = self.line_str(r);
            if l.trim().is_empty() {
                continue;
            }
            let lead = l.chars().take_while(|c| c.is_whitespace()).count();
            let line_start = self.rope.line_to_char(r);
            if all_commented {
                // Remove trailing block suffix first (if any) so indices stay valid
                if !suffix.is_empty() {
                    let line_chars = l.chars().count();
                    let rtrim_len = l.trim_end().chars().count();
                    let head_part: String = l.chars().take(rtrim_len).collect();
                    let suf_rem = if head_part.ends_with(suffix) {
                        suffix.chars().count()
                    } else if head_part.ends_with(trimmed_suffix) {
                        trimmed_suffix.chars().count()
                    } else {
                        0
                    };
                    if suf_rem > 0 && rtrim_len >= lead + suf_rem {
                        let s0 = line_start + rtrim_len - suf_rem;
                        self.rope.remove(s0..line_start + rtrim_len);
                        let new_len = line_chars - suf_rem;
                        if r == self.row {
                            self.col = self.col.min(new_len);
                        }
                        if let Some((ar, ac)) = self.anchor {
                            if r == ar {
                                self.anchor = Some((ar, ac.min(new_len)));
                            }
                        }
                    }
                }
                let rest: String = l.chars().skip(lead).collect();
                let rem = if rest.starts_with(prefix) {
                    plen
                } else if rest.starts_with(trimmed_prefix) {
                    trimmed_prefix.chars().count()
                } else {
                    0
                };
                if rem > 0 {
                    let start = line_start + lead;
                    self.rope.remove(start..start + rem);
                    if r == self.row && self.col > lead {
                        self.col = self.col.saturating_sub(rem).max(lead);
                    }
                    if let Some((ar, ac)) = self.anchor {
                        if r == ar && ac > lead {
                            self.anchor = Some((ar, ac.saturating_sub(rem).max(lead)));
                        }
                    }
                }
            } else {
                let ins_col = aligned_lead.unwrap_or(lead);
                if !suffix.is_empty() {
                    let eol = line_start + l.chars().count();
                    self.rope.insert(eol, suffix);
                }
                let start = line_start + ins_col;
                self.rope.insert(start, prefix);
                if r == self.row && self.col >= ins_col {
                    self.col += plen;
                }
                if let Some((ar, ac)) = self.anchor {
                    if r == ar && ac >= ins_col {
                        self.anchor = Some((ar, ac + plen));
                    }
                }
            }
        }
        self.after_mutate();
    }

    pub fn duplicate(&mut self) {
        self.before_mutate(false);
        if let Some(sel) = self.selected_text() {
            let (_, b) = self.selection_ordered().unwrap();
            let idx = self.pos_to_char_idx(b.0, b.1);
            self.rope.insert(idx, &sel);
            self.anchor = None;
            let (r, c) = self.char_idx_to_pos(idx + sel.chars().count());
            self.row = r;
            self.col = c;
        } else {
            let line = self.line_str(self.row);
            let eol = self.pos_to_char_idx(self.row, self.line_len_chars(self.row));
            self.rope.insert(eol, &format!("\n{line}"));
            self.row += 1;
        }
        self.after_mutate();
    }

    pub fn undo(&mut self) -> bool {
        let Some(snap) = self.undo.pop() else {
            return false;
        };
        self.redo.push(UndoSnap {
            text: self.rope.to_string(),
            row: self.row,
            col: self.col,
            group_typing: false,
        });
        self.rope = Rope::from_str(&snap.text);
        self.row = snap.row.min(self.line_count().saturating_sub(1));
        self.col = snap.col.min(self.line_len_chars(self.row));
        self.anchor = None;
        self.after_mutate();
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(snap) = self.redo.pop() else {
            return false;
        };
        self.undo.push(UndoSnap {
            text: self.rope.to_string(),
            row: self.row,
            col: self.col,
            group_typing: false,
        });
        self.rope = Rope::from_str(&snap.text);
        self.row = snap.row.min(self.line_count().saturating_sub(1));
        self.col = snap.col.min(self.line_len_chars(self.row));
        self.anchor = None;
        self.after_mutate();
        true
    }

    pub fn move_to(&mut self, row: usize, col: usize, select: bool) {
        if select {
            if self.anchor.is_none() {
                self.anchor = Some((self.row, self.col));
            }
        } else {
            self.anchor = None;
        }
        self.row = row.min(self.line_count().saturating_sub(1));
        self.col = col.min(self.line_len_chars(self.row));
        self.follow_cursor = true;
    }

    pub fn content_max_width(&self) -> usize {
        match self.mode {
            DocMode::Edit => self.max_line_w,
            DocMode::Diff => self
                .diff_lines
                .iter()
                .take(4000)
                .map(|s| vis_line_width(s))
                .max()
                .unwrap_or(0),
            _ => 0,
        }
    }

    pub fn max_scroll_y(&self, body_h: usize, scroll_beyond: bool) -> usize {
        let bh = body_h.max(1);
        match self.mode {
            DocMode::Edit => {
                let total = self.line_count();
                if scroll_beyond {
                    // Keep the last real line comfortably visible at top with virtual `~` space below
                    total.saturating_sub(2.min(total))
                } else {
                    total.saturating_sub(bh)
                }
            }
            DocMode::Diff => {
                let total = self.diff_lines.len();
                if scroll_beyond {
                    total.saturating_sub(3.min(total))
                } else {
                    total.saturating_sub(bh)
                }
            }
            DocMode::MarkdownPreview => {
                // +1 for the top breathing-room row above the document
                let total = self
                    .md_cache
                    .as_ref()
                    .map(|c| c.3.len() + 1)
                    .unwrap_or(0);
                if scroll_beyond {
                    total.saturating_sub(3.min(total))
                } else {
                    total.saturating_sub(bh)
                }
            }
            DocMode::Settings => SETTINGS_TOTAL_LINES.saturating_sub(bh),
            _ => 0,
        }
    }

    #[cfg(test)]
    pub fn scroll_by(&mut self, dy: isize, dx: isize, body_h: usize, max_x: usize) {
        self.scroll_by_opts(dy, dx, body_h, max_x, true);
    }

    pub fn scroll_by_opts(
        &mut self,
        dy: isize,
        dx: isize,
        body_h: usize,
        max_x: usize,
        scroll_beyond: bool,
    ) {
        self.follow_cursor = false;
        let max_y = self.max_scroll_y(body_h, scroll_beyond);
        if dy < 0 {
            self.scroll_y = self.scroll_y.saturating_sub((-dy) as usize);
        } else if dy > 0 {
            self.scroll_y = self.scroll_y.saturating_add(dy as usize).min(max_y);
        }
        if dx < 0 {
            self.scroll_x = self.scroll_x.saturating_sub((-dx) as usize);
        } else if dx > 0 {
            self.scroll_x = self.scroll_x.saturating_add(dx as usize).min(max_x);
        }
    }

    pub fn move_word_opts(&mut self, dir: isize, select: bool, subword: bool) {
        let line = self.line_str(self.row);
        let chars: Vec<char> = line.chars().collect();
        let c = self.col.min(chars.len());
        if dir > 0 {
            if c >= chars.len() && self.row + 1 < self.line_count() {
                self.move_to(self.row + 1, 0, select);
                return;
            }
            let next_c = word_right_col(&chars, c, subword);
            self.move_to(self.row, next_c, select);
        } else {
            if c == 0 && self.row > 0 {
                let prev_len = self.line_len_chars(self.row - 1);
                self.move_to(self.row - 1, prev_len, select);
                return;
            }
            let prev_c = word_left_col(&chars, c, subword);
            self.move_to(self.row, prev_c, select);
        }
    }

    pub fn select_word_at(&mut self, row: usize, col: usize) {
        let r = row.min(self.line_count().saturating_sub(1));
        let chars: Vec<char> = self.line_str(r).chars().collect();
        if chars.is_empty() {
            return;
        }
        let c = col.min(chars.len().saturating_sub(1));
        let want_word = is_word(chars[c]);
        let mut a = c;
        let mut b = c + 1;
        while a > 0 && is_word(chars[a - 1]) == want_word {
            a -= 1;
        }
        while b < chars.len() && is_word(chars[b]) == want_word {
            b += 1;
        }
        self.anchor = Some((r, a));
        self.row = r;
        self.col = b;
    }

    pub fn save(&mut self, force: bool) -> Result<(), String> {
        if matches!(self.mode, DocMode::Image | DocMode::Binary | DocMode::Settings) {
            return Ok(());
        }
        if !force && self.disk_conflict {
            return Err("File changed on disk! Press Cmd+S again to overwrite.".into());
        }
        let mut text = self.rope.to_string();
        if self.final_nl && !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        if self.crlf {
            text = text.replace('\n', "\r\n");
        }
        if let Some(parent) = self.path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        fs::write(&self.path, &text).map_err(|e| format!("Save failed: {e}"))?;
        let mtime = fs::metadata(&self.path).and_then(|m| m.modified()).ok();
        self.disk_mtime = mtime;
        self.last_saved_at = mtime.or_else(|| Some(SystemTime::now()));
        self.dirty = false;
        self.disk_conflict = false;
        self.max_line_w = compute_max_line_w(&self.rope);
        Ok(())
    }

    pub fn check_disk(&mut self, root: &Path) -> bool {
        if self.mode == DocMode::Settings {
            return false;
        }
        if self.last_disk_check.elapsed() < Duration::from_secs(2) {
            return false;
        }
        self.last_disk_check = Instant::now();
        let cur_mtime = fs::metadata(&self.path).and_then(|m| m.modified()).ok();
        if cur_mtime == self.disk_mtime {
            return false;
        }
        if self.dirty {
            self.disk_conflict = true;
            return true;
        }
        // Reload unmodified file seamlessly in place while preserving cached git HEAD & diagnostics
        self.reload_preserving_cache(root)
    }

    /// Update buffer from disk in place while preserving cached `head_text`, `diagnostics`,
    /// cursor/scroll, and `DocMode` so `ScreenDiff` emits a single minimal row-diff frame
    /// (zero gutter/diagnostic flicker and zero wasted bytes over SSH).
    /// Returns `true` if the visible document state changed.
    pub fn reload_preserving_cache(&mut self, root: &Path) -> bool {
        if self.mode == DocMode::Settings {
            return false;
        }
        if self.dirty {
            self.disk_conflict = true;
            return true;
        }
        if matches!(self.mode, DocMode::Image | DocMode::Binary) {
            self.reload(root);
            return true;
        }
        let meta = fs::metadata(&self.path).ok();
        let cur_mtime = meta.as_ref().and_then(|m| m.modified().ok());
        let file_len = meta.as_ref().map(|m| m.len()).unwrap_or(0);
        if file_len > MAX_EDIT_BYTES {
            self.reload(root);
            return true;
        }
        let Ok(bytes) = fs::read(&self.path) else {
            return false;
        };
        if bytes.iter().take(4096).any(|&b| b == 0) {
            self.reload(root);
            return true;
        }
        let s = String::from_utf8_lossy(&bytes).into_owned();
        let crlf = s.contains("\r\n");
        let final_nl = s.ends_with('\n');
        let norm = if crlf { s.replace("\r\n", "\n") } else { s };
        let text_changed = self.rope != norm.as_str();
        let mtime_changed = cur_mtime != self.disk_mtime;
        self.disk_mtime = cur_mtime;
        self.last_saved_at = cur_mtime.or(self.last_saved_at);
        self.disk_conflict = false;
        if text_changed {
            self.rope = Rope::from_str(&norm);
            self.crlf = crlf;
            self.final_nl = final_nl;
            self.max_line_w = compute_max_line_w(&self.rope);
            self.syn_cache.clear();
            self.syn_states.clear();
            self.md_cache = None;
            self.edit_rev = self.edit_rev.wrapping_add(1);
            self.row = self.row.min(self.line_count().saturating_sub(1));
            self.col = self.col.min(self.line_len_chars(self.row));
            self.anchor = None;
            if let Some(ref head) = self.head_text {
                self.gutter_marks = compute_gutter_marks(head, &norm);
            }
            self.gutter_dirty = false;
        }
        text_changed || mtime_changed
    }

    pub fn reload(&mut self, root: &Path) {
        if self.mode == DocMode::Settings {
            return;
        }
        let keep_row = self.row;
        let keep_col = self.col;
        let keep_scroll = self.scroll_y;
        let keep_scroll_x = self.scroll_x;
        let keep_follow = self.follow_cursor;
        let keep_mode = self.mode;
        let fresh = Doc::open(
            self.path.clone(),
            root,
            match keep_mode {
                DocMode::Diff => Some("diff"),
                DocMode::Edit => Some("edit"),
                _ => None,
            },
            self.diff_base.clone(),
        );
        *self = fresh;
        self.row = keep_row.min(self.line_count().saturating_sub(1));
        self.col = keep_col.min(self.line_len_chars(self.row));
        self.scroll_y = keep_scroll;
        self.scroll_x = keep_scroll_x;
        self.follow_cursor = keep_follow;
    }

    fn ensure_md(&mut self, width: usize, theme: &Theme) -> &[RenderedLine] {
        let needs = match &self.md_cache {
            Some((w, bg, fg, _)) => *w != width || *bg != theme.bg || *fg != theme.fg,
            None => true,
        };
        if needs {
            let text = self.rope.to_string();
            let rendered = if is_mermaid_path(&self.path) {
                crate::mermaid::render_mermaid(&text, "", width, theme)
                    .unwrap_or_else(|| render_markdown(&format!("```mermaid\n{text}\n```"), width, theme))
            } else {
                render_markdown(&text, width, theme)
            };
            self.md_cache = Some((width, theme.bg, theme.fg, rendered));
        }
        &self.md_cache.as_ref().unwrap().3
    }
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn vis_line_width(s: &str) -> usize {
    if s.is_ascii() && !s.contains('\t') {
        return s.len();
    }
    let mut w = 0usize;
    for ch in s.chars() {
        w += if ch == '\t' {
            4
        } else {
            UnicodeWidthChar::width(ch).unwrap_or(1)
        };
    }
    w
}

fn compute_max_line_w(rope: &Rope) -> usize {
    let mut max_w = 0usize;
    for i in 0..rope.len_lines().min(8000) {
        let line = rope.line(i);
        let mut w = 0usize;
        for ch in line.chars() {
            if ch == '\n' || ch == '\r' {
                continue;
            }
            w += if ch == '\t' {
                4
            } else if ch.is_ascii() {
                1
            } else {
                UnicodeWidthChar::width(ch).unwrap_or(1)
            };
        }
        if w > max_w {
            max_w = w;
        }
    }
    max_w
}

fn detect_indent(text: &str) -> String {
    let mut tabs = 0usize;
    let mut two = 0usize;
    let mut four = 0usize;
    for line in text.lines().take(200) {
        if line.starts_with('\t') {
            tabs += 1;
        } else {
            let sp = line.bytes().take_while(|&b| b == b' ').count();
            if sp == 2 {
                two += 1;
            } else if sp >= 4 && sp % 4 == 0 {
                four += 1;
            }
        }
    }
    if tabs > two + four {
        "\t".into()
    } else if two > four {
        "  ".into()
    } else {
        "    ".into()
    }
}

fn load_diff_lines(file: &Path, root: &Path, base_ref: Option<&str>) -> Vec<String> {
    let repo = toplevel(file.parent().unwrap_or(root)).unwrap_or_else(|| root.to_path_buf());
    let rel = file
        .strip_prefix(&repo)
        .unwrap_or(file)
        .to_string_lossy()
        .replace('\\', "/");
    let mut raw = file_diff(&repo, &rel, base_ref, false);
    if raw.trim().is_empty() && base_ref.is_none() {
        raw = file_diff(&repo, &rel, None, true);
    }
    if !raw.trim().is_empty() {
        return raw.lines().map(String::from).collect();
    }
    // Untracked new file: bounded regular-file read (<= 512 KB, non-binary) so huge files can never OOM!
    if let Ok(meta) = fs::symlink_metadata(file) {
        if meta.file_type().is_file() && meta.len() <= 512 * 1024 {
            if let Ok(f) = fs::File::open(file) {
                let mut bytes = Vec::with_capacity((meta.len() as usize).min(64 * 1024));
                if f.take(512 * 1024 + 1).read_to_end(&mut bytes).is_ok()
                    && bytes.len() <= 512 * 1024
                    && !bytes.iter().take(4096).any(|&b| b == 0)
                {
                    let content = String::from_utf8_lossy(&bytes);
                    let lines: Vec<&str> = content.lines().take(5000).collect();
                    if !lines.is_empty() {
                        let mut out = Vec::with_capacity(lines.len() + 1);
                        out.push(format!("@@ -0,0 +1,{} @@ New file", lines.len()));
                        for l in lines {
                            out.push(format!("+{l}"));
                        }
                        return out;
                    }
                }
            }
        }
    }
    vec!["(No differences)".to_string()]
}

fn parse_hunk_header(line: &str) -> Option<(usize, usize, String)> {
    // Parse `@@ -old_start[,old_count] +new_start[,new_count] @@ [context]`
    let rest = line.strip_prefix("@@ ")?;
    let end_idx = rest.find(" @@")?;
    let range_part = &rest[..end_idx];
    let ctx = rest[end_idx + 3..].trim().to_string();
    let mut old_ln = 1usize;
    let mut new_ln = 1usize;
    for tok in range_part.split_whitespace() {
        if let Some(a) = tok.strip_prefix('-') {
            old_ln = a
                .split(',')
                .next()
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(1);
        } else if let Some(b) = tok.strip_prefix('+') {
            new_ln = b
                .split(',')
                .next()
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(1);
        }
    }
    Some((old_ln, new_ln, ctx))
}

struct EditorApp {
    root: PathBuf,
    docs: Vec<Doc>,
    active: usize,
    back_stack: Vec<BackSpot>,
    closed_tabs: Vec<ClosedTab>,
    settings: Settings,
    settings_cursor: usize,
    settings_tab: u8, // 0 = Preferences, 1 = Keyboard & Rex Notes
    theme: Theme,
    term_bg: Option<Rgb>,
    term_fg: Option<Rgb>,
    hits: Vec<HitBox>,
    hover: Option<(usize, usize)>,
    find_bar: Option<FindBar>,
    hunk_peek: Option<HunkPeek>,
    info_peek: Option<InfoPeek>,
    wrap_rows: Vec<(usize, usize)>,
    wrap_rows_bot: Vec<(usize, usize)>,
    status_msg: Option<(String, Instant)>,
    rex_block: String,
    session_id: String,
    window_id: String,
    last_click: (usize, usize, Instant, u8),
    dragging: bool,
    dragging_in_bottom: bool,
    dragging_scrollbar: bool,
    dragging_bot_scrollbar: bool,
    dragging_hscrollbar: bool,
    // Track live held Shift / Cmd via Kitty keyboard standalone modifier events (`>31u`)
    // so Shift+Click selection and Cmd+Click Go-to-Definition work even when SGR mouse
    // omits Shift/Cmd bits!
    shift_l: bool,
    shift_r: bool,
    cmd_l: bool,
    cmd_r: bool,
    lsp_clients: HashMap<String, LspClient>,
    lsp_starting: HashSet<String>,
    lsp_failed: HashSet<String>,
    lsp_tx: Sender<(String, Option<LspClient>)>,
    lsp_rx: Receiver<(String, Option<LspClient>)>,
    wake_fd: Arc<OwnedFd>,
    ipc_rx: Receiver<(IpcMsg, Vec<OwnedFd>)>,
    lint_tx: Sender<PathBuf>,
    diag_rx: Receiver<(PathBuf, Vec<Diagnostic>)>,
    git_tx: Sender<(PathBuf, PathBuf, Option<String>, bool)>,
    git_rx: Receiver<(PathBuf, Option<String>, Option<Vec<String>>)>,
    live_server: Option<LiveServer>,
    live_url: Option<String>,
    live_remote_control_off: bool,
    ext_link_banner: Option<(String, Option<String>)>,
    live_open_tx: Sender<(String, bool, Result<(), String>)>,
    live_open_rx: Receiver<(String, bool, Result<(), String>)>,
    // Unified tabs (files + real embedded PTY terminals) & general top/bottom split
    next_doc_id: u64,
    tab_order: Vec<UnifiedTab>,
    top_active: Option<UnifiedTab>,
    bot_tabs: Vec<UnifiedTab>,
    bot_active: Option<UnifiedTab>,
    last_docked: Vec<UnifiedTab>,
    tab_scroll: usize,
    tab_follow_active: bool,
    terms: Vec<EmbeddedTerm>,
    next_term_id: u64,
    split_term_open: bool,
    split_term_frac: f32,
    split_focus_term: bool,
    dragging_split_divider: bool,
    dragging_term_scrollbar: bool,
    tab_drag: Option<TabDrag>,
    top_tab_slots: Vec<(usize, usize, UnifiedTab)>,
    bot_tab_slots: Vec<(usize, usize, UnifiedTab)>,
    outgoing_move: Option<OutgoingMove>,
    incoming_offer: Option<IncomingOffer>,
    should_quit: bool,
    term_out_tx: SyncSender<(u64, Vec<u8>)>,
    term_out_rx: Receiver<(u64, Vec<u8>)>,
    last_sz: TermSize,
    screen: ScreenDiff,
    had_image: bool,
    last_image_key: Option<(PathBuf, Option<SystemTime>, u32, usize, usize, u32, u32)>,
    last_drawn_view: Option<(PathBuf, DocMode, usize, usize, usize)>,
    last_top_term_view: Option<(u64, usize, usize, bool)>,
    last_split_term_view: Option<(u64, usize, usize, bool)>,
    find_count_cache: Option<(PathBuf, u64, String, bool, usize, usize, usize, usize)>,
    sidebar_collapsed: bool,
    inplace: bool,
    ext_terms: Vec<ExternalTermInfo>,
    ext_terms_rx: Receiver<Vec<ExternalTermInfo>>,
    agent_menu_block: Option<String>,
    split_menu_open: bool,
    sibling_editor_ids: Vec<String>,
    last_published_tabs: Vec<OpenTabEntry>,
}

impl EditorApp {
    fn new(
        root: PathBuf,
        initial_files: Vec<(PathBuf, Option<usize>, Option<usize>)>,
        ipc_rx: Receiver<(IpcMsg, Vec<OwnedFd>)>,
        wake_fd: Arc<OwnedFd>,
    ) -> Self {
        let root = fs::canonicalize(&root).unwrap_or(root);
        let who = whoami();
        let rex_block = std::env::var("REX_BLOCK")
            .ok()
            .filter(|s| !s.is_empty())
            .or_else(|| who.as_ref().map(|w| w.block_id.clone()))
            .unwrap_or_default();
        let session_id = who.as_ref().map(|w| w.session_id.clone()).unwrap_or_default();
        let window_id = who.as_ref().map(|w| w.window_id.clone()).unwrap_or_default();

        if !window_id.is_empty() && !rex_block.is_empty() {
            save_focused_editor(&window_id, &rex_block);
        }

        // Background Python linter worker so opening/saving never stalls the UI
        let (lint_tx, lint_rx) = mpsc::channel::<PathBuf>();
        let (diag_tx, diag_rx) = mpsc::channel::<(PathBuf, Vec<Diagnostic>)>();
        let lint_wake = Arc::clone(&wake_fd);
        thread::spawn(move || {
            while let Ok(mut p) = lint_rx.recv() {
                while let Ok(np) = lint_rx.try_recv() {
                    p = np;
                }
                let diags = lint_python_file(&p);
                if diag_tx.send((p, diags)).is_err() {
                    break;
                }
                unsafe {
                    let b = 1u8;
                    libc::write(
                        lint_wake.as_raw_fd(),
                        &b as *const u8 as *const libc::c_void,
                        1,
                    );
                }
            }
        });

        // Background git HEAD & diff loader so opening files renders in < 1 ms!
        let (git_tx, git_req_rx) = mpsc::channel::<(PathBuf, PathBuf, Option<String>, bool)>();
        let (git_res_tx, git_rx) = mpsc::channel::<(PathBuf, Option<String>, Option<Vec<String>>)>();
        let git_wake = Arc::clone(&wake_fd);
        thread::spawn(move || {
            while let Ok((path, root_dir, base_ref, want_diff)) = git_req_rx.recv() {
                let repo = toplevel(path.parent().unwrap_or(&root_dir));
                let head = repo
                    .as_deref()
                    .and_then(|r| file_at_ref(r, &path, base_ref.as_deref().unwrap_or("HEAD")));
                let diff = if want_diff {
                    Some(load_diff_lines(&path, &root_dir, base_ref.as_deref()))
                } else {
                    None
                };
                if git_res_tx.send((path, head, diff)).is_err() {
                    break;
                }
                unsafe {
                    let b = 1u8;
                    libc::write(
                        git_wake.as_raw_fd(),
                        &b as *const u8 as *const libc::c_void,
                        1,
                    );
                }
            }
        });

        let (lsp_tx, lsp_rx) = mpsc::channel::<(String, Option<LspClient>)>();
        let (live_open_tx, live_open_rx) = mpsc::channel::<(String, bool, Result<(), String>)>();
        let (term_out_tx, term_out_rx) = mpsc::sync_channel::<(u64, Vec<u8>)>(64);
        let (ext_terms_tx, ext_terms_rx) = mpsc::channel::<Vec<ExternalTermInfo>>();

        // One-shot startup fetch of any wrapped external terminal (`rb-term`) so the live agent
        // pill appears immediately without waiting for the first `_guard` cycle (runs off-thread).
        if !session_id.is_empty() && !window_id.is_empty() {
            let sid = session_id.clone();
            let wid = window_id.clone();
            let et_wake = Arc::clone(&wake_fd);
            thread::spawn(move || {
                let terms = query_external_terms(&sid, &wid);
                if !terms.is_empty() && ext_terms_tx.send(terms).is_ok() {
                    unsafe {
                        let b = 1u8;
                        libc::write(
                            et_wake.as_raw_fd(),
                            &b as *const u8 as *const libc::c_void,
                            1,
                        );
                    }
                }
            });
        }

        let sidebar_collapsed = is_sidebar_collapsed(&window_id);
        let initial_siblings = load_window_editors(&window_id);
        if !window_id.is_empty() && !rex_block.is_empty() {
            register_window_editor(&window_id, &rex_block);
        }
        let mut app = Self {
            root,
            docs: Vec::new(),
            active: 0,
            back_stack: Vec::new(),
            closed_tabs: Vec::new(),
            settings: load_settings(),
            settings_cursor: 0,
            settings_tab: 0,
            theme: Theme::from_terminal(None, None, None),
            term_bg: None,
            term_fg: None,
            hits: Vec::new(),
            hover: None,
            find_bar: None,
            hunk_peek: None,
            info_peek: None,
            wrap_rows: Vec::new(),
            wrap_rows_bot: Vec::new(),
            status_msg: None,
            rex_block,
            session_id,
            window_id,
            last_click: (0, 0, Instant::now(), 0),
            dragging: false,
            dragging_in_bottom: false,
            dragging_scrollbar: false,
            dragging_bot_scrollbar: false,
            dragging_hscrollbar: false,
            shift_l: false,
            shift_r: false,
            cmd_l: false,
            cmd_r: false,
            lsp_clients: HashMap::new(),
            lsp_starting: HashSet::new(),
            lsp_failed: HashSet::new(),
            lsp_tx,
            lsp_rx,
            wake_fd,
            ipc_rx,
            lint_tx,
            diag_rx,
            git_tx,
            git_rx,
            live_server: None,
            live_url: None,
            live_remote_control_off: false,
            ext_link_banner: None,
            live_open_tx,
            live_open_rx,
            next_doc_id: 1,
            tab_order: Vec::new(),
            top_active: None,
            bot_tabs: Vec::new(),
            bot_active: None,
            last_docked: Vec::new(),
            tab_scroll: 0,
            tab_follow_active: true,
            terms: Vec::new(),
            next_term_id: 1,
            split_term_open: false,
            split_term_frac: 0.36,
            split_focus_term: false,
            dragging_split_divider: false,
            dragging_term_scrollbar: false,
            tab_drag: None,
            top_tab_slots: Vec::new(),
            bot_tab_slots: Vec::new(),
            outgoing_move: None,
            incoming_offer: None,
            should_quit: false,
            term_out_tx,
            term_out_rx,
            last_sz: TermSize {
                cols: 80,
                rows: 24,
                px_w: 640,
                px_h: 384,
            },
            screen: ScreenDiff::default(),
            had_image: false,
            last_image_key: None,
            last_drawn_view: None,
            last_top_term_view: None,
            last_split_term_view: None,
            find_count_cache: None,
            sidebar_collapsed,
            inplace: false,
            ext_terms: Vec::new(),
            ext_terms_rx,
            agent_menu_block: None,
            split_menu_open: false,
            sibling_editor_ids: initial_siblings,
            last_published_tabs: Vec::new(),
        };

        for (p, line, col) in initial_files {
            app.open_file(&p, line, col, None, None);
        }
        app.sync_open_tabs_manifest();
        app
    }

    fn doc_mode_tag(mode: DocMode) -> &'static str {
        match mode {
            DocMode::Edit => "edit",
            DocMode::MarkdownPreview => "preview",
            DocMode::Diff => "diff",
            DocMode::Image => "image",
            DocMode::Binary => "binary",
            DocMode::Settings => "settings",
        }
    }

    fn current_open_tab_entries(&self) -> Vec<OpenTabEntry> {
        let mut out = Vec::new();
        for d in &self.docs {
            if d.mode == DocMode::Settings {
                continue;
            }
            let item = UnifiedTab::Doc(d.id);
            let is_top_vis = self.top_active == Some(item);
            let is_bot_vis = self.split_term_open && self.bot_active == Some(item);
            out.push(OpenTabEntry {
                path: d.path.display().to_string(),
                mode: Self::doc_mode_tag(d.mode).to_string(),
                active: is_top_vis || is_bot_vis,
            });
        }
        out
    }

    fn sync_open_tabs_manifest(&mut self) {
        if self.rex_block.is_empty() {
            return;
        }
        let entries = self.current_open_tab_entries();
        if entries != self.last_published_tabs {
            save_open_tabs(&self.rex_block, &entries);
            self.last_published_tabs = entries;
        }
    }

    fn known_window_editors(&self) -> Vec<String> {
        let mut ids = load_window_editors(&self.window_id);
        for id in &self.sibling_editor_ids {
            if !id.is_empty() && !ids.contains(id) {
                ids.push(id.clone());
            }
        }
        ids
    }

    fn sibling_copies_of(&self, path: &Path) -> Vec<String> {
        if self.rex_block.is_empty() || self.window_id.is_empty() {
            return Vec::new();
        }
        let editors = self.known_window_editors();
        if editors.len() <= 1 {
            return Vec::new();
        }
        let canon = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        find_sibling_panes_with_file(&editors, &self.rex_block, &canon)
    }

    fn notify_siblings_saved(&self, path: &Path) {
        let targets = self.sibling_copies_of(path);
        if targets.is_empty() {
            return;
        }
        let canon = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let msg = IpcMsg::Reload {
            path: Some(canon.display().to_string()),
        };
        thread::spawn(move || {
            for blk in targets {
                let _ = send_msg(&pane_socket(&blk), &msg);
            }
        });
    }

    /// If `reuse_open_tab` is enabled and `dest` is NOT open in this pane, try routing the jump
    /// to a live sibling `rb-editor` pane in this tab that already has `dest` open.
    fn try_jump_in_sibling(
        &mut self,
        dest: &Path,
        line: Option<usize>,
        col: Option<usize>,
        mode: Option<&str>,
        anchor: Option<&str>,
        back_spot: Option<BackSpotPayload>,
    ) -> bool {
        if !self.settings.reuse_open_tab || self.rex_block.is_empty() || self.window_id.is_empty() {
            return false;
        }
        let canon = fs::canonicalize(dest).unwrap_or_else(|_| dest.to_path_buf());
        if self.docs.iter().any(|d| d.path == canon) {
            return false;
        }
        let editors = self.known_window_editors();
        if editors.len() <= 1 {
            return false;
        }
        let pref = preferred_open_mode(&canon, mode);
        let focused = load_focused_editor(&self.window_id);
        let candidates = rank_panes_with_open_file(
            &editors,
            Some(&self.rex_block),
            &canon,
            pref,
            focused.as_deref(),
        );
        if candidates.is_empty() {
            return false;
        }
        let msg = IpcMsg::Open {
            path: canon.display().to_string(),
            line,
            col,
            mode: mode.map(String::from),
            diff_base: None,
            anchor: anchor.map(String::from),
            back_spot,
            focus: true,
        };
        for blk in candidates {
            if send_msg(&pane_socket(&blk), &msg) {
                save_focused_editor(&self.window_id, &blk);
                thread::spawn(move || focus_block(&blk));
                return true;
            }
        }
        false
    }

    /// Open `dest` in an adjacent sibling `rb-editor` pane (preferring a sibling that already
    /// holds `dest`, otherwise any live sibling pane, or spawning a new right split if this is
    /// the only editor pane in the tab). Leaves the current pane untouched.
    fn open_in_side_pane(
        &mut self,
        dest: &Path,
        line: Option<usize>,
        col: Option<usize>,
        mode: Option<&str>,
        anchor: Option<&str>,
        back_spot: Option<BackSpotPayload>,
    ) -> bool {
        if self.rex_block.is_empty() || self.window_id.is_empty() {
            return false;
        }
        let canon = fs::canonicalize(dest).unwrap_or_else(|_| dest.to_path_buf());
        let msg = IpcMsg::Open {
            path: canon.display().to_string(),
            line,
            col,
            mode: mode.map(String::from),
            diff_base: None,
            anchor: anchor.map(String::from),
            back_spot,
            focus: true,
        };
        let editors = self.known_window_editors();
        let pref = preferred_open_mode(&canon, mode);
        let focused = load_focused_editor(&self.window_id);
        let mut candidates = rank_panes_with_open_file(
            &editors,
            Some(&self.rex_block),
            &canon,
            pref,
            focused.as_deref(),
        );
        for id in &editors {
            if id != &self.rex_block && !candidates.contains(id) {
                candidates.push(id.clone());
            }
        }
        for blk in candidates {
            if send_msg(&pane_socket(&blk), &msg) {
                save_focused_editor(&self.window_id, &blk);
                thread::spawn(move || focus_block(&blk));
                return true;
            }
        }
        if self.session_id.is_empty() {
            return false;
        }
        let bin = std::env::current_exe()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| "rexbench".into());
        let cmd = vec![bin, "_editor".into(), self.root.display().to_string()];
        let mut env = vec![
            ("PATH", std::env::var("PATH").unwrap_or_default()),
            ("REXBENCH_ROOT", self.root.display().to_string()),
        ];
        if let Ok(rb) = std::env::var("REXBENCH_REX_BIN") {
            if !rb.is_empty() {
                env.push(("REXBENCH_REX_BIN", rb));
            }
        }
        if let Ok(st) = std::env::var("REXBENCH_STATE") {
            if !st.is_empty() {
                env.push(("REXBENCH_STATE", st));
            }
        }
        let Some(new_blk) = new_split(
            &self.session_id,
            &self.rex_block,
            "horizontal",
            "after",
            0.50,
            LABEL_EDITOR,
            &self.root,
            &env,
            Some(&cmd),
            true,
        ) else {
            self.set_msg("Could not create side split pane in Rex");
            return false;
        };
        let win_id = self.window_id.clone();
        thread::spawn(move || {
            let _ = send_msg_wait(&pane_socket(&new_blk), &msg, Duration::from_secs(4));
            if !win_id.is_empty() {
                save_focused_editor(&win_id, &new_blk);
            }
            focus_block(&new_blk);
        });
        true
    }

    fn queue_git(&self, path: &Path, diff_base: Option<String>, want_diff: bool) {
        let _ = self
            .git_tx
            .send((path.to_path_buf(), self.root.clone(), diff_base, want_diff));
    }

    fn is_trusted(&self) -> bool {
        self.settings.is_workspace_trusted(&self.root)
    }

    fn queue_lint(&self, path: &Path, lang: Lang) {
        if lang == Lang::Python && self.is_trusted() {
            let _ = self.lint_tx.send(path.to_path_buf());
        }
    }

    fn warm_lsp_for(&mut self, path: &Path) {
        if !self.is_trusted() {
            return;
        }
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if ext.is_empty()
            || self.lsp_clients.contains_key(&ext)
            || self.lsp_starting.contains(&ext)
            || self.lsp_failed.contains(&ext)
            || server_label_for(&self.root, &ext, &self.settings.lsp_servers).is_none()
        {
            return;
        }
        self.lsp_starting.insert(ext.clone());
        let root = self.root.clone();
        let overrides = self.settings.lsp_servers.clone();
        let tx = self.lsp_tx.clone();
        let wake_fd = Arc::clone(&self.wake_fd);
        thread::spawn(move || {
            let client = LspClient::start_for(&root, &ext, &overrides);
            let _ = tx.send((ext, client));
            unsafe {
                let b = 1u8;
                libc::write(wake_fd.as_raw_fd(), &b as *const u8 as *const libc::c_void, 1);
            }
        });
    }

    fn trust_current_workspace(&mut self) {
        self.settings.trust_workspace(&self.root);
        // Notify sibling sidebar pane so its Restricted banner clears immediately
        if let Some(view) = session_view(&self.session_id) {
            for b in window_blocks(&view, &self.window_id) {
                if b.label == LABEL_SIDEBAR && b.placement == "placed" {
                    let _ = send_msg(
                        &pane_socket(&b.block_id),
                        &IpcMsg::TrustWorkspace {
                            path: self.root.display().to_string(),
                        },
                    );
                }
            }
        }
        if let Some((p, lang)) = self.cur().map(|d| (d.path.clone(), d.lang)) {
            self.queue_lint(&p, lang);
            self.warm_lsp_for(&p);
        }
        self.set_msg("Workspace trusted · LSP warming up in background");
    }

    fn set_msg(&mut self, m: impl Into<String>) {
        self.status_msg = Some((m.into(), Instant::now() + Duration::from_secs(4)));
    }

    fn cur(&self) -> Option<&Doc> {
        self.docs.get(self.active)
    }

    fn cur_mut(&mut self) -> Option<&mut Doc> {
        self.docs.get_mut(self.active)
    }

    fn open_file(
        &mut self,
        path: &Path,
        line: Option<usize>,
        col: Option<usize>,
        mode: Option<&str>,
        diff_base: Option<String>,
    ) {
        let canon = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        if let Some(idx) = self.docs.iter().position(|d| d.path == canon) {
            self.active = idx;
            let mut pending_git: Option<(PathBuf, Option<String>, bool)> = None;
            {
                let doc = &mut self.docs[idx];
                let base_changed = diff_base != doc.diff_base;
                if mode == Some("diff") {
                    doc.mode = DocMode::Diff;
                    doc.diff_base = diff_base.clone();
                    doc.diff_lines = vec!["Loading diff…".to_string()];
                    doc.scroll_y = 0;
                    pending_git = Some((doc.path.clone(), diff_base, true));
                } else {
                    if base_changed {
                        doc.diff_base = diff_base.clone();
                        pending_git = Some((doc.path.clone(), diff_base, false));
                    }
                    if mode == Some("edit")
                        && matches!(doc.mode, DocMode::MarkdownPreview | DocMode::Diff)
                    {
                        doc.mode = DocMode::Edit;
                    } else if mode.is_none() && doc.mode == DocMode::Diff {
                        doc.mode = if doc.lang == Lang::Markdown {
                            DocMode::MarkdownPreview
                        } else {
                            DocMode::Edit
                        };
                    }
                }
            }
            if let Some((p, base, want_diff)) = pending_git {
                self.queue_git(&p, base, want_diff);
            }
            let doc = &mut self.docs[idx];
            if let Some(l) = line {
                let r = l.saturating_sub(1).min(doc.line_count().saturating_sub(1));
                let c = col.unwrap_or(1).saturating_sub(1).min(doc.line_len_chars(r));
                doc.row = r;
                doc.col = c;
                doc.anchor = None;
                doc.follow_cursor = true;
                doc.scroll_y = r.saturating_sub(8);
            }
            let doc_id = self.docs[idx].id;
            let item = UnifiedTab::Doc(doc_id);
            if self.split_term_open && self.bot_tabs.contains(&item) {
                self.bot_active = Some(item);
                self.split_focus_term = true;
            } else {
                if !self.tab_order.contains(&item) {
                    self.tab_order.push(item);
                }
                self.top_active = Some(item);
                self.split_focus_term = false;
            }
        } else {
            let mut doc = Doc::open(canon, &self.root, mode, diff_base.clone());
            if let Some(l) = line {
                let r = l.saturating_sub(1).min(doc.line_count().saturating_sub(1));
                let c = col.unwrap_or(1).saturating_sub(1).min(doc.line_len_chars(r));
                doc.row = r;
                doc.col = c;
                doc.follow_cursor = true;
                doc.scroll_y = r.saturating_sub(8);
            }
            let lang = doc.lang;
            let p = doc.path.clone();
            let want_diff = doc.mode == DocMode::Diff;
            let doc_id = self.next_doc_id;
            self.next_doc_id += 1;
            doc.id = doc_id;
            self.docs.push(doc);
            let item = UnifiedTab::Doc(doc_id);
            self.tab_order.push(item);
            self.top_active = Some(item);
            self.split_focus_term = false;
            self.queue_git(&p, diff_base, want_diff);
            self.queue_lint(&p, lang);
            self.warm_lsp_for(&p);
        }
        self.sync_active_doc();
        self.tab_follow_active = true;
        self.sync_open_tabs_manifest();
        self.publish_active();
    }

    fn publish_active(&self) {
        let rex_block = self.rex_block.clone();
        let path = self
            .cur()
            .filter(|d| d.mode != DocMode::Settings)
            .map(|d| d.path.clone());
        let session_id = self.session_id.clone();
        let window_id = self.window_id.clone();
        // Run off the UI thread so switching/opening tabs has 0ms latency
        thread::spawn(move || {
            if let Some(ref p) = path {
                if !rex_block.is_empty() {
                    save_current_file(&rex_block, p);
                }
            }
            let reveal_path = path
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default();
            if let Some(view) = session_view(&session_id) {
                for b in window_blocks(&view, &window_id) {
                    if b.label == LABEL_SIDEBAR && b.placement == "placed" {
                        let _ = send_msg(
                            &pane_socket(&b.block_id),
                            &IpcMsg::Reveal {
                                path: reveal_path.clone(),
                            },
                        );
                    }
                }
            }
        });
    }

    fn open_settings_tab(&mut self) {
        self.settings = load_settings();
        if let Some(idx) = self.docs.iter().position(|d| d.mode == DocMode::Settings) {
            let item = UnifiedTab::Doc(self.docs[idx].id);
            if self.bot_tabs.contains(&item) {
                self.bot_active = Some(item);
                self.split_term_open = true;
                self.split_focus_term = true;
            } else {
                if !self.tab_order.contains(&item) {
                    self.tab_order.push(item);
                }
                self.top_active = Some(item);
                self.split_focus_term = false;
            }
            self.sync_active_doc();
            self.tab_follow_active = true;
            return;
        }
        let mut doc = Doc::new_settings();
        doc.id = self.next_doc_id;
        self.next_doc_id += 1;
        let item = UnifiedTab::Doc(doc.id);
        self.docs.push(doc);
        self.tab_order.push(item);
        self.top_active = Some(item);
        self.split_focus_term = false;
        self.sync_active_doc();
        self.tab_follow_active = true;
    }

    fn broadcast_settings_changed(&self, trusted_changed: bool) {
        if self.session_id.is_empty() || self.window_id.is_empty() {
            return;
        }
        let session_id = self.session_id.clone();
        let window_id = self.window_id.clone();
        let my_block = self.rex_block.clone();
        let root_str = self.root.display().to_string();
        thread::spawn(move || {
            if let Some(view) = session_view(&session_id) {
                for b in window_blocks(&view, &window_id) {
                    if b.block_id == my_block || b.placement != "placed" {
                        continue;
                    }
                    if b.label == LABEL_SIDEBAR || b.label == LABEL_EDITOR {
                        let _ = send_msg(&pane_socket(&b.block_id), &IpcMsg::SettingsChanged);
                        if trusted_changed {
                            let _ = send_msg(
                                &pane_socket(&b.block_id),
                                &IpcMsg::TrustWorkspace {
                                    path: root_str.clone(),
                                },
                            );
                        }
                    }
                }
            }
        });
    }

    fn toggle_setting_idx(&mut self, idx: usize) {
        self.settings_cursor = idx.min(SETTINGS_ITEM_COUNT - 1);
        let mut trust_changed = false;
        let label = match idx {
            0 => {
                self.settings.autosave = !self.settings.autosave;
                if self.settings.autosave { "Autosave ON" } else { "Autosave OFF" }
            }
            1 => {
                self.settings.soft_wrap = !self.settings.soft_wrap;
                if self.settings.soft_wrap { "Soft Word Wrap ON" } else { "Soft Word Wrap OFF" }
            }
            2 => {
                self.settings.scroll_beyond_last_line = !self.settings.scroll_beyond_last_line;
                if self.settings.scroll_beyond_last_line {
                    "Scroll Beyond Last Line ON"
                } else {
                    "Scroll Beyond Last Line OFF"
                }
            }
            3 => {
                self.settings.auto_close_pairs = !self.settings.auto_close_pairs;
                if self.settings.auto_close_pairs {
                    "Auto-Close Brackets & Quotes ON"
                } else {
                    "Auto-Close Brackets & Quotes OFF"
                }
            }
            4 => {
                self.settings.continue_comments = !self.settings.continue_comments;
                if self.settings.continue_comments {
                    "Continue Comments on Enter ON"
                } else {
                    "Continue Comments on Enter OFF"
                }
            }
            5 => {
                self.settings.align_multiline_comments = !self.settings.align_multiline_comments;
                if self.settings.align_multiline_comments {
                    "Align Multi-line Comments ON"
                } else {
                    "Align Multi-line Comments OFF"
                }
            }
            6 => {
                self.settings.subword_navigation = !self.settings.subword_navigation;
                if self.settings.subword_navigation {
                    "Subword (camelCase) Navigation ON"
                } else {
                    "Subword (camelCase) Navigation OFF"
                }
            }
            7 => {
                self.settings.macos_readline_keys = !self.settings.macos_readline_keys;
                if self.settings.macos_readline_keys {
                    "macOS / Rex Line Keys ON (Cmd+←/→ via Ctrl+A/E; Option+A selects all)"
                } else {
                    "macOS / Rex Line Keys OFF (Ctrl+A selects all)"
                }
            }
            8 => {
                self.settings.reuse_open_tab = !self.settings.reuse_open_tab;
                if self.settings.reuse_open_tab {
                    "Reuse Open Tab Across Panes ON (use ◫ ▾ Duplicate for split copies)"
                } else {
                    "Reuse Open Tab Across Panes OFF (always open in focused pane)"
                }
            }
            9 => {
                self.settings.follow_file = !self.settings.follow_file;
                if self.settings.follow_file {
                    "Follow Active File in Tree ON"
                } else {
                    "Follow Active File in Tree OFF"
                }
            }
            10 => {
                self.settings.show_ignored = !self.settings.show_ignored;
                if self.settings.show_ignored {
                    "Show Gitignored Files ON"
                } else {
                    "Show Gitignored Files OFF"
                }
            }
            11 => {
                trust_changed = true;
                if self.settings.is_workspace_trusted(&self.root) {
                    self.settings.untrust_workspace(&self.root);
                    "Workspace set to Restricted (LSP & Live Server paused)"
                } else {
                    self.settings.trust_workspace(&self.root);
                    let warm: Vec<(PathBuf, Lang)> = self
                        .docs
                        .iter()
                        .filter(|d| d.mode != DocMode::Settings)
                        .map(|d| (d.path.clone(), d.lang))
                        .collect();
                    for (p, lang) in warm {
                        self.queue_lint(&p, lang);
                        self.warm_lsp_for(&p);
                    }
                    "Workspace trusted · LSP & Live Server enabled"
                }
            }
            _ => return,
        };
        save_settings(&self.settings);
        self.broadcast_settings_changed(trust_changed);
        self.screen.invalidate();
        self.set_msg(label);
    }

    fn open_settings_json(&mut self) {
        let p = settings_path();
        if !p.exists() {
            save_settings(&self.settings);
        }
        self.open_file(&p, None, None, Some("edit"), None);
        if let Some(d) = self.cur_mut() {
            d.read_only = false;
        }
    }

    fn open_markdown_link(&mut self, doc_idx: usize, raw_target: &str, sz: TermSize) {
        self.open_markdown_link_opts(doc_idx, raw_target, sz, false);
    }

    fn open_markdown_link_opts(
        &mut self,
        doc_idx: usize,
        raw_target: &str,
        sz: TermSize,
        to_side: bool,
    ) {
        let target = raw_target.trim();
        if target.is_empty() {
            return;
        }
        // External URLs open in the client's browser via `rex open`, falling back cleanly
        // to clipboard + clickable OSC 8 link if Remote Control is off (never silently dropped).
        if target.starts_with("http://")
            || target.starts_with("https://")
            || target.starts_with("mailto:")
        {
            self.spawn_external_url_open(target.to_string());
            self.set_msg(format!("Opening {target}"));
            return;
        }

        // Same-document `#anchor` link
        if let Some(frag) = target.strip_prefix('#') {
            if to_side {
                if let Some((cur_path, ln, cl)) = self
                    .docs
                    .get(doc_idx)
                    .map(|d| (d.path.clone(), d.row + 1, d.col + 1))
                {
                    let back_payload = (!self.rex_block.is_empty()).then(|| BackSpotPayload {
                        block_id: self.rex_block.clone(),
                        path: cur_path.display().to_string(),
                        line: ln,
                        col: cl,
                    });
                    if self.open_in_side_pane(&cur_path, None, None, None, Some(frag), back_payload)
                    {
                        return;
                    }
                }
            }
            if self.scroll_to_md_anchor(doc_idx, frag, sz) {
                self.set_msg(format!("Jumped to #{frag}"));
            } else {
                self.set_msg(format!("Heading not found: #{frag}"));
            }
            return;
        }

        // Split `#fragment`, `?query`, and optional `:line[:col]`
        let (before_frag, frag_opt) = match target.split_once('#') {
            Some((a, b)) => (a, Some(b)),
            None => (target, None),
        };
        let path_part = before_frag.split('?').next().unwrap_or(before_frag);
        let decoded = percent_decode(path_part);
        let (clean_path, jump_line, jump_col) = split_path_line_col(&decoded);

        let cur_info = self
            .docs
            .get(doc_idx)
            .map(|d| (d.path.clone(), d.row + 1, d.col + 1));
        let base_dir = cur_info
            .as_ref()
            .and_then(|(p, _, _)| p.parent())
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| self.root.clone());

        let mut candidates: Vec<PathBuf> = Vec::new();
        if let Some(rel_root) = clean_path.strip_prefix('/') {
            candidates.push(self.root.join(rel_root));
            candidates.push(PathBuf::from(&clean_path));
        } else {
            candidates.push(base_dir.join(&clean_path));
            candidates.push(self.root.join(&clean_path));
        }
        // Also try `.md` fallback for extensionless note/wiki links
        let mut resolved: Option<PathBuf> = None;
        for cand in candidates {
            if cand.is_file() {
                resolved = Some(cand);
                break;
            }
            if cand.extension().is_none() {
                let with_md = cand.with_extension("md");
                if with_md.is_file() {
                    resolved = Some(with_md);
                    break;
                }
            }
        }

        let Some(dest) = resolved else {
            self.set_msg(format!("Link target not found: {target}"));
            return;
        };

        let back_payload = cur_info.as_ref().and_then(|(cur_path, ln, cl)| {
            (!self.rex_block.is_empty()).then(|| BackSpotPayload {
                block_id: self.rex_block.clone(),
                path: cur_path.display().to_string(),
                line: *ln,
                col: *cl,
            })
        });
        let clean_frag = frag_opt.filter(|f| !f.is_empty());
        if to_side {
            if self.open_in_side_pane(&dest, jump_line, jump_col, None, clean_frag, back_payload) {
                return;
            }
        } else if self.try_jump_in_sibling(
            &dest,
            jump_line,
            jump_col,
            None,
            clean_frag,
            back_payload,
        ) {
            return;
        }

        if let Some((cur_path, ln, cl)) = cur_info {
            self.back_stack.push(BackSpot {
                block_id: None,
                path: cur_path,
                line: ln,
                col: cl,
            });
            if self.back_stack.len() > 30 {
                self.back_stack.remove(0);
            }
        }

        self.open_file(&dest, jump_line, jump_col, None, None);
        if let Some(frag) = clean_frag {
            let new_idx = self.active;
            let _ = self.scroll_to_md_anchor(new_idx, frag, sz);
        }
    }

    fn scroll_to_md_anchor(&mut self, doc_idx: usize, anchor: &str, sz: TermSize) -> bool {
        let want = slugify_heading(&percent_decode(anchor));
        if want.is_empty() {
            return false;
        }
        let Some(doc) = self.docs.get_mut(doc_idx) else {
            return false;
        };
        if doc.mode == DocMode::Edit {
            // Find matching Markdown heading line (`# Heading`) directly in the source rope.
            let line_count = doc.line_count();
            for row in 0..line_count {
                let raw = doc.line_str(row);
                let trimmed = raw.trim_start();
                let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
                if hashes == 0 || hashes > 6 {
                    continue;
                }
                let rest = &trimmed[hashes..];
                if !rest.is_empty() && !rest.starts_with(' ') && !rest.starts_with('\t') {
                    continue;
                }
                let heading = rest.trim().trim_end_matches('#').trim();
                if slugify_heading(heading) == want {
                    doc.row = row;
                    doc.col = 0;
                    doc.anchor = None;
                    doc.follow_cursor = true;
                    doc.scroll_y = row.saturating_sub(4);
                    return true;
                }
            }
            return false;
        }
        let content_w = sz.cols.saturating_sub(8).clamp(28, 96);
        let lines = doc.ensure_md(content_w, &self.theme);
        // Find rendered line whose plain text matches the heading slug (best match: bold heading line)
        let mut fallback = None;
        for (idx, rl) in lines.iter().enumerate() {
            let txt: String = rl.segs.iter().map(|s| s.text.as_str()).collect();
            let slug = slugify_heading(&txt);
            if slug == want {
                let is_bold = rl.segs.iter().any(|s| s.style.bold);
                if is_bold {
                    // +1 accounts for the top breathing-room row in draw_markdown_body_at
                    doc.scroll_y = idx + 1;
                    doc.follow_cursor = false;
                    return true;
                }
                if fallback.is_none() {
                    fallback = Some(idx + 1);
                }
            }
        }
        if let Some(row) = fallback {
            doc.scroll_y = row;
            doc.follow_cursor = false;
            return true;
        }
        false
    }

    fn notify_sidebar_refresh(&self) {
        if self.session_id.is_empty() || self.window_id.is_empty() {
            return;
        }
        let session_id = self.session_id.clone();
        let window_id = self.window_id.clone();
        thread::spawn(move || {
            if let Some(view) = session_view(&session_id) {
                for b in window_blocks(&view, &window_id) {
                    if b.label == LABEL_SIDEBAR && b.placement == "placed" {
                        let _ = send_msg(&pane_socket(&b.block_id), &IpcMsg::Refresh);
                    }
                }
            }
        });
    }

    fn doc_idx_by_id(&self, id: u64) -> Option<usize> {
        self.docs.iter().position(|d| d.id == id)
    }

    fn doc_by_id(&self, id: u64) -> Option<&Doc> {
        self.docs.iter().find(|d| d.id == id)
    }

    fn top_doc_idx(&self) -> Option<usize> {
        match self.top_active {
            Some(UnifiedTab::Doc(id)) => self.doc_idx_by_id(id),
            _ => None,
        }
    }

    fn top_term_id(&self) -> Option<u64> {
        match self.top_active {
            Some(UnifiedTab::Term(id)) if self.terms.iter().any(|t| t.id == id) => Some(id),
            _ => None,
        }
    }

    fn bot_doc_idx(&self) -> Option<usize> {
        if !self.split_term_open {
            return None;
        }
        match self.bot_active {
            Some(UnifiedTab::Doc(id)) => self.doc_idx_by_id(id),
            _ => None,
        }
    }

    fn bot_term_id(&self) -> Option<u64> {
        if !self.split_term_open {
            return None;
        }
        match self.bot_active {
            Some(UnifiedTab::Term(id)) if self.terms.iter().any(|t| t.id == id) => Some(id),
            _ => None,
        }
    }

    fn focused_item(&self) -> Option<UnifiedTab> {
        if self.split_term_open && self.split_focus_term {
            self.bot_active.or(self.top_active)
        } else {
            self.top_active.or(self.bot_active)
        }
    }

    fn total_tab_count(&self) -> usize {
        self.tab_order.len() + self.bot_tabs.len()
    }

    fn tab_label(&self, item: UnifiedTab) -> String {
        match item {
            UnifiedTab::Doc(id) => self
                .doc_by_id(id)
                .and_then(|d| d.path.file_name())
                .and_then(|s| s.to_str())
                .unwrap_or("file")
                .to_string(),
            UnifiedTab::Term(id) => self
                .term_by_id(id)
                .map(|t| t.display_title())
                .unwrap_or_else(|| "term".to_string()),
        }
    }

    fn sync_active_doc(&mut self) {
        let target = if self.split_term_open && self.split_focus_term {
            self.bot_doc_idx().or_else(|| self.top_doc_idx())
        } else {
            self.top_doc_idx().or_else(|| self.bot_doc_idx())
        };
        if let Some(idx) = target {
            self.active = idx;
        } else if self.active >= self.docs.len() {
            self.active = self.docs.len().saturating_sub(1);
        }
    }

    fn ensure_valid_actives(&mut self) {
        if let Some(top) = self.top_active {
            if !self.tab_order.contains(&top) {
                self.top_active = self.tab_order.first().copied();
            }
        } else if !self.tab_order.is_empty() {
            self.top_active = self.tab_order.first().copied();
        }
        if self.bot_tabs.is_empty() {
            self.split_term_open = false;
            self.bot_active = None;
            self.split_focus_term = false;
        } else if let Some(bot) = self.bot_active {
            if !self.bot_tabs.contains(&bot) {
                self.bot_active = self.bot_tabs.first().copied();
            }
        } else {
            self.bot_active = self.bot_tabs.first().copied();
        }
        // Never leave the top bar empty while tabs sit in the bottom split
        if self.tab_order.is_empty() && !self.bot_tabs.is_empty() {
            let promoted_active = self.bot_active.or_else(|| self.bot_tabs.first().copied());
            let moved: Vec<UnifiedTab> = self.bot_tabs.drain(..).collect();
            self.tab_order.extend(moved);
            self.top_active = promoted_active;
            self.bot_active = None;
            self.split_term_open = false;
            self.split_focus_term = false;
        }
        self.tab_scroll = self.tab_scroll.min(self.tab_order.len().saturating_sub(1));
        self.sync_active_doc();
    }

    fn close_tab(&mut self, idx: usize) {
        self.close_tab_inner(idx, true);
    }

    fn close_doc_by_id(&mut self, doc_id: u64) {
        if let Some(idx) = self.doc_idx_by_id(doc_id) {
            self.close_tab_inner(idx, true);
        }
    }

    fn close_tab_inner(&mut self, idx: usize, record_closed: bool) {
        if idx >= self.docs.len() {
            return;
        }
        if self.docs[idx].dirty {
            let p = self.docs[idx].path.clone();
            if self.docs[idx].save(false).is_ok() {
                self.notify_siblings_saved(&p);
            }
        }
        let doc_id = self.docs[idx].id;
        let item = UnifiedTab::Doc(doc_id);
        let prev_top_idx = self.tab_order.iter().position(|t| *t == item);
        let prev_bot_idx = self.bot_tabs.iter().position(|t| *t == item);
        let doc = self.docs.remove(idx);
        self.tab_order.retain(|t| *t != item);
        self.bot_tabs.retain(|t| *t != item);
        self.last_docked.retain(|t| *t != item);
        if record_closed && doc.mode != DocMode::Settings {
            let fname = doc
                .path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("tab")
                .to_string();
            self.closed_tabs.retain(|t| t.path != doc.path);
            self.closed_tabs.push(ClosedTab {
                path: doc.path,
                row: doc.row,
                col: doc.col,
                scroll_y: doc.scroll_y,
                mode: doc.mode,
            });
            if self.closed_tabs.len() > 25 {
                self.closed_tabs.remove(0);
            }
            self.set_msg(format!(
                "Closed {fname} · click ↺ or press Ctrl+Shift+T to undo"
            ));
        }
        if self.top_active == Some(item) {
            self.top_active = prev_top_idx.and_then(|i| {
                if self.tab_order.is_empty() {
                    None
                } else {
                    Some(self.tab_order[i.saturating_sub(1).min(self.tab_order.len() - 1)])
                }
            });
        }
        if self.bot_active == Some(item) {
            self.bot_active = prev_bot_idx.and_then(|i| {
                if self.bot_tabs.is_empty() {
                    None
                } else {
                    Some(self.bot_tabs[i.saturating_sub(1).min(self.bot_tabs.len() - 1)])
                }
            });
        }
        self.ensure_valid_actives();
        self.tab_follow_active = true;
        self.sync_open_tabs_manifest();
        self.sync_term_sizes(self.last_sz);
        self.screen.invalidate();
        self.publish_active();
    }

    fn has_top_term(&self) -> bool {
        self.top_term_id().is_some()
    }

    fn split_layout(&self, sz: TermSize) -> Option<(usize, usize, usize)> {
        if !self.split_term_open || sz.rows < 8 || self.bot_tabs.is_empty() {
            return None;
        }
        self.bot_active?;
        let max_bh = sz.rows.saturating_sub(5).max(3);
        let bot_rows = ((sz.rows as f32) * self.split_term_frac)
            .round()
            .clamp(3.0, max_bh as f32) as usize;
        let divider_row = sz.rows.saturating_sub(bot_rows + 1);
        if divider_row < 3 {
            return None;
        }
        Some((divider_row, divider_row + 1, sz.rows - divider_row - 1))
    }

    fn editor_area_sz(&self, sz: TermSize) -> TermSize {
        if let Some((divider_row, _, _)) = self.split_layout(sz) {
            TermSize {
                rows: divider_row,
                ..sz
            }
        } else {
            sz
        }
    }

    fn focused_term_id(&self) -> Option<u64> {
        if self.split_term_open && self.split_focus_term {
            self.bot_term_id()
        } else {
            self.top_term_id()
        }
    }

    fn term_by_id(&self, id: u64) -> Option<&EmbeddedTerm> {
        self.terms.iter().find(|t| t.id == id)
    }

    fn term_by_id_mut(&mut self, id: u64) -> Option<&mut EmbeddedTerm> {
        self.terms.iter_mut().find(|t| t.id == id)
    }

    fn active_unified_index(&self) -> Option<usize> {
        if let Some(top) = self.top_active {
            if let Some(pos) = self.tab_order.iter().position(|t| *t == top) {
                return Some(pos);
            }
        }
        if !self.tab_order.is_empty() {
            return Some(0);
        }
        None
    }

    fn sync_term_sizes(&mut self, sz: TermSize) {
        self.last_sz = sz;
        let term_cols = sz.cols.saturating_sub(1).max(2);
        let ed_sz = self.editor_area_sz(sz);
        let top_rows = ed_sz.rows.saturating_sub(2).max(1);
        let bot_rows = self
            .split_layout(sz)
            .map(|(_, _, bh)| bh.max(1))
            .unwrap_or(top_rows);
        for tm in &mut self.terms {
            tm.vt.set_theme_colors(self.theme.fg, self.theme.bg);
            let in_bot = self.split_term_open && self.bot_tabs.contains(&UnifiedTab::Term(tm.id));
            let target_rows = if in_bot { bot_rows } else { top_rows };
            tm.resize(term_cols, target_rows);
        }
    }

    fn spawn_term_tab(&mut self, sz: TermSize) {
        self.spawn_term_tab_in(sz, false);
    }

    fn spawn_term_tab_in(&mut self, sz: TermSize, in_bottom_split: bool) {
        self.last_sz = sz;
        let id = self.next_term_id;
        self.next_term_id += 1;
        let term_cols = sz.cols.saturating_sub(1).max(2);
        let ed_sz = self.editor_area_sz(sz);
        let term_rows = if in_bottom_split {
            self.split_layout(sz)
                .map(|(_, _, th)| th.max(1))
                .unwrap_or_else(|| {
                    (((sz.rows as f32) * self.split_term_frac).round() as usize).max(3)
                })
        } else {
            ed_sz.rows.saturating_sub(2).max(1)
        };
        match EmbeddedTerm::spawn_with_rex(
            id,
            &self.root,
            term_cols,
            term_rows,
            self.theme.fg,
            self.theme.bg,
            self.term_out_tx.clone(),
            Arc::clone(&self.wake_fd),
            &self.session_id,
            &self.window_id,
        ) {
            Ok(tm) => {
                self.terms.push(tm);
                let item = UnifiedTab::Term(id);
                if in_bottom_split && !self.tab_order.is_empty() {
                    self.bot_tabs.push(item);
                    self.bot_active = Some(item);
                    self.split_term_open = true;
                    self.split_focus_term = true;
                } else {
                    self.tab_order.push(item);
                    self.top_active = Some(item);
                    self.split_focus_term = false;
                }
                self.hunk_peek = None;
                self.info_peek = None;
                self.find_bar = None;
                self.tab_follow_active = true;
                self.ensure_valid_actives();
                self.sync_term_sizes(sz);
                self.screen.invalidate();
            }
            Err(e) => {
                self.set_msg(format!("Could not start terminal: {e}"));
            }
        }
    }

    fn select_top_doc(&mut self, doc_id: u64) {
        let item = UnifiedTab::Doc(doc_id);
        if self.doc_idx_by_id(doc_id).is_none() {
            return;
        }
        if !self.tab_order.contains(&item) {
            self.promote_tab_top(item, self.last_sz);
            return;
        }
        self.top_active = Some(item);
        self.split_focus_term = false;
        self.tab_follow_active = true;
        self.hunk_peek = None;
        self.info_peek = None;
        self.sync_active_doc();
        self.publish_active();
    }

    fn select_term_tab(&mut self, id: u64) {
        if !self.terms.iter().any(|t| t.id == id) {
            return;
        }
        let item = UnifiedTab::Term(id);
        if self.bot_tabs.contains(&item) {
            self.promote_tab_top(item, self.last_sz);
            return;
        }
        if !self.tab_order.contains(&item) {
            self.tab_order.push(item);
        }
        self.top_active = Some(item);
        self.split_focus_term = false;
        self.hunk_peek = None;
        self.info_peek = None;
        self.find_bar = None;
        self.tab_follow_active = true;
        self.sync_active_doc();
        self.sync_term_sizes(self.last_sz);
        self.screen.invalidate();
    }

    fn select_split_tab(&mut self, item: UnifiedTab) {
        if !self.bot_tabs.contains(&item) {
            return;
        }
        self.split_term_open = true;
        self.bot_active = Some(item);
        self.split_focus_term = true;
        self.hunk_peek = None;
        self.info_peek = None;
        self.sync_active_doc();
        self.sync_term_sizes(self.last_sz);
        self.screen.invalidate();
    }

    fn dock_tab_bottom(&mut self, item: UnifiedTab, sz: TermSize) {
        if self.bot_tabs.contains(&item) {
            self.split_term_open = true;
            self.bot_active = Some(item);
            self.split_focus_term = true;
            self.sync_active_doc();
            self.sync_term_sizes(sz);
            self.screen.invalidate();
            return;
        }
        if self.tab_order.len() <= 1 && self.bot_tabs.is_empty() {
            self.set_msg("Open another file or terminal first to split top & bottom");
            return;
        }
        let prev_top_idx = self.tab_order.iter().position(|t| *t == item);
        self.tab_order.retain(|t| *t != item);
        if self.top_active == Some(item) {
            self.top_active = prev_top_idx.and_then(|i| {
                if self.tab_order.is_empty() {
                    None
                } else {
                    Some(self.tab_order[i.saturating_sub(1).min(self.tab_order.len() - 1)])
                }
            });
        }
        self.bot_tabs.push(item);
        self.bot_active = Some(item);
        self.split_term_open = true;
        self.split_focus_term = true;
        self.ensure_valid_actives();
        self.sync_term_sizes(sz);
        self.screen.invalidate();
    }

    fn promote_tab_top(&mut self, item: UnifiedTab, sz: TermSize) {
        let prev_bot_idx = self.bot_tabs.iter().position(|t| *t == item);
        self.bot_tabs.retain(|t| *t != item);
        if self.bot_active == Some(item) {
            self.bot_active = prev_bot_idx.and_then(|i| {
                if self.bot_tabs.is_empty() {
                    None
                } else {
                    Some(self.bot_tabs[i.saturating_sub(1).min(self.bot_tabs.len() - 1)])
                }
            });
        }
        if !self.tab_order.contains(&item) {
            self.tab_order.push(item);
        }
        self.top_active = Some(item);
        self.split_focus_term = false;
        self.ensure_valid_actives();
        self.tab_follow_active = true;
        self.sync_term_sizes(sz);
        self.screen.invalidate();
        self.publish_active();
    }

    fn reorder_tab(&mut self, bar: DragSourceBar, item: UnifiedTab, target_idx: usize) {
        let list = match bar {
            DragSourceBar::Top => &mut self.tab_order,
            DragSourceBar::Bottom => &mut self.bot_tabs,
        };
        let Some(cur_idx) = list.iter().position(|t| *t == item) else {
            return;
        };
        let clamped = target_idx.min(list.len().saturating_sub(1));
        if cur_idx != clamped {
            let moved = list.remove(cur_idx);
            list.insert(clamped, moved);
        }
    }

    fn close_term_tab(&mut self, id: u64) {
        let item = UnifiedTab::Term(id);
        let prev_top_idx = self.tab_order.iter().position(|t| *t == item);
        let prev_bot_idx = self.bot_tabs.iter().position(|t| *t == item);
        self.terms.retain(|t| t.id != id);
        self.tab_order.retain(|t| *t != item);
        self.bot_tabs.retain(|t| *t != item);
        self.last_docked.retain(|t| *t != item);
        if self.top_active == Some(item) {
            self.top_active = prev_top_idx.and_then(|i| {
                if self.tab_order.is_empty() {
                    None
                } else {
                    Some(self.tab_order[i.saturating_sub(1).min(self.tab_order.len() - 1)])
                }
            });
        }
        if self.bot_active == Some(item) {
            self.bot_active = prev_bot_idx.and_then(|i| {
                if self.bot_tabs.is_empty() {
                    None
                } else {
                    Some(self.bot_tabs[i.saturating_sub(1).min(self.bot_tabs.len() - 1)])
                }
            });
        }
        self.ensure_valid_actives();
        self.tab_follow_active = true;
        self.sync_open_tabs_manifest();
        self.sync_term_sizes(self.last_sz);
        self.screen.invalidate();
    }

    fn close_unified_tab(&mut self, item: UnifiedTab) {
        match item {
            UnifiedTab::Doc(id) => self.close_doc_by_id(id),
            UnifiedTab::Term(id) => self.close_term_tab(id),
        }
    }

    /// Collapse the bottom split by merging all docked tabs back into Row 0 (zero hidden
    /// files or background terminals!) while remembering their IDs in `last_docked` so
    /// tapping `⬓` again snaps still-open tabs right back into the bottom split.
    fn collapse_split(&mut self, sz: TermSize) {
        if !self.split_term_open {
            return;
        }
        self.last_docked = self.bot_tabs.clone();
        let moved: Vec<UnifiedTab> = self.bot_tabs.drain(..).collect();
        for item in moved {
            if !self.tab_order.contains(&item) {
                self.tab_order.push(item);
            }
        }
        self.split_term_open = false;
        self.bot_active = None;
        self.split_focus_term = false;
        self.ensure_valid_actives();
        self.tab_follow_active = true;
        self.sync_term_sizes(sz);
        self.screen.invalidate();
    }

    fn toggle_split_term(&mut self, sz: TermSize) {
        self.last_sz = sz;
        if self.split_term_open {
            self.collapse_split(sz);
            return;
        }
        // Soft memory: if any previously-docked tabs are still open in Row 0, snap them back down!
        let mut to_dock: Vec<UnifiedTab> = self
            .last_docked
            .iter()
            .copied()
            .filter(|item| self.tab_order.contains(item))
            .collect();
        // Don't strip Row 0 completely empty when restoring soft memory
        if !to_dock.is_empty() && to_dock.len() >= self.tab_order.len() {
            if self.tab_order.len() > 1 {
                to_dock.truncate(self.tab_order.len() - 1);
            } else {
                to_dock.clear();
            }
        }
        if !to_dock.is_empty() {
            for item in to_dock {
                self.tab_order.retain(|t| *t != item);
                if self.top_active == Some(item) {
                    self.top_active = None;
                }
                self.bot_tabs.push(item);
            }
            self.bot_active = self.bot_tabs.last().copied();
            self.split_term_open = true;
            self.split_focus_term = true;
            self.ensure_valid_actives();
            self.sync_term_sizes(sz);
            self.screen.invalidate();
            return;
        }
        // Otherwise dock an existing terminal tab from Row 0 if another tab can remain on top
        let existing_term = if self.tab_order.len() > 1 {
            self.top_term_id()
                .map(UnifiedTab::Term)
                .or_else(|| {
                    self.tab_order
                        .iter()
                        .rev()
                        .copied()
                        .find(|t| matches!(t, UnifiedTab::Term(_)))
                })
        } else {
            None
        };
        if let Some(titem) = existing_term {
            self.dock_tab_bottom(titem, sz);
        } else {
            self.spawn_term_tab_in(sz, true);
        }
    }

    fn cycle_unified_tab(&mut self, delta: isize) {
        if self.split_term_open && self.split_focus_term && !self.bot_tabs.is_empty() {
            let len = self.bot_tabs.len();
            let cur = self
                .bot_active
                .and_then(|b| self.bot_tabs.iter().position(|t| *t == b))
                .unwrap_or(0);
            let next = ((cur as isize + delta).rem_euclid(len as isize)) as usize;
            let item = self.bot_tabs[next];
            self.select_split_tab(item);
            return;
        }
        if self.tab_order.is_empty() {
            return;
        }
        let len = self.tab_order.len();
        let cur = self.active_unified_index().unwrap_or(0);
        let next = ((cur as isize + delta).rem_euclid(len as isize)) as usize;
        match self.tab_order[next] {
            UnifiedTab::Doc(id) => self.select_top_doc(id),
            UnifiedTab::Term(tid) => self.select_term_tab(tid),
        }
    }

    fn reopen_closed_tab(&mut self) {
        while let Some(tab) = self.closed_tabs.pop() {
            if !tab.path.is_file() {
                continue;
            }
            let mode_str = match tab.mode {
                DocMode::Edit => Some("edit"),
                DocMode::Diff => Some("diff"),
                DocMode::MarkdownPreview => Some("preview"),
                _ => None,
            };
            self.open_file(
                &tab.path,
                Some(tab.row + 1),
                Some(tab.col + 1),
                mode_str,
                None,
            );
            if let Some(doc) = self.cur_mut() {
                doc.scroll_y = tab.scroll_y.min(doc.line_count().saturating_sub(1));
                doc.follow_cursor = true;
            }
            let fname = tab
                .path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("tab");
            self.set_msg(format!("Reopened {fname}"));
            return;
        }
        self.set_msg("No recently closed tabs");
    }

    /// Extract one tab or all tabs (docs + live PTY FDs) for cross-pane transfer.
    fn extract_items_for_transfer(
        &mut self,
        items: &[UnifiedTab],
    ) -> (Vec<TransferDocPayload>, Vec<TransferTermPayload>, Vec<OwnedFd>) {
        let mut docs_out = Vec::new();
        let mut terms_out = Vec::new();
        let mut fds_out = Vec::new();

        for &item in items {
            match item {
                UnifiedTab::Doc(id) => {
                    if let Some(idx) = self.doc_idx_by_id(id) {
                        let doc = self.docs.remove(idx);
                        docs_out.push(doc.to_transfer_payload());
                    }
                    self.tab_order.retain(|t| *t != item);
                    self.bot_tabs.retain(|t| *t != item);
                    self.last_docked.retain(|t| *t != item);
                }
                UnifiedTab::Term(id) => {
                    if let Some(pos) = self.terms.iter().position(|t| t.id == id) {
                        let mut tm = self.terms.remove(pos);
                        if let Some(TransferredTerm {
                            label,
                            child_pid,
                            snapshot,
                            master_fd,
                        }) = tm.take_for_transfer()
                        {
                            terms_out.push(TransferTermPayload {
                                label,
                                child_pid,
                                snapshot,
                            });
                            fds_out.push(master_fd);
                        }
                    }
                    self.tab_order.retain(|t| *t != item);
                    self.bot_tabs.retain(|t| *t != item);
                    self.last_docked.retain(|t| *t != item);
                }
            }
        }
        self.ensure_valid_actives();
        self.sync_term_sizes(self.last_sz);
        self.screen.invalidate();
        (docs_out, terms_out, fds_out)
    }

    /// Import transferred docs and live PTY terminals into `TopTabs` or `BottomSplit`.
    fn import_transferred_items(
        &mut self,
        zone: DropZone,
        docs: Vec<TransferDocPayload>,
        terms: Vec<TransferTermPayload>,
        mut fds: Vec<OwnedFd>,
        prepend_top: bool,
        sz: TermSize,
    ) -> Vec<UnifiedTab> {
        let mut added: Vec<UnifiedTab> = Vec::new();
        let term_cols = sz.cols.saturating_sub(1).max(2);
        let ed_sz = self.editor_area_sz(sz);
        let target_rows = match zone {
            DropZone::BottomSplit => self
                .split_layout(sz)
                .map(|(_, _, bh)| bh.max(1))
                .unwrap_or_else(|| {
                    (((sz.rows as f32) * self.split_term_frac).round() as usize).max(3)
                }),
            DropZone::TopTabs => ed_sz.rows.saturating_sub(2).max(1),
        };

        for dp in docs {
            let canon = fs::canonicalize(&dp.path).unwrap_or_else(|_| PathBuf::from(&dp.path));
            let item = if let Some(existing_idx) = self.docs.iter().position(|d| d.path == canon) {
                let existing = &mut self.docs[existing_idx];
                if dp.dirty {
                    existing.rope = Rope::from_str(&dp.text);
                    existing.dirty = true;
                    existing.syn_cache.clear();
                    existing.syn_states.clear();
                    existing.md_cache = None;
                }
                existing.row = dp.row.min(existing.line_count().saturating_sub(1));
                existing.col = dp.col.min(existing.line_len_chars(existing.row));
                existing.scroll_y = dp.scroll_y;
                existing.scroll_x = dp.scroll_x;
                UnifiedTab::Doc(existing.id)
            } else {
                let mut doc = Doc::from_transfer_payload(dp, &self.root);
                let doc_id = self.next_doc_id;
                self.next_doc_id += 1;
                doc.id = doc_id;
                let lang = doc.lang;
                let p = doc.path.clone();
                let base = doc.diff_base.clone();
                let want_diff = doc.mode == DocMode::Diff;
                self.docs.push(doc);
                self.queue_git(&p, base, want_diff);
                self.queue_lint(&p, lang);
                self.warm_lsp_for(&p);
                UnifiedTab::Doc(doc_id)
            };
            added.push(item);
        }

        for (i, tp) in terms.into_iter().enumerate() {
            if i >= fds.len() {
                break;
            }
            let fd = fds.remove(0);
            let tid = self.next_term_id;
            self.next_term_id += 1;
            if let Ok(tm) = EmbeddedTerm::from_transferred(
                tid,
                fd,
                tp.label,
                tp.child_pid,
                tp.snapshot,
                term_cols,
                target_rows,
                self.theme.fg,
                self.theme.bg,
                self.term_out_tx.clone(),
                Arc::clone(&self.wake_fd),
            ) {
                self.terms.push(tm);
                added.push(UnifiedTab::Term(tid));
            }
        }

        if added.is_empty() {
            return added;
        }

        match zone {
            DropZone::TopTabs => {
                if prepend_top {
                    let mut new_order = Vec::with_capacity(added.len() + self.tab_order.len());
                    for &item in &added {
                        self.bot_tabs.retain(|t| *t != item);
                        self.tab_order.retain(|t| *t != item);
                        new_order.push(item);
                    }
                    new_order.extend(self.tab_order.drain(..));
                    self.tab_order = new_order;
                } else {
                    for &item in &added {
                        self.bot_tabs.retain(|t| *t != item);
                        if !self.tab_order.contains(&item) {
                            self.tab_order.push(item);
                        }
                    }
                }
                self.top_active = added.last().copied();
                self.split_focus_term = false;
            }
            DropZone::BottomSplit => {
                for &item in &added {
                    self.tab_order.retain(|t| *t != item);
                    if self.top_active == Some(item) {
                        self.top_active = None;
                    }
                    if !self.bot_tabs.contains(&item) {
                        self.bot_tabs.push(item);
                    }
                }
                self.split_term_open = true;
                self.bot_active = added.last().copied();
                self.split_focus_term = true;
            }
        }
        self.ensure_valid_actives();
        self.sync_term_sizes(sz);
        self.screen.invalidate();
        self.publish_active();
        added
    }

    fn all_items_ordered(&self) -> Vec<UnifiedTab> {
        let mut all = self.tab_order.clone();
        for &item in &self.bot_tabs {
            if !all.contains(&item) {
                all.push(item);
            }
        }
        all
    }

    fn pop_out_item(&mut self, item: UnifiedTab, direction: &str, side: &str) {
        self.pop_out_items(&[item], direction, side);
    }

    fn pop_out_items(&mut self, items: &[UnifiedTab], direction: &str, side: &str) {
        if items.is_empty() {
            return;
        }
        if items.len() >= self.total_tab_count() {
            self.set_msg("Keep at least one tab in this pane before splitting out");
            return;
        }
        if self.session_id.is_empty() || self.rex_block.is_empty() {
            if items.len() == 1 {
                if let UnifiedTab::Doc(id) = items[0] {
                    if let Some(idx) = self.doc_idx_by_id(id) {
                        let doc = &mut self.docs[idx];
                        if doc.dirty {
                            let _ = doc.save(false);
                        }
                        let spec = format!("{}:{}:{}", doc.path.display(), doc.row + 1, doc.col + 1);
                        self.close_tab_inner(idx, false);
                        self.spawn_cli(&["split", &spec]);
                    }
                }
            }
            return;
        }
        let bin = std::env::current_exe()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| "rexbench".into());
        let cmd = vec![bin, "_editor".into(), self.root.display().to_string()];
        let mut env = vec![
            ("PATH", std::env::var("PATH").unwrap_or_default()),
            ("REXBENCH_ROOT", self.root.display().to_string()),
        ];
        if let Ok(rb) = std::env::var("REXBENCH_REX_BIN") {
            if !rb.is_empty() {
                env.push(("REXBENCH_REX_BIN", rb));
            }
        }
        if let Ok(st) = std::env::var("REXBENCH_STATE") {
            if !st.is_empty() {
                env.push(("REXBENCH_STATE", st));
            }
        }
        let Some(new_blk) = new_split(
            &self.session_id,
            &self.rex_block,
            direction,
            side,
            0.50,
            LABEL_EDITOR,
            &self.root,
            &env,
            Some(&cmd),
            true,
        ) else {
            self.set_msg("Could not create split pane in Rex");
            return;
        };

        let (docs, terms, fds) = self.extract_items_for_transfer(items);
        let src_blk = self.rex_block.clone();
        let win_id = self.window_id.clone();
        thread::spawn(move || {
            let raw_fds: Vec<libc::c_int> = fds.iter().map(|f| f.as_raw_fd()).collect();
            let msg = IpcMsg::TransferTabs {
                source_block: src_blk,
                zone: DropZone::TopTabs,
                docs,
                terms,
                focus: true,
                close_source: false,
            };
            let _ = send_msg_with_fds_wait(
                &pane_socket(&new_blk),
                &msg,
                &raw_fds,
                Duration::from_secs(4),
            );
            drop(fds);
            if !win_id.is_empty() {
                save_focused_editor(&win_id, &new_blk);
            }
            focus_block(&new_blk);
        });
    }

    fn spawn_empty_split(&mut self, direction: &str, side: &str) {
        if self.session_id.is_empty() || self.rex_block.is_empty() {
            self.spawn_cli(&["split"]);
            return;
        }
        let bin = std::env::current_exe()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| "rexbench".into());
        let cmd = vec![bin, "_editor".into(), self.root.display().to_string()];
        let mut env = vec![
            ("PATH", std::env::var("PATH").unwrap_or_default()),
            ("REXBENCH_ROOT", self.root.display().to_string()),
        ];
        if let Ok(rb) = std::env::var("REXBENCH_REX_BIN") {
            if !rb.is_empty() {
                env.push(("REXBENCH_REX_BIN", rb));
            }
        }
        if let Ok(st) = std::env::var("REXBENCH_STATE") {
            if !st.is_empty() {
                env.push(("REXBENCH_STATE", st));
            }
        }
        if let Some(new_blk) = new_split(
            &self.session_id,
            &self.rex_block,
            direction,
            side,
            0.50,
            LABEL_EDITOR,
            &self.root,
            &env,
            Some(&cmd),
            true,
        ) {
            if !self.window_id.is_empty() {
                save_focused_editor(&self.window_id, &new_blk);
            }
            focus_block(&new_blk);
        } else {
            self.set_msg("Could not create split pane in Rex");
        }
    }

    fn enter_move_mode(
        &mut self,
        origin: MoveBarOrigin,
        prefer_all: bool,
        single_override: Option<UnifiedTab>,
    ) {
        if origin == MoveBarOrigin::Bottom && self.bot_tabs.is_empty() {
            return;
        }
        let siblings = if !self.session_id.is_empty() && !self.window_id.is_empty() {
            sibling_editors(&self.session_id, &self.window_id, &self.rex_block)
        } else {
            Vec::new()
        };
        let is_empty = self.total_tab_count() == 0;
        let single_item = if is_empty {
            None
        } else {
            single_override.or_else(|| match origin {
                MoveBarOrigin::Bottom => self.bot_active.or_else(|| self.bot_tabs.first().copied()),
                MoveBarOrigin::Top => self.top_active.or_else(|| self.focused_item()),
            })
        };
        let all_tabs = if is_empty {
            !siblings.is_empty()
        } else {
            match origin {
                MoveBarOrigin::Bottom => prefer_all && self.bot_tabs.len() > 1,
                MoveBarOrigin::Top => prefer_all && !siblings.is_empty(),
            }
        };
        self.outgoing_move = Some(OutgoingMove {
            origin,
            all_tabs,
            single_item,
            siblings,
            expires_at: Instant::now() + Duration::from_secs(20),
        });
        self.broadcast_move_offer();
        self.screen.invalidate();
    }

    fn outgoing_move_items(&self, om: &OutgoingMove) -> Vec<UnifiedTab> {
        if om.all_tabs {
            match om.origin {
                MoveBarOrigin::Bottom => self.bot_tabs.clone(),
                MoveBarOrigin::Top => self.all_items_ordered(),
            }
        } else {
            om.single_item.into_iter().collect()
        }
    }

    fn broadcast_move_offer(&self) {
        let Some(ref om) = self.outgoing_move else {
            return;
        };
        if om.siblings.is_empty() {
            return;
        }
        let items = self.outgoing_move_items(om);
        let single_label = om
            .single_item
            .map(|it| self.tab_label(it))
            .unwrap_or_else(|| "tab".to_string());
        let term_count = items
            .iter()
            .filter(|t| matches!(t, UnifiedTab::Term(_)))
            .count();
        let whole_pane = om.origin == MoveBarOrigin::Top && om.all_tabs;
        let msg = IpcMsg::MoveOffer {
            source_block: self.rex_block.clone(),
            tab_count: items.len(),
            single_label,
            all_tabs: om.all_tabs,
            whole_pane,
            term_count,
        };
        let sibs = om.siblings.clone();
        thread::spawn(move || {
            for s in sibs {
                let _ = send_msg(&pane_socket(&s), &msg);
            }
        });
    }

    fn cancel_move_mode(&mut self, broadcast: bool) {
        if let Some(om) = self.outgoing_move.take() {
            if broadcast && !om.siblings.is_empty() {
                let msg = IpcMsg::MoveCancel {
                    source_block: self.rex_block.clone(),
                };
                thread::spawn(move || {
                    for s in om.siblings {
                        let _ = send_msg(&pane_socket(&s), &msg);
                    }
                });
            }
            self.screen.invalidate();
        }
        if let Some(inc) = self.incoming_offer.take() {
            if broadcast {
                let msg = IpcMsg::MoveCancel {
                    source_block: inc.source_block.clone(),
                };
                let src = inc.source_block;
                thread::spawn(move || {
                    let _ = send_msg(&pane_socket(&src), &msg);
                });
            }
            self.screen.invalidate();
        }
    }

    fn handle_move_accept(&mut self, target_block: String, zone: DropZone) {
        let Some(om) = self.outgoing_move.take() else {
            return;
        };
        let items = self.outgoing_move_items(&om);
        // Clear drop overlays on any other siblings
        let other_sibs: Vec<String> = om
            .siblings
            .into_iter()
            .filter(|s| s != &target_block)
            .collect();
        if !other_sibs.is_empty() {
            let cancel = IpcMsg::MoveCancel {
                source_block: self.rex_block.clone(),
            };
            thread::spawn(move || {
                for s in other_sibs {
                    let _ = send_msg(&pane_socket(&s), &cancel);
                }
            });
        }

        if items.is_empty() {
            return;
        }
        let close_source = (om.origin == MoveBarOrigin::Top && om.all_tabs)
            || items.len() >= self.total_tab_count();
        let (docs, terms, fds) = self.extract_items_for_transfer(&items);
        let raw_fds: Vec<libc::c_int> = fds.iter().map(|f| f.as_raw_fd()).collect();
        let msg = IpcMsg::TransferTabs {
            source_block: self.rex_block.clone(),
            zone,
            docs,
            terms,
            focus: true,
            close_source,
        };
        let ok = send_msg_with_fds(&pane_socket(&target_block), &msg, &raw_fds);
        drop(fds);
        if ok && close_source {
            self.should_quit = true;
        } else if !ok {
            self.set_msg("Could not reach target pane");
        }
    }

    fn accept_incoming_drop(&mut self, zone: DropZone) {
        let Some(offer) = self.incoming_offer.take() else {
            return;
        };
        self.screen.invalidate();

        // Clear overlays on any other sibling panes
        if !self.session_id.is_empty() && !self.window_id.is_empty() {
            let other_sibs: Vec<String> =
                sibling_editors(&self.session_id, &self.window_id, &self.rex_block)
                    .into_iter()
                    .filter(|s| s != &offer.source_block)
                    .collect();
            if !other_sibs.is_empty() {
                let cancel = IpcMsg::MoveCancel {
                    source_block: offer.source_block.clone(),
                };
                thread::spawn(move || {
                    for s in other_sibs {
                        let _ = send_msg(&pane_socket(&s), &cancel);
                    }
                });
            }
        }

        // Smart Survivor: when merging ALL tabs from a pane that owns MORE live terminals
        // than this pane (e.g. files on left + bash terminals on right), flip the transfer
        // under the hood so the terminal-owning pane survives and `$REX_BLOCK` stays live!
        let smart_survivor = offer.whole_pane
            && offer.term_count > self.terms.len()
            && self.live_server.is_none();
        if smart_survivor {
            let active_top_doc = self.top_doc_idx();
            let active_top_term = self
                .top_term_id()
                .and_then(|tid| self.terms.iter().position(|t| t.id == tid));
            let all = self.all_items_ordered();
            let (docs, terms, fds) = self.extract_items_for_transfer(&all);
            let raw_fds: Vec<libc::c_int> = fds.iter().map(|f| f.as_raw_fd()).collect();
            let msg = IpcMsg::SmartMergeFromTarget {
                target_block: self.rex_block.clone(),
                zone,
                docs,
                terms,
                active_doc_idx: active_top_doc,
                active_term_idx: active_top_term,
            };
            let ok = send_msg_with_fds(&pane_socket(&offer.source_block), &msg, &raw_fds);
            drop(fds);
            if ok {
                // Keep this block alive briefly until the surviving source finishes any
                // 3-pane `rex swap` and replies with `IpcMsg::ClosePane` (or closes this block).
                self.set_msg("Merging pane…");
            } else {
                self.set_msg("Could not complete smart merge");
            }
            return;
        }

        let accept = IpcMsg::MoveAccept {
            target_block: self.rex_block.clone(),
            zone,
        };
        let src = offer.source_block;
        thread::spawn(move || {
            let _ = send_msg(&pane_socket(&src), &accept);
        });
    }

    fn handle_smart_merge_from_target(
        &mut self,
        target_block: String,
        zone: DropZone,
        docs: Vec<TransferDocPayload>,
        terms: Vec<TransferTermPayload>,
        fds: Vec<OwnedFd>,
        active_doc_idx: Option<usize>,
        active_term_idx: Option<usize>,
        sz: TermSize,
    ) {
        // Cancel our outgoing move state
        if let Some(om) = self.outgoing_move.take() {
            let cancel = IpcMsg::MoveCancel {
                source_block: self.rex_block.clone(),
            };
            for s in om.siblings {
                if s != target_block {
                    let _ = send_msg(&pane_socket(&s), &cancel);
                }
            }
        }

        // Preserve our own live terminals/tabs in the requested zone before importing target's tabs!
        let own_items = self.all_items_ordered();
        let own_active = self.focused_item().or_else(|| own_items.last().copied());
        let imported = match zone {
            DropZone::BottomSplit => {
                // Our own tabs (the live terminals!) become the bottom split; target's files go on top!
                self.tab_order.clear();
                self.bot_tabs = own_items;
                self.bot_active = own_active;
                self.split_term_open = !self.bot_tabs.is_empty();
                let added = self.import_transferred_items(
                    DropZone::TopTabs,
                    docs,
                    terms,
                    fds,
                    true,
                    sz,
                );
                // Restore target's active top tab cleanly
                let preferred_top = active_doc_idx
                    .and_then(|i| added.iter().filter(|t| matches!(t, UnifiedTab::Doc(_))).nth(i))
                    .or_else(|| {
                        active_term_idx.and_then(|i| {
                            added
                                .iter()
                                .filter(|t| matches!(t, UnifiedTab::Term(_)))
                                .nth(i)
                        })
                    })
                    .copied()
                    .or_else(|| added.last().copied());
                if let Some(top) = preferred_top {
                    self.top_active = Some(top);
                }
                self.split_focus_term = true;
                added
            }
            DropZone::TopTabs => {
                // Target's tabs go ahead of our own tabs in Row 0
                let added = self.import_transferred_items(
                    DropZone::TopTabs,
                    docs,
                    terms,
                    fds,
                    true,
                    sz,
                );
                if let Some(own) = own_active {
                    self.top_active = Some(own);
                }
                added
            }
        };
        let _ = imported;
        self.ensure_valid_actives();
        self.sync_term_sizes(sz);
        self.screen.invalidate();

        // If we aren't direct siblings of `target_block` (e.g. 3+ editor panes), swap into
        // `target_block`'s exact slot before closing it so the merged pane lands right where
        // the user tapped!
        let sid = self.session_id.clone();
        let wid = self.window_id.clone();
        let me = self.rex_block.clone();
        if !sid.is_empty() && !wid.is_empty() && !me.is_empty() && !target_block.is_empty() {
            thread::spawn(move || {
                if let Some(view) = session_view(&sid) {
                    if !are_direct_siblings(&view, &wid, &me, &target_block) {
                        let _ = swap_blocks(&sid, &me, &target_block);
                    }
                }
                let _ = send_msg(&pane_socket(&target_block), &IpcMsg::ClosePane);
                thread::sleep(Duration::from_millis(80));
                if !is_inplace_editor(&target_block) {
                    close_block(&target_block);
                }
                save_focused_editor(&wid, &me);
                focus_block(&me);
            });
        }
    }

    fn handle_drop_pane_move(&mut self, dir: &str) {
        let Some(offer) = self.incoming_offer.take() else {
            return;
        };
        let sid = self.session_id.clone();
        let me = self.rex_block.clone();
        let src = offer.source_block.clone();
        let dir = dir.to_string();
        // Cancel overlay on source & all siblings
        if !sid.is_empty() && !self.window_id.is_empty() {
            let sibs = sibling_editors(&sid, &self.window_id, &me);
            let cancel = IpcMsg::MoveCancel {
                source_block: src.clone(),
            };
            thread::spawn(move || {
                for s in sibs {
                    let _ = send_msg(&pane_socket(&s), &cancel);
                }
                if dir == "swap" {
                    let _ = swap_blocks(&sid, &src, &me);
                } else {
                    let ratio = if dir == "below" { Some(35) } else { Some(50) };
                    let _ = move_block(&sid, &src, &dir, &me, ratio);
                }
                focus_block(&src);
            });
        }
        self.screen.invalidate();
    }

    fn intra_drop_hint(&self, sz: TermSize) -> Option<IntraDropHint> {
        let drag = self.tab_drag.as_ref()?;
        if !drag.active {
            return None;
        }
        let split_info = self.split_layout(sz);
        let div_row = split_info.map(|(d, _, _)| d);
        match drag.source_bar {
            DragSourceBar::Top => {
                if drag.cur_row == 0 {
                    return None;
                }
                if self.total_tab_count() > 1 && drag.cur_col < 6 {
                    return Some(IntraDropHint::SplitLeft);
                }
                if self.total_tab_count() > 1 && drag.cur_col + 6 >= sz.cols {
                    return Some(IntraDropHint::SplitRight);
                }
                let dock_threshold = div_row.unwrap_or_else(|| (sz.rows * 55 / 100).max(3));
                if drag.cur_row >= dock_threshold {
                    return Some(IntraDropHint::DockBottom);
                }
                None
            }
            DragSourceBar::Bottom => {
                let drow = div_row.unwrap_or(sz.rows / 2);
                if drag.cur_row == drow {
                    return None;
                }
                if self.total_tab_count() > 1 && drag.cur_col < 6 {
                    return Some(IntraDropHint::SplitLeft);
                }
                if self.total_tab_count() > 1 && drag.cur_col + 6 >= sz.cols {
                    return Some(IntraDropHint::SplitRight);
                }
                if drag.cur_row <= (drow / 2).max(2) {
                    return Some(IntraDropHint::PromoteTop);
                }
                None
            }
        }
    }

    fn pop_out_current(&mut self) {
        self.split_menu_open = false;
        let Some(item) = self.focused_item() else {
            self.set_msg("No open tab to pop out");
            return;
        };
        self.pop_out_item(item, "horizontal", "after");
    }

    fn duplicate_doc_to_split(&mut self, doc_idx: usize, direction: &str, side: &str) {
        self.split_menu_open = false;
        let Some(doc) = self.docs.get_mut(doc_idx) else {
            self.set_msg("No file tab to duplicate");
            return;
        };
        if doc.mode == DocMode::Settings {
            self.set_msg("Settings tab cannot be duplicated");
            return;
        }
        // Flush clean save first when autosave is ON so both copies start in sync with disk.
        if self.settings.autosave && doc.dirty && !doc.read_only && !doc.disk_conflict {
            let _ = doc.save(false);
        }
        let payload = doc.to_transfer_payload();
        let spec = format!("{}:{}:{}", doc.path.display(), doc.row + 1, doc.col + 1);
        if self.session_id.is_empty() || self.rex_block.is_empty() {
            self.spawn_cli(&["split", &spec]);
            return;
        }
        let bin = std::env::current_exe()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| "rexbench".into());
        let cmd = vec![bin, "_editor".into(), self.root.display().to_string()];
        let mut env = vec![
            ("PATH", std::env::var("PATH").unwrap_or_default()),
            ("REXBENCH_ROOT", self.root.display().to_string()),
        ];
        if let Ok(rb) = std::env::var("REXBENCH_REX_BIN") {
            if !rb.is_empty() {
                env.push(("REXBENCH_REX_BIN", rb));
            }
        }
        if let Ok(st) = std::env::var("REXBENCH_STATE") {
            if !st.is_empty() {
                env.push(("REXBENCH_STATE", st));
            }
        }
        let Some(new_blk) = new_split(
            &self.session_id,
            &self.rex_block,
            direction,
            side,
            0.50,
            LABEL_EDITOR,
            &self.root,
            &env,
            Some(&cmd),
            true,
        ) else {
            self.set_msg("Could not create split pane in Rex");
            return;
        };

        let src_blk = self.rex_block.clone();
        let win_id = self.window_id.clone();
        thread::spawn(move || {
            let msg = IpcMsg::TransferTabs {
                source_block: src_blk,
                zone: DropZone::TopTabs,
                docs: vec![payload],
                terms: Vec::new(),
                focus: true,
                close_source: false,
            };
            let _ = send_msg_with_fds_wait(
                &pane_socket(&new_blk),
                &msg,
                &[],
                Duration::from_secs(4),
            );
            if !win_id.is_empty() {
                save_focused_editor(&win_id, &new_blk);
            }
            focus_block(&new_blk);
        });
    }

    fn duplicate_current_to_split(&mut self, direction: &str, side: &str) {
        if self.cur().is_none() {
            self.set_msg("No file tab to duplicate");
            return;
        }
        let idx = self.active;
        self.duplicate_doc_to_split(idx, direction, side);
    }

    fn goto_definition(&mut self) {
        self.goto_definition_opts(false);
    }

    fn goto_definition_opts(&mut self, to_side: bool) {
        if !self.is_trusted() {
            self.set_msg("Restricted Mode · click [ Trust ] (top right) to enable LSP Go-to-Definition");
            return;
        }
        let Some(doc) = self.cur() else {
            return;
        };
        let path = doc.path.clone();
        let line0 = doc.row;
        let col0 = doc.col;
        let line_text = doc.line_str(line0);
        let text = doc.rope.to_string();
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let lang_id = match ext.as_str() {
            "py" | "pyi" => "python",
            "rs" => "rust",
            "go" => "go",
            "ts" | "tsx" => "typescript",
            "js" | "jsx" => "javascript",
            "c" | "h" => "c",
            "cc" | "cpp" | "hpp" => "cpp",
            "lua" => "lua",
            _ => &ext,
        };

        // Ensure background LSP is warming up for this language
        self.warm_lsp_for(&path);

        // 1. Try semantic LSP if already warm and running
        let mut loc = None;
        let mut via_lsp = false;
        if let Some(client) = self.lsp_clients.get_mut(&ext) {
            client.sync_doc(&path, lang_id, &text);
            if let Some(found) = client.goto_definition(&path, line0, col0) {
                loc = Some(found);
                via_lsp = true;
            }
        }

        // 2. Instant project-wide symbol-definition fallback (while LSP warms up or when no LSP installed)
        if loc.is_none() {
            if let Some(word) = word_at_col(&line_text, col0) {
                loc = find_symbol_definition(&self.root, &path, line0, &word);
            }
        }

        if let Some(target) = loc {
            let back_payload = (!self.rex_block.is_empty()).then(|| BackSpotPayload {
                block_id: self.rex_block.clone(),
                path: path.display().to_string(),
                line: line0 + 1,
                col: col0 + 1,
            });
            if to_side {
                if self.open_in_side_pane(
                    &target.path,
                    Some(target.line),
                    Some(target.col),
                    Some("edit"),
                    None,
                    back_payload,
                ) {
                    return;
                }
            } else if self.try_jump_in_sibling(
                &target.path,
                Some(target.line),
                Some(target.col),
                Some("edit"),
                None,
                back_payload,
            ) {
                return;
            }
            self.back_stack.push(BackSpot {
                block_id: None,
                path: path.clone(),
                line: line0 + 1,
                col: col0 + 1,
            });
            if self.back_stack.len() > 100 {
                self.back_stack.remove(0);
            }
            self.open_file(&target.path, Some(target.line), Some(target.col), Some("edit"), None);
            self.set_msg(if via_lsp {
                "Jumped via LSP · click ◀ Back (top right) or press Ctrl+B to return"
            } else {
                "Jumped to definition · click ◀ Back (top right) or press Ctrl+B to return"
            });
        } else if self.lsp_starting.contains(&ext) {
            self.set_msg("LSP is still indexing — try again in a second");
        } else {
            self.set_msg("No definition found under cursor");
        }
    }

    fn go_back(&mut self) {
        let Some(spot) = self.back_stack.pop() else {
            self.set_msg("Nothing to go back to");
            return;
        };
        if let Some(orig_blk) = spot.block_id.as_deref() {
            if !orig_blk.is_empty() && orig_blk != self.rex_block {
                let msg = IpcMsg::Open {
                    path: spot.path.display().to_string(),
                    line: Some(spot.line),
                    col: Some(spot.col),
                    mode: None,
                    diff_base: None,
                    anchor: None,
                    back_spot: None,
                    focus: true,
                };
                if send_msg(&pane_socket(orig_blk), &msg) {
                    if !self.window_id.is_empty() {
                        save_focused_editor(&self.window_id, orig_blk);
                    }
                    let blk = orig_blk.to_string();
                    thread::spawn(move || focus_block(&blk));
                    return;
                }
            }
        }
        self.open_file(&spot.path, Some(spot.line), Some(spot.col), None, None);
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

    fn open_find_bar(&mut self, show_replace: bool) {
        let sel = self
            .cur()
            .and_then(|d| d.selected_text())
            .filter(|s| !s.is_empty() && !s.contains('\n') && s.len() <= 120);
        if let Some(ref mut fb) = self.find_bar {
            if let Some(s) = sel {
                fb.query = LineInput::new(s);
            }
            if show_replace {
                fb.show_replace = true;
                fb.focus_replace = !fb.query.is_empty();
            } else {
                fb.focus_replace = false;
            }
        } else {
            let query = LineInput::new(sel.unwrap_or_default());
            let focus_replace = show_replace && !query.is_empty();
            self.find_bar = Some(FindBar {
                query,
                replace: LineInput::default(),
                show_replace,
                focus_replace,
                case_sensitive: false,
                find_x0: 7,
                repl_x0: 7,
                dragging: false,
            });
        }
    }

    fn count_find_matches_cached(&mut self, q: &str, case_sensitive: bool) -> (usize, usize) {
        if q.is_empty() {
            return (0, 0);
        }
        let Some(doc) = self.cur() else {
            return (0, 0);
        };
        if let Some((ref cp, crev, ref cq, ccs, crow, ccol, ccur, ctot)) = self.find_count_cache {
            if cp == &doc.path
                && crev == doc.edit_rev
                && cq == q
                && ccs == case_sensitive
                && crow == doc.row
                && ccol == doc.col
            {
                return (ccur, ctot);
            }
        }
        let res = self.count_find_matches(q, case_sensitive);
        if let Some(doc) = self.cur() {
            self.find_count_cache = Some((
                doc.path.clone(),
                doc.edit_rev,
                q.to_string(),
                case_sensitive,
                doc.row,
                doc.col,
                res.0,
                res.1,
            ));
        }
        res
    }

    fn count_find_matches(&self, q: &str, case_sensitive: bool) -> (usize, usize) {
        if q.is_empty() {
            return (0, 0);
        }
        let Some(doc) = self.cur() else {
            return (0, 0);
        };
        let needle = if case_sensitive {
            q.to_string()
        } else {
            q.to_ascii_lowercase()
        };
        let mut total = 0usize;
        let mut cur_idx = 0usize;
        for r in 0..doc.line_count().min(10_000) {
            let raw = doc.line_str(r);
            let hay = if case_sensitive {
                raw
            } else {
                raw.to_ascii_lowercase()
            };
            let mut start = 0usize;
            while let Some(pos) = hay[start..].find(needle.as_str()) {
                let b = start + pos;
                let c = hay[..b].chars().count();
                total += 1;
                if r == doc.row && c == doc.col {
                    cur_idx = total;
                }
                start = b + needle.len().max(1);
            }
        }
        (cur_idx, total)
    }

    fn find_next(&mut self, forward: bool) {
        let Some((q, case_sensitive)) = self
            .find_bar
            .as_ref()
            .filter(|fb| !fb.query.is_empty())
            .map(|fb| (fb.query.text.clone(), fb.case_sensitive))
        else {
            return;
        };
        let needle = if case_sensitive {
            q.clone()
        } else {
            q.to_ascii_lowercase()
        };
        let Some(doc) = self.cur_mut() else {
            return;
        };
        let total = doc.line_count();
        for step in 0..=total {
            let r = if forward {
                (doc.row + step) % total
            } else {
                (doc.row + total - (step % total)) % total
            };
            let raw = doc.line_str(r);
            let hay = if case_sensitive {
                raw
            } else {
                raw.to_ascii_lowercase()
            };
            if forward {
                let search_from = if step == 0 { doc.col + 1 } else { 0 };
                let byte_from: usize = hay.chars().take(search_from).map(|c| c.len_utf8()).sum();
                if byte_from <= hay.len() {
                    if let Some(rel) = hay[byte_from..].find(&needle) {
                        let match_byte = byte_from + rel;
                        let match_col = hay[..match_byte].chars().count();
                        doc.row = r;
                        doc.col = match_col;
                        doc.anchor = Some((r, match_col + q.chars().count()));
                        doc.follow_cursor = true;
                        return;
                    }
                }
            } else {
                let limit_chars = if step == 0 { doc.col } else { usize::MAX };
                let byte_end: usize = hay.chars().take(limit_chars).map(|c| c.len_utf8()).sum();
                if let Some(match_byte) = hay[..byte_end].rfind(&needle) {
                    let match_col = hay[..match_byte].chars().count();
                    doc.row = r;
                    doc.col = match_col;
                    doc.anchor = Some((r, match_col + q.chars().count()));
                    doc.follow_cursor = true;
                    return;
                }
            }
        }
        self.set_msg(format!("No match for '{q}'"));
    }

    fn replace_current_match(&mut self) {
        let Some((q, repl, case_sensitive)) = self
            .find_bar
            .as_ref()
            .filter(|fb| !fb.query.is_empty())
            .map(|fb| (fb.query.text.clone(), fb.replace.text.clone(), fb.case_sensitive))
        else {
            return;
        };
        let mut replaced = false;
        if let Some(doc) = self.cur_mut() {
            if doc.mode == DocMode::Edit {
                let sel_matches = doc.selected_text().is_some_and(|s| {
                    if case_sensitive {
                        s == q
                    } else {
                        s.to_ascii_lowercase() == q.to_ascii_lowercase()
                    }
                });
                if sel_matches {
                    doc.insert_str(&repl);
                    replaced = true;
                }
            }
        }
        if !replaced {
            self.find_next(true);
            return;
        }
        self.find_next(true);
    }

    fn replace_all_current(&mut self) {
        let Some((q, repl, case_sensitive)) = self
            .find_bar
            .as_ref()
            .filter(|fb| !fb.query.is_empty())
            .map(|fb| (fb.query.text.clone(), fb.replace.text.clone(), fb.case_sensitive))
        else {
            return;
        };
        let n = if let Some(doc) = self.cur_mut() {
            if doc.mode == DocMode::Edit {
                doc.replace_all_matches(&q, &repl, case_sensitive)
            } else {
                0
            }
        } else {
            0
        };
        if n > 0 {
            self.set_msg(format!("Replaced {n} occurrence{}", if n == 1 { "" } else { "s" }));
        } else {
            self.set_msg(format!("No match for '{q}'"));
        }
    }

    fn open_hunk_peek(&mut self, line_idx: usize) -> bool {
        let Some(doc) = self.cur() else {
            return false;
        };
        let Some(ref head) = doc.head_text else {
            return false;
        };
        let cur_text = doc.rope.to_string();
        let Some(hunk) = hunk_at_line(head, &cur_text, line_idx) else {
            return false;
        };
        let base_label = doc
            .diff_base
            .clone()
            .unwrap_or_else(|| "HEAD".to_string());
        let doc_path = doc.path.clone();
        self.info_peek = None;
        self.hunk_peek = Some(HunkPeek {
            doc_path,
            base_label,
            hunk,
        });
        true
    }

    fn jump_hunk(&mut self, forward: bool) {
        let Some(doc) = self.cur() else {
            return;
        };
        if doc.mode == DocMode::Diff {
            let mut hunk_rows: Vec<usize> = doc
                .diff_lines
                .iter()
                .enumerate()
                .filter(|(_, l)| l.starts_with("@@ "))
                .map(|(i, _)| i)
                .collect();
            if hunk_rows.is_empty() {
                self.set_msg("No diff hunks in this view");
                return;
            }
            let cur_y = doc.scroll_y;
            let idx = if forward {
                hunk_rows
                    .iter()
                    .position(|&r| r > cur_y)
                    .unwrap_or(0)
            } else {
                hunk_rows
                    .iter()
                    .rposition(|&r| r < cur_y)
                    .unwrap_or(hunk_rows.len() - 1)
            };
            let target = hunk_rows.swap_remove(idx);
            let total = hunk_rows.len() + 1;
            if let Some(d) = self.cur_mut() {
                d.scroll_y = target;
            }
            self.set_msg(format!("Diff hunk {}/{total}", idx + 1));
            return;
        }
        let Some(ref head) = doc.head_text else {
            self.set_msg("No git changes in this file");
            return;
        };
        let cur_text = doc.rope.to_string();
        let hunks = list_hunks(head, &cur_text);
        if hunks.is_empty() {
            self.hunk_peek = None;
            self.set_msg("No git changes in this file");
            return;
        }
        let cur_row = doc.row;
        let hunk_line = |h: &DiffHunk| -> usize {
            if h.new_start == h.new_end {
                h.new_start.saturating_sub(1)
            } else {
                h.new_start
            }
        };
        let idx = if forward {
            hunks
                .iter()
                .position(|h| hunk_line(h) > cur_row)
                .unwrap_or(0)
        } else {
            hunks
                .iter()
                .rposition(|h| hunk_line(h) < cur_row)
                .unwrap_or(hunks.len() - 1)
        };
        let total = hunks.len();
        let chosen = hunks[idx].clone();
        let target_line = hunk_line(&chosen);
        let base_label = doc
            .diff_base
            .clone()
            .unwrap_or_else(|| "HEAD".to_string());
        let doc_path = doc.path.clone();
        let peek_was_open = self.hunk_peek.is_some();
        if let Some(d) = self.cur_mut() {
            let max_r = d.line_count().saturating_sub(1);
            d.move_to(target_line.min(max_r), 0, false);
        }
        if peek_was_open {
            self.info_peek = None;
            self.hunk_peek = Some(HunkPeek {
                doc_path,
                base_label: base_label.clone(),
                hunk: chosen,
            });
        }
        self.set_msg(format!("Change {}/{total} (vs {base_label})", idx + 1));
    }

    fn open_diag_peek_for_line(&mut self, line0: usize) -> bool {
        let Some(doc) = self.cur() else {
            return false;
        };
        let matching: Vec<&Diagnostic> = doc.diagnostics.iter().filter(|d| d.line == line0).collect();
        if matching.is_empty() {
            return false;
        }
        let is_error = matching.iter().any(|d| d.is_error);
        let total = doc.diagnostics.len();
        let first_idx = doc
            .diagnostics
            .iter()
            .position(|d| d.line == line0)
            .unwrap_or(0);
        let lines: Vec<String> = matching
            .iter()
            .map(|d| {
                let tag = if d.is_error { "Error" } else { "Warn" };
                format!("[{tag}] {}", d.message)
            })
            .collect();
        let doc_path = doc.path.clone();
        self.hunk_peek = None;
        self.info_peek = Some(InfoPeek {
            doc_path,
            title: format!("Diagnostic {}/{total} · Ln {}", first_idx + 1, line0 + 1),
            is_error,
            has_diags: true,
            lines,
        });
        true
    }

    fn jump_diagnostic(&mut self, forward: bool) {
        let Some(doc) = self.cur() else {
            return;
        };
        if doc.diagnostics.is_empty() {
            self.set_msg("No diagnostics in this file");
            return;
        }
        let mut diag_lines: Vec<usize> = doc.diagnostics.iter().map(|d| d.line).collect();
        diag_lines.sort_unstable();
        diag_lines.dedup();
        let cur_row = doc.row;
        let idx = if forward {
            diag_lines
                .iter()
                .position(|&l| l > cur_row)
                .unwrap_or(0)
        } else {
            diag_lines
                .iter()
                .rposition(|&l| l < cur_row)
                .unwrap_or(diag_lines.len() - 1)
        };
        let target = diag_lines[idx];
        if let Some(d) = self.cur_mut() {
            let max_r = d.line_count().saturating_sub(1);
            d.move_to(target.min(max_r), 0, false);
        }
        self.open_diag_peek_for_line(target);
    }

    fn inspect_info(&mut self, line_override: Option<usize>) {
        let Some(doc) = self.cur() else {
            return;
        };
        let path = doc.path.clone();
        let line0 = line_override.unwrap_or(doc.row);
        let col0 = if line_override.is_some() { 0 } else { doc.col };
        let line_text = doc.line_str(line0);
        let text = doc.rope.to_string();
        let has_diags = !doc.diagnostics.is_empty();
        let mut lines: Vec<String> = Vec::new();
        let mut is_error = false;
        for d in doc.diagnostics.iter().filter(|d| d.line == line0) {
            if d.is_error {
                is_error = true;
            }
            let tag = if d.is_error { "Error" } else { "Warn" };
            lines.push(format!("[{tag}] {}", d.message));
        }
        let diag_count = lines.len();

        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let lang_id = match ext.as_str() {
            "py" | "pyi" => "python",
            "rs" => "rust",
            "go" => "go",
            "ts" | "tsx" => "typescript",
            "js" | "jsx" => "javascript",
            "c" | "h" => "c",
            "cc" | "cpp" | "hpp" => "cpp",
            "lua" => "lua",
            _ => &ext,
        };

        let mut title = String::new();
        if self.is_trusted() && line_override.is_none() {
            self.warm_lsp_for(&path);
            if let Some(client) = self.lsp_clients.get_mut(&ext) {
                client.sync_doc(&path, lang_id, &text);
                if let Some(hover_txt) = client.hover(&path, line0, col0) {
                    if !lines.is_empty() {
                        lines.push("───".to_string());
                    }
                    for l in hover_txt.lines().take(12) {
                        lines.push(l.to_string());
                    }
                    title = format!("LSP Hover ({}) · Ln {}", client.label, line0 + 1);
                }
            }
        }

        if lines.is_empty() {
            if let Some(word) = word_at_col(&line_text, col0) {
                if let Some(loc) = find_symbol_definition(&self.root, &path, line0, &word) {
                    let rel = loc
                        .path
                        .strip_prefix(&self.root)
                        .unwrap_or(&loc.path)
                        .display()
                        .to_string();
                    let snippet = fs::read_to_string(&loc.path)
                        .ok()
                        .and_then(|s| s.lines().nth(loc.line.saturating_sub(1)).map(|l| l.trim().to_string()))
                        .unwrap_or_default();
                    title = format!("Symbol `{word}` · {rel}:{}", loc.line);
                    if !snippet.is_empty() {
                        lines.push(snippet);
                    }
                    lines.push("Press F12 or Cmd/Ctrl+Click to jump to definition".to_string());
                }
            }
        } else if title.is_empty() {
            title = format!(
                "{} Diagnostic{} · Ln {}",
                diag_count,
                if diag_count == 1 { "" } else { "s" },
                line0 + 1
            );
        }

        if lines.is_empty() {
            if has_diags {
                self.jump_diagnostic(true);
            } else {
                self.set_msg("No hover info or diagnostics at cursor");
            }
            return;
        }

        self.hunk_peek = None;
        self.info_peek = Some(InfoPeek {
            doc_path: path,
            title,
            is_error,
            has_diags,
            lines,
        });
    }

    fn revert_peeked_hunk(&mut self) {
        let Some(peek) = self.hunk_peek.take() else {
            return;
        };
        if let Some(doc) = self.cur_mut() {
            if doc.path == peek.doc_path && doc.mode == DocMode::Edit {
                doc.revert_hunk(&peek.hunk);
                if let Some(ref head) = doc.head_text {
                    doc.gutter_marks = compute_gutter_marks(head, &doc.rope.to_string());
                    doc.gutter_dirty = false;
                }
                self.set_msg("Reverted hunk (Cmd+Z to undo)");
            }
        }
    }

    fn ensure_live_server(&mut self) -> bool {
        if !self.is_trusted() {
            self.set_msg(
                "Restricted Mode · click [ Trust ] (top right) before starting Live Server",
            );
            return false;
        }
        // Flush active dirty doc before opening so browser sees the latest edits right away.
        if let Some(doc) = self.cur_mut() {
            if doc.dirty && !doc.read_only && !doc.disk_conflict {
                let _ = doc.save(false);
            }
        }
        if self.live_server.is_none() {
            match LiveServer::start(&self.root) {
                Ok(srv) => self.live_server = Some(srv),
                Err(e) => {
                    self.set_msg(format!("Live Server failed to start: {e}"));
                    return false;
                }
            }
        }
        true
    }

    fn spawn_browser_open(&mut self, url: String) {
        self.live_url = Some(url.clone());
        let sid = self.session_id.clone();
        let wid = self.window_id.clone();
        let blk = self.rex_block.clone();
        let tx = self.live_open_tx.clone();
        let wake_fd = Arc::clone(&self.wake_fd);
        let open_target = url;
        thread::spawn(move || {
            let res = open_url(&open_target, Some(&sid), Some(&wid), Some(&blk));
            let _ = tx.send((open_target, true, res));
            unsafe {
                let b = 1u8;
                libc::write(wake_fd.as_raw_fd(), &b as *const u8 as *const libc::c_void, 1);
            }
        });
        // Keep the status-bar link pill steady in place (zero toast swap jitter).
        self.status_msg = None;
    }

    fn spawn_external_url_open(&mut self, url: String) {
        let sid = self.session_id.clone();
        let wid = self.window_id.clone();
        let blk = self.rex_block.clone();
        let tx = self.live_open_tx.clone();
        let wake_fd = Arc::clone(&self.wake_fd);
        thread::spawn(move || {
            let res = open_url(
                &url,
                (!sid.is_empty()).then_some(sid.as_str()),
                (!wid.is_empty()).then_some(wid.as_str()),
                (!blk.is_empty()).then_some(blk.as_str()),
            );
            let _ = tx.send((url, false, res));
            unsafe {
                let b = 1u8;
                libc::write(wake_fd.as_raw_fd(), &b as *const u8 as *const libc::c_void, 1);
            }
        });
    }

    fn start_or_open_live_server(&mut self, override_path: Option<&Path>) {
        // When invoked on a Diff view without an explicit file override, open the browser Diff viewer!
        if override_path.is_none() && self.cur().is_some_and(|d| d.mode == DocMode::Diff) {
            self.open_diff_in_browser(None, None, true);
            return;
        }
        if !self.ensure_live_server() {
            return;
        }
        let Some(ref srv) = self.live_server else {
            return;
        };
        let target_path = override_path.map(PathBuf::from).or_else(|| {
            self.cur()
                .filter(|d| !d.external && LiveServer::is_previewable(&d.path))
                .map(|d| d.path.clone())
        });
        let url = target_path
            .as_deref()
            .and_then(|p| srv.url_for_preview(p))
            .unwrap_or_else(|| srv.root_url());
        self.spawn_browser_open(url);
    }

    fn open_diff_in_browser(
        &mut self,
        explicit_file: Option<&str>,
        explicit_base: Option<&str>,
        use_active_doc_if_none: bool,
    ) {
        if !self.ensure_live_server() {
            return;
        }
        let active_rel_base = if explicit_file.is_none() && use_active_doc_if_none {
            self.cur().and_then(|d| {
                if d.external {
                    return None;
                }
                let rel = d
                    .path
                    .strip_prefix(&self.root)
                    .ok()?
                    .to_string_lossy()
                    .replace('\\', "/");
                Some((rel, d.diff_base.clone()))
            })
        } else {
            None
        };
        let file_arg = explicit_file
            .map(String::from)
            .or_else(|| active_rel_base.as_ref().map(|(r, _)| r.clone()));
        let base_arg = explicit_base
            .map(String::from)
            .or_else(|| active_rel_base.and_then(|(_, b)| b));
        let Some(ref srv) = self.live_server else {
            return;
        };
        let url = srv.url_for_diff(file_arg.as_deref(), base_arg.as_deref());
        self.spawn_browser_open(url);
    }

    fn stop_live_server(&mut self) {
        self.live_url = None;
        self.live_remote_control_off = false;
        if self.live_server.take().is_some() {
            self.set_msg("Live Server stopped");
        } else {
            self.set_msg("Live Server is not running");
        }
    }

    fn bottom_bar_rows(&self) -> usize {
        if self.find_bar.as_ref().is_some_and(|fb| fb.show_replace) {
            2
        } else {
            1
        }
    }

    fn total_bottom_rows(&self, _sz: TermSize) -> usize {
        self.bottom_bar_rows()
    }

    fn peek_rows(&self, sz: TermSize) -> usize {
        let max_peek = sz.rows.saturating_sub(self.total_bottom_rows(sz) + 5).min(8);
        if let Some(ref peek) = self.hunk_peek {
            if self.cur().map(|d| &d.path) == Some(&peek.doc_path) {
                let content_lines = (peek.hunk.old_lines.len() + peek.hunk.new_lines.len()).max(1);
                return (1 + content_lines).min(max_peek);
            }
        }
        if let Some(ref info) = self.info_peek {
            if self.cur().map(|d| &d.path) == Some(&info.doc_path) {
                let content_lines = info.lines.len().max(1);
                return (1 + content_lines).min(max_peek);
            }
        }
        0
    }

    fn gutter_width(doc: &Doc) -> usize {
        let digits = doc.line_count().to_string().len().max(3);
        digits + 3 // " 123▌ "
    }

    fn hscroll_layout(&self, sz: TermSize) -> Option<(usize, usize, usize, usize, usize, usize)> {
        if sz.rows < 4 || sz.cols < 12 || self.peek_rows(sz) > 0 {
            return None;
        }
        let doc = self.top_doc_idx().and_then(|i| self.docs.get(i))?;
        if (doc.mode == DocMode::Edit && self.settings.soft_wrap)
            || (doc.mode != DocMode::Edit && doc.mode != DocMode::Diff)
        {
            return None;
        }
        let gw = if doc.mode == DocMode::Edit {
            Self::gutter_width(doc)
        } else {
            1
        };
        let text_w = sz.cols.saturating_sub(gw + 1).max(1);
        let content_w = doc.content_max_width();
        let max_x = content_w.saturating_sub(text_w.saturating_sub(4).max(1));
        if max_x == 0 && doc.scroll_x == 0 {
            return None;
        }
        let bbar = self.total_bottom_rows(sz);
        if sz.rows <= 2 + bbar {
            return None;
        }
        let hrow = sz.rows - bbar - 1;
        let left_x = gw.min(sz.cols.saturating_sub(2));
        let right_x = sz.cols.saturating_sub(1);
        let (track_x0, track_x1) = if right_x >= left_x + 6 {
            (left_x + 1, right_x - 1)
        } else {
            (left_x, right_x)
        };
        Some((hrow, left_x, track_x0, track_x1, text_w, max_x.max(doc.scroll_x)))
    }

    fn body_height(&self, sz: TermSize) -> usize {
        let bbar = self.total_bottom_rows(sz);
        let peek = self.peek_rows(sz);
        let h_extra = if self.hscroll_layout(sz).is_some() { 1 } else { 0 };
        sz.rows.saturating_sub(1 + bbar + peek + h_extra)
    }

    fn max_scroll_x(&self, sz: TermSize) -> usize {
        let Some(doc) = self.cur() else {
            return 0;
        };
        if (doc.mode == DocMode::Edit && self.settings.soft_wrap)
            || (doc.mode != DocMode::Edit && doc.mode != DocMode::Diff)
        {
            return 0;
        }
        let gw = if doc.mode == DocMode::Edit {
            Self::gutter_width(doc)
        } else {
            1
        };
        let text_w = sz.cols.saturating_sub(gw + 1).max(1);
        doc.content_max_width().saturating_sub(text_w.saturating_sub(4).max(1))
    }

    fn draw_agent_menu_bar(&mut self, row_idx: usize, cols: usize, t: &Theme) -> String {
        let mut rb = RowBuf::new(row_idx + 1, cols, t.fg, t.bar_bg);
        let Some(bid) = self.agent_menu_block.clone() else {
            return rb.finish(t.bar_bg);
        };
        let info = self
            .ext_terms
            .iter()
            .find(|e| e.block_id == bid)
            .cloned();
        let (name, placement) = match info {
            Some(e) => (e.name, e.placement),
            None => {
                self.agent_menu_block = None;
                return rb.finish(t.bar_bg);
            }
        };
        let head = format!(" ▸ {} ", truncate(&name, 12));
        rb.push(&head, Style::new().fg(t.accent).bg(t.bar_bg).bold());
        if cols >= 68 {
            let state_tag = format!("({placement}) ");
            rb.push(&state_tag, Style::new().fg(t.dim_fg).bg(t.bar_bg));
        }

        let actions: [(&str, &str, &str, bool); 4] = [
            (" Float ", " Float ", "float", placement == "floating"),
            (" Minimize ", " Min ", "minimize", placement == "minimized"),
            (" Dock Right ", " Right ", "dock-right", placement == "docked"),
            (" Dock Below ", " Below ", "dock-below", false),
        ];
        let cancel_lbl = " × ";
        let cancel_w = str_width(cancel_lbl) + 1;
        for (long_lbl, short_lbl, act, is_cur) in actions {
            let lbl = if cols >= 64 { long_lbl } else { short_lbl };
            if rb.used + str_width(lbl) + 1 + cancel_w > cols {
                break;
            }
            let x0 = rb.used;
            let st = if is_cur {
                Style::new().fg(t.accent_fg).bg(t.pill_active_bg).bold()
            } else {
                Style::new().fg(t.fg).bg(t.pill_bg)
            };
            rb.push(lbl, st);
            self.hits.push(HitBox {
                row: row_idx,
                x0,
                x1: rb.used,
                action: TabHit::AgentAction(bid.clone(), act),
            });
            rb.push(" ", Style::new().bg(t.bar_bg));
        }
        if cols > rb.used + cancel_w {
            rb.push_spaces(cols - rb.used - cancel_w, t.bar_bg);
        }
        if rb.used + str_width(cancel_lbl) <= cols {
            let cx0 = rb.used;
            rb.push(cancel_lbl, Style::new().fg(t.muted_fg).bg(t.pill_bg));
            self.hits.push(HitBox {
                row: row_idx,
                x0: cx0,
                x1: rb.used,
                action: TabHit::AgentMenuCancel,
            });
            rb.push(" ", Style::new().bg(t.bar_bg));
        }
        rb.finish(t.bar_bg)
    }

    fn draw_split_menu_bar(&mut self, row_idx: usize, cols: usize, t: &Theme) -> String {
        let mut rb = RowBuf::new(row_idx + 1, cols, t.fg, t.bar_bg);
        rb.push(" ◫ ", Style::new().fg(t.accent).bg(t.bar_bg).bold());
        let fname = self
            .cur()
            .filter(|d| d.mode != DocMode::Settings)
            .and_then(|d| d.path.file_name())
            .and_then(|s| s.to_str())
            .map(|s| truncate(s, 18));
        if let Some(ref f) = fname {
            if cols >= 64 {
                rb.push(&format!("{f} "), Style::new().fg(t.heading_fg).bg(t.bar_bg).bold());
            }
        } else {
            rb.push("Split ", Style::new().fg(t.heading_fg).bg(t.bar_bg).bold());
        }

        let dup_r = if cols >= 58 { " ⧉ Duplicate → " } else { " ⧉ → " };
        let dup_b = if cols >= 72 { " ⧉ Duplicate ↓ " } else { " ⧉ ↓ " };
        let move_r = if cols >= 62 { " ◫ Move → " } else { " → " };
        let new_sp = if cols >= 76 { " + New Split " } else { " + Split " };

        let mut actions: Vec<(&str, TabHit, bool)> = Vec::new();
        if fname.is_some() {
            actions.push((dup_r, TabHit::DuplicateSplitRight, true));
            actions.push((dup_b, TabHit::DuplicateSplitBelow, false));
        }
        if self.total_tab_count() > 1 {
            actions.push((move_r, TabHit::PopOut, false));
        }
        actions.push((new_sp, TabHit::NewEmptySplit, false));

        let cancel_lbl = " × ";
        let cancel_w = str_width(cancel_lbl) + 1;
        for (lbl, act, accent) in actions {
            if rb.used + str_width(lbl) + cancel_w + 1 > cols {
                break;
            }
            let x0 = rb.used;
            let st = if accent {
                Style::new().fg(t.accent_fg).bg(t.pill_active_bg).bold()
            } else {
                Style::new().fg(t.fg).bg(t.pill_bg)
            };
            rb.push(lbl, st);
            self.hits.push(HitBox {
                row: row_idx,
                x0,
                x1: rb.used,
                action: act,
            });
            rb.push(" ", Style::new().bg(t.bar_bg));
        }
        if cols > rb.used + cancel_w {
            rb.push_spaces(cols - rb.used - cancel_w, t.bar_bg);
        }
        if rb.used + str_width(cancel_lbl) <= cols {
            let cx0 = rb.used;
            rb.push(cancel_lbl, Style::new().fg(t.muted_fg).bg(t.pill_bg));
            self.hits.push(HitBox {
                row: row_idx,
                x0: cx0,
                x1: rb.used,
                action: TabHit::SplitMenuCancel,
            });
            rb.push(" ", Style::new().bg(t.bar_bg));
        }
        rb.finish(t.bar_bg)
    }

    fn draw_outgoing_move_bar(&mut self, row_idx: usize, cols: usize, t: &Theme) -> String {
        let mut rb = RowBuf::new(row_idx + 1, cols, t.fg, t.bar_bg);
        let Some(om) = self.outgoing_move.clone() else {
            return rb.finish(t.bar_bg);
        };
        rb.push(" ⇄ ", Style::new().fg(t.accent).bg(t.bar_bg).bold());
        let item_lbl = om
            .single_item
            .map(|it| truncate(&self.tab_label(it), 14))
            .unwrap_or_else(|| "tab".into());
        let is_bot = om.origin == MoveBarOrigin::Bottom;
        let is_empty = self.total_tab_count() == 0;

        if is_empty {
            if !om.siblings.is_empty() {
                rb.push(
                    if cols >= 54 { "Empty pane " } else { "Empty " },
                    Style::new().fg(t.heading_fg).bg(t.bar_bg).bold(),
                );
                let close_lbl = if cols >= 58 { " × Close pane " } else { " Close " };
                let cancel_lbl = " × ";
                let rw = str_width(close_lbl) + 1 + str_width(cancel_lbl) + 1;
                let hint = "· Tap target to tile ";
                if rb.used + str_width(hint) + rw < cols {
                    rb.push(hint, Style::new().fg(t.muted_fg).bg(t.bar_bg));
                }
                if cols > rb.used + rw {
                    rb.push_spaces(cols - rb.used - rw, t.bar_bg);
                }
                let clx0 = rb.used;
                rb.push(close_lbl, Style::new().fg(t.err_fg).bg(t.pill_bg).bold());
                self.hits.push(HitBox {
                    row: row_idx,
                    x0: clx0,
                    x1: rb.used,
                    action: TabHit::MoveCloseEmptyPane,
                });
                rb.push(" ", Style::new().bg(t.bar_bg));
                let cx0 = rb.used;
                rb.push(cancel_lbl, Style::new().fg(t.muted_fg).bg(t.pill_bg));
                self.hits.push(HitBox {
                    row: row_idx,
                    x0: cx0,
                    x1: rb.used,
                    action: TabHit::MoveCancel,
                });
                rb.push(" ", Style::new().bg(t.bar_bg));
            } else {
                if cols >= 48 {
                    rb.push("Empty pane ", Style::new().fg(t.heading_fg).bg(t.bar_bg).bold());
                }
                let split_r = if cols >= 54 { " ◫ Split Right " } else { " → " };
                let split_b = if cols >= 64 { " ⬓ Split Below " } else { " ↓ " };
                let cancel_lbl = " × ";
                for (lbl, act) in [
                    (split_r, TabHit::MoveSingleSplitRight),
                    (split_b, TabHit::MoveSingleSplitBelow),
                ] {
                    if rb.used + str_width(lbl) + 5 > cols {
                        break;
                    }
                    let x0 = rb.used;
                    rb.push(lbl, Style::new().fg(t.fg).bg(t.pill_bg));
                    self.hits.push(HitBox {
                        row: row_idx,
                        x0,
                        x1: rb.used,
                        action: act,
                    });
                    rb.push(" ", Style::new().bg(t.bar_bg));
                }
                let cw = str_width(cancel_lbl) + 1;
                if cols > rb.used + cw {
                    rb.push_spaces(cols - rb.used - cw, t.bar_bg);
                }
                let cx0 = rb.used;
                rb.push(cancel_lbl, Style::new().fg(t.muted_fg).bg(t.pill_bg));
                self.hits.push(HitBox {
                    row: row_idx,
                    x0: cx0,
                    x1: rb.used,
                    action: TabHit::MoveCancel,
                });
                rb.push(" ", Style::new().bg(t.bar_bg));
            }
            return rb.finish(t.bar_bg);
        }

        if !om.siblings.is_empty() {
            let show_scope = !is_bot || self.bot_tabs.len() > 1;
            if show_scope {
                let all_lbl = if is_bot {
                    format!(" All Bottom ({}) ", self.bot_tabs.len())
                } else {
                    format!(" All ({}) ", self.total_tab_count())
                };
                let x0 = rb.used;
                let st_all = if om.all_tabs {
                    Style::new().fg(t.accent_fg).bg(t.pill_active_bg).bold()
                } else {
                    Style::new().fg(t.muted_fg).bg(t.pill_bg)
                };
                rb.push(&all_lbl, st_all);
                self.hits.push(HitBox {
                    row: row_idx,
                    x0,
                    x1: rb.used,
                    action: TabHit::MoveScopeAll,
                });
                rb.push(" ", Style::new().bg(t.bar_bg));
            }

            if om.single_item.is_some() {
                let one_lbl = format!(" {item_lbl} ");
                let ox0 = rb.used;
                let st_one = if !om.all_tabs || !show_scope {
                    Style::new().fg(t.accent_fg).bg(t.pill_active_bg).bold()
                } else {
                    Style::new().fg(t.muted_fg).bg(t.pill_bg)
                };
                rb.push(&one_lbl, st_one);
                self.hits.push(HitBox {
                    row: row_idx,
                    x0: ox0,
                    x1: rb.used,
                    action: TabHit::MoveScopeSingle,
                });
                rb.push(" ", Style::new().bg(t.bar_bg));
            }

            let cancel_lbl = if cols >= 54 { " × Cancel " } else { " × " };
            let cw = str_width(cancel_lbl) + 1;
            let hint = if cols >= 68 {
                "· Tap a highlighted pane "
            } else {
                "· Tap target "
            };
            if rb.used + str_width(hint) + cw < cols {
                rb.push(hint, Style::new().fg(t.muted_fg).bg(t.bar_bg));
            }
            if cols > rb.used + cw {
                rb.push_spaces(cols - rb.used - cw, t.bar_bg);
            }
            let cx0 = rb.used;
            rb.push(cancel_lbl, Style::new().fg(t.muted_fg).bg(t.pill_bg));
            self.hits.push(HitBox {
                row: row_idx,
                x0: cx0,
                x1: rb.used,
                action: TabHit::MoveCancel,
            });
            rb.push(" ", Style::new().bg(t.bar_bg));
        } else {
            // Single-pane mode: instant 1-tap Dock/Promote/Split Right/Split Left/Split Below!
            if is_bot && self.bot_tabs.len() > 1 {
                let all_lbl = if cols >= 66 {
                    format!(" All Bottom ({}) ", self.bot_tabs.len())
                } else {
                    format!(" All ({}) ", self.bot_tabs.len())
                };
                let ax0 = rb.used;
                let st_all = if om.all_tabs {
                    Style::new().fg(t.accent_fg).bg(t.pill_active_bg).bold()
                } else {
                    Style::new().fg(t.muted_fg).bg(t.pill_bg)
                };
                rb.push(&all_lbl, st_all);
                self.hits.push(HitBox {
                    row: row_idx,
                    x0: ax0,
                    x1: rb.used,
                    action: TabHit::MoveScopeAll,
                });
                rb.push(" ", Style::new().bg(t.bar_bg));

                let ox0 = rb.used;
                let st_one = if !om.all_tabs {
                    Style::new().fg(t.accent_fg).bg(t.pill_active_bg).bold()
                } else {
                    Style::new().fg(t.muted_fg).bg(t.pill_bg)
                };
                rb.push(&format!(" {item_lbl} "), st_one);
                self.hits.push(HitBox {
                    row: row_idx,
                    x0: ox0,
                    x1: rb.used,
                    action: TabHit::MoveScopeSingle,
                });
                rb.push(" ", Style::new().bg(t.bar_bg));
            } else if cols >= 52 {
                rb.push(
                    &format!("{item_lbl} "),
                    Style::new().fg(t.heading_fg).bg(t.bar_bg).bold(),
                );
            }

            let in_bot = is_bot || om.single_item.is_some_and(|it| self.bot_tabs.contains(&it));
            let dock_lbl = if in_bot {
                if cols >= 56 { " ▲ Top " } else { " ▲ " }
            } else if cols >= 56 {
                " ⬓ Bottom "
            } else {
                " ⬓ "
            };
            let split_r = if cols >= 60 { " ◫ Right " } else { " → " };
            let split_l = if cols >= 68 { " ◫ Left " } else { " ← " };
            let split_b = if cols >= 74 { " ⬓ Split Below " } else { " ↓ " };
            let dup_r = if cols >= 72 { " ⧉ Duplicate → " } else { " ⧉ → " };
            let cancel_lbl = " × ";

            let is_single_file = !om.all_tabs
                && matches!(om.single_item, Some(UnifiedTab::Doc(id)) if self.doc_idx_by_id(id).is_some_and(|i| self.docs[i].mode != DocMode::Settings));
            let mut actions: Vec<(&str, TabHit, bool)> = if is_bot {
                vec![
                    (dock_lbl, TabHit::MoveSingleDock, true),
                    (split_r, TabHit::MoveSingleSplitRight, false),
                    (split_l, TabHit::MoveSingleSplitLeft, false),
                ]
            } else {
                vec![
                    (dock_lbl, TabHit::MoveSingleDock, true),
                    (split_r, TabHit::MoveSingleSplitRight, false),
                    (split_b, TabHit::MoveSingleSplitBelow, false),
                ]
            };
            if is_single_file {
                actions.push((dup_r, TabHit::MoveSingleDuplicateRight, false));
            }
            for (lbl, act, accent) in actions {
                if rb.used + str_width(lbl) + 5 > cols {
                    break;
                }
                let x0 = rb.used;
                let st = if accent {
                    Style::new().fg(t.accent_fg).bg(t.pill_active_bg).bold()
                } else {
                    Style::new().fg(t.fg).bg(t.pill_bg)
                };
                rb.push(lbl, st);
                self.hits.push(HitBox {
                    row: row_idx,
                    x0,
                    x1: rb.used,
                    action: act,
                });
                rb.push(" ", Style::new().bg(t.bar_bg));
            }
            let cw = str_width(cancel_lbl) + 1;
            if cols > rb.used + cw {
                rb.push_spaces(cols - rb.used - cw, t.bar_bg);
            }
            let cx0 = rb.used;
            rb.push(cancel_lbl, Style::new().fg(t.muted_fg).bg(t.pill_bg));
            self.hits.push(HitBox {
                row: row_idx,
                x0: cx0,
                x1: rb.used,
                action: TabHit::MoveCancel,
            });
            rb.push(" ", Style::new().bg(t.bar_bg));
        }
        rb.finish(t.bar_bg)
    }

    fn draw_incoming_drop_overlay(
        &mut self,
        screen_rows: &mut Vec<String>,
        cols: usize,
        rows: usize,
        t: &Theme,
    ) {
        let Some(offer) = self.incoming_offer.clone() else {
            return;
        };
        let body_rows = rows.saturating_sub(2);
        if offer.tab_count == 0 {
            // Pure 5-zone spatial tiling overlay for moving/swapping an empty sibling pane!
            let top_h = (body_rows / 3).max(1);
            let bot_h = (body_rows / 3).max(1);
            let mid_h = body_rows.saturating_sub(top_h + bot_h);

            let top_mid = top_h / 2;
            for i in 0..top_h {
                let screen_r = 1 + i;
                let bg = t.sel_bg;
                let mut rb = RowBuf::new(screen_r + 1, cols, t.fg, bg);
                if i == 0 {
                    let inner = cols.saturating_sub(4);
                    rb.push(" ┌", Style::new().fg(t.accent).bg(bg));
                    rb.push_repeat('─', inner, Style::new().fg(t.accent).bg(bg));
                    rb.push("┐ ", Style::new().fg(t.accent).bg(bg));
                } else if i == top_mid {
                    let lbl = truncate("  ↑ Move Empty Pane Above  ", cols.saturating_sub(6));
                    let pad = cols.saturating_sub(str_width(&lbl) + 4) / 2;
                    rb.push(" │", Style::new().fg(t.accent).bg(bg));
                    rb.push_spaces(pad, bg);
                    rb.push(&lbl, Style::new().fg(t.accent_fg).bg(t.pill_active_bg).bold());
                    rb.push_spaces(cols.saturating_sub(rb.used + 2), bg);
                    rb.push("│ ", Style::new().fg(t.accent).bg(bg));
                } else {
                    rb.push(" │", Style::new().fg(t.accent).bg(bg));
                    rb.push_spaces(cols.saturating_sub(4), bg);
                    rb.push("│ ", Style::new().fg(t.accent).bg(bg));
                }
                self.hits.push(HitBox {
                    row: screen_r,
                    x0: 0,
                    x1: cols,
                    action: TabHit::DropPaneMove("above"),
                });
                screen_rows.push(rb.finish(bg));
            }

            let col1 = cols / 3;
            let col2 = (cols * 2) / 3;
            let mid_center = mid_h / 2;
            for i in 0..mid_h {
                let screen_r = 1 + top_h + i;
                let bg = t.tab_active_bg;
                let mut rb = RowBuf::new(screen_r + 1, cols, t.fg, bg);
                if i == 0 {
                    rb.push(" ├", Style::new().fg(t.accent).bg(bg));
                    rb.push_repeat('─', col1.saturating_sub(2), Style::new().fg(t.accent).bg(bg));
                    rb.push("┬", Style::new().fg(t.accent).bg(bg));
                    rb.push_repeat(
                        '─',
                        col2.saturating_sub(col1 + 1),
                        Style::new().fg(t.accent).bg(bg),
                    );
                    rb.push("┬", Style::new().fg(t.accent).bg(bg));
                    rb.push_repeat(
                        '─',
                        cols.saturating_sub(col2 + 3),
                        Style::new().fg(t.accent).bg(bg),
                    );
                    rb.push("┤ ", Style::new().fg(t.accent).bg(bg));
                } else if i == mid_center {
                    let segments = [
                        (0, col1, if cols >= 54 { " ← Left " } else { " ← " }),
                        (col1, col2, if cols >= 54 { " ⇄ Swap " } else { " ⇄ " }),
                        (col2, cols, if cols >= 54 { " → Right " } else { " → " }),
                    ];
                    for (idx, (sx0, sx1, lbl)) in segments.iter().enumerate() {
                        let seg_w = sx1.saturating_sub(*sx0);
                        let shown = truncate(lbl, seg_w.saturating_sub(3));
                        let lead = if idx == 0 { " │" } else { "│" };
                        let trail = if idx == 2 { "│ " } else { "" };
                        let inner_w = seg_w.saturating_sub(str_width(lead) + str_width(trail));
                        let lpad = inner_w.saturating_sub(str_width(&shown)) / 2;
                        let rpad = inner_w.saturating_sub(lpad + str_width(&shown));
                        rb.push(lead, Style::new().fg(t.accent).bg(bg));
                        rb.push_spaces(lpad, bg);
                        rb.push(
                            &shown,
                            Style::new().fg(t.accent_fg).bg(t.pill_active_bg).bold(),
                        );
                        rb.push_spaces(rpad, bg);
                        if !trail.is_empty() {
                            rb.push(trail, Style::new().fg(t.accent).bg(bg));
                        }
                    }
                } else {
                    rb.push(" │", Style::new().fg(t.accent).bg(bg));
                    rb.push_spaces(col1.saturating_sub(2), bg);
                    rb.push("│", Style::new().fg(t.accent).bg(bg));
                    rb.push_spaces(col2.saturating_sub(col1 + 1), bg);
                    rb.push("│", Style::new().fg(t.accent).bg(bg));
                    rb.push_spaces(cols.saturating_sub(col2 + 3), bg);
                    rb.push("│ ", Style::new().fg(t.accent).bg(bg));
                }
                self.hits.push(HitBox {
                    row: screen_r,
                    x0: 0,
                    x1: col1,
                    action: TabHit::DropPaneMove("left"),
                });
                self.hits.push(HitBox {
                    row: screen_r,
                    x0: col1,
                    x1: col2,
                    action: TabHit::DropPaneMove("swap"),
                });
                self.hits.push(HitBox {
                    row: screen_r,
                    x0: col2,
                    x1: cols,
                    action: TabHit::DropPaneMove("right"),
                });
                screen_rows.push(rb.finish(bg));
            }

            let bot_mid = bot_h / 2;
            for i in 0..bot_h {
                let screen_r = 1 + top_h + mid_h + i;
                let bg = t.sel_bg;
                let mut rb = RowBuf::new(screen_r + 1, cols, t.fg, bg);
                if i == 0 {
                    rb.push(" ├", Style::new().fg(t.accent).bg(bg));
                    rb.push_repeat('─', col1.saturating_sub(2), Style::new().fg(t.accent).bg(bg));
                    rb.push("┴", Style::new().fg(t.accent).bg(bg));
                    rb.push_repeat(
                        '─',
                        col2.saturating_sub(col1 + 1),
                        Style::new().fg(t.accent).bg(bg),
                    );
                    rb.push("┴", Style::new().fg(t.accent).bg(bg));
                    rb.push_repeat(
                        '─',
                        cols.saturating_sub(col2 + 3),
                        Style::new().fg(t.accent).bg(bg),
                    );
                    rb.push("┤ ", Style::new().fg(t.accent).bg(bg));
                } else if i + 1 == bot_h && bot_h >= 3 {
                    let inner = cols.saturating_sub(4);
                    rb.push(" └", Style::new().fg(t.accent).bg(bg));
                    rb.push_repeat('─', inner, Style::new().fg(t.accent).bg(bg));
                    rb.push("┘ ", Style::new().fg(t.accent).bg(bg));
                } else if i == bot_mid {
                    let lbl = truncate("  ↓ Move Empty Pane Below  ", cols.saturating_sub(6));
                    let pad = cols.saturating_sub(str_width(&lbl) + 4) / 2;
                    rb.push(" │", Style::new().fg(t.accent).bg(bg));
                    rb.push_spaces(pad, bg);
                    rb.push(&lbl, Style::new().fg(t.accent_fg).bg(t.pill_active_bg).bold());
                    rb.push_spaces(cols.saturating_sub(rb.used + 2), bg);
                    rb.push("│ ", Style::new().fg(t.accent).bg(bg));
                } else {
                    rb.push(" │", Style::new().fg(t.accent).bg(bg));
                    rb.push_spaces(cols.saturating_sub(4), bg);
                    rb.push("│ ", Style::new().fg(t.accent).bg(bg));
                }
                self.hits.push(HitBox {
                    row: screen_r,
                    x0: 0,
                    x1: cols,
                    action: TabHit::DropPaneMove("below"),
                });
                screen_rows.push(rb.finish(bg));
            }

            if rows >= 2 {
                let frow = rows - 1;
                let mut rb = RowBuf::new(frow + 1, cols, t.fg, t.bar_bg);
                rb.push(
                    " Tap a tiling zone to place empty pane ",
                    Style::new().fg(t.muted_fg).bg(t.bar_bg),
                );
                let cancel_lbl = if cols >= 54 { " Esc Cancel " } else { " × " };
                let cw = str_width(cancel_lbl) + 1;
                if cols > rb.used + cw {
                    rb.push_spaces(cols - rb.used - cw, t.bar_bg);
                }
                let cx0 = rb.used;
                rb.push(cancel_lbl, Style::new().fg(t.muted_fg).bg(t.pill_bg));
                self.hits.push(HitBox {
                    row: frow,
                    x0: cx0,
                    x1: rb.used,
                    action: TabHit::DropCancel,
                });
                rb.push(" ", Style::new().bg(t.bar_bg));
                screen_rows.push(rb.finish(t.bar_bg));
            }
            return;
        }
        let top_h = (body_rows / 2).max(1);
        let bot_h = body_rows.saturating_sub(top_h);
        let subject = if offer.all_tabs {
            if offer.tab_count == 1 {
                format!("\"{}\"", truncate(&offer.single_label, 18))
            } else {
                format!("all {} tabs", offer.tab_count)
            }
        } else {
            format!("\"{}\"", truncate(&offer.single_label, 20))
        };
        let top_title = format!("  + Merge {subject} into Top Tabs  ");
        let bot_title = format!("  ⬓ Merge {subject} into Bottom Split  ");

        // Top drop zone (rows 1 .. 1 + top_h)
        let top_mid = top_h / 2;
        for i in 0..top_h {
            let screen_r = 1 + i;
            let bg = t.sel_bg;
            let mut rb = RowBuf::new(screen_r + 1, cols, t.fg, bg);
            if i == 0 {
                let inner = cols.saturating_sub(4);
                rb.push(" ┌", Style::new().fg(t.accent).bg(bg));
                rb.push_repeat('─', inner, Style::new().fg(t.accent).bg(bg));
                rb.push("┐ ", Style::new().fg(t.accent).bg(bg));
            } else if i + 1 == top_h && top_h >= 3 {
                let inner = cols.saturating_sub(4);
                rb.push(" └", Style::new().fg(t.accent).bg(bg));
                rb.push_repeat('─', inner, Style::new().fg(t.accent).bg(bg));
                rb.push("┘ ", Style::new().fg(t.accent).bg(bg));
            } else if i == top_mid {
                let shown = truncate(&top_title, cols.saturating_sub(6));
                let pad = cols.saturating_sub(str_width(&shown) + 4) / 2;
                rb.push(" │", Style::new().fg(t.accent).bg(bg));
                rb.push_spaces(pad, bg);
                rb.push(&shown, Style::new().fg(t.accent_fg).bg(t.pill_active_bg).bold());
                let rem = cols.saturating_sub(rb.used + 2);
                rb.push_spaces(rem, bg);
                rb.push("│ ", Style::new().fg(t.accent).bg(bg));
            } else {
                rb.push(" │", Style::new().fg(t.accent).bg(bg));
                let rem = cols.saturating_sub(4);
                rb.push_spaces(rem, bg);
                rb.push("│ ", Style::new().fg(t.accent).bg(bg));
            }
            self.hits.push(HitBox {
                row: screen_r,
                x0: 0,
                x1: cols,
                action: TabHit::DropAccept(DropZone::TopTabs),
            });
            screen_rows.push(rb.finish(bg));
        }

        // Bottom drop zone (rows 1 + top_h .. 1 + top_h + bot_h)
        let bot_mid = bot_h / 2;
        for i in 0..bot_h {
            let screen_r = 1 + top_h + i;
            let bg = t.tab_active_bg;
            let mut rb = RowBuf::new(screen_r + 1, cols, t.fg, bg);
            if i == 0 {
                let inner = cols.saturating_sub(4);
                rb.push(" ┌", Style::new().fg(t.accent).bg(bg));
                rb.push_repeat('─', inner, Style::new().fg(t.accent).bg(bg));
                rb.push("┐ ", Style::new().fg(t.accent).bg(bg));
            } else if i + 1 == bot_h && bot_h >= 3 {
                let inner = cols.saturating_sub(4);
                rb.push(" └", Style::new().fg(t.accent).bg(bg));
                rb.push_repeat('─', inner, Style::new().fg(t.accent).bg(bg));
                rb.push("┘ ", Style::new().fg(t.accent).bg(bg));
            } else if i == bot_mid {
                let shown = truncate(&bot_title, cols.saturating_sub(6));
                let pad = cols.saturating_sub(str_width(&shown) + 4) / 2;
                rb.push(" │", Style::new().fg(t.accent).bg(bg));
                rb.push_spaces(pad, bg);
                rb.push(&shown, Style::new().fg(t.accent_fg).bg(t.pill_active_bg).bold());
                let rem = cols.saturating_sub(rb.used + 2);
                rb.push_spaces(rem, bg);
                rb.push("│ ", Style::new().fg(t.accent).bg(bg));
            } else {
                rb.push(" │", Style::new().fg(t.accent).bg(bg));
                let rem = cols.saturating_sub(4);
                rb.push_spaces(rem, bg);
                rb.push("│ ", Style::new().fg(t.accent).bg(bg));
            }
            self.hits.push(HitBox {
                row: screen_r,
                x0: 0,
                x1: cols,
                action: TabHit::DropAccept(DropZone::BottomSplit),
            });
            screen_rows.push(rb.finish(bg));
        }

        // Footer bar: optional native Rex pane move/swap (only for whole-pane moves) + Cancel
        if rows >= 2 {
            let frow = rows - 1;
            let mut rb = RowBuf::new(frow + 1, cols, t.fg, t.bar_bg);
            if offer.whole_pane {
                let lead = if cols >= 64 { " Move pane: " } else { " Pane: " };
                rb.push(lead, Style::new().fg(t.muted_fg).bg(t.bar_bg));
                let pills = if cols >= 58 {
                    [
                        (" ↓ Below ", "below"),
                        (" ← Left ", "left"),
                        (" → Right ", "right"),
                        (" ⇄ Swap ", "swap"),
                    ]
                } else {
                    [
                        (" ↓ ", "below"),
                        (" ← ", "left"),
                        (" → ", "right"),
                        (" ⇄ ", "swap"),
                    ]
                };
                for (lbl, dir) in pills {
                    if rb.used + str_width(lbl) + 10 > cols {
                        break;
                    }
                    let x0 = rb.used;
                    rb.push(lbl, Style::new().fg(t.fg).bg(t.pill_bg));
                    self.hits.push(HitBox {
                        row: frow,
                        x0,
                        x1: rb.used,
                        action: TabHit::DropPaneMove(dir),
                    });
                    rb.push(" ", Style::new().bg(t.bar_bg));
                }
            } else {
                rb.push(
                    " Tap a zone above to drop tab ",
                    Style::new().fg(t.muted_fg).bg(t.bar_bg),
                );
            }
            let cancel_lbl = if cols >= 54 { " Esc Cancel " } else { " × " };
            let cw = str_width(cancel_lbl) + 1;
            if cols > rb.used + cw {
                rb.push_spaces(cols - rb.used - cw, t.bar_bg);
            }
            let cx0 = rb.used;
            rb.push(cancel_lbl, Style::new().fg(t.muted_fg).bg(t.pill_bg));
            self.hits.push(HitBox {
                row: frow,
                x0: cx0,
                x1: rb.used,
                action: TabHit::DropCancel,
            });
            rb.push(" ", Style::new().bg(t.bar_bg));
            screen_rows.push(rb.finish(t.bar_bg));
        }
    }

    fn draw_doc_status_compact(
        &self,
        doc_idx: usize,
        row_idx: usize,
        cols: usize,
        focused: bool,
        rows_out: &mut Vec<String>,
        t: &Theme,
    ) {
        let mut rb = RowBuf::new(row_idx + 1, cols, t.fg, t.bar_bg);
        let Some(d) = self.docs.get(doc_idx) else {
            rows_out.push(rb.finish(t.bar_bg));
            return;
        };
        let fname = d
            .path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("untitled");
        rb.push(
            if focused { " ▎ " } else { "   " },
            Style::new().fg(t.accent).bg(t.bar_bg),
        );
        rb.push(
            &truncate(fname, cols.saturating_sub(24)),
            Style::new()
                .fg(if focused { t.heading_fg } else { t.muted_fg })
                .bg(t.bar_bg),
        );
        if d.dirty {
            rb.push(" ● unsaved", Style::new().fg(t.unsaved_fg).bg(t.bar_bg));
        } else if d.read_only {
            rb.push(" (read-only)", Style::new().fg(t.warn_fg).bg(t.bar_bg));
        }
        let pos = format!(" Ln {},Col {} ", d.row + 1, d.col + 1);
        let pw = str_width(&pos);
        if cols > rb.used + pw {
            rb.push_spaces(cols - rb.used - pw, t.bar_bg);
            rb.push(&pos, Style::new().fg(t.dim_fg).bg(t.bar_bg));
        }
        rows_out.push(rb.finish(t.bar_bg));
    }

    fn draw(&mut self, term: &RawTerminal, sz: TermSize) {
        self.sync_open_tabs_manifest();
        self.hits.clear();
        self.top_tab_slots.clear();
        self.bot_tab_slots.clear();
        let cols = sz.cols;
        let rows = sz.rows;
        let t = self.theme.clone();
        let mut screen_rows: Vec<String> = Vec::with_capacity(rows);
        let mut prefix = String::new();
        let mut suffix = String::new();

        // Only send Kitty graphics clear ONCE when transitioning away from an image tab!
        let top_term = self.has_top_term();
        let top_doc = self.top_doc_idx();
        let bot_doc = self.bot_doc_idx();
        let showing_image = self.incoming_offer.is_none()
            && (top_doc.is_some_and(|i| self.docs[i].mode == DocMode::Image && self.docs[i].image.is_some())
                || bot_doc.is_some_and(|i| self.docs[i].mode == DocMode::Image && self.docs[i].image.is_some()));
        if !showing_image && self.had_image {
            prefix.push_str("\x1b_Ga=d,d=a,q=2\x1b\\");
            self.had_image = false;
            self.last_image_key = None;
            self.screen.invalidate();
        } else if showing_image {
            self.had_image = true;
        }

        // Keep embedded PTY dimensions & live theme colors in sync before rendering
        self.sync_term_sizes(sz);
        let split_info = self.split_layout(sz);
        let ed_sz = self.editor_area_sz(sz);
        let is_split = split_info.is_some();

        // Row 0: Clean, horizontally scrollable VS Code-style unified tab bar (or Top Move Mode bar!)
        if rows >= 1 {
            if self
                .outgoing_move
                .as_ref()
                .is_some_and(|o| o.origin == MoveBarOrigin::Top)
            {
                screen_rows.push(self.draw_outgoing_move_bar(0, cols, &t));
            } else if self.agent_menu_block.is_some() {
                screen_rows.push(self.draw_agent_menu_bar(0, cols, &t));
            } else if self.split_menu_open {
                screen_rows.push(self.draw_split_menu_bar(0, cols, &t));
            } else {
                let mut rb = RowBuf::new(1, cols, t.fg, t.bar_bg);

                // Keep Row 0 right pills ultra-lean so tabs ALWAYS get 80-94% of the width (even on 68-col iPad!)
                // Tuple: (label, action, custom_style_override_or_active_flag)
                let mut right_pills: Vec<(String, TabHit, Option<Style>)> = Vec::new();
                let active_st = Style::new().fg(t.accent_fg).bg(t.pill_active_bg).bold();
                let normal_st = Style::new().fg(t.muted_fg).bg(t.pill_bg);
                if let Some(ref srv) = self.live_server {
                    right_pills.push((
                        format!(" ● :{} ↗ ", srv.port()),
                        TabHit::LiveStartOrOpen,
                        Some(active_st),
                    ));
                    let stop_lbl = if cols >= 96 { " ■ Stop " } else { " ■ " };
                    right_pills.push((stop_lbl.into(), TabHit::LiveStop, None));
                }
                if !top_term {
                    if let Some(spot) = self.back_stack.last() {
                        let lbl = if cols >= 96 {
                            let fname = spot
                                .path
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or("back");
                            format!(" ◀ {fname}:{} ", spot.line)
                        } else {
                            " ◀ ".to_string()
                        };
                        right_pills.push((lbl, TabHit::GoBack, Some(active_st)));
                    }
                    if let Some(d) = self.cur() {
                        if d.mode == DocMode::Settings {
                            let lbl = if cols >= 64 { " Open JSON ↗ " } else { " JSON " };
                            right_pills.push((lbl.into(), TabHit::SettingsOpenJson, None));
                        } else if d.read_only {
                            let lbl = if cols >= 84 { " Unlock " } else { " \u{f09c} " };
                            right_pills.push((lbl.into(), TabHit::UnlockEdit, Some(active_st)));
                        } else if !self.is_trusted() {
                            let lbl = if cols >= 84 { " \u{f023} Trust " } else { " \u{f023} " };
                            right_pills.push((lbl.into(), TabHit::TrustWorkspace, Some(active_st)));
                        }
                        if self.live_server.is_none() && d.mode != DocMode::Settings {
                            if d.mode == DocMode::Diff && !d.external {
                                let lbl = if cols >= 86 { " ↗ Browser " } else { " ↗ Web " };
                                right_pills.push((lbl.into(), TabHit::OpenDiffBrowser, None));
                            } else if !d.external && LiveServer::is_previewable(&d.path) {
                                let lbl = if LiveServer::is_media(&d.path)
                                    || LiveServer::is_markdown(&d.path)
                                {
                                    if cols >= 86 { " ↗ Browser " } else { " ↗ Web " }
                                } else {
                                    " Live ↗ "
                                };
                                right_pills.push((lbl.into(), TabHit::LiveStartOrOpen, None));
                            }
                        }
                        if d.mode != DocMode::Settings
                            && (d.lang == Lang::Markdown || is_mermaid_path(&d.path))
                        {
                            let lbl = if d.mode == DocMode::MarkdownPreview {
                                " Edit "
                            } else {
                                " Preview "
                            };
                            right_pills.push((lbl.into(), TabHit::TogglePreview, None));
                        }
                    }
                }
                // Live wrapped external terminal / coding agent (`rb-term`) pill:
                // click to toggle float/minimize drawer; click `▾` (or right-click) to dock/float.
                for et in self.ext_terms.iter().take(2) {
                    let glyph = match et.status.as_str() {
                        "blocked" => "!",
                        "error" => "✗",
                        "working" => "◐",
                        "done" => "✓",
                        _ => match et.placement.as_str() {
                            "minimized" => "▸",
                            "floating" => "◈",
                            _ => "●",
                        },
                    };
                    let pill_st = match et.status.as_str() {
                        "blocked" => Style::new().fg(t.warn_fg).bg(t.warn_bg).bold(),
                        "error" => Style::new().fg(t.err_fg).bg(t.err_bg).bold(),
                        "working" => Style::new().fg(t.accent).bg(t.pill_bg).bold(),
                        "done" => Style::new().fg(t.saved_fg).bg(t.pill_bg).bold(),
                        _ => {
                            if et.placement == "minimized" {
                                active_st
                            } else {
                                Style::new().fg(t.fg).bg(t.pill_bg)
                            }
                        }
                    };
                    let lbl = if cols >= 54 {
                        format!(" {glyph} {} ", truncate(&et.name, 10))
                    } else {
                        format!(" {glyph} ")
                    };
                    right_pills.push((lbl, TabHit::AgentToggle(et.block_id.clone()), Some(pill_st)));
                    if cols >= 60 {
                        right_pills.push((
                            " ▾ ".into(),
                            TabHit::AgentMenu(et.block_id.clone()),
                            Some(normal_st),
                        ));
                    }
                }
                if cols >= 30 {
                    right_pills.push((" ⇄ ".into(), TabHit::ToggleMoveMode, None));
                }
                if cols >= 44 {
                    let on_settings = self.cur().is_some_and(|d| d.mode == DocMode::Settings);
                    right_pills.push((
                        " ⚙ ".into(),
                        TabHit::OpenSettings,
                        if on_settings { Some(active_st) } else { None },
                    ));
                }
                right_pills.push((
                    " ⬓ ".into(),
                    TabHit::TermToggleSplit,
                    if is_split { Some(active_st) } else { None },
                ));

                let right_w: usize = right_pills.iter().map(|(s, _, _)| str_width(s) + 1).sum();
                let plus_lbl = if self.terms.is_empty() && cols >= 58 { " + ❯ " } else { " + " };
                let plus_w = str_width(plus_lbl) + 1;

                // Left-edge 1-click collapsible sidebar toggle (` ◧ `): accented when collapsed so it's
                // unmistakable on small/iPad screens, subtle when open so it stays out of the way.
                let show_sb_btn = cols >= 24;
                let left_w = if show_sb_btn { 4 } else { 0 };
                if show_sb_btn {
                    let sx0 = rb.used;
                    let sb_st = if self.sidebar_collapsed {
                        Style::new().fg(t.accent_fg).bg(t.pill_active_bg).bold()
                    } else {
                        Style::new().fg(t.muted_fg).bg(t.pill_bg)
                    };
                    rb.push(" ◧ ", sb_st);
                    self.hits.push(HitBox {
                        row: 0,
                        x0: sx0,
                        x1: rb.used,
                        action: TabHit::ToggleSidebar,
                    });
                    rb.push(" ", Style::new().bg(t.bar_bg));
                }

                let tabs_area_w = cols.saturating_sub(left_w + right_w + plus_w + 1);
                let tabs_end = left_w + tabs_area_w;

                let max_lbl_w = if self.tab_order.len() <= 2 {
                    22
                } else if self.tab_order.len() <= 4 {
                    16
                } else {
                    13
                };

                // Precompute display metrics for every top tab (files + embedded terminals)
                struct TabSpec {
                    item: UnifiedTab,
                    active: bool,
                    glyph: &'static str,
                    glyph_rgb: Rgb,
                    label: String,
                    dirty: bool,
                    width: usize,
                }
                let mut specs: Vec<TabSpec> = Vec::with_capacity(self.tab_order.len());
                for &item in &self.tab_order {
                    match item {
                        UnifiedTab::Doc(doc_id) => {
                            let Some(d) = self.doc_by_id(doc_id) else {
                                continue;
                            };
                            let active = self.top_active == Some(item);
                            let (glyph, icon_rgb, fname) = if d.mode == DocMode::Settings {
                                ("⚙", t.accent, "Settings")
                            } else {
                                let name = d
                                    .path
                                    .file_name()
                                    .and_then(|s| s.to_str())
                                    .unwrap_or("untitled");
                                let (g, rgb) = icon_for(name, false, false, t.light);
                                (g, rgb, name)
                            };
                            let label = truncate(fname, max_lbl_w);
                            let w = 1
                                + str_width(glyph)
                                + 1
                                + str_width(&label)
                                + if d.dirty { 2 } else { 0 }
                                + 2 // " ×"
                                + 1; // trailing gap
                            specs.push(TabSpec {
                                item,
                                active,
                                glyph,
                                glyph_rgb: icon_rgb,
                                label,
                                dirty: d.dirty,
                                width: w,
                            });
                        }
                        UnifiedTab::Term(tid) => {
                            let Some(tm) = self.term_by_id(tid) else {
                                continue;
                            };
                            let active = self.top_active == Some(item);
                            let raw_title = tm.display_title();
                            let label = truncate(&raw_title, max_lbl_w.min(14));
                            let w = 1 + 2 + str_width(&label) + 2 + 1;
                            specs.push(TabSpec {
                                item,
                                active,
                                glyph: "❯",
                                glyph_rgb: t.accent,
                                label,
                                dirty: false,
                                width: w,
                            });
                        }
                    }
                }

                if specs.is_empty() {
                    if tabs_area_w >= 10 {
                        rb.push("▎", Style::new().fg(t.accent).bg(t.tab_active_bg));
                        rb.push(" Welcome ", Style::new().fg(t.heading_fg).bg(t.tab_active_bg).bold());
                        rb.push(" ", Style::new().bg(t.bar_bg));
                    }
                } else {
                    self.tab_scroll = self.tab_scroll.min(specs.len() - 1);
                    if self.tab_follow_active {
                        if let Some(act_idx) = specs.iter().position(|s| s.active) {
                            if act_idx < self.tab_scroll {
                                self.tab_scroll = act_idx;
                            }
                            while self.tab_scroll < act_idx {
                                let left_arrow = if self.tab_scroll > 0 { 2 } else { 0 };
                                let right_arrow = if act_idx + 1 < specs.len() { 2 } else { 0 };
                                let avail = tabs_area_w.saturating_sub(left_arrow + right_arrow);
                                let span_w: usize = specs[self.tab_scroll..=act_idx]
                                    .iter()
                                    .map(|s| s.width)
                                    .sum();
                                if span_w <= avail {
                                    break;
                                }
                                self.tab_scroll += 1;
                            }
                        }
                        while self.tab_scroll > 0 {
                            let candidate = self.tab_scroll - 1;
                            let left_arrow = if candidate > 0 { 2 } else { 0 };
                            let avail = tabs_area_w.saturating_sub(left_arrow);
                            let total_from_cand: usize =
                                specs[candidate..].iter().map(|s| s.width).sum();
                            if total_from_cand <= avail {
                                self.tab_scroll = candidate;
                            } else {
                                break;
                            }
                        }
                    }

                    let show_left = self.tab_scroll > 0;
                    if show_left && tabs_area_w >= 4 {
                        let lx0 = rb.used;
                        rb.push("◀ ", Style::new().fg(t.accent).bg(t.bar_bg).bold());
                        let lx1 = rb.used;
                        self.hits.push(HitBox {
                            row: 0,
                            x0: lx0,
                            x1: lx1,
                            action: TabHit::TabScrollLeft,
                        });
                    }

                    let dragging_item = self
                        .tab_drag
                        .as_ref()
                        .filter(|d| d.active)
                        .map(|d| d.item);
                    let mut drawn_end = self.tab_scroll;
                    for idx in self.tab_scroll..specs.len() {
                        let s = &specs[idx];
                        let has_more_after = idx + 1 < specs.len();
                        let right_arrow_need = if has_more_after { 2 } else { 0 };
                        let rem = tabs_end.saturating_sub(rb.used + right_arrow_need);
                        if idx > self.tab_scroll && s.width > rem {
                            break;
                        }
                        let is_dragged = dragging_item == Some(s.item);
                        let tab_bg = if is_dragged {
                            t.pill_active_bg
                        } else if s.active {
                            t.tab_active_bg
                        } else {
                            t.bar_bg
                        };
                        let x0 = rb.used;
                        if s.active || is_dragged {
                            rb.push("▎", Style::new().fg(t.accent).bg(tab_bg));
                        } else {
                            rb.push(" ", Style::new().bg(tab_bg));
                        }
                        rb.push(
                            s.glyph,
                            Style::new()
                                .fg(if is_dragged {
                                    t.accent_fg
                                } else if s.active {
                                    s.glyph_rgb
                                } else {
                                    t.dim_fg
                                })
                                .bg(tab_bg),
                        );
                        rb.push(" ", Style::new().bg(tab_bg));
                        let name_cap = tabs_end
                            .saturating_sub(rb.used + right_arrow_need + 4)
                            .max(3);
                        let shown_lbl = truncate(&s.label, name_cap);
                        let name_st = if is_dragged {
                            Style::new().fg(t.accent_fg).bg(tab_bg).bold()
                        } else if s.active {
                            Style::new().fg(t.heading_fg).bg(tab_bg).bold()
                        } else {
                            Style::new().fg(t.dim_fg).bg(tab_bg)
                        };
                        rb.push(&shown_lbl, name_st);
                        if s.dirty {
                            rb.push(" ●", Style::new().fg(t.unsaved_fg).bg(tab_bg));
                        }
                        let close_x0 = rb.used;
                        rb.push(
                            " ×",
                            Style::new()
                                .fg(if is_dragged {
                                    t.accent_fg
                                } else if s.active {
                                    t.muted_fg
                                } else {
                                    t.gutter_fg
                                })
                                .bg(tab_bg),
                        );
                        let x1 = rb.used;
                        self.top_tab_slots.push((x0, x1, s.item));
                        let (sel_act, close_act) = match s.item {
                            UnifiedTab::Doc(id) => (TabHit::SelectDoc(id), TabHit::CloseDoc(id)),
                            UnifiedTab::Term(tid) => (TabHit::TermSelect(tid), TabHit::TermClose(tid)),
                        };
                        self.hits.push(HitBox {
                            row: 0,
                            x0,
                            x1: close_x0,
                            action: sel_act,
                        });
                        self.hits.push(HitBox {
                            row: 0,
                            x0: close_x0,
                            x1,
                            action: close_act,
                        });
                        rb.push(" ", Style::new().bg(t.bar_bg));
                        drawn_end = idx + 1;
                    }

                    if drawn_end < specs.len() && rb.used + 2 <= tabs_end {
                        let rx0 = rb.used;
                        rb.push("▶ ", Style::new().fg(t.accent).bg(t.bar_bg).bold());
                        let rx1 = rb.used;
                        self.hits.push(HitBox {
                            row: 0,
                            x0: rx0,
                            x1: rx1,
                            action: TabHit::TabScrollRight,
                        });
                    }
                }

                // Instant `+` button to open a new integrated terminal tab right in Row 0!
                if rb.used + str_width(plus_lbl) <= cols.saturating_sub(right_w) {
                    let px0 = rb.used;
                    rb.push(plus_lbl, Style::new().fg(t.muted_fg).bg(t.pill_bg));
                    let px1 = rb.used;
                    self.hits.push(HitBox {
                        row: 0,
                        x0: px0,
                        x1: px1,
                        action: TabHit::TermNew,
                    });
                    rb.push(" ", Style::new().bg(t.bar_bg));
                }

                if cols > rb.used + right_w {
                    rb.push_spaces(cols - rb.used - right_w, t.bar_bg);
                }
                for (lbl, act, custom_st) in right_pills {
                    let x0 = rb.used;
                    let st = custom_st.unwrap_or(normal_st);
                    rb.push(&lbl, st);
                    let x1 = rb.used;
                    self.hits.push(HitBox {
                        row: 0,
                        x0,
                        x1,
                        action: act,
                    });
                    rb.push(" ", Style::new().bg(t.bar_bg));
                }
                screen_rows.push(rb.finish(t.bar_bg));
            }
        }

        // If a sibling pane is offering tabs to merge/move, show big interactive drop zones!
        if self.incoming_offer.is_some() {
            self.draw_incoming_drop_overlay(&mut screen_rows, cols, rows, &t);
            let frame = self
                .screen
                .compose_frame(cols, &prefix, screen_rows, &suffix, CursorState::Hidden);
            if !frame.is_empty() {
                let _ = term.write_all(&frame);
            }
            return;
        }

        // Top area: rows 1 .. ed_sz.rows (shows EITHER a top embedded terminal OR a top file/Welcome!)
        let mut cursor_screen: Option<(usize, usize)> = None;
        let mut top_is_term_cursor = false;
        self.wrap_rows.clear();
        self.wrap_rows_bot.clear();

        if top_term {
            let top_h = ed_sz.rows.saturating_sub(2);
            let top_focused = !is_split || !self.split_focus_term;
            if let Some(tid) = self.top_term_id() {
                let mut scroll_delta: isize = 0;
                let prev_v = self.last_top_term_view;
                let mut next_v = None;
                if let Some(tm) = self.term_by_id_mut(tid) {
                    let cur_v = (tid, top_h, tm.vt.scroll_offset, tm.vt.in_alt);
                    let pushed = tm.vt.take_pending_scroll_up();
                    if let Some((t0, h0, sb0, alt0)) = prev_v {
                        if t0 == tid && h0 == top_h && !alt0 && !tm.vt.in_alt && top_h >= 4 {
                            if sb0 == 0 && tm.vt.scroll_offset == 0 && pushed > 0 {
                                scroll_delta = pushed as isize;
                            } else if sb0 != tm.vt.scroll_offset {
                                scroll_delta = (sb0 as isize) - (tm.vt.scroll_offset as isize);
                            }
                        }
                    }
                    next_v = Some(cur_v);
                }
                self.last_top_term_view = next_v;
                if scroll_delta != 0 {
                    prefix.push_str(&self.screen.scroll_region(cols, rows, 1, 1 + top_h, scroll_delta));
                }
                cursor_screen =
                    self.draw_term_rows(&mut screen_rows, tid, 1, cols, top_h, &t, top_focused);
                top_is_term_cursor = true;
            } else {
                self.last_top_term_view = None;
                for r in 0..top_h {
                    screen_rows.push(RowBuf::new(r + 2, cols, t.fg, t.bg).finish(t.bg));
                }
            }
            if ed_sz.rows >= 2 {
                self.draw_term_status_bar(&mut screen_rows, ed_sz.rows - 1, cols, &t);
            }
            self.last_drawn_view = None;
        } else {
            self.last_top_term_view = None;
            let bbar_rows = self.bottom_bar_rows();
            let peek_h = self.peek_rows(ed_sz);
            let hscroll = self.hscroll_layout(ed_sz);
            let has_hscroll = hscroll.is_some();
            let body_h = ed_sz
                .rows
                .saturating_sub(1 + bbar_rows + peek_h + if has_hscroll { 1 } else { 0 });

            if let Some(d_idx) = top_doc {
                let mode = self.docs[d_idx].mode;
                match mode {
                    DocMode::Edit => {
                        if self.settings.soft_wrap {
                            cursor_screen = self.draw_edit_body_wrapped_at(
                                d_idx,
                                1,
                                false,
                                &mut screen_rows,
                                cols,
                                body_h,
                                &t,
                            );
                        } else {
                            cursor_screen = self.draw_edit_body_at(
                                d_idx,
                                1,
                                &mut screen_rows,
                                cols,
                                body_h,
                                &t,
                            );
                        }
                    }
                    DocMode::MarkdownPreview => {
                        self.draw_markdown_body_at(d_idx, 1, &mut screen_rows, cols, body_h, &t);
                    }
                    DocMode::Diff => {
                        self.draw_diff_body_at(d_idx, 1, &mut screen_rows, cols, body_h, &t);
                    }
                    DocMode::Image => {
                        self.draw_image_body_at(
                            d_idx,
                            1,
                            &mut screen_rows,
                            &mut suffix,
                            cols,
                            body_h,
                            sz.cell_px(),
                            &t,
                        );
                    }
                    DocMode::Binary => {
                        for r in 0..body_h {
                            let mut rb = RowBuf::new(r + 2, cols, t.dim_fg, t.bg);
                            if r == body_h / 2 {
                                let msg = self.docs[d_idx].line_str(0);
                                let pad = cols.saturating_sub(str_width(&msg)) / 2;
                                rb.push(&" ".repeat(pad), Style::new().bg(t.bg));
                                rb.push(&msg, Style::new().fg(t.muted_fg).bg(t.bg));
                            }
                            screen_rows.push(rb.finish(t.bg));
                        }
                    }
                    DocMode::Settings => {
                        self.draw_settings_body_at(d_idx, 1, &mut screen_rows, cols, body_h, &t);
                    }
                }
            } else {
                self.draw_welcome(&mut screen_rows, cols, body_h, &t);
            }

            if peek_h > 0 {
                let peek_start_row = 1 + body_h;
                if self.hunk_peek.is_some() {
                    self.draw_hunk_peek(&mut screen_rows, peek_start_row, peek_h, cols, &t);
                } else if self.info_peek.is_some() {
                    self.draw_info_peek(&mut screen_rows, peek_start_row, peek_h, cols, &t);
                }
            }

            if let Some(hl) = hscroll {
                self.draw_hscrollbar(&mut screen_rows, hl, cols, &t);
            }

            if ed_sz.rows >= 2 {
                let bar_start = ed_sz.rows.saturating_sub(bbar_rows);
                self.draw_status_bar(&mut screen_rows, bar_start, cols, &t);
            }

            let cur_view = if is_split {
                None
            } else {
                top_doc.and_then(|i| self.docs.get(i)).map(|d| {
                    (d.path.clone(), d.mode, d.scroll_y, d.scroll_x, body_h)
                })
            };
            if let (Some((p0, m0, y0, x0, h0)), Some((p1, m1, y1, x1, h1))) =
                (&self.last_drawn_view, &cur_view)
            {
                if p0 == p1
                    && m0 == m1
                    && x0 == x1
                    && h0 == h1
                    && !self.settings.soft_wrap
                    && !matches!(*m1, DocMode::Image | DocMode::Binary | DocMode::Settings)
                    && y0 != y1
                    && body_h >= 4
                {
                    let delta = (*y1 as isize) - (*y0 as isize);
                    prefix.push_str(&self.screen.scroll_region(cols, rows, 1, 1 + body_h, delta));
                }
            }
            self.last_drawn_view = cur_view;
        }

        // General Bottom Split Panel (hosts BOTH files AND live embedded terminals!)
        let mut bot_cursor_screen: Option<(usize, usize)> = None;
        let mut bot_is_term_cursor = false;
        if let Some((div_row, bot_top, bot_h)) = split_info {
            self.draw_split_divider(&mut screen_rows, div_row, cols, &t);
            if let Some(tid) = self.bot_term_id() {
                let mut scroll_delta: isize = 0;
                let prev_v = self.last_split_term_view;
                let mut next_v = None;
                if let Some(tm) = self.term_by_id_mut(tid) {
                    let cur_v = (tid, bot_h, tm.vt.scroll_offset, tm.vt.in_alt);
                    let pushed = tm.vt.take_pending_scroll_up();
                    if let Some((t0, h0, sb0, alt0)) = prev_v {
                        if t0 == tid && h0 == bot_h && !alt0 && !tm.vt.in_alt && bot_h >= 4 {
                            if sb0 == 0 && tm.vt.scroll_offset == 0 && pushed > 0 {
                                scroll_delta = pushed as isize;
                            } else if sb0 != tm.vt.scroll_offset {
                                scroll_delta = (sb0 as isize) - (tm.vt.scroll_offset as isize);
                            }
                        }
                    }
                    next_v = Some(cur_v);
                }
                self.last_split_term_view = next_v;
                if scroll_delta != 0 {
                    prefix.push_str(&self.screen.scroll_region(
                        cols,
                        rows,
                        bot_top,
                        bot_top + bot_h,
                        scroll_delta,
                    ));
                }
                bot_cursor_screen = self.draw_term_rows(
                    &mut screen_rows,
                    tid,
                    bot_top,
                    cols,
                    bot_h,
                    &t,
                    self.split_focus_term,
                );
                bot_is_term_cursor = true;
            } else if let Some(d_idx) = self.bot_doc_idx() {
                self.last_split_term_view = None;
                let has_status = bot_h >= 2;
                let doc_body_h = if has_status { bot_h - 1 } else { bot_h };
                let mode = self.docs[d_idx].mode;
                match mode {
                    DocMode::Edit => {
                        if self.settings.soft_wrap {
                            bot_cursor_screen = self.draw_edit_body_wrapped_at(
                                d_idx,
                                bot_top,
                                true,
                                &mut screen_rows,
                                cols,
                                doc_body_h,
                                &t,
                            );
                        } else {
                            bot_cursor_screen = self.draw_edit_body_at(
                                d_idx,
                                bot_top,
                                &mut screen_rows,
                                cols,
                                doc_body_h,
                                &t,
                            );
                        }
                    }
                    DocMode::MarkdownPreview => {
                        self.draw_markdown_body_at(
                            d_idx,
                            bot_top,
                            &mut screen_rows,
                            cols,
                            doc_body_h,
                            &t,
                        );
                    }
                    DocMode::Diff => {
                        self.draw_diff_body_at(
                            d_idx,
                            bot_top,
                            &mut screen_rows,
                            cols,
                            doc_body_h,
                            &t,
                        );
                    }
                    DocMode::Image => {
                        self.draw_image_body_at(
                            d_idx,
                            bot_top,
                            &mut screen_rows,
                            &mut suffix,
                            cols,
                            doc_body_h,
                            sz.cell_px(),
                            &t,
                        );
                    }
                    DocMode::Binary => {
                        for r in 0..doc_body_h {
                            let mut rb = RowBuf::new(bot_top + r + 1, cols, t.dim_fg, t.bg);
                            if r == doc_body_h / 2 {
                                let msg = self.docs[d_idx].line_str(0);
                                let pad = cols.saturating_sub(str_width(&msg)) / 2;
                                rb.push(&" ".repeat(pad), Style::new().bg(t.bg));
                                rb.push(&msg, Style::new().fg(t.muted_fg).bg(t.bg));
                            }
                            screen_rows.push(rb.finish(t.bg));
                        }
                    }
                    DocMode::Settings => {
                        self.draw_settings_body_at(
                            d_idx,
                            bot_top,
                            &mut screen_rows,
                            cols,
                            doc_body_h,
                            &t,
                        );
                    }
                }
                if has_status {
                    self.draw_doc_status_compact(
                        d_idx,
                        bot_top + doc_body_h,
                        cols,
                        self.split_focus_term,
                        &mut screen_rows,
                        &t,
                    );
                }
            } else {
                self.last_split_term_view = None;
                for r in 0..bot_h {
                    screen_rows.push(RowBuf::new(bot_top + r + 1, cols, t.fg, t.bg).finish(t.bg));
                }
            }
        } else {
            self.last_split_term_view = None;
        }

        // Subtle live intra-pane drag drop cue banner (dock bottom / move top / split edge)
        if let Some(hint) = self.intra_drop_hint(sz) {
            let (target_row, msg) = match hint {
                IntraDropHint::DockBottom => (
                    rows.saturating_sub(1),
                    " ⬓ Drop here to dock in Bottom Split ",
                ),
                IntraDropHint::PromoteTop => (
                    1.min(rows.saturating_sub(1)),
                    " ▲ Drop here to move to Top Tabs ",
                ),
                IntraDropHint::SplitLeft => (
                    (rows / 2).max(1).min(rows.saturating_sub(1)),
                    " ◫ Drop here to split Left into a new Rex pane ",
                ),
                IntraDropHint::SplitRight => (
                    (rows / 2).max(1).min(rows.saturating_sub(1)),
                    " ◫ Drop here to split Right into a new Rex pane ",
                ),
            };
            if target_row < screen_rows.len() {
                let mut rb = RowBuf::new(target_row + 1, cols, t.accent_fg, t.pill_active_bg);
                let shown = truncate(msg, cols.saturating_sub(2));
                let pad = cols.saturating_sub(str_width(&shown)) / 2;
                rb.push_spaces(pad, t.pill_active_bg);
                rb.push(&shown, Style::new().fg(t.accent_fg).bg(t.pill_active_bg).bold());
                screen_rows[target_row] = rb.finish(t.pill_active_bg);
            }
        }

        // Show or hide terminal caret (Find bar > bottom split > top pane!)
        let find_cursor = if !top_term && ed_sz.rows >= 2 {
            self.find_bar.as_ref().map(|fb| {
                let bbar_rows = self.bottom_bar_rows();
                let bar_start = ed_sz.rows.saturating_sub(bbar_rows);
                let find_box_w = (cols * 32 / 100).clamp(14, 34);
                let inner_w = find_box_w.saturating_sub(2).max(4);
                if fb.focus_replace && fb.show_replace {
                    (
                        bar_start + 1,
                        (fb.repl_x0 + fb.replace.cursor_screen_offset(inner_w))
                            .min(cols.saturating_sub(1)),
                    )
                } else {
                    (
                        bar_start,
                        (fb.find_x0 + fb.query.cursor_screen_offset(inner_w))
                            .min(cols.saturating_sub(1)),
                    )
                }
            })
        } else {
            None
        };
        let cursor = if let Some((cy, cx)) = find_cursor {
            CursorState::Visible { row: cy, col: cx, shape: 5 }
        } else if self.split_focus_term && is_split {
            match bot_cursor_screen {
                Some((cy, cx)) => CursorState::Visible {
                    row: cy,
                    col: cx,
                    shape: if bot_is_term_cursor { 2 } else { 5 },
                },
                None => CursorState::Hidden,
            }
        } else if let Some((cy, cx)) = cursor_screen {
            let shape = if top_is_term_cursor { 2 } else { 5 };
            CursorState::Visible { row: cy, col: cx, shape }
        } else {
            CursorState::Hidden
        };

        let frame = self.screen.compose_frame(cols, &prefix, screen_rows, &suffix, cursor);
        if !frame.is_empty() {
            let _ = term.write_all(&frame);
        }
    }

    fn draw_term_rows(
        &self,
        rows_out: &mut Vec<String>,
        tid: u64,
        start_row: usize,
        cols: usize,
        height: usize,
        t: &Theme,
        focused: bool,
    ) -> Option<(usize, usize)> {
        let Some(tm) = self.term_by_id(tid) else {
            for r in 0..height {
                rows_out.push(RowBuf::new(start_row + r + 1, cols, t.fg, t.bg).finish(t.bg));
            }
            return None;
        };
        let sb_len = tm.vt.scrollback_len();
        let total = sb_len + height;
        let thumb = if sb_len > 0 && height > 0 {
            let th = ((height * height) / total.max(1)).clamp(1, height);
            let max_top = height.saturating_sub(th);
            let ty = max_top.saturating_sub((tm.vt.scroll_offset * max_top) / sb_len.max(1));
            Some((ty, th))
        } else {
            Some((0, 0))
        };
        let sel = tm.selection();
        for r in 0..height {
            rows_out.push(tm.vt.render_row(
                r,
                start_row + r + 1,
                cols,
                t,
                sel,
                thumb,
                !focused && r == tm.vt.cur_row,
            ));
        }
        if focused && tm.vt.scroll_offset == 0 && tm.vt.cursor_visible && tm.vt.cur_row < height {
            Some((start_row + tm.vt.cur_row, tm.vt.cur_col.min(cols.saturating_sub(2))))
        } else {
            None
        }
    }

    fn draw_split_divider(
        &mut self,
        rows_out: &mut Vec<String>,
        row_idx: usize,
        cols: usize,
        t: &Theme,
    ) {
        if self
            .outgoing_move
            .as_ref()
            .is_some_and(|o| o.origin == MoveBarOrigin::Bottom)
        {
            rows_out.push(self.draw_outgoing_move_bar(row_idx, cols, t));
            return;
        }
        let mut rb = RowBuf::new(row_idx + 1, cols, t.fg, t.bar_bg);
        let focus_fg = if self.split_focus_term { t.accent } else { t.muted_fg };
        let only_terms = self.bot_tabs.iter().all(|it| matches!(it, UnifiedTab::Term(_)));
        let hdr = if cols >= 68 {
            if only_terms { " ⬓ TERMINAL " } else { " ⬓ SPLIT " }
        } else {
            " ⬓ "
        };
        rb.push(hdr, Style::new().fg(focus_fg).bg(t.bar_bg).bold());
        // Right controls: `[ ⇄ ] ▲  ▼  × ` (17 cols with ⇄, 13 cols on ultra-narrow panes)
        let show_move = cols >= 36 && !self.bot_tabs.is_empty();
        let right_w = if show_move { 17usize } else { 13usize };
        let budget = cols.saturating_sub(right_w + 4);
        let dragging_item = self
            .tab_drag
            .as_ref()
            .filter(|d| d.active)
            .map(|d| d.item);
        let items = self.bot_tabs.clone();
        for item in items {
            if rb.used + 8 >= budget {
                break;
            }
            let active = self.bot_active == Some(item);
            let is_dragged = dragging_item == Some(item);
            let bg = if is_dragged {
                t.pill_active_bg
            } else if active {
                t.tab_active_bg
            } else {
                t.bar_bg
            };
            let (glyph, glyph_rgb, title, dirty) = match item {
                UnifiedTab::Term(tid) => {
                    let Some(tm) = self.term_by_id(tid) else {
                        continue;
                    };
                    ("❯", t.accent, tm.display_title(), false)
                }
                UnifiedTab::Doc(did) => {
                    let Some(d) = self.doc_by_id(did) else {
                        continue;
                    };
                    let fname = d
                        .path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("untitled");
                    let (g, c) = icon_for(fname, false, false, t.light);
                    (g, c, fname.to_string(), d.dirty)
                }
            };
            let x0 = rb.used;
            if active || is_dragged {
                rb.push("▎", Style::new().fg(t.accent).bg(bg));
            } else {
                rb.push(" ", Style::new().bg(bg));
            }
            rb.push(
                glyph,
                Style::new()
                    .fg(if is_dragged {
                        t.accent_fg
                    } else if active {
                        glyph_rgb
                    } else {
                        t.dim_fg
                    })
                    .bg(bg),
            );
            rb.push(" ", Style::new().bg(bg));
            let title_shown = truncate(&title, budget.saturating_sub(rb.used + 4).min(14));
            rb.push(
                &title_shown,
                if is_dragged {
                    Style::new().fg(t.accent_fg).bg(bg).bold()
                } else if active {
                    Style::new().fg(t.heading_fg).bg(bg).bold()
                } else {
                    Style::new().fg(t.muted_fg).bg(bg)
                },
            );
            if dirty {
                rb.push(" ●", Style::new().fg(t.unsaved_fg).bg(bg));
            }
            let cx0 = rb.used;
            rb.push(
                " ×",
                Style::new()
                    .fg(if is_dragged { t.accent_fg } else { t.muted_fg })
                    .bg(bg),
            );
            let x1 = rb.used;
            self.bot_tab_slots.push((x0, x1, item));
            self.hits.push(HitBox {
                row: row_idx,
                x0,
                x1: cx0,
                action: TabHit::SplitSelect(item),
            });
            self.hits.push(HitBox {
                row: row_idx,
                x0: cx0,
                x1,
                action: TabHit::SplitCloseTab(item),
            });
            rb.push(" ", Style::new().bg(t.bar_bg));
        }
        if rb.used + 4 <= cols.saturating_sub(right_w) {
            let px0 = rb.used;
            rb.push(" + ", Style::new().fg(t.muted_fg).bg(t.pill_bg));
            let px1 = rb.used;
            self.hits.push(HitBox {
                row: row_idx,
                x0: px0,
                x1: px1,
                action: TabHit::SplitTermNew,
            });
            rb.push(" ", Style::new().bg(t.bar_bg));
        }
        let grip_avail = cols.saturating_sub(rb.used + right_w);
        if grip_avail > 1 {
            rb.push(
                &"─".repeat(grip_avail.saturating_sub(1)),
                Style::new()
                    .fg(if self.dragging_split_divider { t.accent } else { t.border })
                    .bg(t.bar_bg),
            );
            rb.push(" ", Style::new().bg(t.bar_bg));
        }
        if show_move {
            let x0 = rb.used;
            rb.push(" ⇄ ", Style::new().fg(t.muted_fg).bg(t.pill_bg));
            self.hits.push(HitBox {
                row: row_idx,
                x0,
                x1: rb.used,
                action: TabHit::ToggleBottomMoveMode,
            });
            rb.push(" ", Style::new().bg(t.bar_bg));
        }
        for (lbl, act) in [
            (" ▲ ", TabHit::SplitGrow),
            (" ▼ ", TabHit::SplitShrink),
            (" × ", TabHit::SplitClose),
        ] {
            let x0 = rb.used;
            rb.push(lbl, Style::new().fg(t.muted_fg).bg(t.pill_bg));
            self.hits.push(HitBox {
                row: row_idx,
                x0,
                x1: rb.used,
                action: act,
            });
            rb.push(" ", Style::new().bg(t.bar_bg));
        }
        rows_out.push(rb.finish(t.bar_bg));
    }

    fn draw_term_status_bar(
        &mut self,
        rows_out: &mut Vec<String>,
        row_idx: usize,
        cols: usize,
        t: &Theme,
    ) {
        let mut rb = RowBuf::new(row_idx + 1, cols, t.fg, t.bar_bg);
        if let Some((ref msg, exp)) = self.status_msg {
            if Instant::now() < exp {
                rb.push(" ", Style::new().bg(t.bar_bg));
                rb.push(
                    &truncate(msg, cols.saturating_sub(2)),
                    Style::new().fg(t.heading_fg).bg(t.bar_bg),
                );
                rows_out.push(rb.finish(t.bar_bg));
                return;
            }
        }
        rb.push(" ", Style::new().bg(t.bar_bg));
        if let Some(tm) = self.top_term_id().and_then(|id| self.term_by_id(id)) {
            rb.push("❯ ", Style::new().fg(t.accent).bg(t.bar_bg).bold());
            rb.push(&truncate(&tm.display_title(), 20), Style::new().fg(t.heading_fg).bg(t.bar_bg));
            if tm.vt.scroll_offset > 0 {
                rb.push(
                    &format!(" · ↑{} lines ", tm.vt.scroll_offset),
                    Style::new().fg(t.warn_fg).bg(t.bar_bg),
                );
            } else {
                rb.push(" ", Style::new().bg(t.bar_bg));
            }
        }
        if let Some(ref srv) = self.live_server {
            let lx0 = rb.used;
            let full_url = self.live_url.clone().unwrap_or_else(|| srv.root_url());
            let lbl = format!(" ↗ http://127.0.0.1:{} ", srv.port());
            rb.push_link(
                &lbl,
                &full_url,
                Style::new().fg(t.link).bg(t.pill_bg).underline(),
            );
            self.hits.push(HitBox {
                row: row_idx,
                x0: lx0,
                x1: rb.used,
                action: TabHit::LiveStartOrOpen,
            });
            rb.push(" ", Style::new().bg(t.bar_bg));
        }
        let hint = if cols >= 78 {
            "Ctrl+T new tab · Ctrl+W close · Drag to copy "
        } else {
            "Ctrl+T new · Ctrl+W close "
        };
        let hw = str_width(hint);
        if cols > rb.used + hw {
            rb.push(&" ".repeat(cols - rb.used - hw), Style::new().bg(t.bar_bg));
            rb.push(hint, Style::new().fg(t.dim_fg).bg(t.bar_bg));
        }
        rows_out.push(rb.finish(t.bar_bg));
    }

    fn draw_welcome(&mut self, rows_out: &mut Vec<String>, cols: usize, body_h: usize, t: &Theme) {
        let mid = body_h / 2;
        for r in 0..body_h {
            let screen_row = r + 1;
            let mut rb = RowBuf::new(screen_row + 1, cols, t.fg, t.bg);
            if r + 2 == mid {
                let title = "Rexbench";
                let pad = cols.saturating_sub(title.len()) / 2;
                rb.push(&" ".repeat(pad), Style::new().bg(t.bg));
                rb.push(title, Style::new().fg(t.heading_fg).bg(t.bg).bold());
            } else if r + 1 == mid {
                let sub = "Click a file on the left, or choose an action below";
                let pad = cols.saturating_sub(sub.len()) / 2;
                rb.push(&" ".repeat(pad), Style::new().bg(t.bg));
                rb.push(sub, Style::new().fg(t.dim_fg).bg(t.bg));
            } else if r == mid + 1 {
                let mut pills: Vec<(String, TabHit, bool)> = Vec::new();
                if let Some(last) = self.closed_tabs.last() {
                    let fname = last
                        .path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("tab");
                    pills.push((format!(" ↺ Reopen {fname} "), TabHit::ReopenTab, true));
                }
                pills.push((" Open file ".into(), TabHit::WelcomeFind, false));
                pills.push((" Terminal ".into(), TabHit::TermNew, false));
                pills.push((" Search text ".into(), TabHit::WelcomeSearch, false));
                pills.push((" Git ".into(), TabHit::WelcomeGit, false));
                pills.push((" ⚙ Settings ".into(), TabHit::WelcomeSettings, false));
                pills.push((" Help ".into(), TabHit::WelcomeHelp, false));
                let total_w: usize = pills.iter().map(|(s, _, _)| str_width(s) + 2).sum();
                let pad = cols.saturating_sub(total_w) / 2;
                rb.push(&" ".repeat(pad), Style::new().bg(t.bg));
                for (lbl, act, accent) in pills {
                    let x0 = rb.used;
                    let st = if accent {
                        Style::new().fg(t.accent_fg).bg(t.pill_active_bg).bold()
                    } else {
                        Style::new().fg(t.fg).bg(t.pill_bg)
                    };
                    rb.push(&lbl, st);
                    let x1 = rb.used;
                    self.hits.push(HitBox {
                        row: screen_row,
                        x0,
                        x1,
                        action: act,
                    });
                    rb.push("  ", Style::new().bg(t.bg));
                }
            }
            rows_out.push(rb.finish(t.bg));
        }
    }

    fn draw_settings_body_at(
        &mut self,
        doc_idx: usize,
        start_row: usize,
        rows_out: &mut Vec<String>,
        cols: usize,
        body_h: usize,
        t: &Theme,
    ) {
        enum VisLine {
            Blank,
            Header,
            SubTabs,
            SubPath(String),
            Section(&'static str),
            ToggleTop {
                idx: usize,
                title: &'static str,
                on: bool,
            },
            ToggleDesc {
                idx: usize,
                desc: String,
            },
            Shortcut(&'static str, &'static str),
        }

        let repo_name = self
            .root
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("workspace");
        let trusted = self.settings.is_workspace_trusted(&self.root);
        let s = &self.settings;
        let active_tab = self.settings_tab;

        let mut vis: Vec<VisLine> = Vec::with_capacity(SETTINGS_TOTAL_LINES);
        let mut toggle_vis_row: [usize; SETTINGS_ITEM_COUNT] = [0; SETTINGS_ITEM_COUNT];

        vis.push(VisLine::Blank);
        vis.push(VisLine::Header);
        vis.push(VisLine::SubTabs);
        vis.push(VisLine::Blank);

        if active_tab == 0 {
            vis.push(VisLine::SubPath(settings_path().display().to_string()));
            vis.push(VisLine::Blank);

            let push_toggle = |vis: &mut Vec<VisLine>,
                               rows: &mut [usize; SETTINGS_ITEM_COUNT],
                               idx: usize,
                               title: &'static str,
                               desc: String,
                               on: bool| {
                rows[idx] = vis.len();
                vis.push(VisLine::ToggleTop { idx, title, on });
                vis.push(VisLine::ToggleDesc { idx, desc });
            };

            vis.push(VisLine::Section("EDITOR"));
            push_toggle(
                &mut vis,
                &mut toggle_vis_row,
                0,
                "Autosave",
                "Save modified files automatically 1 second after typing".into(),
                s.autosave,
            );
            push_toggle(
                &mut vis,
                &mut toggle_vis_row,
                1,
                "Soft Word Wrap",
                "Wrap long lines inside the viewport (Alt+Z or Wrap pill)".into(),
                s.soft_wrap,
            );
            push_toggle(
                &mut vis,
                &mut toggle_vis_row,
                2,
                "Scroll Beyond Last Line",
                "Allow scrolling past the end of files & Markdown previews (with ~ / EOF marker)".into(),
                s.scroll_beyond_last_line,
            );
            push_toggle(
                &mut vis,
                &mut toggle_vis_row,
                3,
                "Auto-Close Brackets & Quotes",
                "Auto-insert () [] {} \"\" '' ``, wrap selections, and delete empty pairs".into(),
                s.auto_close_pairs,
            );
            push_toggle(
                &mut vis,
                &mut toggle_vis_row,
                4,
                "Continue Comments on Enter",
                "Continue //, #, -- comments on Enter (press Enter on empty comment to exit)".into(),
                s.continue_comments,
            );
            push_toggle(
                &mut vis,
                &mut toggle_vis_row,
                5,
                "Align Multi-line Comments",
                "Align Cmd+/ comments to the block's minimum indent (VS Code style)".into(),
                s.align_multiline_comments,
            );
            push_toggle(
                &mut vis,
                &mut toggle_vis_row,
                6,
                "Subword (camelCase) Navigation",
                "Stop Option+←/→ inside camelCase and snake_case identifiers".into(),
                s.subword_navigation,
            );
            push_toggle(
                &mut vis,
                &mut toggle_vis_row,
                7,
                "macOS / Rex Line Keys (Cmd+←/→)",
                "Map Ctrl+A/E/U to line start/end/kill for Rex Cmd+←/→ & Cmd+Backspace; Option+A selects all".into(),
                s.macos_readline_keys,
            );
            push_toggle(
                &mut vis,
                &mut toggle_vis_row,
                8,
                "Reuse Open Tab Across Panes",
                "Focus an existing split pane when opening an already-open file (use ◫ ▾ Duplicate for copies)".into(),
                s.reuse_open_tab,
            );
            vis.push(VisLine::Blank);

            vis.push(VisLine::Section("SIDEBAR & WORKSPACE"));
            push_toggle(
                &mut vis,
                &mut toggle_vis_row,
                9,
                "Follow Active File in Tree",
                "Auto-expand and highlight the active editor file in the sidebar".into(),
                s.follow_file,
            );
            push_toggle(
                &mut vis,
                &mut toggle_vis_row,
                10,
                "Show Gitignored Files",
                "Display gitignored files and folders dimmed in the sidebar tree".into(),
                s.show_ignored,
            );
            push_toggle(
                &mut vis,
                &mut toggle_vis_row,
                11,
                "Trust Current Workspace",
                format!("Allow LSP servers, linters & Live Server in {repo_name}"),
                trusted,
            );
            vis.push(VisLine::Blank);
        } else {
            vis.push(VisLine::SubPath(
                "All macOS / Rex terminal shims are isolated in src/keymap.rs for easy updates".into(),
            ));
            vis.push(VisLine::Blank);
            for &(sec_title, entries) in KEYBOARD_REFERENCE_SECTIONS {
                vis.push(VisLine::Section(sec_title));
                for &(keys, desc) in entries {
                    vis.push(VisLine::Shortcut(keys, desc));
                }
                vis.push(VisLine::Blank);
            }
        }

        let max_scroll = vis.len().saturating_sub(body_h);
        let doc = &mut self.docs[doc_idx];
        if doc.scroll_y > max_scroll {
            doc.scroll_y = max_scroll;
        }
        if active_tab == 0 {
            let cur_row = toggle_vis_row[self.settings_cursor.min(SETTINGS_ITEM_COUNT - 1)];
            if cur_row < doc.scroll_y {
                doc.scroll_y = cur_row.saturating_sub(1);
            } else if cur_row + 2 > doc.scroll_y + body_h && body_h >= 4 {
                doc.scroll_y = (cur_row + 3).saturating_sub(body_h).min(max_scroll);
            }
        }
        let scroll = doc.scroll_y;
        let selected_idx = self.settings_cursor;
        let hover_pos = self.hover;
        let virt_total = vis.len().max(body_h);
        let thumb_h = if max_scroll == 0 || virt_total <= body_h {
            0
        } else {
            ((body_h * body_h) / virt_total).clamp(1, body_h)
        };
        let thumb_y = if thumb_h == 0 || body_h <= thumb_h {
            0
        } else {
            (scroll.min(max_scroll) * (body_h - thumb_h)) / max_scroll.max(1)
        };

        let margin = if cols >= 72 { 4 } else { 2 };
        let inner_w = cols.saturating_sub(margin * 2 + 1).max(16);

        for r in 0..body_h {
            let screen_row = start_row + r;
            let vi = scroll + r;
            let on_thumb = thumb_h > 0 && r >= thumb_y && r < thumb_y + thumb_h;
            let mut rb = RowBuf::new(screen_row + 1, cols, t.fg, t.bg);
            if vi >= vis.len() {
                rows_out.push(rb.finish_with_scrollbar(t.bg, t.bg, on_thumb, t.thumb_fg));
                continue;
            }
            match &vis[vi] {
                VisLine::Blank => {}
                VisLine::Header => {
                    rb.push(&" ".repeat(margin), Style::new().bg(t.bg));
                    rb.push("⚙  Rexbench Settings", Style::new().fg(t.heading_fg).bg(t.bg).bold());
                    let btn = if cols >= 54 { " Open settings.json ↗ " } else { " JSON ↗ " };
                    let bw = str_width(btn);
                    if rb.used + bw + 2 < cols.saturating_sub(margin) {
                        let gap = cols.saturating_sub(margin + bw + rb.used);
                        rb.push(&" ".repeat(gap), Style::new().bg(t.bg));
                        let bx0 = rb.used;
                        let is_hov = hover_pos.is_some_and(|(hr, hc)| hr == screen_row && hc >= bx0 && hc < bx0 + bw);
                        let st = if is_hov {
                            Style::new().fg(t.accent_fg).bg(t.pill_active_bg).bold()
                        } else {
                            Style::new().fg(t.accent).bg(t.pill_bg)
                        };
                        rb.push(btn, st);
                        let bx1 = rb.used;
                        self.hits.push(HitBox {
                            row: screen_row,
                            x0: bx0,
                            x1: bx1,
                            action: TabHit::SettingsOpenJson,
                        });
                    }
                }
                VisLine::SubTabs => {
                    rb.push(&" ".repeat(margin), Style::new().bg(t.bg));
                    let tabs: [(&str, u8); 2] = [
                        (" ⚙ Preferences ", 0),
                        (if cols >= 52 { " ⌨ Keyboard & Rex Notes " } else { " ⌨ Keyboard " }, 1),
                    ];
                    for (lbl, tid) in tabs {
                        let x0 = rb.used;
                        let st = if active_tab == tid {
                            Style::new().fg(t.accent_fg).bg(t.pill_active_bg).bold()
                        } else {
                            Style::new().fg(t.muted_fg).bg(t.pill_bg)
                        };
                        rb.push(lbl, st);
                        let x1 = rb.used;
                        self.hits.push(HitBox {
                            row: screen_row,
                            x0,
                            x1,
                            action: TabHit::SettingsSubTab(tid),
                        });
                        rb.push("  ", Style::new().bg(t.bg));
                    }
                    if cols >= 78 {
                        rb.push("Tab to switch", Style::new().fg(t.dim_fg).bg(t.bg));
                    }
                }
                VisLine::SubPath(p) => {
                    rb.push(&" ".repeat(margin), Style::new().bg(t.bg));
                    rb.push(
                        &truncate(p, inner_w),
                        Style::new().fg(t.dim_fg).bg(t.bg),
                    );
                }
                VisLine::Section(title) => {
                    rb.push(&" ".repeat(margin), Style::new().bg(t.bg));
                    rb.push(title, Style::new().fg(t.accent).bg(t.bg).bold());
                    let rem = inner_w.saturating_sub(str_width(title) + 1);
                    if rem >= 4 {
                        rb.push(" ", Style::new().bg(t.bg));
                        rb.push(&"─".repeat(rem.min(56)), Style::new().fg(t.border).bg(t.bg));
                    }
                }
                VisLine::ToggleTop { idx, title, on } => {
                    let focused = *idx == selected_idx;
                    let row_bg = if focused { t.row_sel_bg } else { t.bg };
                    rb.push(&" ".repeat(margin), Style::new().bg(t.bg));
                    let x0 = rb.used;
                    if focused {
                        rb.push("▎ ", Style::new().fg(t.accent).bg(row_bg));
                    } else {
                        rb.push("  ", Style::new().bg(row_bg));
                    }
                    let (pill, pill_st) = if *on {
                        (" ● ON  ", Style::new().fg(t.accent_fg).bg(t.pill_active_bg).bold())
                    } else {
                        (" ○ OFF ", Style::new().fg(t.muted_fg).bg(t.pill_bg))
                    };
                    rb.push(pill, pill_st);
                    rb.push("  ", Style::new().bg(row_bg));
                    let title_cap = inner_w.saturating_sub(12);
                    rb.push(
                        &truncate(title, title_cap),
                        Style::new().fg(t.heading_fg).bg(row_bg).bold(),
                    );
                    let fill_end = (margin + inner_w).min(cols.saturating_sub(1));
                    if rb.used < fill_end && focused {
                        rb.push(&" ".repeat(fill_end - rb.used), Style::new().bg(row_bg));
                    }
                    let x1 = rb.used.max(fill_end);
                    self.hits.push(HitBox {
                        row: screen_row,
                        x0,
                        x1,
                        action: TabHit::SettingsToggle(*idx),
                    });
                }
                VisLine::ToggleDesc { idx, desc } => {
                    let focused = *idx == selected_idx;
                    let row_bg = if focused { t.row_sel_bg } else { t.bg };
                    rb.push(&" ".repeat(margin), Style::new().bg(t.bg));
                    let x0 = rb.used;
                    if focused {
                        rb.push("▎          ", Style::new().fg(t.accent).bg(row_bg));
                    } else {
                        rb.push("           ", Style::new().bg(row_bg));
                    }
                    let desc_cap = inner_w.saturating_sub(12);
                    rb.push(
                        &truncate(desc, desc_cap),
                        Style::new().fg(t.dim_fg).bg(row_bg),
                    );
                    let fill_end = (margin + inner_w).min(cols.saturating_sub(1));
                    if rb.used < fill_end && focused {
                        rb.push(&" ".repeat(fill_end - rb.used), Style::new().bg(row_bg));
                    }
                    let x1 = rb.used.max(fill_end);
                    self.hits.push(HitBox {
                        row: screen_row,
                        x0,
                        x1,
                        action: TabHit::SettingsToggle(*idx),
                    });
                }
                VisLine::Shortcut(keys, desc) => {
                    rb.push(&" ".repeat(margin + 2), Style::new().bg(t.bg));
                    let key_col = 32usize.min(inner_w / 2);
                    let kstr = truncate(keys, key_col);
                    rb.push(&kstr, Style::new().fg(t.fg).bg(t.bg).bold());
                    let pad = key_col.saturating_sub(str_width(&kstr)) + 2;
                    rb.push(&" ".repeat(pad), Style::new().bg(t.bg));
                    let dcap = inner_w.saturating_sub(key_col + 4);
                    rb.push(&truncate(desc, dcap), Style::new().fg(t.dim_fg).bg(t.bg));
                }
            }
            rows_out.push(rb.finish_with_scrollbar(t.bg, t.bg, on_thumb, t.thumb_fg));
        }
    }

    fn draw_edit_body_at(
        &mut self,
        doc_idx: usize,
        start_row: usize,
        rows_out: &mut Vec<String>,
        cols: usize,
        body_h: usize,
        t: &Theme,
    ) -> Option<(usize, usize)> {
        let scroll_beyond = self.settings.scroll_beyond_last_line;
        let doc = &mut self.docs[doc_idx];
        let gw = Self::gutter_width(doc);
        let text_w = cols.saturating_sub(gw + 1).max(1);
        let total = doc.line_count();
        let max_scroll_y = doc.max_scroll_y(body_h, scroll_beyond);
        let max_scroll_x = doc.max_line_w.saturating_sub(text_w.saturating_sub(4).max(1));

        if doc.follow_cursor {
            if doc.row < doc.scroll_y {
                doc.scroll_y = doc.row;
            } else if body_h > 0 && doc.row >= doc.scroll_y + body_h {
                doc.scroll_y = doc.row + 1 - body_h;
            }
            if doc.col < doc.scroll_x {
                doc.scroll_x = doc.col;
            } else if doc.col >= doc.scroll_x + text_w {
                doc.scroll_x = doc.col + 1 - text_w;
            }
        } else {
            if doc.scroll_y > max_scroll_y {
                doc.scroll_y = max_scroll_y;
            }
            if doc.scroll_x > max_scroll_x {
                doc.scroll_x = max_scroll_x;
            }
        }

        let sel = doc.selection_ordered();
        let find_spec = self.find_bar.as_ref().filter(|fb| !fb.query.is_empty()).map(|fb| {
            let needle = if fb.case_sensitive {
                fb.query.text.clone()
            } else {
                fb.query.as_str().to_ascii_lowercase()
            };
            (needle, fb.case_sensitive)
        });
        let mut cursor_pos = None;

        let virt_total = max_scroll_y + body_h;
        let thumb_h = if max_scroll_y == 0 || virt_total <= body_h {
            0
        } else {
            ((body_h * body_h) / virt_total).clamp(1, body_h)
        };
        let thumb_y = if thumb_h == 0 || body_h <= thumb_h {
            0
        } else {
            (doc.scroll_y.min(max_scroll_y) * (body_h - thumb_h)) / max_scroll_y.max(1)
        };

        let num_w = gw.saturating_sub(3);
        let theme_key = (t.bg, t.fg);
        if doc.syn_theme_key != theme_key {
            doc.syn_cache.clear();
            doc.syn_theme_key = theme_key;
        }
        if doc.syn_cache.len() > 2000 {
            doc.syn_cache.clear();
        }

        for i in 0..body_h {
            let line_idx = doc.scroll_y + i;
            let screen_row = start_row + i;
            let is_caret_row = line_idx == doc.row;
            let row_bg = if is_caret_row { t.caret_row_bg } else { t.bg };
            let mut rb = RowBuf::new(screen_row + 1, cols, t.fg, row_bg);

            if line_idx < total {
                let diag_err = doc
                    .diagnostics
                    .iter()
                    .find(|d| d.line == line_idx)
                    .map(|d| d.is_error);
                if let Some(is_error) = diag_err {
                    rb.push(
                        "●",
                        Style::new()
                            .fg(if is_error { t.err_fg } else { t.warn_fg })
                            .bg(row_bg),
                    );
                } else {
                    rb.push(" ", Style::new().bg(row_bg));
                }
                let num = format!("{:>width$}", line_idx + 1, width = num_w);
                rb.push(
                    &num,
                    Style::new()
                        .fg(if is_caret_row { t.muted_fg } else { t.gutter_fg })
                        .bg(row_bg),
                );
                match doc.gutter_marks.get(&line_idx) {
                    Some(GutterMark::Added) => rb.push("▎", Style::new().fg(t.git_added).bg(row_bg)),
                    Some(GutterMark::Modified) => rb.push("▎", Style::new().fg(t.git_modified).bg(row_bg)),
                    Some(GutterMark::DeletedBelow) => rb.push("▁", Style::new().fg(t.git_untracked).bg(row_bg)),
                    None => rb.push(" ", Style::new().bg(row_bg)),
                }
                rb.push(" ", Style::new().bg(row_bg));

                let mut find_ranges: Vec<(usize, usize)> = Vec::new();
                if let Some((ref needle, case_sens)) = find_spec {
                    let raw_line = doc.line_str(line_idx);
                    let hay = if case_sens {
                        raw_line
                    } else {
                        raw_line.to_ascii_lowercase()
                    };
                    let mut start = 0;
                    while let Some(pos) = hay[start..].find(needle.as_str()) {
                        let byte_start = start + pos;
                        let c0 = hay[..byte_start].chars().count();
                        let c1 = c0 + needle.chars().count();
                        find_ranges.push((c0, c1));
                        start = byte_start + needle.len().max(1);
                    }
                }

                if !doc.syn_cache.contains_key(&line_idx) {
                    let st = doc.lex_state_at(line_idx);
                    let raw_line = doc.line_str(line_idx);
                    let (spans, _) = highlight_line_with_state(&raw_line, doc.lang, t, st);
                    doc.syn_cache.insert(line_idx, spans);
                }
                let spans = doc.syn_cache.get(&line_idx).unwrap();

                let sel_range = sel.and_then(|(a, b)| {
                    if line_idx < a.0 || line_idx > b.0 {
                        return None;
                    }
                    let c0 = if line_idx == a.0 { a.1 } else { 0 };
                    let c1 = if line_idx == b.0 { b.1 } else { usize::MAX };
                    Some((c0, c1))
                });

                let mut char_i = 0usize;
                let mut vis_col = 0usize;
                let mut cursor_x = gw;

                for sp in spans {
                    // Fast path: whole ASCII span with no selection/find/tabs (supports scroll_x too!)
                    let has_overlay = sel_range.is_some() || !find_ranges.is_empty() || diag_err.is_some();
                    if !has_overlay && sp.text.is_ascii() && !sp.text.contains('\t') {
                        let len = sp.text.len();
                        if is_caret_row && doc.col >= char_i && doc.col <= char_i + len {
                            let abs_c = vis_col + (doc.col - char_i);
                            if abs_c >= doc.scroll_x {
                                cursor_x = gw + (abs_c - doc.scroll_x);
                            }
                        }
                        let span_end = vis_col + len;
                        let view_end = doc.scroll_x + text_w;
                        if span_end > doc.scroll_x && vis_col < view_end {
                            let s0 = doc.scroll_x.saturating_sub(vis_col);
                            let s1 = view_end.saturating_sub(vis_col).min(len);
                            if s0 < s1 {
                                rb.push(&sp.text[s0..s1], sp.style.bg(row_bg));
                            }
                        }
                        vis_col += len;
                        char_i += len;
                        continue;
                    }
                    let mut ch_buf = [0u8; 4];
                    for ch in sp.text.chars() {
                        if is_caret_row && char_i == doc.col {
                            cursor_x = gw + vis_col.saturating_sub(doc.scroll_x);
                        }
                        let ch_str: &str = if ch == '\t' {
                            "    "
                        } else {
                            ch.encode_utf8(&mut ch_buf)
                        };
                        let cw = if ch == '\t' {
                            4
                        } else {
                            UnicodeWidthChar::width(ch).unwrap_or(1)
                        };
                        let in_sel = sel_range.is_some_and(|(a, b)| char_i >= a && char_i < b);
                        let in_find = find_ranges.iter().any(|&(a, b)| char_i >= a && char_i < b);
                        let mut st = sp.style;
                        st.bg = Some(if in_sel {
                            t.sel_bg
                        } else if in_find {
                            t.find_bg
                        } else if let Some(is_error) = diag_err {
                            if is_error { t.err_bg } else { t.warn_bg }
                        } else {
                            row_bg
                        });

                        if vis_col + cw > doc.scroll_x && vis_col < doc.scroll_x + text_w {
                            rb.push(ch_str, st);
                        }
                        vis_col += cw;
                        char_i += 1;
                    }
                }
                if vis_col > doc.max_line_w {
                    doc.max_line_w = vis_col;
                }
                if is_caret_row && doc.col >= char_i {
                    cursor_x = gw + vis_col.saturating_sub(doc.scroll_x);
                }
                if is_caret_row && cursor_x >= gw && cursor_x < cols.saturating_sub(1) {
                    cursor_pos = Some((screen_row, cursor_x));
                }
            } else {
                // Subtle dimmed `~` in the gutter marks virtual scroll-beyond-EOF space
                rb.push(" ", Style::new().bg(t.bg));
                let tilde = format!("{:>width$}", "~", width = num_w);
                rb.push(&tilde, Style::new().fg(t.guide_fg).bg(t.bg));
                rb.push_spaces(gw.saturating_sub(1 + num_w), t.bg);
            }

            let on_thumb = thumb_h > 0 && i >= thumb_y && i < thumb_y + thumb_h;
            let fill_bg = if line_idx < total { row_bg } else { t.bg };
            rows_out.push(rb.finish_with_scrollbar(fill_bg, t.bg, on_thumb, t.thumb_fg));
        }

        cursor_pos
    }

    fn draw_edit_body_wrapped_at(
        &mut self,
        doc_idx: usize,
        start_row: usize,
        is_bottom: bool,
        rows_out: &mut Vec<String>,
        cols: usize,
        body_h: usize,
        t: &Theme,
    ) -> Option<(usize, usize)> {
        let scroll_beyond = self.settings.scroll_beyond_last_line;
        let doc = &mut self.docs[doc_idx];
        let gw = Self::gutter_width(doc);
        let text_w = cols.saturating_sub(gw + 1).max(1);
        let total = doc.line_count();
        let max_scroll_y = doc.max_scroll_y(body_h, scroll_beyond);
        doc.scroll_x = 0;

        if doc.follow_cursor {
            if doc.row < doc.scroll_y {
                doc.scroll_y = doc.row;
            } else if body_h > 0 && doc.row >= doc.scroll_y + body_h {
                doc.scroll_y = doc.row.saturating_sub(body_h / 2);
            }
        } else if doc.scroll_y > max_scroll_y {
            doc.scroll_y = max_scroll_y;
        }

        let sel = doc.selection_ordered();
        let find_spec = self
            .find_bar
            .as_ref()
            .filter(|fb| !fb.query.is_empty())
            .map(|fb| {
                let needle = if fb.case_sensitive {
                    fb.query.text.clone()
                } else {
                    fb.query.as_str().to_ascii_lowercase()
                };
                (needle, fb.case_sensitive)
            });

        let virt_total = max_scroll_y + body_h;
        let thumb_h = if max_scroll_y == 0 || virt_total <= body_h {
            0
        } else {
            ((body_h * body_h) / virt_total).clamp(1, body_h)
        };
        let thumb_y = if thumb_h == 0 || body_h <= thumb_h {
            0
        } else {
            (doc.scroll_y.min(max_scroll_y) * (body_h - thumb_h)) / max_scroll_y.max(1)
        };

        let num_w = gw.saturating_sub(3);
        let theme_key = (t.bg, t.fg);
        if doc.syn_theme_key != theme_key {
            doc.syn_cache.clear();
            doc.syn_theme_key = theme_key;
        }
        if doc.syn_cache.len() > 2000 {
            doc.syn_cache.clear();
        }

        let mut cursor_pos = None;
        let mut screen_i = 0usize;
        let mut line_idx = doc.scroll_y;

        while screen_i < body_h {
            if line_idx >= total {
                let mut rb = RowBuf::new(start_row + screen_i + 1, cols, t.fg, t.bg);
                rb.push(" ", Style::new().bg(t.bg));
                let tilde = format!("{:>width$}", "~", width = num_w);
                rb.push(&tilde, Style::new().fg(t.guide_fg).bg(t.bg));
                let on_thumb = thumb_h > 0 && screen_i >= thumb_y && screen_i < thumb_y + thumb_h;
                rows_out.push(rb.finish_with_scrollbar(t.bg, t.bg, on_thumb, t.thumb_fg));
                if is_bottom {
                    self.wrap_rows_bot.push((total.saturating_sub(1), 0));
                } else {
                    self.wrap_rows.push((total.saturating_sub(1), 0));
                }
                screen_i += 1;
                continue;
            }

            let is_caret_row = line_idx == doc.row;
            let row_bg = if is_caret_row { t.caret_row_bg } else { t.bg };
            let diag_err = doc
                .diagnostics
                .iter()
                .find(|d| d.line == line_idx)
                .map(|d| d.is_error);

            let mut find_ranges: Vec<(usize, usize)> = Vec::new();
            if let Some((ref needle, case_sens)) = find_spec {
                let raw_line = doc.line_str(line_idx);
                let hay = if case_sens {
                    raw_line
                } else {
                    raw_line.to_ascii_lowercase()
                };
                let mut start = 0;
                while let Some(pos) = hay[start..].find(needle.as_str()) {
                    let byte_start = start + pos;
                    let c0 = hay[..byte_start].chars().count();
                    let c1 = c0 + needle.chars().count();
                    find_ranges.push((c0, c1));
                    start = byte_start + needle.len().max(1);
                }
            }

            if !doc.syn_cache.contains_key(&line_idx) {
                let st = doc.lex_state_at(line_idx);
                let raw_line = doc.line_str(line_idx);
                let (spans, _) = highlight_line_with_state(&raw_line, doc.lang, t, st);
                doc.syn_cache.insert(line_idx, spans);
            }
            let spans = doc.syn_cache.get(&line_idx).unwrap();
            let sel_range = sel.and_then(|(a, b)| {
                if line_idx < a.0 || line_idx > b.0 {
                    return None;
                }
                let c0 = if line_idx == a.0 { a.1 } else { 0 };
                let c1 = if line_idx == b.0 { b.1 } else { usize::MAX };
                Some((c0, c1))
            });

            // Build wrapped chunks of (char_index_start, Vec<(String, Style, usize)>, char_count)
            let mut chunks: Vec<(usize, Vec<(String, Style, usize)>)> = vec![(0, Vec::new())];
            let mut cur_w = 0usize;
            let mut char_i = 0usize;
            for sp in spans {
                for ch in sp.text.chars() {
                    let ch_str = if ch == '\t' { "    ".to_string() } else { ch.to_string() };
                    let cw = if ch == '\t' {
                        4
                    } else {
                        UnicodeWidthChar::width(ch).unwrap_or(1)
                    };
                    let in_sel = sel_range.is_some_and(|(a, b)| char_i >= a && char_i < b);
                    let in_find = find_ranges.iter().any(|&(a, b)| char_i >= a && char_i < b);
                    let mut st = sp.style;
                    st.bg = Some(if in_sel {
                        t.sel_bg
                    } else if in_find {
                        t.find_bg
                    } else if let Some(is_error) = diag_err {
                        if is_error { t.err_bg } else { t.warn_bg }
                    } else {
                        row_bg
                    });
                    if cur_w + cw > text_w && cur_w > 0 {
                        chunks.push((char_i, Vec::new()));
                        cur_w = 0;
                    }
                    chunks.last_mut().unwrap().1.push((ch_str, st, cw));
                    cur_w += cw;
                    char_i += 1;
                }
            }

            let total_chars = char_i;
            for (sub_i, (c_start, cells)) in chunks.into_iter().enumerate() {
                if screen_i >= body_h {
                    break;
                }
                let screen_row = start_row + screen_i;
                let mut rb = RowBuf::new(screen_row + 1, cols, t.fg, row_bg);
                if sub_i == 0 {
                    if let Some(is_error) = diag_err {
                        rb.push(
                            "●",
                            Style::new()
                                .fg(if is_error { t.err_fg } else { t.warn_fg })
                                .bg(row_bg),
                        );
                    } else {
                        rb.push(" ", Style::new().bg(row_bg));
                    }
                    let num = format!("{:>width$}", line_idx + 1, width = num_w);
                    rb.push(
                        &num,
                        Style::new()
                            .fg(if is_caret_row { t.muted_fg } else { t.gutter_fg })
                            .bg(row_bg),
                    );
                    match doc.gutter_marks.get(&line_idx) {
                        Some(GutterMark::Added) => rb.push("▎", Style::new().fg(t.git_added).bg(row_bg)),
                        Some(GutterMark::Modified) => rb.push("▎", Style::new().fg(t.git_modified).bg(row_bg)),
                        Some(GutterMark::DeletedBelow) => rb.push("▁", Style::new().fg(t.git_untracked).bg(row_bg)),
                        None => rb.push(" ", Style::new().bg(row_bg)),
                    }
                    rb.push(" ", Style::new().bg(row_bg));
                } else {
                    let pad = gw.saturating_sub(2);
                    rb.push_spaces(pad, row_bg);
                    rb.push("↪ ", Style::new().fg(t.guide_fg).bg(row_bg));
                }

                let mut vis = 0usize;
                let c_end = c_start + cells.len();
                for (k, (txt, st, cw)) in cells.into_iter().enumerate() {
                    if is_caret_row && c_start + k == doc.col {
                        cursor_pos = Some((screen_row, (gw + vis).min(cols.saturating_sub(2))));
                    }
                    rb.push(&txt, st);
                    vis += cw;
                }
                if is_caret_row && cursor_pos.is_none() && doc.col >= c_start && doc.col <= c_end && c_end == total_chars {
                    cursor_pos = Some((screen_row, (gw + vis).min(cols.saturating_sub(2))));
                }

                let on_thumb = thumb_h > 0 && screen_i >= thumb_y && screen_i < thumb_y + thumb_h;
                rows_out.push(rb.finish_with_scrollbar(row_bg, t.bg, on_thumb, t.thumb_fg));
                if is_bottom {
                    self.wrap_rows_bot.push((line_idx, c_start));
                } else {
                    self.wrap_rows.push((line_idx, c_start));
                }
                screen_i += 1;
            }
            line_idx += 1;
        }

        cursor_pos
    }

    fn draw_hunk_peek(
        &mut self,
        rows_out: &mut Vec<String>,
        start_row: usize,
        peek_h: usize,
        cols: usize,
        t: &Theme,
    ) {
        let Some(peek) = self.hunk_peek.clone() else {
            return;
        };
        let mut rb = RowBuf::new(start_row + 1, cols, t.fg, t.bar_bg);
        rb.push(" ▎ ", Style::new().fg(t.git_modified).bg(t.bar_bg).bold());
        rb.push(
            &format!(
                "Git Hunk (vs {}) · -{} / +{} ",
                truncate(&peek.base_label, 16),
                peek.hunk.old_lines.len(),
                peek.hunk.new_lines.len()
            ),
            Style::new().fg(t.heading_fg).bg(t.bar_bg).bold(),
        );
        let pills = [
            (" ▲ ", TabHit::HunkPrev, false),
            (" ▼ ", TabHit::HunkNext, false),
            (" ↺ Revert hunk ", TabHit::HunkRevert, true),
            (" Copy old ", TabHit::HunkCopyOld, false),
            (" × ", TabHit::HunkClose, false),
        ];
        let pw: usize = pills.iter().map(|(s, _, _)| str_width(s) + 1).sum();
        if cols > rb.used + pw {
            rb.push(&" ".repeat(cols - rb.used - pw), Style::new().bg(t.bar_bg));
        }
        for (lbl, act, accent) in pills {
            let x0 = rb.used;
            let st = if accent {
                Style::new().fg(t.accent_fg).bg(t.pill_active_bg).bold()
            } else {
                Style::new().fg(t.muted_fg).bg(t.pill_bg)
            };
            rb.push(lbl, st);
            let x1 = rb.used;
            self.hits.push(HitBox {
                row: start_row,
                x0,
                x1,
                action: act,
            });
            rb.push(" ", Style::new().bg(t.bar_bg));
        }
        rows_out.push(rb.finish(t.bar_bg));

        let mut lines: Vec<(char, &str)> = Vec::new();
        for l in &peek.hunk.old_lines {
            lines.push(('-', l.as_str()));
        }
        for l in &peek.hunk.new_lines {
            lines.push(('+', l.as_str()));
        }
        let body_rows = peek_h.saturating_sub(1);
        for i in 0..body_rows {
            let r = start_row + 1 + i;
            let mut rb = RowBuf::new(r + 1, cols, t.fg, t.bg);
            if let Some(&(sign, txt)) = lines.get(i) {
                let (fg, bg) = if sign == '-' {
                    (t.git_untracked, t.del_bg)
                } else {
                    (t.git_added, t.add_bg)
                };
                rb.push(&format!(" {sign} "), Style::new().fg(fg).bg(bg).bold());
                rb.push(&truncate(txt, cols.saturating_sub(4)), Style::new().fg(fg).bg(bg));
                rows_out.push(rb.finish(bg));
            } else {
                rows_out.push(rb.finish(t.bg));
            }
        }
    }

    fn draw_info_peek(
        &mut self,
        rows_out: &mut Vec<String>,
        start_row: usize,
        peek_h: usize,
        cols: usize,
        t: &Theme,
    ) {
        let Some(info) = self.info_peek.clone() else {
            return;
        };
        let mut rb = RowBuf::new(start_row + 1, cols, t.fg, t.bar_bg);
        let badge_fg = if info.is_error {
            t.err_fg
        } else if info.has_diags {
            t.warn_fg
        } else {
            t.accent
        };
        rb.push(
            if info.is_error { " ✗ " } else { " ℹ " },
            Style::new().fg(badge_fg).bg(t.bar_bg).bold(),
        );
        rb.push(
            &truncate(&info.title, cols.saturating_sub(24)),
            Style::new().fg(t.heading_fg).bg(t.bar_bg).bold(),
        );
        let mut pills: Vec<(&str, TabHit)> = Vec::new();
        if info.has_diags {
            pills.push((" ▲ Prev ", TabHit::DiagPrev));
            pills.push((" ▼ Next ", TabHit::DiagNext));
        }
        pills.push((" × ", TabHit::InfoClose));
        let pw: usize = pills.iter().map(|(s, _)| str_width(s) + 1).sum();
        if cols > rb.used + pw {
            rb.push(&" ".repeat(cols - rb.used - pw), Style::new().bg(t.bar_bg));
        }
        for (lbl, act) in pills {
            let x0 = rb.used;
            rb.push(lbl, Style::new().fg(t.muted_fg).bg(t.pill_bg));
            let x1 = rb.used;
            self.hits.push(HitBox {
                row: start_row,
                x0,
                x1,
                action: act,
            });
            rb.push(" ", Style::new().bg(t.bar_bg));
        }
        rows_out.push(rb.finish(t.bar_bg));

        let body_rows = peek_h.saturating_sub(1);
        for i in 0..body_rows {
            let r = start_row + 1 + i;
            let mut rb = RowBuf::new(r + 1, cols, t.fg, t.bg);
            if let Some(line) = info.lines.get(i) {
                let fg = if line.starts_with("[Error]") {
                    t.err_fg
                } else if line.starts_with("[Warn]") {
                    t.warn_fg
                } else if line == "───" {
                    t.border
                } else {
                    t.fg
                };
                rb.push("  ", Style::new().bg(t.bg));
                rb.push(&truncate(line, cols.saturating_sub(3)), Style::new().fg(fg).bg(t.bg));
            }
            rows_out.push(rb.finish(t.bg));
        }
    }

    fn draw_markdown_body_at(
        &mut self,
        doc_idx: usize,
        start_row: usize,
        rows_out: &mut Vec<String>,
        cols: usize,
        body_h: usize,
        t: &Theme,
    ) {
        let scroll_beyond = self.settings.scroll_beyond_last_line;
        let hover_pos = self.hover;
        let content_w = cols.saturating_sub(8).clamp(28, 96);
        let pad_left = cols.saturating_sub(content_w) / 2;

        let doc = &mut self.docs[doc_idx];
        let content_lines = doc.ensure_md(content_w, t).len();
        // Row 0 is 1 blank line of top breathing room; content sits on rows 1..=content_lines
        let total = content_lines + 1;
        let max_scroll = doc.max_scroll_y(body_h, scroll_beyond);
        if doc.scroll_y > max_scroll {
            doc.scroll_y = max_scroll;
        }
        let scroll = doc.scroll_y;
        let virt_total = max_scroll + body_h;
        let thumb_h = if max_scroll == 0 || virt_total <= body_h {
            0
        } else {
            ((body_h * body_h) / virt_total).clamp(1, body_h)
        };
        let thumb_y = if thumb_h == 0 || body_h <= thumb_h {
            0
        } else {
            (scroll.min(max_scroll) * (body_h - thumb_h)) / max_scroll.max(1)
        };

        let mut link_hits: Vec<HitBox> = Vec::new();
        {
            let lines = self.docs[doc_idx].ensure_md(content_w, t);
            for i in 0..body_h {
                let screen_row = start_row + i;
                let vrow = scroll + i;
                let on_thumb = thumb_h > 0 && i >= thumb_y && i < thumb_y + thumb_h;
                let mut rb = RowBuf::new(screen_row + 1, cols, t.fg, t.bg);
                if vrow == 0 {
                    // Top breathing room above heading
                    rows_out.push(rb.finish_with_scrollbar(t.bg, t.bg, on_thumb, t.thumb_fg));
                } else if let Some(rl) = lines.get(vrow - 1) {
                    let row_bg = rl.bg.unwrap_or(t.bg);
                    if pad_left > 0 {
                        rb.push(&" ".repeat(pad_left), Style::new().bg(t.bg));
                    }
                    for seg in &rl.segs {
                        let x0 = rb.used;
                        let seg_w = str_width(&seg.text);
                        let is_hov = seg.link.is_some()
                            && hover_pos.is_some_and(|(hr, hc)| {
                                hr == screen_row && hc >= x0 && hc < x0 + seg_w
                            });
                        let st = if is_hov { seg.style.bold() } else { seg.style };
                        if let Some(ref target) = seg.link {
                            let is_ext = target.starts_with("http://")
                                || target.starts_with("https://")
                                || target.starts_with("mailto:");
                            if is_ext {
                                rb.push_link(&seg.text, target, st);
                            } else {
                                rb.push(&seg.text, st);
                            }
                        } else {
                            rb.push(&seg.text, st);
                        }
                        let x1 = rb.used;
                        if let Some(ref target) = seg.link {
                            if x1 > x0 {
                                link_hits.push(HitBox {
                                    row: screen_row,
                                    x0,
                                    x1,
                                    action: TabHit::MarkdownLink {
                                        doc_idx,
                                        target: target.clone(),
                                    },
                                });
                            }
                        }
                    }
                    rows_out.push(rb.finish_with_scrollbar(row_bg, t.bg, on_thumb, t.thumb_fg));
                } else if vrow == total && content_lines > 0 {
                    // Subtle end-of-document marker separating real content from scroll-beyond space
                    let label = "  end of document  ";
                    let side = content_w.saturating_sub(str_width(label)) / 2;
                    let side = side.min(18);
                    let rule_w = side * 2 + str_width(label);
                    let rule_pad = pad_left + content_w.saturating_sub(rule_w) / 2;
                    rb.push(&" ".repeat(rule_pad), Style::new().bg(t.bg));
                    rb.push(&"─".repeat(side), Style::new().fg(t.guide_fg).bg(t.bg));
                    rb.push(label, Style::new().fg(t.gutter_fg).bg(t.bg));
                    rb.push(&"─".repeat(side), Style::new().fg(t.guide_fg).bg(t.bg));
                    rows_out.push(rb.finish_with_scrollbar(t.bg, t.bg, on_thumb, t.thumb_fg));
                } else {
                    rows_out.push(rb.finish_with_scrollbar(t.bg, t.bg, on_thumb, t.thumb_fg));
                }
            }
        }
        self.hits.extend(link_hits);
    }

    fn draw_diff_body_at(
        &mut self,
        doc_idx: usize,
        start_row: usize,
        rows_out: &mut Vec<String>,
        cols: usize,
        body_h: usize,
        t: &Theme,
    ) {
        enum DiffRow<'a> {
            Banner { rel: String, adds: usize, dels: usize, base: String },
            Hunk { new_ln: usize, ctx: String },
            Line { old_ln: Option<usize>, new_ln: Option<usize>, sign: char, code: &'a str },
            Info(&'a str),
        }

        let doc = &mut self.docs[doc_idx];
        let lang = doc.lang;
        let rel = doc
            .path
            .strip_prefix(&self.root)
            .unwrap_or(&doc.path)
            .to_string_lossy()
            .to_string();
        let base_lbl = doc
            .diff_base
            .clone()
            .unwrap_or_else(|| "HEAD".to_string());

        let mut adds = 0usize;
        let mut dels = 0usize;
        let mut parsed: Vec<DiffRow> = Vec::with_capacity(doc.diff_lines.len() + 2);
        let mut old_ln = 1usize;
        let mut new_ln = 1usize;
        let mut saw_hunk = false;

        for raw in &doc.diff_lines {
            if raw.starts_with("diff --git ")
                || raw.starts_with("index ")
                || raw.starts_with("--- ")
                || raw.starts_with("+++ ")
                || raw.starts_with("new file mode")
                || raw.starts_with("deleted file mode")
                || raw.starts_with("old mode")
                || raw.starts_with("new mode")
                || raw.starts_with("similarity index")
                || raw.starts_with("rename from")
                || raw.starts_with("rename to")
            {
                continue;
            }
            if let Some((o, n, ctx)) = parse_hunk_header(raw) {
                saw_hunk = true;
                old_ln = o;
                new_ln = n;
                parsed.push(DiffRow::Hunk { new_ln: n, ctx });
                continue;
            }
            if saw_hunk {
                if let Some(code) = raw.strip_prefix('+') {
                    adds += 1;
                    parsed.push(DiffRow::Line {
                        old_ln: None,
                        new_ln: Some(new_ln),
                        sign: '+',
                        code,
                    });
                    new_ln += 1;
                } else if let Some(code) = raw.strip_prefix('-') {
                    dels += 1;
                    parsed.push(DiffRow::Line {
                        old_ln: Some(old_ln),
                        new_ln: None,
                        sign: '-',
                        code,
                    });
                    old_ln += 1;
                } else if let Some(code) = raw.strip_prefix(' ') {
                    parsed.push(DiffRow::Line {
                        old_ln: Some(old_ln),
                        new_ln: Some(new_ln),
                        sign: ' ',
                        code,
                    });
                    old_ln += 1;
                    new_ln += 1;
                } else if !raw.starts_with('\\') {
                    parsed.push(DiffRow::Info(raw.as_str()));
                }
            } else {
                parsed.push(DiffRow::Info(raw.as_str()));
            }
        }
        if saw_hunk {
            parsed.insert(
                0,
                DiffRow::Banner {
                    rel,
                    adds,
                    dels,
                    base: base_lbl,
                },
            );
        }

        let total = parsed.len();
        let gutter_w = if cols >= 54 { 12usize } else { 7usize };
        let text_w = cols.saturating_sub(gutter_w + 1).max(1);
        let max_scroll = if self.settings.scroll_beyond_last_line {
            total.saturating_sub(3.min(total))
        } else {
            total.saturating_sub(body_h)
        };
        if doc.scroll_y > max_scroll {
            doc.scroll_y = max_scroll;
        }
        let max_x = doc
            .content_max_width()
            .saturating_sub(text_w.saturating_sub(4).max(1));
        if doc.scroll_x > max_x {
            doc.scroll_x = max_x;
        }
        let virt_total = max_scroll + body_h;
        let thumb_h = if max_scroll == 0 || virt_total <= body_h {
            0
        } else {
            ((body_h * body_h) / virt_total).clamp(1, body_h)
        };
        let thumb_y = if thumb_h == 0 || body_h <= thumb_h {
            0
        } else {
            (doc.scroll_y.min(max_scroll) * (body_h - thumb_h)) / max_scroll.max(1)
        };

        for i in 0..body_h {
            let mut rb = RowBuf::new(start_row + i + 1, cols, t.fg, t.bg);
            let mut row_bg = t.bg;
            if let Some(row_item) = parsed.get(doc.scroll_y + i) {
                match row_item {
                    DiffRow::Banner {
                        rel,
                        adds,
                        dels,
                        base,
                    } => {
                        row_bg = t.bar_bg;
                        rb.push(" ⎇ ", Style::new().fg(t.accent).bg(row_bg).bold());
                        let stats = format!(" +{adds} -{dels} · vs {base} ");
                        let name_cap = cols.saturating_sub(rb.used + str_width(&stats) + 2);
                        rb.push(
                            &truncate(rel, name_cap),
                            Style::new().fg(t.heading_fg).bg(row_bg).bold(),
                        );
                        rb.push("  ", Style::new().bg(row_bg));
                        rb.push(
                            &format!("+{adds}"),
                            Style::new().fg(t.git_added).bg(row_bg).bold(),
                        );
                        rb.push(" ", Style::new().bg(row_bg));
                        rb.push(
                            &format!("-{dels}"),
                            Style::new().fg(t.err_fg).bg(row_bg).bold(),
                        );
                        if cols > rb.used + base.len() + 7 {
                            rb.push(
                                &format!("  vs {base}"),
                                Style::new().fg(t.dim_fg).bg(row_bg),
                            );
                        }
                    }
                    DiffRow::Hunk { new_ln, ctx } => {
                        row_bg = t.hunk_bg;
                        let hdr = if ctx.is_empty() {
                            format!(" ── Line {new_ln} ")
                        } else {
                            format!(" ── Line {new_ln} · {ctx} ")
                        };
                        let shown = truncate(&hdr, cols.saturating_sub(2));
                        rb.push(&shown, Style::new().fg(t.hunk_fg).bg(row_bg).bold());
                        let pad = cols.saturating_sub(rb.used + 2);
                        rb.push_repeat('─', pad, Style::new().fg(t.border).bg(row_bg));
                    }
                    DiffRow::Info(msg) => {
                        rb.push("  ", Style::new().bg(row_bg));
                        rb.push(
                            &truncate(msg, cols.saturating_sub(4)),
                            Style::new().fg(t.muted_fg).bg(row_bg),
                        );
                    }
                    DiffRow::Line {
                        old_ln,
                        new_ln,
                        sign,
                        code,
                    } => {
                        let (lbg, sign_fg) = match sign {
                            '+' => (t.add_bg, t.git_added),
                            '-' => (t.del_bg, t.err_fg),
                            _ => (t.bg, t.gutter_fg),
                        };
                        row_bg = lbg;
                        if gutter_w >= 12 {
                            let o_str = old_ln
                                .map(|n| format!("{n:>4}"))
                                .unwrap_or_else(|| "    ".into());
                            let n_str = new_ln
                                .map(|n| format!("{n:>4}"))
                                .unwrap_or_else(|| "    ".into());
                            rb.push(&o_str, Style::new().fg(t.gutter_fg).bg(row_bg));
                            rb.push(" ", Style::new().bg(row_bg));
                            rb.push(
                                &n_str,
                                Style::new()
                                    .fg(if *sign == '+' { t.git_added } else { t.gutter_fg })
                                    .bg(row_bg),
                            );
                            rb.push("│", Style::new().fg(t.border).bg(row_bg));
                            rb.push(
                                &format!("{sign}"),
                                Style::new().fg(sign_fg).bg(row_bg).bold(),
                            );
                            rb.push(" ", Style::new().bg(row_bg));
                        } else {
                            let ln_str = new_ln
                                .or(*old_ln)
                                .map(|n| format!("{n:>4}"))
                                .unwrap_or_else(|| "    ".into());
                            rb.push(&ln_str, Style::new().fg(t.gutter_fg).bg(row_bg));
                            rb.push("│", Style::new().fg(t.border).bg(row_bg));
                            rb.push(
                                &format!("{sign}"),
                                Style::new().fg(sign_fg).bg(row_bg).bold(),
                            );
                            rb.push(" ", Style::new().bg(row_bg));
                        }

                        // Render real syntax highlighting of the file's language over the diff tint!
                        let spans = highlight_line(code, lang, t);
                        let mut vis_col = 0usize;
                        let view_end = doc.scroll_x + text_w;
                        for sp in spans {
                            for ch in sp.text.chars() {
                                let cw = if ch == '\t' {
                                    4
                                } else {
                                    UnicodeWidthChar::width(ch).unwrap_or(1)
                                };
                                if vis_col + cw > doc.scroll_x && vis_col < view_end {
                                    if ch == '\t' {
                                        rb.push("    ", sp.style.bg(row_bg));
                                    } else {
                                        let mut buf = [0u8; 4];
                                        rb.push(ch.encode_utf8(&mut buf), sp.style.bg(row_bg));
                                    }
                                }
                                vis_col += cw;
                                if vis_col >= view_end {
                                    break;
                                }
                            }
                            if vis_col >= view_end {
                                break;
                            }
                        }
                    }
                }
            } else {
                rb.push("  ~", Style::new().fg(t.guide_fg).bg(t.bg));
            }
            let on_thumb = thumb_h > 0 && i >= thumb_y && i < thumb_y + thumb_h;
            rows_out.push(rb.finish_with_scrollbar(row_bg, t.bg, on_thumb, t.thumb_fg));
        }
    }

    fn draw_hscrollbar(
        &self,
        rows_out: &mut Vec<String>,
        hl: (usize, usize, usize, usize, usize, usize),
        cols: usize,
        t: &Theme,
    ) {
        let (hrow, left_x, track_x0, track_x1, text_w, max_x) = hl;
        let Some(doc) = self.top_doc_idx().and_then(|i| self.docs.get(i)) else {
            return;
        };
        let scroll_x = doc.scroll_x.min(max_x);
        let content_w = doc.content_max_width().max(text_w + scroll_x).max(1);
        let has_arrows = track_x0 > left_x;
        let track_len = track_x1.saturating_sub(track_x0);

        let mut rb = RowBuf::new(hrow + 1, cols, t.dim_fg, t.bg);
        if left_x > 0 {
            rb.push(&" ".repeat(left_x), Style::new().bg(t.bg));
        }
        if has_arrows {
            let left_fg = if scroll_x > 0 { t.muted_fg } else { t.guide_fg };
            rb.push("◂", Style::new().fg(left_fg).bg(t.bg));
        }
        if track_len > 0 {
            let thumb_w = ((track_len * text_w) / content_w).clamp(2.min(track_len), track_len);
            let thumb_x = if max_x == 0 || track_len <= thumb_w {
                0
            } else {
                (scroll_x * (track_len - thumb_w)) / max_x
            };
            let thumb_fg = if self.dragging_hscrollbar {
                t.accent
            } else {
                t.thumb_fg
            };
            if thumb_x > 0 {
                rb.push(&"─".repeat(thumb_x), Style::new().fg(t.border).bg(t.bg));
            }
            rb.push(&"━".repeat(thumb_w), Style::new().fg(thumb_fg).bg(t.bg));
            let after = track_len.saturating_sub(thumb_x + thumb_w);
            if after > 0 {
                rb.push(&"─".repeat(after), Style::new().fg(t.border).bg(t.bg));
            }
        }
        if has_arrows {
            let right_fg = if scroll_x < max_x { t.muted_fg } else { t.guide_fg };
            rb.push("▸", Style::new().fg(right_fg).bg(t.bg));
        }
        rows_out.push(rb.finish(t.bg));
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_image_body_at(
        &mut self,
        doc_idx: usize,
        start_row: usize,
        rows_out: &mut Vec<String>,
        suffix: &mut String,
        cols: usize,
        body_h: usize,
        cell_px: (f32, f32),
        t: &Theme,
    ) {
        for i in 0..body_h {
            let rb = RowBuf::new(start_row + i + 1, cols, t.fg, t.bg);
            rows_out.push(rb.finish(t.bg));
        }
        if let Some(ref img) = self.docs[doc_idx].image {
            let img_id = (self.docs[doc_idx].id as u32).saturating_add(10);
            let key = (
                img.png_path.clone(),
                self.docs[doc_idx].disk_mtime,
                img_id,
                cols,
                body_h,
                cell_px.0.to_bits(),
                cell_px.1.to_bits(),
            );
            // Cache Kitty graphics upload: never re-read/re-base64/re-transmit MBs on every redraw!
            if self.last_image_key.as_ref() != Some(&key) {
                if let Some(seq) =
                    render_kitty_image(img, img_id, 0, start_row, cols, body_h, cell_px)
                {
                    suffix.push_str(&seq);
                    self.last_image_key = Some(key);
                }
            }
        } else {
            let mid = body_h / 2;
            let name = self.docs[doc_idx]
                .path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("image")
                .to_string();
            let can_web = !self.docs[doc_idx].external
                && LiveServer::is_previewable(&self.docs[doc_idx].path);
            let mut rb = RowBuf::new(start_row + mid + 1, cols, t.dim_fg, t.bg);
            let msg = format!("  {name} · Inline preview needs ImageMagick/sips");
            rb.push(&truncate(&msg, cols.saturating_sub(2)), Style::new().fg(t.dim_fg).bg(t.bg));
            if let Some(slot) = rows_out.get_mut(mid) {
                *slot = rb.finish(t.bg);
            }
            if can_web && mid + 2 < body_h {
                let btn_row = mid + 2;
                let mut rb2 = RowBuf::new(start_row + btn_row + 1, cols, t.fg, t.bg);
                rb2.push("  ", Style::new().bg(t.bg));
                let bx0 = rb2.used;
                rb2.push(
                    " ↗ Open in Browser ",
                    Style::new().fg(t.accent_fg).bg(t.accent).bold(),
                );
                let bx1 = rb2.used;
                self.hits.push(HitBox {
                    row: start_row + btn_row,
                    x0: bx0,
                    x1: bx1,
                    action: TabHit::LiveStartOrOpen,
                });
                if let Some(slot) = rows_out.get_mut(btn_row) {
                    *slot = rb2.finish(t.bg);
                }
            }
        }
    }

    fn draw_status_bar(&mut self, rows_out: &mut Vec<String>, row_idx: usize, cols: usize, t: &Theme) {
        if let Some(mut fb) = self.find_bar.take() {
            let (cur_m, total_m) = self.count_find_matches_cached(fb.query.as_str(), fb.case_sensitive);
            let match_lbl = if fb.query.is_empty() {
                String::new()
            } else if total_m == 0 {
                " 0/0 ".to_string()
            } else {
                format!(" {cur_m}/{total_m} ")
            };

            // Row 1: Find bar
            let mut rb = RowBuf::new(row_idx + 1, cols, t.fg, t.bar_bg);
            rb.push(" Find ", Style::new().fg(t.accent).bg(t.bar_bg).bold());
            let find_box_w = (cols * 32 / 100).clamp(14, 34);
            let f_bg = if !fb.focus_replace { t.tab_active_bg } else { t.pill_bg };
            let fx0 = rb.used;
            rb.push(" ", Style::new().bg(f_bg));
            fb.find_x0 = rb.used;
            let f_inner_w = find_box_w.saturating_sub(2).max(4);
            fb.query.render(
                &mut rb,
                f_inner_w,
                !fb.focus_replace,
                "",
                Style::new().fg(t.heading_fg).bg(f_bg),
                Style::new().fg(t.dim_fg).bg(f_bg),
                Style::new().fg(t.accent_fg).bg(t.accent).bold(),
                Style::new().fg(t.heading_fg).bg(t.sel_bg),
                Style::new().fg(t.accent).bg(f_bg),
            );
            let f_end = fx0 + find_box_w;
            if rb.used < f_end {
                rb.push(&" ".repeat(f_end - rb.used), Style::new().bg(f_bg));
            }
            let fx1 = rb.used;
            self.hits.push(HitBox { row: row_idx, x0: fx0, x1: fx1, action: TabHit::FindBox });

            if !match_lbl.is_empty() {
                rb.push(
                    &match_lbl,
                    Style::new()
                        .fg(if total_m == 0 { t.err_fg } else { t.dim_fg })
                        .bg(t.bar_bg),
                );
            } else {
                rb.push(" ", Style::new().bg(t.bar_bg));
            }

            let fpills = [
                (" ▲ ", TabHit::FindPrev, false),
                (" ▼ ", TabHit::FindNext, false),
                (" Aa ", TabHit::FindToggleCase, fb.case_sensitive),
                (if fb.show_replace { " Replace ▴ " } else { " Replace ▾ " }, TabHit::FindToggleReplace, fb.show_replace),
                (" × ", TabHit::FindClose, false),
            ];
            for (lbl, act, active) in fpills {
                if rb.used + str_width(lbl) + 1 > cols {
                    break;
                }
                let x0 = rb.used;
                let st = if active {
                    Style::new().fg(t.accent_fg).bg(t.pill_active_bg).bold()
                } else {
                    Style::new().fg(t.muted_fg).bg(t.pill_bg)
                };
                rb.push(lbl, st);
                let x1 = rb.used;
                self.hits.push(HitBox { row: row_idx, x0, x1, action: act });
                rb.push(" ", Style::new().bg(t.bar_bg));
            }
            if cols > rb.used + 16 {
                rb.push("Tab switch · Esc", Style::new().fg(t.dim_fg).bg(t.bar_bg));
            }
            rows_out.push(rb.finish(t.bar_bg));

            // Optional Row 2: Replace bar
            if fb.show_replace {
                let rrow = row_idx + 1;
                let mut rb = RowBuf::new(rrow + 1, cols, t.fg, t.bar_bg);
                rb.push(" Repl ", Style::new().fg(t.accent).bg(t.bar_bg).bold());
                let r_bg = if fb.focus_replace { t.tab_active_bg } else { t.pill_bg };
                let rx0 = rb.used;
                rb.push(" ", Style::new().bg(r_bg));
                fb.repl_x0 = rb.used;
                fb.replace.render(
                    &mut rb,
                    f_inner_w,
                    fb.focus_replace,
                    "",
                    Style::new().fg(t.heading_fg).bg(r_bg),
                    Style::new().fg(t.dim_fg).bg(r_bg),
                    Style::new().fg(t.accent_fg).bg(t.accent).bold(),
                    Style::new().fg(t.heading_fg).bg(t.sel_bg),
                    Style::new().fg(t.accent).bg(r_bg),
                );
                let r_end = rx0 + find_box_w;
                if rb.used < r_end {
                    rb.push(&" ".repeat(r_end - rb.used), Style::new().bg(r_bg));
                }
                let rx1 = rb.used;
                self.hits.push(HitBox { row: rrow, x0: rx0, x1: rx1, action: TabHit::ReplaceBox });
                rb.push(" ", Style::new().bg(t.bar_bg));

                let rpills = [
                    (" Replace ", TabHit::ReplaceOne, true),
                    (" Replace All ", TabHit::ReplaceAll, false),
                ];
                for (lbl, act, accent) in rpills {
                    if rb.used + str_width(lbl) + 1 > cols {
                        break;
                    }
                    let x0 = rb.used;
                    let st = if accent {
                        Style::new().fg(t.accent_fg).bg(t.pill_active_bg).bold()
                    } else {
                        Style::new().fg(t.muted_fg).bg(t.pill_bg)
                    };
                    rb.push(lbl, st);
                    let x1 = rb.used;
                    self.hits.push(HitBox { row: rrow, x0, x1, action: act });
                    rb.push(" ", Style::new().bg(t.bar_bg));
                }
                if let Some((ref msg, exp)) = self.status_msg {
                    if Instant::now() < exp && cols > rb.used + 4 {
                        rb.push(&truncate(msg, cols - rb.used - 1), Style::new().fg(t.saved_fg).bg(t.bar_bg));
                    }
                }
                rows_out.push(rb.finish(t.bar_bg));
            }
            self.find_bar = Some(fb);
            return;
        }

        let mut rb = RowBuf::new(row_idx + 1, cols, t.fg, t.bar_bg);

        if let Some((ref msg, exp)) = self.status_msg {
            if Instant::now() < exp {
                let is_live_msg = self.live_server.is_some()
                    && (msg.contains("Live Server") || msg.contains("127.0.0.1:"));
                rb.push(" ", Style::new().bg(t.bar_bg));
                let st = if is_live_msg {
                    Style::new().fg(t.link).bg(t.bar_bg).underline()
                } else {
                    Style::new().fg(t.heading_fg).bg(t.bar_bg)
                };
                rb.push(&truncate(msg, cols.saturating_sub(2)), st);
                if is_live_msg {
                    self.hits.push(HitBox {
                        row: row_idx,
                        x0: 0,
                        x1: cols,
                        action: TabHit::LiveStartOrOpen,
                    });
                }
                rows_out.push(rb.finish(t.bar_bg));
                return;
            }
        }

        if let Some((ref url, ref err_opt)) = self.ext_link_banner.clone() {
            rb.push(" ", Style::new().bg(t.bar_bg));
            let copy_lbl = " Copy ";
            let close_lbl = " × ";
            let right_w = str_width(copy_lbl) + 1 + str_width(close_lbl) + 1;
            let hint = match err_opt {
                Some(err) => format!(" · {err}"),
                None => " · Cmd+Click to open".to_string(),
            };
            let max_url_w = cols.saturating_sub(right_w + 10).clamp(16, 72);
            let url_lbl = format!(" ↗ {} ", truncate(url, max_url_w));
            rb.push_link(
                &url_lbl,
                url,
                Style::new().fg(t.link).bg(t.pill_bg).underline(),
            );
            let rem = cols.saturating_sub(rb.used + right_w + 1);
            if rem > 4 {
                rb.push(
                    &truncate(&hint, rem),
                    Style::new().fg(t.dim_fg).bg(t.bar_bg),
                );
            }
            if cols > rb.used + right_w {
                rb.push_spaces(cols - rb.used - right_w, t.bar_bg);
            }
            if rb.used + str_width(copy_lbl) + str_width(close_lbl) + 1 <= cols {
                let cpx0 = rb.used;
                rb.push(copy_lbl, Style::new().fg(t.fg).bg(t.pill_bg));
                self.hits.push(HitBox {
                    row: row_idx,
                    x0: cpx0,
                    x1: rb.used,
                    action: TabHit::CopyExtLink,
                });
                rb.push(" ", Style::new().bg(t.bar_bg));
            }
            if rb.used + str_width(close_lbl) <= cols {
                let cx0 = rb.used;
                rb.push(close_lbl, Style::new().fg(t.muted_fg).bg(t.pill_bg));
                self.hits.push(HitBox {
                    row: row_idx,
                    x0: cx0,
                    x1: rb.used,
                    action: TabHit::DismissExtLink,
                });
                rb.push(" ", Style::new().bg(t.bar_bg));
            }
            rows_out.push(rb.finish(t.bar_bg));
            return;
        }

        let Some(doc) = self.top_doc_idx().and_then(|i| self.docs.get(i)) else {
            rb.push(
                " Ready · Click a file on the left or press Cmd+Shift+O",
                Style::new().fg(t.dim_fg).bg(t.bar_bg),
            );
            rows_out.push(rb.finish(t.bar_bg));
            return;
        };

        if doc.mode == DocMode::Settings {
            rb.push(" ⚙ Settings ", Style::new().fg(t.accent).bg(t.bar_bg).bold());
            let hint = "· Saves live to settings.json · Click or Space to toggle · Esc/Ctrl+W to close";
            let budget = cols.saturating_sub(rb.used + 1);
            if budget > 4 {
                rb.push(&truncate(hint, budget), Style::new().fg(t.dim_fg).bg(t.bar_bg));
            }
            rows_out.push(rb.finish(t.bar_bg));
            return;
        }

        rb.push(" ", Style::new().bg(t.bar_bg));
        if doc.read_only {
            rb.push(
                "\u{f023} External (read-only) ",
                Style::new().fg(t.warn_fg).bg(t.bar_bg).bold(),
            );
        } else if doc.disk_conflict {
            rb.push("⚠ Changed on disk ", Style::new().fg(t.err_fg).bg(t.bar_bg).bold());
        } else if doc.dirty {
            rb.push(
                if doc.external { "⚠ External · ● NOT SAVED YET " } else { "● NOT SAVED YET " },
                Style::new().fg(t.unsaved_fg).bg(t.bar_bg).bold(),
            );
        } else if let Some(ts) = doc.last_saved_at {
            rb.push(
                &format!(
                    "{}✓ Saved {} ",
                    if doc.external { "External · " } else { "" },
                    format_time_hms(ts)
                ),
                Style::new().fg(t.saved_fg).bg(t.bar_bg),
            );
        }

        let mut live_hit: Option<HitBox> = None;
        if let Some(ref srv) = self.live_server {
            let lx0 = rb.used;
            let full_url = if doc.mode == DocMode::Diff && !doc.external {
                let rel_opt = doc
                    .path
                    .strip_prefix(&self.root)
                    .ok()
                    .map(|p| p.to_string_lossy().replace('\\', "/"));
                srv.url_for_diff(rel_opt.as_deref(), doc.diff_base.as_deref())
            } else if !doc.external && LiveServer::is_previewable(&doc.path) {
                srv.url_for_preview(&doc.path)
                    .or_else(|| self.live_url.clone())
                    .unwrap_or_else(|| srv.root_url())
            } else {
                self.live_url.clone().unwrap_or_else(|| srv.root_url())
            };
            let lbl = format!(" ↗ http://127.0.0.1:{} ", srv.port());
            rb.push_link(
                &lbl,
                &full_url,
                Style::new().fg(t.link).bg(t.pill_bg).underline(),
            );
            let lx1 = rb.used;
            live_hit = Some(HitBox {
                row: row_idx,
                x0: lx0,
                x1: lx1,
                action: TabHit::LiveStartOrOpen,
            });
            rb.push(" ", Style::new().bg(t.bar_bg));
        }
        let cur_diag = doc.diagnostics.iter().find(|d| d.line == doc.row);
        let err_count = doc.diagnostics.iter().filter(|d| d.is_error).count();
        let warn_count = doc.diagnostics.len().saturating_sub(err_count);
        let mut diag_hit: Option<HitBox> = None;
        if err_count > 0 || warn_count > 0 {
            let dx0 = rb.used;
            let (badge, bfg) = if err_count > 0 && warn_count > 0 {
                (format!(" ✗ {err_count} ⚠ {warn_count} "), t.err_fg)
            } else if err_count > 0 {
                (format!(" ✗ {err_count} "), t.err_fg)
            } else {
                (format!(" ⚠ {warn_count} "), t.warn_fg)
            };
            rb.push(&badge, Style::new().fg(bfg).bg(t.pill_bg).bold());
            let dx1 = rb.used;
            diag_hit = Some(HitBox {
                row: row_idx,
                x0: dx0,
                x1: dx1,
                action: TabHit::DiagInspect,
            });
            rb.push(" ", Style::new().bg(t.bar_bg));
        }
        let rel = doc
            .path
            .strip_prefix(&self.root)
            .unwrap_or(&doc.path)
            .to_string_lossy()
            .replace('/', " › ");

        // Compact clickable action pills in the status bar so Row 0 stays 100% open for normal tabs!
        let mut bar_pills: Vec<(&str, TabHit, bool)> = Vec::new();
        if !self.closed_tabs.is_empty() {
            bar_pills.push((" ↺ ", TabHit::ReopenTab, false));
        }
        if doc.mode == DocMode::Edit {
            bar_pills.push((" Wrap ", TabHit::ToggleWrap, self.settings.soft_wrap));
        }
        if (doc.mode == DocMode::Image || doc.mode == DocMode::MarkdownPreview)
            && !doc.external
            && LiveServer::is_previewable(&doc.path)
        {
            let lbl = if cols >= 78 { " ↗ Browser " } else { " ↗ Web " };
            bar_pills.push((lbl, TabHit::LiveStartOrOpen, false));
        }
        if doc.mode != DocMode::Image && doc.mode != DocMode::Binary {
            let is_diff = doc.mode == DocMode::Diff;
            let has_changes = !doc.gutter_marks.is_empty()
                || (is_diff && doc.diff_lines.iter().any(|l| l.starts_with("@@ ")));
            if has_changes && cols >= 78 {
                bar_pills.push((" ▲ ", TabHit::HunkPrev, false));
                bar_pills.push((" ▼ ", TabHit::HunkNext, false));
            }
            if is_diff && !doc.external {
                bar_pills.push((" ↗ Web ", TabHit::OpenDiffBrowser, false));
            }
            bar_pills.push((" Diff ", TabHit::ToggleDiff, is_diff));
        }
        let split_lbl = if cols >= 64 { " ◫ ▾ " } else { " ◫ " };
        bar_pills.push((split_lbl, TabHit::ToggleSplitMenu, self.split_menu_open));

        let pills_w: usize = bar_pills.iter().map(|(s, _, _)| str_width(s) + 1).sum();
        let right = if doc.mode == DocMode::Image {
            if let Some(ref img) = doc.image {
                format!("{}×{}  Image ", img.width, img.height)
            } else {
                "Image ".into()
            }
        } else if doc.mode == DocMode::MarkdownPreview {
            "Preview ".into()
        } else if doc.mode == DocMode::Diff {
            String::new()
        } else if cols < 82 {
            format!("Ln {},Col {} ", doc.row + 1, doc.col + 1)
        } else {
            let indent = if doc.indent_unit == "\t" {
                "Tab".to_string()
            } else {
                format!("{} sp", doc.indent_unit.len())
            };
            let ext = doc
                .path
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let lsp_badge = if !self.is_trusted() {
                " · Restricted".to_string()
            } else if let Some(c) = self.lsp_clients.get(&ext) {
                format!(" · LSP: {}", c.label)
            } else if self.lsp_starting.contains(&ext) {
                " · LSP…".to_string()
            } else {
                " · Def ✓".to_string()
            };
            format!(
                "Ln {}, Col {} · {} · {}{} ",
                doc.row + 1,
                doc.col + 1,
                indent,
                doc.lang.label(),
                lsp_badge
            )
        };

        let rw = str_width(&right);
        let right_total = pills_w + rw;
        let left_budget = cols.saturating_sub(rb.used + right_total + 3);
        let hovered_md_link = match self.hovered_hit(self.hover) {
            Some(TabHit::MarkdownLink { target, .. }) => Some(target),
            _ => None,
        };
        if let Some(target) = hovered_md_link {
            rb.push("↗ ", Style::new().fg(t.link).bg(t.bar_bg).bold());
            rb.push(
                &truncate(&target, left_budget),
                Style::new().fg(t.link).bg(t.bar_bg),
            );
        } else if let Some(d) = cur_diag {
            rb.push("· ", Style::new().fg(t.dim_fg).bg(t.bar_bg));
            rb.push(
                &truncate(&d.message, left_budget),
                Style::new()
                    .fg(if d.is_error { t.err_fg } else { t.warn_fg })
                    .bg(t.bar_bg),
            );
        } else if self.live_remote_control_off && left_budget >= 18 {
            let hint = "Cmd/Ctrl+Click link (or enable Rex Remote Control)";
            rb.push(
                &truncate(hint, left_budget),
                Style::new().fg(t.dim_fg).bg(t.bar_bg),
            );
        } else if left_budget > 4 {
            rb.push("· ", Style::new().fg(t.dim_fg).bg(t.bar_bg));
            rb.push(
                &truncate(&rel, left_budget),
                Style::new().fg(t.muted_fg).bg(t.bar_bg),
            );
        }

        let mut extra_hits: Vec<HitBox> = Vec::new();
        if cols > rb.used + right_total {
            rb.push(&" ".repeat(cols - rb.used - right_total), Style::new().bg(t.bar_bg));
            for (lbl, act, active) in bar_pills {
                let x0 = rb.used;
                let st = if active {
                    Style::new().fg(t.accent_fg).bg(t.pill_active_bg).bold()
                } else {
                    Style::new().fg(t.muted_fg).bg(t.pill_bg)
                };
                rb.push(lbl, st);
                extra_hits.push(HitBox {
                    row: row_idx,
                    x0,
                    x1: rb.used,
                    action: act,
                });
                rb.push(" ", Style::new().bg(t.bar_bg));
            }
            rb.push(&right, Style::new().fg(t.dim_fg).bg(t.bar_bg));
        } else if cols > rb.used + rw {
            rb.push(&" ".repeat(cols - rb.used - rw), Style::new().bg(t.bar_bg));
            rb.push(&right, Style::new().fg(t.dim_fg).bg(t.bar_bg));
        }

        rows_out.push(rb.finish(t.bar_bg));
        if let Some(h) = live_hit {
            self.hits.push(h);
        }
        if let Some(h) = diag_hit {
            self.hits.push(h);
        }
        self.hits.extend(extra_hits);
    }

    fn hovered_hit(&self, pos: Option<(usize, usize)>) -> Option<TabHit> {
        let (r, c) = pos?;
        self.hits
            .iter()
            .find(|h| h.row == r && c >= h.x0 && c < h.x1)
            .map(|h| h.action.clone())
    }

    fn shift_held(&self) -> bool {
        self.shift_l || self.shift_r
    }

    fn cmd_held(&self) -> bool {
        self.cmd_l || self.cmd_r
    }

    fn clear_held_mods(&mut self) {
        self.shift_l = false;
        self.shift_r = false;
        self.cmd_l = false;
        self.cmd_r = false;
    }

    fn handle_event(&mut self, ev: Event, sz: TermSize) -> (bool, bool) {
        match ev {
            Event::ModifierKey { key, pressed } => {
                match key {
                    ModKey::LeftShift => self.shift_l = pressed,
                    ModKey::RightShift => self.shift_r = pressed,
                    ModKey::LeftCmd => self.cmd_l = pressed,
                    ModKey::RightCmd => self.cmd_r = pressed,
                    _ => {}
                }
                return (true, false);
            }
            Event::Focus(focused) => {
                self.clear_held_mods();
                if !focused && self.settings.autosave {
                    let mut saved_paths: Vec<(PathBuf, Lang)> = Vec::new();
                    let sibling_check: Vec<bool> = self
                        .docs
                        .iter()
                        .map(|d| {
                            d.dirty
                                && !d.read_only
                                && !d.disk_conflict
                                && !self.sibling_copies_of(&d.path).is_empty()
                        })
                        .collect();
                    for (d, should_flush) in self.docs.iter_mut().zip(sibling_check) {
                        if should_flush && d.save(false).is_ok() {
                            saved_paths.push((d.path.clone(), d.lang));
                        }
                    }
                    if !saved_paths.is_empty() {
                        if let Some(ref srv) = self.live_server {
                            srv.notify_change();
                        }
                        self.notify_sidebar_refresh();
                        for (p, lang) in saved_paths {
                            self.notify_siblings_saved(&p);
                            self.queue_lint(&p, lang);
                        }
                        return (true, true);
                    }
                }
                return (true, false);
            }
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
            Event::Paste(text) => {
                if let Some(tid) = self.focused_term_id() {
                    if let Some(tm) = self.term_by_id_mut(tid) {
                        tm.vt.scroll_to_bottom();
                        if tm.vt.bracketed_paste {
                            tm.write_input(b"\x1b[200~");
                            tm.write_input(text.as_bytes());
                            tm.write_input(b"\x1b[201~");
                        } else {
                            tm.write_input(text.as_bytes());
                        }
                    }
                } else if let Some(ref mut fb) = self.find_bar {
                    if fb.focus_replace {
                        fb.replace.insert_str(&text);
                    } else if fb.query.insert_str(&text) {
                        self.find_next(true);
                    }
                } else if let Some(doc) = self.cur_mut() {
                    if doc.mode == DocMode::Edit {
                        if doc.read_only {
                            self.set_msg("External file is read-only · click [ Unlock ] to edit");
                        } else {
                            doc.insert_str(&text);
                        }
                    }
                }
            }
            Event::Mouse { kind, col, row, mut mods } => {
                mods.shift |= self.shift_held();
                mods.cmd |= self.cmd_held();
                if matches!(kind, MouseKind::Move) {
                    let prev_hit = self.hovered_hit(self.hover);
                    self.hover = Some((row, col));
                    let next_hit = self.hovered_hit(self.hover);
                    // Zero redraws when moving mouse over code text!
                    return (true, prev_hit != next_hit);
                }
                self.hover = Some((row, col));
                let top_term = self.has_top_term();
                let split_info = self.split_layout(sz);
                let ed_sz = self.editor_area_sz(sz);
                let bot_tid = self.bot_term_id();
                let top_tid = self.top_term_id();
                let bot_doc = self.bot_doc_idx();
                // Helper: is `row` inside an active embedded terminal body (TOP OR BOTTOM split)?
                // Returns `Some((tid, term_row, term_h, is_bottom_split))`
                let term_region = |r: usize| -> Option<(u64, usize, usize, bool)> {
                    if let Some((_, ttop, th)) = split_info {
                        if r >= ttop && r < ttop + th {
                            let tid = bot_tid?;
                            return Some((tid, r - ttop, th, true));
                        }
                    }
                    if top_term {
                        let tid = top_tid?;
                        let th = ed_sz.rows.saturating_sub(2);
                        if r >= 1 && r < 1 + th {
                            return Some((tid, r - 1, th, false));
                        }
                    }
                    None
                };
                // Helper: is `row` inside a file body in the bottom split?
                // Returns `Some((doc_idx, bot_top, doc_body_h))`
                let bot_doc_region = |r: usize| -> Option<(usize, usize, usize)> {
                    let (_, btop, bh) = split_info?;
                    let doc_idx = bot_doc?;
                    let doc_h = if bh >= 2 { bh - 1 } else { bh };
                    if r >= btop && r < btop + doc_h {
                        Some((doc_idx, btop, doc_h))
                    } else {
                        None
                    }
                };

                match kind {
                    MouseKind::Move => return (true, false),
                    MouseKind::ScrollUp => {
                        if self.incoming_offer.is_some() {
                            return (true, false);
                        }
                        if row == 0 {
                            self.tab_follow_active = false;
                            self.tab_scroll = self.tab_scroll.saturating_sub(1);
                            return (true, true);
                        }
                        // Swipe/scroll UP on the split divider grows the bottom panel (iPad-friendly!)
                        if let Some((div_row, _, _)) = split_info {
                            if row == div_row {
                                self.split_term_frac = (self.split_term_frac + 0.06).min(0.78);
                                self.sync_term_sizes(sz);
                                return (true, true);
                            }
                        }
                        if let Some((tid, tr, _, _)) = term_region(row) {
                            if let Some(tm) = self.term_by_id_mut(tid) {
                                if tm.vt.mouse_mode != 0 && !mods.shift {
                                    if let Some(seq) = encode_mouse_sgr(kind, col, tr, mods) {
                                        tm.write_input(&seq);
                                    }
                                } else {
                                    tm.vt.scroll_up(3);
                                }
                            }
                            return (true, true);
                        }
                        if let Some((d_idx, _, doc_h)) = bot_doc_region(row) {
                            let max_x = self.doc_max_scroll_x(d_idx, sz.cols);
                            let sb = self.settings.scroll_beyond_last_line;
                            if let Some(doc) = self.docs.get_mut(d_idx) {
                                if mods.shift {
                                    doc.scroll_by_opts(0, -4, doc_h, max_x, sb);
                                } else {
                                    doc.scroll_by_opts(-1, 0, doc_h, max_x, sb);
                                }
                            }
                            return (true, true);
                        }
                        let body_h = self.body_height(ed_sz);
                        let max_x = self.max_scroll_x(ed_sz);
                        let sb = self.settings.scroll_beyond_last_line;
                        let on_hbar = self.hscroll_layout(ed_sz).is_some_and(|(hr, ..)| row == hr);
                        if let Some(d_idx) = self.top_doc_idx() {
                            if let Some(doc) = self.docs.get_mut(d_idx) {
                                if mods.shift || on_hbar {
                                    doc.scroll_by_opts(0, -4, body_h, max_x, sb);
                                } else {
                                    doc.scroll_by_opts(-1, 0, body_h, max_x, sb);
                                }
                            }
                        }
                    }
                    MouseKind::ScrollDown => {
                        if self.incoming_offer.is_some() {
                            return (true, false);
                        }
                        if row == 0 {
                            self.tab_follow_active = false;
                            if self.tab_scroll + 1 < self.tab_order.len() {
                                self.tab_scroll += 1;
                            }
                            return (true, true);
                        }
                        // Swipe/scroll DOWN on the split divider shrinks the bottom panel (iPad-friendly!)
                        if let Some((div_row, _, _)) = split_info {
                            if row == div_row {
                                self.split_term_frac = (self.split_term_frac - 0.06).max(0.15);
                                self.sync_term_sizes(sz);
                                return (true, true);
                            }
                        }
                        if let Some((tid, tr, _, _)) = term_region(row) {
                            if let Some(tm) = self.term_by_id_mut(tid) {
                                if tm.vt.mouse_mode != 0 && !mods.shift {
                                    if let Some(seq) = encode_mouse_sgr(kind, col, tr, mods) {
                                        tm.write_input(&seq);
                                    }
                                } else {
                                    tm.vt.scroll_down(3);
                                }
                            }
                            return (true, true);
                        }
                        if let Some((d_idx, _, doc_h)) = bot_doc_region(row) {
                            let max_x = self.doc_max_scroll_x(d_idx, sz.cols);
                            let sb = self.settings.scroll_beyond_last_line;
                            if let Some(doc) = self.docs.get_mut(d_idx) {
                                if mods.shift {
                                    doc.scroll_by_opts(0, 4, doc_h, max_x, sb);
                                } else {
                                    doc.scroll_by_opts(1, 0, doc_h, max_x, sb);
                                }
                            }
                            return (true, true);
                        }
                        let body_h = self.body_height(ed_sz);
                        let max_x = self.max_scroll_x(ed_sz);
                        let sb = self.settings.scroll_beyond_last_line;
                        let on_hbar = self.hscroll_layout(ed_sz).is_some_and(|(hr, ..)| row == hr);
                        if let Some(d_idx) = self.top_doc_idx() {
                            if let Some(doc) = self.docs.get_mut(d_idx) {
                                if mods.shift || on_hbar {
                                    doc.scroll_by_opts(0, 4, body_h, max_x, sb);
                                } else {
                                    doc.scroll_by_opts(1, 0, body_h, max_x, sb);
                                }
                            }
                        }
                    }
                    MouseKind::ScrollLeft => {
                        if row == 0 {
                            self.tab_follow_active = false;
                            self.tab_scroll = self.tab_scroll.saturating_sub(1);
                            return (true, true);
                        }
                        if let Some((d_idx, _, doc_h)) = bot_doc_region(row) {
                            let max_x = self.doc_max_scroll_x(d_idx, sz.cols);
                            let sb = self.settings.scroll_beyond_last_line;
                            if let Some(doc) = self.docs.get_mut(d_idx) {
                                doc.scroll_by_opts(0, -4, doc_h, max_x, sb);
                            }
                            return (true, true);
                        }
                        let body_h = self.body_height(ed_sz);
                        let max_x = self.max_scroll_x(ed_sz);
                        let sb = self.settings.scroll_beyond_last_line;
                        if let Some(d_idx) = self.top_doc_idx() {
                            if let Some(doc) = self.docs.get_mut(d_idx) {
                                doc.scroll_by_opts(0, -4, body_h, max_x, sb);
                            }
                        }
                    }
                    MouseKind::ScrollRight => {
                        if row == 0 {
                            self.tab_follow_active = false;
                            if self.tab_scroll + 1 < self.tab_order.len() {
                                self.tab_scroll += 1;
                            }
                            return (true, true);
                        }
                        if let Some((d_idx, _, doc_h)) = bot_doc_region(row) {
                            let max_x = self.doc_max_scroll_x(d_idx, sz.cols);
                            let sb = self.settings.scroll_beyond_last_line;
                            if let Some(doc) = self.docs.get_mut(d_idx) {
                                doc.scroll_by_opts(0, 4, doc_h, max_x, sb);
                            }
                            return (true, true);
                        }
                        let body_h = self.body_height(ed_sz);
                        let max_x = self.max_scroll_x(ed_sz);
                        let sb = self.settings.scroll_beyond_last_line;
                        if let Some(d_idx) = self.top_doc_idx() {
                            if let Some(doc) = self.docs.get_mut(d_idx) {
                                doc.scroll_by_opts(0, 4, body_h, max_x, sb);
                            }
                        }
                    }
                    MouseKind::Down(MouseBtn::Middle) => {
                        if let Some(hit) = self
                            .hits
                            .iter()
                            .find(|h| h.row == row && col >= h.x0 && col < h.x1)
                            .cloned()
                        {
                            match hit.action {
                                TabHit::SelectDoc(id) | TabHit::CloseDoc(id) => {
                                    self.close_doc_by_id(id);
                                    return (true, true);
                                }
                                TabHit::TermSelect(id) | TabHit::TermClose(id) => {
                                    self.close_term_tab(id);
                                    return (true, true);
                                }
                                TabHit::SplitSelect(item) | TabHit::SplitCloseTab(item) => {
                                    self.close_unified_tab(item);
                                    return (true, true);
                                }
                                TabHit::MarkdownLink { doc_idx, target } => {
                                    self.open_markdown_link_opts(doc_idx, &target, sz, true);
                                    return (true, true);
                                }
                                _ => {}
                            }
                        }
                        if let Some((tid, tr, _, _)) = term_region(row) {
                            if let Some(tm) = self.term_by_id_mut(tid) {
                                if tm.vt.mouse_mode != 0 && !mods.shift {
                                    if let Some(seq) = encode_mouse_sgr(kind, col, tr, mods) {
                                        tm.write_input(&seq);
                                    }
                                }
                            }
                        }
                    }
                    MouseKind::Down(MouseBtn::Right) => {
                        // Right-clicking a Markdown link opens it to the side!
                        if let Some(TabHit::MarkdownLink { doc_idx, target }) = self
                            .hits
                            .iter()
                            .find(|h| h.row == row && col >= h.x0 && col < h.x1)
                            .map(|h| h.action.clone())
                        {
                            self.open_markdown_link_opts(doc_idx, &target, sz, true);
                            return (true, true);
                        }
                        // Right-clicking the live agent pill on Row 0 opens the inline Agent Action Bar!
                        if row == 0 {
                            if let Some(hit) = self
                                .hits
                                .iter()
                                .find(|h| h.row == 0 && col >= h.x0 && col < h.x1)
                                .cloned()
                            {
                                match hit.action {
                                    TabHit::AgentToggle(bid) | TabHit::AgentMenu(bid) => {
                                        self.agent_menu_block = Some(bid);
                                        return (true, true);
                                    }
                                    _ => {}
                                }
                            }
                            if let Some(&(_, _, item)) = self
                                .top_tab_slots
                                .iter()
                                .find(|&&(x0, x1, _)| col >= x0 && col < x1)
                            {
                                self.enter_move_mode(MoveBarOrigin::Top, false, Some(item));
                                return (true, true);
                            }
                        } else if let Some((div_row, _, _)) = split_info {
                            if row == div_row {
                                if let Some(&(_, _, item)) = self
                                    .bot_tab_slots
                                    .iter()
                                    .find(|&&(x0, x1, _)| col >= x0 && col < x1)
                                {
                                    self.enter_move_mode(MoveBarOrigin::Bottom, false, Some(item));
                                    return (true, true);
                                }
                            }
                        }
                        if let Some((tid, tr, _, _)) = term_region(row) {
                            if let Some(tm) = self.term_by_id_mut(tid) {
                                if tm.vt.mouse_mode != 0 && !mods.shift {
                                    if let Some(seq) = encode_mouse_sgr(kind, col, tr, mods) {
                                        tm.write_input(&seq);
                                    }
                                }
                            }
                            return (true, true);
                        }
                        if let Some((d_idx, btop, _)) = bot_doc_region(row) {
                            self.split_focus_term = true;
                            self.sync_active_doc();
                            self.click_body_pos_in(d_idx, btop, true, row, col, false);
                            self.goto_definition();
                            return (true, true);
                        }
                        let body_end = 1 + self.body_height(ed_sz);
                        if !top_term && row >= 1 && row < body_end {
                            self.split_focus_term = false;
                            self.sync_active_doc();
                            self.click_body_pos(row, col, false);
                            self.goto_definition();
                        }
                    }
                    MouseKind::Down(MouseBtn::Left) => {
                        if let Some(hit) = self
                            .hits
                            .iter()
                            .find(|h| h.row == row && col >= h.x0 && col < h.x1)
                            .cloned()
                        {
                            if matches!(hit.action, TabHit::FindBox | TabHit::ReplaceBox) {
                                let now = Instant::now();
                                let clicks = if self.last_click.0 == row
                                    && self.last_click.1 == col
                                    && now.duration_since(self.last_click.2) < Duration::from_millis(450)
                                {
                                    (self.last_click.3 % 3) + 1
                                } else {
                                    1
                                };
                                self.last_click = (row, col, now, clicks);
                                if let Some(ref mut fb) = self.find_bar {
                                    let is_repl = hit.action == TabHit::ReplaceBox;
                                    if is_repl {
                                        fb.show_replace = true;
                                    }
                                    fb.focus_replace = is_repl;
                                    let x0 = if is_repl { fb.repl_x0 } else { fb.find_x0 };
                                    let rel = col.saturating_sub(x0);
                                    let inp = if is_repl { &mut fb.replace } else { &mut fb.query };
                                    match clicks {
                                        1 => {
                                            inp.click(rel, is_extend_selection_click(mods));
                                            fb.dragging = true;
                                        }
                                        2 => {
                                            inp.select_word_at(rel);
                                            fb.dragging = false;
                                        }
                                        _ => {
                                            inp.select_all();
                                            fb.dragging = false;
                                        }
                                    }
                                }
                                return (true, true);
                            }
                            if let TabHit::MarkdownLink { doc_idx, target } = hit.action {
                                let to_side = mods.cmd || mods.alt || mods.ctrl;
                                self.open_markdown_link_opts(doc_idx, &target, sz, to_side);
                                return (true, true);
                            }
                            // Arm intra-pane tab drag when pressing on a tab label (not its `×` close button!)
                            let drag_arm = match &hit.action {
                                TabHit::SelectDoc(id) => Some((UnifiedTab::Doc(*id), DragSourceBar::Top)),
                                TabHit::TermSelect(id) => Some((UnifiedTab::Term(*id), DragSourceBar::Top)),
                                TabHit::SplitSelect(item) => Some((*item, DragSourceBar::Bottom)),
                                _ => None,
                            };
                            self.run_hit(hit.action, sz);
                            if let Some((item, source_bar)) = drag_arm {
                                self.tab_drag = Some(TabDrag {
                                    item,
                                    source_bar,
                                    start_row: row,
                                    start_col: col,
                                    cur_row: row,
                                    cur_col: col,
                                    active: false,
                                });
                            }
                            return (true, true);
                        }
                        if self.incoming_offer.is_some() {
                            return (true, false);
                        }
                        // Dragging the bottom split divider bar smoothly resizes the panel!
                        if let Some((div_row, _, _)) = split_info {
                            if row == div_row {
                                self.dragging_split_divider = true;
                                self.split_focus_term = true;
                                self.sync_active_doc();
                                return (true, true);
                            }
                        }
                        // Click inside embedded terminal body (TOP pane OR BOTTOM split)
                        if let Some((tid, tr, th, is_bot)) = term_region(row) {
                            self.split_focus_term = is_bot;
                            self.sync_active_doc();
                            if col + 1 >= sz.cols {
                                if let Some(tm) = self.term_by_id_mut(tid) {
                                    let sb = tm.vt.max_scroll();
                                    if sb > 0 && th > 1 {
                                        let frac = (th - 1 - tr.min(th - 1)) as f64 / (th - 1) as f64;
                                        tm.vt.scroll_offset = (frac * sb as f64).round() as usize;
                                    }
                                }
                                self.dragging_term_scrollbar = true;
                                return (true, true);
                            }
                            // Check for Ctrl/Cmd/Alt+click on an OSC 8 link inside the terminal
                            let link_url = if mods.ctrl || mods.cmd || mods.alt {
                                self.term_by_id(tid).and_then(|tm| {
                                    let cell = tm.vt.visible_row(tr)?.get(col)?;
                                    tm.vt.link_url(cell.link_id).map(|s| s.to_string())
                                })
                            } else {
                                None
                            };
                            if let Some(url) = link_url {
                                self.spawn_external_url_open(url);
                                return (true, true);
                            }
                            if let Some(tm) = self.term_by_id_mut(tid) {
                                if tm.vt.mouse_mode != 0 && !mods.shift {
                                    if let Some(seq) = encode_mouse_sgr(kind, col, tr, mods) {
                                        tm.write_input(&seq);
                                    }
                                } else {
                                    tm.sel_anchor = Some((tr, col));
                                    tm.sel_cursor = Some((tr, col));
                                    tm.dragging_sel = true;
                                }
                            }
                            return (true, true);
                        }
                        // Click inside a FILE docked in the bottom split!
                        if let Some((d_idx, btop, doc_h)) = bot_doc_region(row) {
                            self.split_focus_term = true;
                            self.sync_active_doc();
                            if col + 1 >= sz.cols {
                                self.jump_doc_scrollbar(d_idx, row, btop, doc_h);
                                self.dragging_bot_scrollbar = true;
                                return (true, true);
                            }
                            if self.docs[d_idx].mode == DocMode::MarkdownPreview {
                                // Single click focuses preview without yanking into Edit mode;
                                // double-click (or the `Edit` pill / `e`) switches to Edit!
                                let now = Instant::now();
                                let is_double = self.last_click.0 == row
                                    && self.last_click.1 == col
                                    && now.duration_since(self.last_click.2) < Duration::from_millis(400);
                                self.last_click = (row, col, now, if is_double { 2 } else { 1 });
                                if is_double {
                                    self.docs[d_idx].mode = DocMode::Edit;
                                }
                                return (true, true);
                            }
                            if self.docs[d_idx].mode == DocMode::Edit {
                                let now = Instant::now();
                                let clicks = if self.last_click.0 == row
                                    && self.last_click.1 == col
                                    && now.duration_since(self.last_click.2) < Duration::from_millis(400)
                                {
                                    (self.last_click.3 + 1).min(3)
                                } else {
                                    1
                                };
                                let extend = is_extend_selection_click(mods);
                                self.last_click = (row, col, now, clicks);
                                self.click_body_pos_in(d_idx, btop, true, row, col, extend);
                                if is_goto_def_click(mods) {
                                    self.goto_definition_opts(mods.alt);
                                } else if !extend && clicks == 2 {
                                    let r = self.docs[d_idx].row;
                                    let c = self.docs[d_idx].col;
                                    self.docs[d_idx].select_word_at(r, c);
                                } else if !extend && clicks == 3 {
                                    let r = self.docs[d_idx].row;
                                    let len = self.docs[d_idx].line_len_chars(r);
                                    self.docs[d_idx].anchor = Some((r, 0));
                                    self.docs[d_idx].col = len;
                                } else {
                                    self.dragging = true;
                                    self.dragging_in_bottom = true;
                                }
                            }
                            return (true, true);
                        }
                        if let Some((_, btop, bh)) = split_info {
                            if row >= btop && row < btop + bh {
                                self.split_focus_term = true;
                                self.sync_active_doc();
                                return (true, true);
                            }
                        }
                        if top_term {
                            self.split_focus_term = false;
                            self.sync_active_doc();
                            return (true, true);
                        }
                        self.split_focus_term = false;
                        self.sync_active_doc();
                        // Click on bottom horizontal scrollbar (arrows or track)
                        if let Some((hrow, left_x, track_x0, track_x1, _, max_x)) = self.hscroll_layout(ed_sz) {
                            if row == hrow && self.top_doc_idx().is_some() {
                                let has_arrows = track_x0 > left_x;
                                if has_arrows && col <= left_x {
                                    if let Some(doc) = self.cur_mut() {
                                        doc.follow_cursor = false;
                                        doc.scroll_x = doc.scroll_x.saturating_sub(8);
                                    }
                                    return (true, true);
                                }
                                if has_arrows && col >= track_x1 {
                                    if let Some(doc) = self.cur_mut() {
                                        doc.follow_cursor = false;
                                        doc.scroll_x = (doc.scroll_x + 8).min(max_x);
                                    }
                                    return (true, true);
                                }
                                self.jump_hscrollbar(col, ed_sz);
                                self.dragging_hscrollbar = true;
                                return (true, true);
                            }
                        }
                        let body_end = 1 + self.body_height(ed_sz);
                        if row >= 1 && row < body_end {
                            if let Some(d_idx) = self.top_doc_idx() {
                                // Click on right-edge scrollbar jumps directly to that spot in the file
                                if col + 1 >= sz.cols {
                                    self.jump_scrollbar(row, ed_sz);
                                    self.dragging_scrollbar = true;
                                    return (true, true);
                                }
                                if self.docs[d_idx].mode == DocMode::MarkdownPreview {
                                    // Single click focuses preview without yanking into Edit mode;
                                    // double-click (or the `Edit` pill / `e`) switches to Edit!
                                    let now = Instant::now();
                                    let is_double = self.last_click.0 == row
                                        && self.last_click.1 == col
                                        && now.duration_since(self.last_click.2) < Duration::from_millis(400);
                                    self.last_click = (row, col, now, if is_double { 2 } else { 1 });
                                    if is_double {
                                        self.docs[d_idx].mode = DocMode::Edit;
                                    }
                                    return (true, true);
                                }
                                if self.docs[d_idx].mode == DocMode::Edit {
                                    // Clicking a git gutter mark (`▎` / `▁`) opens inline Hunk Peek + Revert
                                    // (skip when Shift or Option is held so Option/Shift+Click extends selection cleanly).
                                    let extend = is_extend_selection_click(mods);
                                    let gw = Self::gutter_width(&self.docs[d_idx]);
                                    if col < gw && !extend {
                                        let clicked_line = if self.settings.soft_wrap {
                                            self.wrap_rows
                                                .get(row.saturating_sub(1))
                                                .map(|(l, _)| *l)
                                        } else {
                                            Some(self.docs[d_idx].scroll_y + row - 1)
                                        };
                                        if let Some(line_idx) = clicked_line {
                                            let has_diag = self.docs[d_idx]
                                                .diagnostics
                                                .iter()
                                                .any(|d| d.line == line_idx);
                                            if has_diag && col <= 1 {
                                                if self.open_diag_peek_for_line(line_idx) {
                                                    return (true, true);
                                                }
                                            }
                                            if self.docs[d_idx].gutter_marks.contains_key(&line_idx) {
                                                if self.open_hunk_peek(line_idx) {
                                                    return (true, true);
                                                }
                                            }
                                            if has_diag {
                                                if self.open_diag_peek_for_line(line_idx) {
                                                    return (true, true);
                                                }
                                            }
                                        }
                                    }
                                    let now = Instant::now();
                                    let clicks = if self.last_click.0 == row
                                        && self.last_click.1 == col
                                        && now.duration_since(self.last_click.2) < Duration::from_millis(400)
                                    {
                                        (self.last_click.3 + 1).min(3)
                                    } else {
                                        1
                                    };
                                    self.last_click = (row, col, now, clicks);
                                    self.click_body_pos(row, col, extend);
                                    if is_goto_def_click(mods) {
                                        self.goto_definition_opts(mods.alt);
                                    } else if !extend && clicks == 2 {
                                        let r = self.docs[d_idx].row;
                                        let c = self.docs[d_idx].col;
                                        self.docs[d_idx].select_word_at(r, c);
                                    } else if !extend && clicks == 3 {
                                        let r = self.docs[d_idx].row;
                                        let len = self.docs[d_idx].line_len_chars(r);
                                        self.docs[d_idx].anchor = Some((r, 0));
                                        self.docs[d_idx].col = len;
                                    } else {
                                        self.dragging = true;
                                        self.dragging_in_bottom = false;
                                    }
                                }
                            }
                        }
                    }
                    MouseKind::Drag(MouseBtn::Left) => {
                        // Intra-pane tab drag: live-reorder along the same bar OR show dock/promote/split cue!
                        if let Some(mut drag) = self.tab_drag.clone() {
                            drag.cur_row = row;
                            drag.cur_col = col;
                            if !drag.active
                                && (col.abs_diff(drag.start_col) >= 2
                                    || row.abs_diff(drag.start_row) >= 1)
                            {
                                drag.active = true;
                            }
                            if drag.active && row == drag.start_row {
                                let slots = match drag.source_bar {
                                    DragSourceBar::Top => &self.top_tab_slots,
                                    DragSourceBar::Bottom => &self.bot_tab_slots,
                                };
                                if let Some(&(_, _, target_item)) =
                                    slots.iter().find(|&&(x0, x1, _)| col >= x0 && col < x1)
                                {
                                    if target_item != drag.item {
                                        let list = match drag.source_bar {
                                            DragSourceBar::Top => &self.tab_order,
                                            DragSourceBar::Bottom => &self.bot_tabs,
                                        };
                                        if let Some(target_idx) =
                                            list.iter().position(|t| *t == target_item)
                                        {
                                            self.reorder_tab(drag.source_bar, drag.item, target_idx);
                                        }
                                    }
                                }
                            }
                            self.tab_drag = Some(drag);
                            return (true, true);
                        }
                        if self.dragging_split_divider && sz.rows >= 8 {
                            let new_term_rows = sz.rows.saturating_sub(row + 1).max(3);
                            let frac = (new_term_rows as f32 / sz.rows as f32).clamp(0.15, 0.78);
                            self.split_term_frac = frac;
                            self.sync_term_sizes(sz);
                            return (true, true);
                        }
                        if self.dragging_term_scrollbar {
                            if let Some(tid) = self.focused_term_id().or_else(|| self.bot_term_id()) {
                                let (ttop, th) = if self.split_focus_term {
                                    split_info
                                        .map(|(_, tt, h)| (tt, h))
                                        .unwrap_or((1, ed_sz.rows.saturating_sub(2)))
                                } else {
                                    (1, ed_sz.rows.saturating_sub(2))
                                };
                                let tr = row.saturating_sub(ttop).min(th.saturating_sub(1));
                                if let Some(tm) = self.term_by_id_mut(tid) {
                                    let sb = tm.vt.max_scroll();
                                    if sb > 0 && th > 1 {
                                        let frac = (th - 1 - tr) as f64 / (th - 1) as f64;
                                        tm.vt.scroll_offset = (frac * sb as f64).round() as usize;
                                    }
                                }
                            }
                            return (true, true);
                        }
                        if let Some(tid) = self.focused_term_id().or_else(|| self.bot_term_id()) {
                            let (ttop, th) = if self.split_focus_term {
                                split_info
                                    .map(|(_, tt, h)| (tt, h))
                                    .unwrap_or((1, ed_sz.rows.saturating_sub(2)))
                            } else {
                                (1, ed_sz.rows.saturating_sub(2))
                            };
                            if let Some(tm) = self.term_by_id_mut(tid) {
                                if tm.dragging_sel {
                                    let tr = row.saturating_sub(ttop).min(th.saturating_sub(1));
                                    tm.sel_cursor = Some((tr, col.min(tm.vt.cols)));
                                    return (true, true);
                                } else if tm.vt.mouse_mode >= 1002 && !mods.shift {
                                    let tr = row.saturating_sub(ttop).min(th.saturating_sub(1));
                                    if let Some(seq) = encode_mouse_sgr(kind, col, tr, mods) {
                                        tm.write_input(&seq);
                                    }
                                    return (true, false);
                                }
                            }
                        }
                        if let Some(ref mut fb) = self.find_bar {
                            if fb.dragging {
                                let x0 = if fb.focus_replace { fb.repl_x0 } else { fb.find_x0 };
                                let rel = col.saturating_sub(x0);
                                if fb.focus_replace {
                                    fb.replace.drag(rel);
                                } else {
                                    fb.query.drag(rel);
                                }
                                return (true, true);
                            }
                        }
                        if self.dragging_bot_scrollbar {
                            if let Some((_, btop, bh)) = split_info {
                                if let Some(d_idx) = self.bot_doc_idx() {
                                    let doc_h = if bh >= 2 { bh - 1 } else { bh };
                                    self.jump_doc_scrollbar(d_idx, row, btop, doc_h);
                                }
                            }
                            return (true, true);
                        }
                        if self.dragging_hscrollbar && self.top_doc_idx().is_some() {
                            self.jump_hscrollbar(col, ed_sz);
                            return (true, true);
                        }
                        if self.dragging_scrollbar && self.top_doc_idx().is_some() {
                            self.jump_scrollbar(row, ed_sz);
                            return (true, true);
                        }
                        if self.dragging && self.dragging_in_bottom {
                            if let Some((d_idx, btop, _)) = bot_doc_region(row) {
                                if let Some((tr, tc)) =
                                    self.screen_to_doc_pos_in(d_idx, btop, true, row, col)
                                {
                                    let doc = &mut self.docs[d_idx];
                                    if doc.mode == DocMode::Edit {
                                        doc.move_to(tr, tc, true);
                                    }
                                }
                            }
                            return (true, true);
                        }
                        let body_end = 1 + self.body_height(ed_sz);
                        if self.dragging && !self.dragging_in_bottom && !top_term {
                            if let Some(d_idx) = self.top_doc_idx() {
                                if self.docs[d_idx].mode == DocMode::Edit {
                                    if row == 0 {
                                        // Dragging above top edge auto-scrolls upward while extending selection
                                        self.docs[d_idx].scroll_y =
                                            self.docs[d_idx].scroll_y.saturating_sub(1);
                                        if let Some((tr, tc)) =
                                            self.screen_to_doc_pos_in(d_idx, 1, false, 1, col)
                                        {
                                            self.docs[d_idx].move_to(tr, tc, true);
                                            self.docs[d_idx].follow_cursor = false;
                                        }
                                    } else if row >= body_end {
                                        // Dragging below bottom edge auto-scrolls downward while extending selection
                                        let body_h = self.body_height(ed_sz);
                                        let max_y = self.docs[d_idx]
                                            .max_scroll_y(body_h, self.settings.scroll_beyond_last_line);
                                        self.docs[d_idx].scroll_y =
                                            (self.docs[d_idx].scroll_y + 1).min(max_y);
                                        let clamped_r = body_end.saturating_sub(1).max(1);
                                        if let Some((tr, tc)) =
                                            self.screen_to_doc_pos_in(d_idx, 1, false, clamped_r, col)
                                        {
                                            self.docs[d_idx].move_to(tr, tc, true);
                                            self.docs[d_idx].follow_cursor = false;
                                        }
                                    } else if let Some((target_r, target_c)) =
                                        self.screen_to_doc_pos_in(d_idx, 1, false, row, col)
                                    {
                                        self.docs[d_idx].move_to(target_r, target_c, true);
                                    }
                                }
                            }
                        }
                    }
                    MouseKind::Up(MouseBtn::Left) => {
                        if let Some(drag) = self.tab_drag.take() {
                            let hint = if drag.active {
                                let mut tmp = drag.clone();
                                tmp.cur_row = row;
                                tmp.cur_col = col;
                                self.tab_drag = Some(tmp);
                                let h = self.intra_drop_hint(sz);
                                self.tab_drag = None;
                                h
                            } else {
                                None
                            };
                            match hint {
                                Some(IntraDropHint::DockBottom) => {
                                    self.dock_tab_bottom(drag.item, sz);
                                }
                                Some(IntraDropHint::PromoteTop) => {
                                    self.promote_tab_top(drag.item, sz);
                                }
                                Some(IntraDropHint::SplitLeft) => {
                                    self.pop_out_item(drag.item, "horizontal", "before");
                                }
                                Some(IntraDropHint::SplitRight) => {
                                    self.pop_out_item(drag.item, "horizontal", "after");
                                }
                                None => {
                                    if drag.active {
                                        self.screen.invalidate();
                                    }
                                }
                            }
                            return (true, drag.active);
                        }
                        let was_hdrag = self.dragging_hscrollbar
                            || self.dragging_split_divider
                            || self.dragging_bot_scrollbar;
                        self.dragging = false;
                        self.dragging_in_bottom = false;
                        self.dragging_scrollbar = false;
                        self.dragging_bot_scrollbar = false;
                        self.dragging_hscrollbar = false;
                        self.dragging_split_divider = false;
                        self.dragging_term_scrollbar = false;
                        let mut copied_msg = false;
                        if let Some(tid) = self.focused_term_id().or_else(|| self.bot_term_id()) {
                            let (ttop, th) = if let Some((_, tt, h)) = split_info {
                                (tt, h)
                            } else {
                                (1, sz.rows.saturating_sub(2))
                            };
                            if let Some(tm) = self.term_by_id_mut(tid) {
                                if tm.dragging_sel {
                                    tm.dragging_sel = false;
                                    if let Some((a, b)) = tm.selection() {
                                        let txt = tm.vt.extract_selection(a, b);
                                        if !txt.trim().is_empty() {
                                            clipboard_set(&txt);
                                            copied_msg = true;
                                        }
                                    } else {
                                        tm.sel_anchor = None;
                                        tm.sel_cursor = None;
                                    }
                                } else if tm.vt.mouse_mode != 0 && !mods.shift {
                                    let tr = row.saturating_sub(ttop).min(th.saturating_sub(1));
                                    if let Some(seq) = encode_mouse_sgr(kind, col, tr, mods) {
                                        tm.write_input(&seq);
                                    }
                                }
                            }
                        }
                        if copied_msg {
                            self.set_msg("Copied terminal selection");
                        }
                        if let Some(ref mut fb) = self.find_bar {
                            fb.dragging = false;
                        }
                        return (true, was_hdrag || copied_msg);
                    }
                    _ => return (true, false),
                }
            }
            Event::Key(key, mods) => {
                return (self.handle_key(key, mods, sz), true);
            }
        }
        (true, true)
    }

    fn doc_max_scroll_x(&self, doc_idx: usize, cols: usize) -> usize {
        let Some(doc) = self.docs.get(doc_idx) else {
            return 0;
        };
        if (doc.mode == DocMode::Edit && self.settings.soft_wrap)
            || (doc.mode != DocMode::Edit && doc.mode != DocMode::Diff)
        {
            return 0;
        }
        let gw = if doc.mode == DocMode::Edit {
            Self::gutter_width(doc)
        } else {
            1
        };
        let text_w = cols.saturating_sub(gw + 1).max(1);
        doc.content_max_width()
            .saturating_sub(text_w.saturating_sub(4).max(1))
    }

    fn jump_doc_scrollbar(&mut self, doc_idx: usize, row: usize, start_row: usize, body_h: usize) {
        let body_h = body_h.max(1);
        let frac = row
            .saturating_sub(start_row)
            .min(body_h.saturating_sub(1)) as f64
            / body_h.saturating_sub(1).max(1) as f64;
        let scroll_beyond = self.settings.scroll_beyond_last_line;
        if let Some(doc) = self.docs.get_mut(doc_idx) {
            doc.follow_cursor = false;
            let max_y = doc.max_scroll_y(body_h, scroll_beyond);
            doc.scroll_y = (frac * max_y as f64).round() as usize;
        }
    }

    fn jump_scrollbar(&mut self, row: usize, sz: TermSize) {
        if let Some(d_idx) = self.top_doc_idx() {
            let body_h = self.body_height(sz);
            self.jump_doc_scrollbar(d_idx, row, 1, body_h);
        }
    }

    fn jump_hscrollbar(&mut self, col: usize, sz: TermSize) {
        let Some((_, _, track_x0, track_x1, _, max_x)) = self.hscroll_layout(sz) else {
            return;
        };
        let track_len = track_x1.saturating_sub(track_x0).max(1);
        let pos = col.saturating_sub(track_x0).min(track_len.saturating_sub(1));
        let frac = pos as f64 / track_len.saturating_sub(1).max(1) as f64;
        if let Some(d_idx) = self.top_doc_idx() {
            if let Some(doc) = self.docs.get_mut(d_idx) {
                doc.follow_cursor = false;
                doc.scroll_x = (frac * max_x as f64).round() as usize;
            }
        }
    }

    fn screen_to_doc_pos_in(
        &self,
        doc_idx: usize,
        start_row: usize,
        is_bottom: bool,
        row: usize,
        col: usize,
    ) -> Option<(usize, usize)> {
        let doc = self.docs.get(doc_idx)?;
        if doc.mode != DocMode::Edit {
            return None;
        }
        let gw = Self::gutter_width(doc);
        let rel_row = row.saturating_sub(start_row);
        if self.settings.soft_wrap {
            let wrows = if is_bottom {
                &self.wrap_rows_bot
            } else {
                &self.wrap_rows
            };
            let &(line_idx, c_start) = wrows.get(rel_row)?;
            let target_r = line_idx.min(doc.line_count().saturating_sub(1));
            let target_c = c_start + col.saturating_sub(gw);
            Some((target_r, target_c))
        } else {
            let target_r = (doc.scroll_y + rel_row).min(doc.line_count().saturating_sub(1));
            let target_c = doc.scroll_x + col.saturating_sub(gw);
            Some((target_r, target_c))
        }
    }

    fn click_body_pos_in(
        &mut self,
        doc_idx: usize,
        start_row: usize,
        is_bottom: bool,
        row: usize,
        col: usize,
        select: bool,
    ) {
        if let Some((target_r, target_c)) =
            self.screen_to_doc_pos_in(doc_idx, start_row, is_bottom, row, col)
        {
            if let Some(doc) = self.docs.get_mut(doc_idx) {
                doc.move_to(target_r, target_c, select);
            }
        }
    }

    fn click_body_pos(&mut self, row: usize, col: usize, select: bool) {
        if let Some(d_idx) = self.top_doc_idx() {
            self.click_body_pos_in(d_idx, 1, false, row, col, select);
        }
    }

    fn run_hit(&mut self, action: TabHit, sz: TermSize) {
        match action {
            TabHit::SelectDoc(id) => self.select_top_doc(id),
            TabHit::TabScrollLeft => {
                self.tab_follow_active = false;
                self.tab_scroll = self.tab_scroll.saturating_sub(1);
            }
            TabHit::TabScrollRight => {
                self.tab_follow_active = false;
                if self.tab_scroll + 1 < self.tab_order.len() {
                    self.tab_scroll += 1;
                }
            }
            TabHit::CloseDoc(id) => self.close_doc_by_id(id),
            TabHit::ReopenTab => self.reopen_closed_tab(),
            TabHit::GoBack => self.go_back(),
            TabHit::ToggleWrap => {
                self.settings.soft_wrap = !self.settings.soft_wrap;
                save_settings(&self.settings);
                self.broadcast_settings_changed(false);
                self.screen.invalidate();
                self.set_msg(if self.settings.soft_wrap {
                    "Word wrap ON (Alt+Z to toggle)"
                } else {
                    "Word wrap OFF (Alt+Z to toggle)"
                });
            }
            TabHit::TogglePreview => {
                if let Some(doc) = self.cur_mut() {
                    doc.mode = if doc.mode == DocMode::MarkdownPreview {
                        DocMode::Edit
                    } else {
                        DocMode::MarkdownPreview
                    };
                }
            }
            TabHit::ToggleDiff => {
                if let Some(doc) = self.cur_mut() {
                    if doc.mode == DocMode::Diff {
                        doc.mode = if doc.lang == Lang::Markdown {
                            DocMode::MarkdownPreview
                        } else {
                            DocMode::Edit
                        };
                    } else {
                        doc.diff_lines = vec!["Loading diff…".to_string()];
                        doc.mode = DocMode::Diff;
                        doc.scroll_y = 0;
                        let p = doc.path.clone();
                        let base = doc.diff_base.clone();
                        self.queue_git(&p, base, true);
                    }
                }
            }
            TabHit::TrustWorkspace => self.trust_current_workspace(),
            TabHit::UnlockEdit => {
                if let Some(doc) = self.cur_mut() {
                    doc.read_only = false;
                }
                self.set_msg("Editing unlocked for this external file");
            }
            TabHit::PopOut => self.pop_out_current(),
            TabHit::ToggleSplitMenu => {
                self.outgoing_move = None;
                self.agent_menu_block = None;
                self.split_menu_open = !self.split_menu_open;
            }
            TabHit::SplitMenuCancel => {
                self.split_menu_open = false;
            }
            TabHit::DuplicateSplitRight => self.duplicate_current_to_split("horizontal", "after"),
            TabHit::DuplicateSplitBelow => self.duplicate_current_to_split("vertical", "after"),
            TabHit::NewEmptySplit => {
                self.split_menu_open = false;
                self.spawn_empty_split("horizontal", "after");
            }
            TabHit::WelcomeFind => self.spawn_cli(&["palette"]),
            TabHit::WelcomeSearch => self.spawn_cli(&["grep"]),
            TabHit::WelcomeGit => self.spawn_cli(&["git"]),
            TabHit::WelcomeSettings | TabHit::OpenSettings => self.open_settings_tab(),
            TabHit::SettingsSubTab(tab) => {
                self.settings_tab = tab.min(1);
                if let Some(d) = self.cur_mut() {
                    if d.mode == DocMode::Settings {
                        d.scroll_y = 0;
                    }
                }
                self.screen.invalidate();
            }
            TabHit::SettingsToggle(idx) => self.toggle_setting_idx(idx),
            TabHit::SettingsOpenJson => self.open_settings_json(),
            TabHit::MarkdownLink { doc_idx, target } => self.open_markdown_link(doc_idx, &target, sz),
            TabHit::WelcomeHelp => self.spawn_cli(&["help"]),
            TabHit::FindBox => {
                if let Some(ref mut fb) = self.find_bar {
                    fb.focus_replace = false;
                }
            }
            TabHit::ReplaceBox => {
                if let Some(ref mut fb) = self.find_bar {
                    fb.show_replace = true;
                    fb.focus_replace = true;
                }
            }
            TabHit::FindPrev => self.find_next(false),
            TabHit::FindNext => self.find_next(true),
            TabHit::FindToggleCase => {
                if let Some(ref mut fb) = self.find_bar {
                    fb.case_sensitive = !fb.case_sensitive;
                }
                self.find_next(true);
            }
            TabHit::FindToggleReplace => {
                if let Some(ref mut fb) = self.find_bar {
                    fb.show_replace = !fb.show_replace;
                    fb.focus_replace = fb.show_replace;
                }
            }
            TabHit::ReplaceOne => self.replace_current_match(),
            TabHit::ReplaceAll => self.replace_all_current(),
            TabHit::FindClose => self.find_bar = None,
            TabHit::HunkPrev => self.jump_hunk(false),
            TabHit::HunkNext => self.jump_hunk(true),
            TabHit::HunkRevert => self.revert_peeked_hunk(),
            TabHit::HunkCopyOld => {
                if let Some(ref peek) = self.hunk_peek {
                    clipboard_set(&peek.hunk.old_lines.join("\n"));
                    self.set_msg("Copied old hunk lines to clipboard");
                }
            }
            TabHit::HunkClose => self.hunk_peek = None,
            TabHit::DiagInspect => {
                let row = self.cur().map(|d| d.row);
                if let Some(r) = row {
                    if !self.open_diag_peek_for_line(r) {
                        self.jump_diagnostic(true);
                    }
                }
            }
            TabHit::DiagPrev => self.jump_diagnostic(false),
            TabHit::DiagNext => self.jump_diagnostic(true),
            TabHit::InfoClose => self.info_peek = None,
            TabHit::LiveStartOrOpen => self.start_or_open_live_server(None),
            TabHit::LiveStop => self.stop_live_server(),
            TabHit::OpenDiffBrowser => self.open_diff_in_browser(None, None, true),
            TabHit::CopyExtLink => {
                if let Some((url, _)) = self.ext_link_banner.take() {
                    clipboard_set(&url);
                    self.set_msg("Copied link to clipboard");
                }
            }
            TabHit::DismissExtLink => self.ext_link_banner = None,
            TabHit::TermSelect(id) => self.select_term_tab(id),
            TabHit::TermClose(id) => self.close_term_tab(id),
            TabHit::ToggleSidebar => self.spawn_cli(&["sidebar"]),
            TabHit::TermNew => self.spawn_term_tab_in(sz, false),
            TabHit::TermToggleSplit => self.toggle_split_term(sz),
            TabHit::SplitSelect(item) => self.select_split_tab(item),
            TabHit::SplitCloseTab(item) => self.close_unified_tab(item),
            TabHit::SplitTermNew => self.spawn_term_tab_in(sz, true),
            TabHit::SplitGrow => {
                self.split_term_frac = (self.split_term_frac + 0.10).min(0.78);
                self.sync_term_sizes(sz);
                self.screen.invalidate();
            }
            TabHit::SplitShrink => {
                self.split_term_frac = (self.split_term_frac - 0.10).max(0.15);
                self.sync_term_sizes(sz);
                self.screen.invalidate();
            }
            TabHit::SplitClose => self.collapse_split(sz),
            TabHit::ToggleMoveMode => {
                if self
                    .outgoing_move
                    .as_ref()
                    .is_some_and(|o| o.origin == MoveBarOrigin::Top)
                {
                    self.cancel_move_mode(true);
                } else {
                    self.cancel_move_mode(true);
                    self.enter_move_mode(MoveBarOrigin::Top, true, None);
                }
            }
            TabHit::ToggleBottomMoveMode => {
                if self
                    .outgoing_move
                    .as_ref()
                    .is_some_and(|o| o.origin == MoveBarOrigin::Bottom)
                {
                    self.cancel_move_mode(true);
                } else {
                    self.cancel_move_mode(true);
                    self.enter_move_mode(MoveBarOrigin::Bottom, true, None);
                }
            }
            TabHit::MoveScopeAll => {
                if let Some(ref mut om) = self.outgoing_move {
                    om.all_tabs = true;
                    om.expires_at = Instant::now() + Duration::from_secs(20);
                }
                self.broadcast_move_offer();
                self.screen.invalidate();
            }
            TabHit::MoveScopeSingle => {
                if let Some(ref mut om) = self.outgoing_move {
                    om.all_tabs = false;
                    om.expires_at = Instant::now() + Duration::from_secs(20);
                }
                self.broadcast_move_offer();
                self.screen.invalidate();
            }
            TabHit::MoveCancel => self.cancel_move_mode(true),
            TabHit::MoveSingleDock => {
                if let Some(om) = self.outgoing_move.take() {
                    if om.origin == MoveBarOrigin::Bottom && om.all_tabs {
                        self.collapse_split(sz);
                    } else if let Some(item) = om.single_item {
                        if self.bot_tabs.contains(&item) {
                            self.promote_tab_top(item, sz);
                        } else {
                            self.dock_tab_bottom(item, sz);
                        }
                    }
                }
            }
            TabHit::MoveSingleSplitRight => {
                if let Some(om) = self.outgoing_move.take() {
                    if self.total_tab_count() == 0 {
                        self.spawn_empty_split("horizontal", "after");
                    } else {
                        let items = self.outgoing_move_items(&om);
                        self.pop_out_items(&items, "horizontal", "after");
                    }
                }
            }
            TabHit::MoveSingleSplitLeft => {
                if let Some(om) = self.outgoing_move.take() {
                    if self.total_tab_count() == 0 {
                        self.spawn_empty_split("horizontal", "before");
                    } else {
                        let items = self.outgoing_move_items(&om);
                        self.pop_out_items(&items, "horizontal", "before");
                    }
                }
            }
            TabHit::MoveSingleSplitBelow => {
                if let Some(om) = self.outgoing_move.take() {
                    if self.total_tab_count() == 0 {
                        self.spawn_empty_split("vertical", "after");
                    } else {
                        let items = self.outgoing_move_items(&om);
                        self.pop_out_items(&items, "vertical", "after");
                    }
                }
            }
            TabHit::MoveSingleDuplicateRight => {
                if let Some(om) = self.outgoing_move.take() {
                    if let Some(UnifiedTab::Doc(id)) = om.single_item {
                        if let Some(idx) = self.doc_idx_by_id(id) {
                            self.duplicate_doc_to_split(idx, "horizontal", "after");
                        }
                    }
                }
            }
            TabHit::MoveCloseEmptyPane => {
                let has_siblings = self
                    .outgoing_move
                    .as_ref()
                    .is_some_and(|o| !o.siblings.is_empty());
                self.cancel_move_mode(true);
                if self.total_tab_count() == 0 && has_siblings {
                    self.should_quit = true;
                }
            }
            TabHit::DropAccept(zone) => self.accept_incoming_drop(zone),
            TabHit::DropPaneMove(dir) => self.handle_drop_pane_move(dir),
            TabHit::DropCancel => self.cancel_move_mode(true),
            TabHit::AgentToggle(bid) => {
                self.agent_menu_block = None;
                self.spawn_cli(&["agent", "toggle", "--block", &bid]);
            }
            TabHit::AgentMenu(bid) => {
                self.outgoing_move = None;
                self.agent_menu_block = Some(bid);
            }
            TabHit::AgentAction(bid, act) => {
                self.agent_menu_block = None;
                self.spawn_cli(&["agent", act, "--block", &bid]);
                let label = match act {
                    "float" => "Floating terminal drawer",
                    "minimize" => "Minimized terminal to bar",
                    "dock-right" => "Docked terminal on right",
                    "dock-below" => "Docked terminal below",
                    _ => "Updated terminal layout",
                };
                self.set_msg(label);
            }
            TabHit::AgentMenuCancel => {
                self.agent_menu_block = None;
            }
        }
    }

    fn handle_key(&mut self, key: Key, mods: Modifiers, sz: TermSize) -> bool {
        // Self-heal held Shift/Cmd tracking on non-character keys in case a release was ever missed
        if !matches!(key, Key::Char(_)) {
            if !mods.shift {
                self.shift_l = false;
                self.shift_r = false;
            }
            if !mods.cmd {
                self.cmd_l = false;
                self.cmd_r = false;
            }
        }
        if key == Key::Esc && (self.outgoing_move.is_some() || self.incoming_offer.is_some()) {
            self.cancel_move_mode(true);
            return true;
        }
        let primary = mods.cmd || mods.ctrl;

        // When keyboard focus is in an embedded integrated terminal tab (top OR bottom split),
        // handle instant 0ms tab shortcuts first and forward everything else directly to the PTY!
        if let Some(tid) = self.focused_term_id() {
            if mods.ctrl && !mods.alt && !mods.shift && matches!(key, Key::Char('t') | Key::Char('T')) {
                let in_bottom = self.split_term_open && self.split_focus_term;
                self.spawn_term_tab_in(sz, in_bottom);
                return true;
            }
            if mods.ctrl && !mods.alt && !mods.shift && matches!(key, Key::Char('w') | Key::Char('W')) {
                self.close_term_tab(tid);
                return true;
            }
            if primary && key == Key::PageUp {
                self.cycle_unified_tab(-1);
                return true;
            }
            if primary && key == Key::PageDown {
                self.cycle_unified_tab(1);
                return true;
            }
            if mods.shift && !mods.ctrl && !mods.alt && key == Key::PageUp {
                if let Some(tm) = self.term_by_id_mut(tid) {
                    tm.vt.scroll_up(sz.rows.saturating_sub(4).max(4));
                }
                return true;
            }
            if mods.shift && !mods.ctrl && !mods.alt && key == Key::PageDown {
                if let Some(tm) = self.term_by_id_mut(tid) {
                    tm.vt.scroll_down(sz.rows.saturating_sub(4).max(4));
                }
                return true;
            }
            // Cmd+C or Ctrl+Shift+C copies selection (never steals plain Ctrl+C SIGINT!)
            if (mods.cmd || (mods.ctrl && mods.shift)) && matches!(key, Key::Char('c') | Key::Char('C')) {
                let copied = self.term_by_id_mut(tid).and_then(|tm| {
                    let (a, b) = tm.selection()?;
                    let txt = tm.vt.extract_selection(a, b);
                    tm.sel_anchor = None;
                    tm.sel_cursor = None;
                    Some(txt)
                });
                if let Some(txt) = copied {
                    if !txt.is_empty() {
                        clipboard_set(&txt);
                        self.set_msg("Copied terminal selection");
                    }
                }
                return true;
            }
            // Cmd+V or Ctrl+Shift+V pastes clipboard into PTY
            if (mods.cmd || (mods.ctrl && mods.shift)) && matches!(key, Key::Char('v') | Key::Char('V')) {
                if let Some(txt) = clipboard_get() {
                    if let Some(tm) = self.term_by_id_mut(tid) {
                        tm.vt.scroll_to_bottom();
                        if tm.vt.bracketed_paste {
                            tm.write_input(b"\x1b[200~");
                            tm.write_input(txt.as_bytes());
                            tm.write_input(b"\x1b[201~");
                        } else {
                            tm.write_input(txt.as_bytes());
                        }
                    }
                }
                return true;
            }
            if let Some(tm) = self.term_by_id_mut(tid) {
                tm.vt.scroll_to_bottom();
                tm.sel_anchor = None;
                tm.sel_cursor = None;
                let bytes = encode_key(&key, mods, tm.vt.app_cursor_keys);
                tm.write_input(&bytes);
            }
            return true;
        }

        // Inline Find & Replace bar input
        if self.find_bar.is_some() {
            if primary && matches!(key, Key::Char('f')) {
                self.open_find_bar(false);
                return true;
            }
            if primary && matches!(key, Key::Char('h')) {
                self.open_find_bar(true);
                return true;
            }
            if primary && matches!(key, Key::Char('c')) {
                if let Some(ref fb) = self.find_bar {
                    let inp = if fb.focus_replace { &fb.replace } else { &fb.query };
                    if let Some(sel) = inp.selected_text() {
                        clipboard_set(&sel);
                    }
                }
                return true;
            }
            match key {
                Key::Esc => {
                    self.find_bar = None;
                }
                Key::Tab => {
                    if let Some(ref mut fb) = self.find_bar {
                        if !fb.show_replace {
                            fb.show_replace = true;
                            fb.focus_replace = true;
                        } else {
                            fb.focus_replace = !fb.focus_replace;
                        }
                    }
                }
                Key::Enter => {
                    let in_replace = self.find_bar.as_ref().is_some_and(|fb| fb.focus_replace);
                    if in_replace {
                        if mods.alt || mods.cmd {
                            self.replace_all_current();
                        } else {
                            self.replace_current_match();
                        }
                    } else {
                        self.find_next(!mods.shift);
                    }
                }
                _ => {
                    let mut search_changed = false;
                    if let Some(ref mut fb) = self.find_bar {
                        if fb.focus_replace {
                            let _ = fb.replace.handle_key(key, mods);
                        } else {
                            let (_, changed) = fb.query.handle_key(key, mods);
                            search_changed = changed;
                        }
                    }
                    if search_changed {
                        self.find_next(true);
                    }
                }
            }
            return true;
        }

        // Alt+Z toggles soft word wrap (VS Code convention)
        if mods.alt && !primary && matches!(key, Key::Char('z') | Key::Char('Z')) {
            self.run_hit(TabHit::ToggleWrap, sz);
            return true;
        }
        // Alt+K inspects LSP hover docs & diagnostics at cursor
        if mods.alt && !primary && matches!(key, Key::Char('k') | Key::Char('K')) {
            self.inspect_info(None);
            return true;
        }
        // Alt+] / Alt+[ (and F7 / Shift+F7) navigate next / previous git hunk
        if (mods.alt && !primary && matches!(key, Key::Char(']'))) || (key == Key::F(7) && !mods.shift) {
            self.jump_hunk(true);
            return true;
        }
        if (mods.alt && !primary && matches!(key, Key::Char('['))) || (key == Key::F(7) && mods.shift) {
            self.jump_hunk(false);
            return true;
        }
        // F8 / Shift+F8 navigate next / previous diagnostic
        if key == Key::F(8) {
            self.jump_diagnostic(!mods.shift);
            return true;
        }
        // Esc dismisses inline Split Menu, External Link Banner, Agent Action Bar, Hunk Peek, or Info Peek if open
        if key == Key::Esc
            && (self.split_menu_open
                || self.ext_link_banner.is_some()
                || self.agent_menu_block.is_some()
                || self.hunk_peek.is_some()
                || self.info_peek.is_some())
        {
            self.split_menu_open = false;
            self.ext_link_banner = None;
            self.agent_menu_block = None;
            self.hunk_peek = None;
            self.info_peek = None;
            return true;
        }
        // In-place CLI workbench (`rexbench` / `rexbench .`): Ctrl+Q cleanly exits back to shell
        if self.inplace && mods.ctrl && !mods.alt && !mods.shift && matches!(key, Key::Char('q') | Key::Char('Q')) {
            self.should_quit = true;
            return false;
        }

        // Global workbench shortcuts inside editor
        if primary {
            match key {
                Key::Char('s') => {
                    let saved_info = if let Some(doc) = self.cur_mut() {
                        let force = doc.disk_conflict;
                        match doc.save(force) {
                            Ok(()) => Some(Ok((doc.path.clone(), doc.lang))),
                            Err(e) => Some(Err(e)),
                        }
                    } else {
                        None
                    };
                    match saved_info {
                        Some(Ok((p, lang))) => {
                            self.queue_lint(&p, lang);
                            if let Some(ref srv) = self.live_server {
                                srv.notify_change();
                            }
                            self.notify_sidebar_refresh();
                            self.notify_siblings_saved(&p);
                            self.set_msg("Saved");
                        }
                        Some(Err(e)) => self.set_msg(e),
                        None => {}
                    }
                    return true;
                }
                Key::Char('z') => {
                    if let Some(doc) = self.cur_mut() {
                        if mods.shift {
                            doc.redo();
                        } else {
                            doc.undo();
                        }
                    }
                    return true;
                }
                Key::Char('y') => {
                    if let Some(doc) = self.cur_mut() {
                        doc.redo();
                    }
                    return true;
                }
                Key::Char('f') => {
                    self.open_find_bar(mods.alt);
                    return true;
                }
                Key::Char('h') => {
                    self.open_find_bar(true);
                    return true;
                }
                Key::Char('w') => {
                    if !self.docs.is_empty() {
                        self.close_tab(self.active);
                    }
                    return true;
                }
                Key::Char('t') | Key::Char('T') if mods.shift => {
                    self.reopen_closed_tab();
                    return true;
                }
                Key::Char('t') if !mods.shift => {
                    let in_bottom = self.split_term_open && self.split_focus_term;
                    self.spawn_term_tab_in(sz, in_bottom);
                    return true;
                }
                Key::Char('p') => {
                    self.spawn_cli(&["palette"]);
                    return true;
                }
                Key::Char('g') => {
                    self.spawn_cli(&["git"]);
                    return true;
                }
                Key::Char('b') => {
                    self.go_back();
                    return true;
                }
                Key::Char('c') => {
                    if let Some(doc) = self.cur() {
                        let txt = doc
                            .selected_text()
                            .unwrap_or_else(|| format!("{}\n", doc.line_str(doc.row)));
                        clipboard_set(&txt);
                        self.set_msg("Copied");
                    }
                    return true;
                }
                Key::Char('x') => {
                    if let Some(doc) = self.cur_mut() {
                        if doc.mode == DocMode::Edit {
                            if let Some(sel) = doc.selected_text() {
                                clipboard_set(&sel);
                                doc.before_mutate(false);
                                doc.delete_selection_raw();
                                doc.after_mutate();
                            } else {
                                let line = doc.line_str(doc.row);
                                clipboard_set(&format!("{line}\n"));
                                doc.before_mutate(false);
                                let start = doc.rope.line_to_char(doc.row);
                                let end = if doc.row + 1 < doc.rope.len_lines() {
                                    doc.rope.line_to_char(doc.row + 1)
                                } else {
                                    doc.rope.len_chars()
                                };
                                doc.rope.remove(start..end);
                                doc.row = doc.row.min(doc.line_count().saturating_sub(1));
                                doc.col = 0;
                                doc.after_mutate();
                            }
                        }
                    }
                    return true;
                }
                Key::Char('v') => {
                    if let Some(txt) = clipboard_get() {
                        if let Some(doc) = self.cur_mut() {
                            if doc.mode == DocMode::Edit {
                                doc.insert_str(&txt);
                            }
                        }
                    }
                    return true;
                }
                Key::Char('d') => {
                    if self.cur().is_some_and(|d| d.mode == DocMode::Edit && d.read_only) {
                        self.set_msg("External file is read-only · click [ Unlock Edit ] to edit");
                        return true;
                    }
                    if let Some(doc) = self.cur_mut() {
                        if doc.mode == DocMode::Edit {
                            doc.duplicate();
                        }
                    }
                    return true;
                }
                Key::Char('/') => {
                    if self.cur().is_some_and(|d| d.mode == DocMode::Edit && d.read_only) {
                        self.set_msg("External file is read-only · click [ Unlock Edit ] to edit");
                        return true;
                    }
                    let align = self.settings.align_multiline_comments;
                    if let Some(doc) = self.cur_mut() {
                        if doc.mode == DocMode::Edit {
                            doc.toggle_comment_opts(align);
                        }
                    }
                    return true;
                }
                Key::Char('k' | 'K') if mods.shift => {
                    if self.cur().is_some_and(|d| d.mode == DocMode::Edit && d.read_only) {
                        self.set_msg("External file is read-only · click [ Unlock Edit ] to edit");
                        return true;
                    }
                    if let Some(doc) = self.cur_mut() {
                        if doc.mode == DocMode::Edit {
                            doc.delete_lines();
                        }
                    }
                    return true;
                }
                Key::PageUp => {
                    self.cycle_unified_tab(-1);
                    return true;
                }
                Key::PageDown => {
                    self.cycle_unified_tab(1);
                    return true;
                }
                _ => {}
            }
        }

        if key == Key::F(1) {
            self.spawn_cli(&["help"]);
            return true;
        }
        if key == Key::F(12) {
            self.goto_definition_opts(mods.alt);
            return true;
        }

        let Some(mode) = self.cur().map(|d| d.mode) else {
            return true;
        };

        // Interactive Settings tab navigation & toggles
        if mode == DocMode::Settings {
            match key {
                Key::Tab | Key::Left | Key::Right => {
                    self.settings_tab = if self.settings_tab == 0 { 1 } else { 0 };
                    if let Some(d) = self.cur_mut() {
                        d.scroll_y = 0;
                    }
                    self.screen.invalidate();
                }
                Key::Down | Key::Char('j') => {
                    if self.settings_tab == 0 {
                        self.settings_cursor = (self.settings_cursor + 1).min(SETTINGS_ITEM_COUNT - 1);
                    } else if let Some(d) = self.cur_mut() {
                        d.scroll_y = (d.scroll_y + 1).min(SETTINGS_TOTAL_LINES);
                    }
                }
                Key::Up | Key::Char('k') => {
                    if self.settings_tab == 0 {
                        self.settings_cursor = self.settings_cursor.saturating_sub(1);
                    } else if let Some(d) = self.cur_mut() {
                        d.scroll_y = d.scroll_y.saturating_sub(1);
                    }
                }
                Key::Char(' ') | Key::Enter if self.settings_tab == 0 => {
                    let idx = self.settings_cursor;
                    self.toggle_setting_idx(idx);
                }
                Key::Char('o') => self.open_settings_json(),
                Key::PageDown => {
                    if let Some(d) = self.cur_mut() {
                        d.scroll_y = (d.scroll_y + 6).min(SETTINGS_TOTAL_LINES);
                    }
                }
                Key::PageUp => {
                    if let Some(d) = self.cur_mut() {
                        d.scroll_y = d.scroll_y.saturating_sub(6);
                    }
                }
                Key::Esc => {
                    let idx = self.active;
                    self.close_tab_inner(idx, false);
                }
                _ => {}
            }
            return true;
        }

        // Preview / Diff / Image navigation keys
        if mode != DocMode::Edit {
            let page = sz.rows.saturating_sub(4).max(1);
            match key {
                Key::Down | Key::Char('j') => {
                    if let Some(d) = self.cur_mut() {
                        d.scroll_y += 1;
                    }
                }
                Key::Up | Key::Char('k') => {
                    if let Some(d) = self.cur_mut() {
                        d.scroll_y = d.scroll_y.saturating_sub(1);
                    }
                }
                Key::PageDown | Key::Char(' ') => {
                    if let Some(d) = self.cur_mut() {
                        d.scroll_y += page;
                    }
                }
                Key::PageUp => {
                    if let Some(d) = self.cur_mut() {
                        d.scroll_y = d.scroll_y.saturating_sub(page);
                    }
                }
                Key::Char('e') | Key::Enter if mode == DocMode::MarkdownPreview => {
                    if let Some(d) = self.cur_mut() {
                        d.mode = DocMode::Edit;
                    }
                }
                Key::Char('d') | Key::Esc if mode == DocMode::Diff => {
                    if let Some(d) = self.cur_mut() {
                        d.mode = if d.lang == Lang::Markdown {
                            DocMode::MarkdownPreview
                        } else {
                            DocMode::Edit
                        };
                    }
                }
                _ => {}
            }
            return true;
        }

        // Isolated Rex / macOS terminal compatibility shims (src/keymap.rs):
        // - Option+←/→ (`Alt+b` / `Alt+f`), Alt+d forward word delete
        // - Cmd+←/→ (`Ctrl+A` / `Ctrl+E`), Cmd+Backspace (`Ctrl+U`), Ctrl+K
        // - Select All (`Option+A` / `Cmd+A`, or `Ctrl+A` when `macos_readline_keys == false`)
        if let Some(compat) = resolve_editor_compat(&key, mods, self.settings.macos_readline_keys) {
            let subword = self.settings.subword_navigation;
            let mutates = matches!(
                compat,
                CompatAction::DeleteWordRight
                    | CompatAction::DeleteToLineStart
                    | CompatAction::DeleteToLineEnd
            );
            if mutates && self.cur().is_some_and(|d| d.read_only) {
                self.set_msg("External file is read-only · click [ Unlock Edit ] to edit");
                return true;
            }
            let doc = &mut self.docs[self.active];
            match compat {
                CompatAction::SelectAll => {
                    let last_r = doc.line_count().saturating_sub(1);
                    let last_c = doc.line_len_chars(last_r);
                    doc.anchor = Some((0, 0));
                    doc.row = last_r;
                    doc.col = last_c;
                }
                CompatAction::LineStart { select } => {
                    let first_non_ws = doc
                        .line_str(doc.row)
                        .chars()
                        .take_while(|c| c.is_whitespace())
                        .count();
                    let target = if doc.col == first_non_ws { 0 } else { first_non_ws };
                    doc.move_to(doc.row, target, select);
                }
                CompatAction::LineEnd { select } => {
                    let len = doc.line_len_chars(doc.row);
                    doc.move_to(doc.row, len, select);
                }
                CompatAction::WordLeft { select } => doc.move_word_opts(-1, select, subword),
                CompatAction::WordRight { select } => doc.move_word_opts(1, select, subword),
                CompatAction::DeleteWordRight => doc.delete_word_right(subword),
                CompatAction::DeleteToLineStart => doc.delete_to_line_start(),
                CompatAction::DeleteToLineEnd => doc.delete_to_line_end(),
            }
            return true;
        }

        if self.cur().is_some_and(|d| d.read_only) {
            if matches!(key, Key::Enter | Key::Tab | Key::Backspace | Key::Delete)
                || matches!(key, Key::Char(_) if !mods.ctrl && !mods.cmd && !mods.alt)
                || (mods.alt
                    && !mods.ctrl
                    && !mods.cmd
                    && matches!(key, Key::Up | Key::Down | Key::Char('d' | 'D')))
            {
                self.set_msg("External file is read-only · click [ Unlock Edit ] to edit");
                return true;
            }
        }
        // Edit mode keys
        let page = sz.rows.saturating_sub(4).max(1);
        let subword = self.settings.subword_navigation;
        let auto_close = self.settings.auto_close_pairs;
        let cont_comments = self.settings.continue_comments;
        let doc = &mut self.docs[self.active];
        match key {
            Key::Esc => {
                doc.anchor = None;
            }
            Key::Up => {
                if mods.cmd {
                    doc.move_to(0, 0, mods.shift);
                } else if mods.alt && !mods.ctrl {
                    if mods.shift {
                        doc.copy_lines(-1);
                    } else {
                        doc.move_lines(-1);
                    }
                } else if doc.row > 0 {
                    doc.move_to(doc.row - 1, doc.col, mods.shift);
                }
            }
            Key::Down => {
                if mods.cmd {
                    let last_r = doc.line_count().saturating_sub(1);
                    let last_c = doc.line_len_chars(last_r);
                    doc.move_to(last_r, last_c, mods.shift);
                } else if mods.alt && !mods.ctrl {
                    if mods.shift {
                        doc.copy_lines(1);
                    } else {
                        doc.move_lines(1);
                    }
                } else if doc.row + 1 < doc.line_count() {
                    doc.move_to(doc.row + 1, doc.col, mods.shift);
                }
            }
            Key::Left => {
                if mods.cmd {
                    let first_non_ws = doc
                        .line_str(doc.row)
                        .chars()
                        .take_while(|c| c.is_whitespace())
                        .count();
                    let target = if doc.col == first_non_ws { 0 } else { first_non_ws };
                    doc.move_to(doc.row, target, mods.shift);
                } else if mods.alt || mods.ctrl {
                    doc.move_word_opts(-1, mods.shift, subword);
                } else if !mods.shift && doc.selection_ordered().is_some() {
                    let (a, _) = doc.selection_ordered().unwrap();
                    doc.move_to(a.0, a.1, false);
                } else if doc.col > 0 {
                    doc.move_to(doc.row, doc.col - 1, mods.shift);
                } else if doc.row > 0 {
                    let prev_len = doc.line_len_chars(doc.row - 1);
                    doc.move_to(doc.row - 1, prev_len, mods.shift);
                }
            }
            Key::Right => {
                if mods.cmd {
                    let len = doc.line_len_chars(doc.row);
                    doc.move_to(doc.row, len, mods.shift);
                } else if mods.alt || mods.ctrl {
                    doc.move_word_opts(1, mods.shift, subword);
                } else if !mods.shift && doc.selection_ordered().is_some() {
                    let (_, b) = doc.selection_ordered().unwrap();
                    doc.move_to(b.0, b.1, false);
                } else if doc.col < doc.line_len_chars(doc.row) {
                    doc.move_to(doc.row, doc.col + 1, mods.shift);
                } else if doc.row + 1 < doc.line_count() {
                    doc.move_to(doc.row + 1, 0, mods.shift);
                }
            }
            Key::Home => {
                if mods.ctrl {
                    doc.move_to(0, 0, mods.shift);
                } else {
                    let first_non_ws = doc
                        .line_str(doc.row)
                        .chars()
                        .take_while(|c| c.is_whitespace())
                        .count();
                    let target = if doc.col == first_non_ws { 0 } else { first_non_ws };
                    doc.move_to(doc.row, target, mods.shift);
                }
            }
            Key::End => {
                if mods.ctrl {
                    let last_r = doc.line_count().saturating_sub(1);
                    let last_c = doc.line_len_chars(last_r);
                    doc.move_to(last_r, last_c, mods.shift);
                } else {
                    let len = doc.line_len_chars(doc.row);
                    doc.move_to(doc.row, len, mods.shift);
                }
            }
            Key::PageUp => {
                doc.move_to(doc.row.saturating_sub(page), doc.col, mods.shift);
            }
            Key::PageDown => {
                doc.move_to(
                    (doc.row + page).min(doc.line_count().saturating_sub(1)),
                    doc.col,
                    mods.shift,
                );
            }
            Key::Enter => {
                if primary && mods.shift {
                    doc.insert_line_above();
                } else if primary {
                    doc.insert_line_below();
                } else {
                    doc.newline_smart_opts(cont_comments);
                }
            }
            Key::Tab => doc.indent(mods.shift),
            Key::Backspace => {
                if mods.cmd {
                    doc.delete_to_line_start();
                } else if mods.alt || mods.ctrl {
                    doc.delete_word_left(subword);
                } else {
                    doc.backspace_opts(auto_close);
                }
            }
            Key::Delete => {
                if mods.cmd {
                    doc.delete_to_line_end();
                } else if mods.alt || mods.ctrl {
                    doc.delete_word_right(subword);
                } else {
                    doc.delete_fwd();
                }
            }
            Key::Char(ch) if !mods.ctrl && !mods.cmd && !mods.alt => {
                doc.insert_char_smart(ch, auto_close);
            }
            _ => {}
        }
        true
    }
}

pub fn run_editor(
    root: PathBuf,
    initial_files: Vec<(PathBuf, Option<usize>, Option<usize>)>,
) -> std::io::Result<()> {
    let init_term = std::env::var("REXBENCH_INIT_TERM").ok().as_deref() == Some("1");
    run_editor_with_opts(
        root,
        initial_files,
        EditorLaunchOpts {
            init_term,
            inplace: false,
        },
    )
}

pub fn run_editor_with_opts(
    root: PathBuf,
    initial_files: Vec<(PathBuf, Option<usize>, Option<usize>)>,
    opts: EditorLaunchOpts,
) -> std::io::Result<()> {
    let mut pipe_fds = [0i32; 2];
    unsafe {
        if libc::pipe(pipe_fds.as_mut_ptr()) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let fl0 = libc::fcntl(pipe_fds[0], libc::F_GETFL);
        libc::fcntl(pipe_fds[0], libc::F_SETFL, fl0 | libc::O_NONBLOCK);
        let fd0 = libc::fcntl(pipe_fds[0], libc::F_GETFD);
        if fd0 >= 0 {
            libc::fcntl(pipe_fds[0], libc::F_SETFD, fd0 | libc::FD_CLOEXEC);
        }
        let fl1 = libc::fcntl(pipe_fds[1], libc::F_GETFL);
        libc::fcntl(pipe_fds[1], libc::F_SETFL, fl1 | libc::O_NONBLOCK);
        let fd1 = libc::fcntl(pipe_fds[1], libc::F_GETFD);
        if fd1 >= 0 {
            libc::fcntl(pipe_fds[1], libc::F_SETFD, fd1 | libc::FD_CLOEXEC);
        }
    }
    let wake_rd = unsafe { OwnedFd::from_raw_fd(pipe_fds[0]) };
    let wake_wr = Arc::new(unsafe { OwnedFd::from_raw_fd(pipe_fds[1]) });

    let (ipc_tx, ipc_rx) = mpsc::channel();
    let rex_block = std::env::var("REX_BLOCK")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| whoami().map(|w| w.block_id))
        .unwrap_or_default();
    let sock_path = if !rex_block.is_empty() {
        let p = pane_socket(&rex_block);
        let _ = spawn_socket_server_with_fds(p.clone(), ipc_tx, Some(wake_wr.as_raw_fd()));
        Some(p)
    } else {
        None
    };

    // Disable 1003h any-event mouse tracking in editor: eliminates 120Hz mouse-move network spam
    // over remote Rex while keeping click, drag (1002h), double/triple-click, right-click & wheel!
    let term = RawTerminal::enter_editor(false)?;
    let mut app = EditorApp::new(root, initial_files, ipc_rx, Arc::clone(&wake_wr));
    app.inplace = opts.inplace;
    let mut sz = TermSize::query(libc::STDIN_FILENO);
    let mut input_buf = Vec::new();
    let mut dirty = true;
    let mut pty_dirty = false;
    let mut last_pty_draw = Instant::now() - Duration::from_secs(1);
    let mut last_theme_poll = Instant::now();
    let mut seen_color_scheme = false;
    let mut last_input_at = Instant::now();

    // If launched with no files and `init_term` (e.g. `rexbench new` or in-place `rexbench .`),
    // open a ready integrated terminal tab immediately so the user has live tabs on Row 0!
    if app.docs.is_empty() && opts.init_term {
        app.spawn_term_tab(sz);
    }

    loop {
        while let Ok(terms) = app.ext_terms_rx.try_recv() {
            if app.ext_terms != terms {
                app.ext_terms = terms;
                dirty = true;
            }
        }
        while let Ok((url, is_live, res)) = app.live_open_rx.try_recv() {
            match res {
                Ok(()) => {
                    if is_live {
                        if app.live_remote_control_off {
                            app.live_remote_control_off = false;
                            dirty = true;
                        }
                    } else if app.ext_link_banner.is_some() {
                        app.ext_link_banner = None;
                        dirty = true;
                    }
                }
                Err(err) => {
                    let rc_off = err.contains("not accepting actions")
                        || err.contains("Remote Control");
                    if is_live {
                        if rc_off {
                            // Steady, non-jittering status-bar hint instead of a flashing toast!
                            if !app.live_remote_control_off {
                                app.live_remote_control_off = true;
                                dirty = true;
                            }
                        } else {
                            app.set_msg(format!("Live Server {url} · {err}"));
                            dirty = true;
                        }
                    } else {
                        // Never silently drop external URL open failures or clobber clipboard:
                        // show clickable OSC 8 URL + explicit [ Copy ] button on the status bar.
                        app.status_msg = None;
                        app.ext_link_banner = Some((url, (!rc_off).then_some(err)));
                        dirty = true;
                    }
                }
            }
        }
        // Drain embedded PTY output chunks (bounded to 32 chunks/tick so high-throughput output
        // like `yes` never starves keyboard input such as Ctrl+C or clicking ×!).
        let mut exited_terms: Vec<u64> = Vec::new();
        let mut drained = 0usize;
        while drained < 32 {
            let Ok((tid, chunk)) = app.term_out_rx.try_recv() else {
                break;
            };
            drained += 1;
            if chunk.is_empty() {
                exited_terms.push(tid);
            } else {
                let is_visible = app.top_term_id() == Some(tid)
                    || app.bot_term_id() == Some(tid);
                if let Some(tm) = app.term_by_id_mut(tid) {
                    let prev_title = if !is_visible {
                        Some(tm.vt.title.clone())
                    } else {
                        None
                    };
                    tm.vt.process(&chunk);
                    tm.flush_replies();
                    if is_visible {
                        pty_dirty = true;
                    } else if prev_title.as_deref() != Some(tm.vt.title.as_str()) {
                        dirty = true;
                    }
                }
            }
        }
        if drained == 32 {
            unsafe {
                let b = 1u8;
                libc::write(wake_wr.as_raw_fd(), &b as *const u8 as *const libc::c_void, 1);
            }
        }
        for tid in exited_terms {
            app.close_term_tab(tid);
            dirty = true;
        }
        while let Ok((ext, client_opt)) = app.lsp_rx.try_recv() {
            app.lsp_starting.remove(&ext);
            if let Some(mut client) = client_opt {
                // Immediately open currently loaded docs of this ext so the LSP indexes them right away!
                let lang_id = match ext.as_str() {
                    "py" | "pyi" => "python",
                    "rs" => "rust",
                    "go" => "go",
                    "ts" | "tsx" => "typescript",
                    "js" | "jsx" => "javascript",
                    "c" | "h" => "c",
                    "cc" | "cpp" | "hpp" => "cpp",
                    "lua" => "lua",
                    _ => ext.as_str(),
                };
                for d in &app.docs {
                    let dext = d
                        .path
                        .extension()
                        .and_then(|s| s.to_str())
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    if dext == ext {
                        client.sync_doc(&d.path, lang_id, &d.rope.to_string());
                    }
                }
                app.lsp_clients.insert(ext, client);
                dirty = true;
            } else {
                app.lsp_failed.insert(ext);
                dirty = true;
            }
        }
        while let Ok((p, diags)) = app.diag_rx.try_recv() {
            for d in &mut app.docs {
                if d.path == p {
                    d.diagnostics = diags.clone();
                    dirty = true;
                }
            }
        }
        while let Ok((p, head, diff)) = app.git_rx.try_recv() {
            for d in &mut app.docs {
                if d.path == p {
                    if let Some(ref h) = head {
                        d.gutter_marks = compute_gutter_marks(h, &d.rope.to_string());
                    } else {
                        d.gutter_marks.clear();
                    }
                    d.head_text = head.clone();
                    if let Some(ref dl) = diff {
                        d.diff_lines = dl.clone();
                    }
                    dirty = true;
                }
            }
        }
        while let Ok((msg, fds)) = app.ipc_rx.try_recv() {
            match msg {
                IpcMsg::Open {
                    path,
                    line,
                    col,
                    mode,
                    diff_base,
                    anchor,
                    back_spot,
                    ..
                } => {
                    if let Some(bs) = back_spot {
                        app.back_stack.push(BackSpot {
                            block_id: Some(bs.block_id),
                            path: PathBuf::from(bs.path),
                            line: bs.line,
                            col: bs.col,
                        });
                        if app.back_stack.len() > 100 {
                            app.back_stack.remove(0);
                        }
                    }
                    app.open_file(Path::new(&path), line, col, mode.as_deref(), diff_base);
                    if let Some(frag) = anchor.filter(|f| !f.is_empty()) {
                        let new_idx = app.active;
                        let _ = app.scroll_to_md_anchor(new_idx, &frag, sz);
                    }
                    dirty = true;
                }
                IpcMsg::Reload { path } => {
                    let root = app.root.clone();
                    let target_canon = path
                        .as_deref()
                        .map(|p| fs::canonicalize(p).unwrap_or_else(|_| PathBuf::from(p)));
                    let mut conflict_seen = false;
                    let mut refresh_diffs: Vec<(PathBuf, Option<String>)> = Vec::new();
                    let mut refresh_lint: Vec<(PathBuf, Lang)> = Vec::new();
                    let mut any_changed = false;
                    for d in &mut app.docs {
                        if target_canon.as_ref().is_none_or(|p| &d.path == p) {
                            let was_dirty = d.dirty;
                            if d.reload_preserving_cache(&root) {
                                any_changed = true;
                                if was_dirty && d.disk_conflict {
                                    conflict_seen = true;
                                } else {
                                    if d.mode == DocMode::Diff {
                                        refresh_diffs.push((d.path.clone(), d.diff_base.clone()));
                                    }
                                    refresh_lint.push((d.path.clone(), d.lang));
                                }
                            }
                        }
                    }
                    for (p, base) in refresh_diffs {
                        app.queue_git(&p, base, true);
                    }
                    for (p, lang) in refresh_lint {
                        app.queue_lint(&p, lang);
                    }
                    if conflict_seen {
                        app.set_msg("File saved in another pane — Reload or Cmd+S to overwrite");
                    }
                    if any_changed {
                        dirty = true;
                    }
                }
                IpcMsg::GoToDef => {
                    app.goto_definition();
                    dirty = true;
                }
                IpcMsg::GoBack => {
                    app.go_back();
                    dirty = true;
                }
                IpcMsg::PopOut => {
                    app.pop_out_current();
                    dirty = true;
                }
                IpcMsg::DuplicateSplit { direction } => {
                    let dir = if direction == "vertical" {
                        "vertical"
                    } else {
                        "horizontal"
                    };
                    app.duplicate_current_to_split(dir, "after");
                    dirty = true;
                }
                IpcMsg::SyncEditors { editor_ids } => {
                    app.sibling_editor_ids = editor_ids;
                }
                IpcMsg::TrustWorkspace { .. } => {
                    app.settings = load_settings();
                    if let Some((p, lang)) = app.cur().map(|d| (d.path.clone(), d.lang)) {
                        app.queue_lint(&p, lang);
                        app.warm_lsp_for(&p);
                    }
                    dirty = true;
                }
                IpcMsg::ToggleLiveServer { path, stop_only } => {
                    if stop_only {
                        app.stop_live_server();
                    } else {
                        let p = path.as_deref().map(Path::new);
                        app.start_or_open_live_server(p);
                    }
                    dirty = true;
                }
                IpcMsg::OpenBrowserDiff { file, base } => {
                    app.open_diff_in_browser(file.as_deref(), base.as_deref(), false);
                    dirty = true;
                }
                IpcMsg::NewTerminal => {
                    app.spawn_term_tab(sz);
                    dirty = true;
                }
                IpcMsg::ToggleSplitTerm => {
                    app.toggle_split_term(sz);
                    dirty = true;
                }
                IpcMsg::SetSidebarCollapsed { collapsed } => {
                    if app.sidebar_collapsed != collapsed {
                        app.sidebar_collapsed = collapsed;
                        dirty = true;
                    }
                }
                IpcMsg::SyncExternalTerms { terms } => {
                    if app.ext_terms != terms {
                        app.ext_terms = terms;
                        if let Some(ref bid) = app.agent_menu_block {
                            if !app.ext_terms.iter().any(|e| &e.block_id == bid) {
                                app.agent_menu_block = None;
                            }
                        }
                        dirty = true;
                    }
                }
                IpcMsg::MoveOffer {
                    source_block,
                    tab_count,
                    single_label,
                    all_tabs,
                    whole_pane,
                    term_count,
                } => {
                    if source_block != app.rex_block {
                        app.outgoing_move = None;
                        app.incoming_offer = Some(IncomingOffer {
                            source_block,
                            tab_count,
                            single_label,
                            all_tabs,
                            whole_pane,
                            term_count,
                            expires_at: Instant::now() + Duration::from_secs(20),
                        });
                        app.screen.invalidate();
                        dirty = true;
                    }
                }
                IpcMsg::MoveCancel { source_block } => {
                    if app
                        .incoming_offer
                        .as_ref()
                        .is_some_and(|o| o.source_block == source_block)
                    {
                        app.incoming_offer = None;
                        app.screen.invalidate();
                        dirty = true;
                    }
                    if app.outgoing_move.is_some() && source_block == app.rex_block {
                        app.outgoing_move = None;
                        app.screen.invalidate();
                        dirty = true;
                    }
                }
                IpcMsg::MoveAccept { target_block, zone } => {
                    app.handle_move_accept(target_block, zone);
                    dirty = true;
                }
                IpcMsg::TransferTabs {
                    source_block,
                    zone,
                    docs,
                    terms,
                    focus,
                    close_source,
                } => {
                    app.incoming_offer = None;
                    app.import_transferred_items(zone, docs, terms, fds, false, sz);
                    if close_source && !source_block.is_empty() && source_block != app.rex_block {
                        let sb = source_block.clone();
                        thread::spawn(move || {
                            let _ = send_msg(&pane_socket(&sb), &IpcMsg::ClosePane);
                            thread::sleep(Duration::from_millis(80));
                            if !is_inplace_editor(&sb) {
                                close_block(&sb);
                            }
                        });
                    }
                    if focus && !app.rex_block.is_empty() {
                        let me = app.rex_block.clone();
                        let wid = app.window_id.clone();
                        thread::spawn(move || {
                            if !wid.is_empty() {
                                save_focused_editor(&wid, &me);
                            }
                            focus_block(&me);
                        });
                    }
                    dirty = true;
                }
                IpcMsg::SmartMergeFromTarget {
                    target_block,
                    zone,
                    docs,
                    terms,
                    active_doc_idx,
                    active_term_idx,
                } => {
                    app.handle_smart_merge_from_target(
                        target_block,
                        zone,
                        docs,
                        terms,
                        fds,
                        active_doc_idx,
                        active_term_idx,
                        sz,
                    );
                    dirty = true;
                }
                IpcMsg::ClosePane => {
                    app.should_quit = true;
                }
                IpcMsg::OpenSettings => {
                    app.open_settings_tab();
                    dirty = true;
                }
                IpcMsg::SettingsChanged => {
                    app.settings = load_settings();
                    app.screen.invalidate();
                    dirty = true;
                }
                IpcMsg::RefreshTerms => {}
                _ => {}
            }
        }

        if app.should_quit {
            break;
        }

        // Auto-expire stale cross-pane Move Mode / Drop Overlays so no pane can ever get stuck
        let now_exp = Instant::now();
        if app
            .outgoing_move
            .as_ref()
            .is_some_and(|o| now_exp >= o.expires_at)
        {
            app.cancel_move_mode(true);
            dirty = true;
        }
        if app
            .incoming_offer
            .as_ref()
            .is_some_and(|o| now_exp >= o.expires_at)
        {
            app.incoming_offer = None;
            app.screen.invalidate();
            dirty = true;
        }

        // Autosave + debounced gutter diff + disk reload check
        let autosave = app.settings.autosave;
        let root_clone = app.root.clone();
        let mut to_lint = Vec::new();
        let mut any_saved = false;
        for d in &mut app.docs {
            if d.refresh_gutter_if_due() {
                dirty = true;
            }
            if autosave
                && d.dirty
                && !d.disk_conflict
                && d.last_edit.is_some_and(|t| t.elapsed() >= AUTOSAVE_DELAY)
            {
                if d.save(false).is_ok() {
                    to_lint.push((d.path.clone(), d.lang));
                    any_saved = true;
                    dirty = true;
                }
            }
            if d.check_disk(&root_clone) {
                dirty = true;
            }
        }
        if any_saved {
            if let Some(ref srv) = app.live_server {
                srv.notify_change();
            }
            app.notify_sidebar_refresh();
            for (p, _) in &to_lint {
                app.notify_siblings_saved(p);
            }
        }
        for (p, lang) in to_lint {
            app.queue_lint(&p, lang);
        }

        // Clear expired toast message cleanly
        if let Some((_, exp)) = app.status_msg {
            if Instant::now() >= exp {
                app.status_msg = None;
                dirty = true;
            }
        }

        // Always verify live terminal size (<1µs ioctl) so missed SIGWINCH can never stale-clamp scroll!
        let cur_sz = TermSize::query(libc::STDIN_FILENO);
        if take_resized() || cur_sz != sz {
            sz = cur_sz;
            app.sync_term_sizes(sz);
            app.screen.invalidate();
            app.last_image_key = None;
            app.last_top_term_view = None;
            app.last_split_term_view = None;
            dirty = true;
        }
        // Only fall back to rare OSC 10/11 polling if the terminal doesn't support CSI ?2031/?997!
        if !seen_color_scheme
            && last_theme_poll.elapsed() >= Duration::from_secs(60)
            && last_input_at.elapsed() >= Duration::from_secs(2)
        {
            last_theme_poll = Instant::now();
            term.query_theme();
        }

        // Coalesce high-throughput PTY output bursts (~33ms / 30fps cap) while keeping keyboard/mouse 0ms!
        const PTY_FRAME_PACE: Duration = Duration::from_millis(33);
        let pty_due = pty_dirty && (dirty || last_pty_draw.elapsed() >= PTY_FRAME_PACE);
        if dirty || pty_due {
            app.draw(&term, sz);
            if pty_dirty {
                last_pty_draw = Instant::now();
                pty_dirty = false;
            }
            dirty = false;
        }

        let mut fds = [
            libc::pollfd {
                fd: libc::STDIN_FILENO,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake_rd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let now = Instant::now();
        let poll_ms: i32 = if input_buf.as_slice() == b"\x1b" {
            25
        } else {
            let mut wait_ms: i32 = if app.docs.is_empty() {
                5000
            } else if last_input_at.elapsed() >= Duration::from_secs(10) {
                4000
            } else {
                2000
            };
            if pty_dirty {
                let rem = PTY_FRAME_PACE
                    .saturating_sub(last_pty_draw.elapsed())
                    .as_millis() as i32;
                wait_ms = wait_ms.min(rem.max(5));
            }
            if let Some((_, exp)) = app.status_msg {
                let rem = exp.saturating_duration_since(now).as_millis() as i32;
                wait_ms = wait_ms.min(rem.max(50));
            }
            for d in &app.docs {
                if d.gutter_dirty {
                    if let Some(t) = d.last_edit {
                        let rem = Duration::from_millis(180)
                            .saturating_sub(t.elapsed())
                            .as_millis() as i32;
                        wait_ms = wait_ms.min(rem.max(20));
                    }
                }
                if autosave && d.dirty && !d.disk_conflict {
                    if let Some(t) = d.last_edit {
                        let rem = AUTOSAVE_DELAY
                            .saturating_sub(t.elapsed())
                            .as_millis() as i32;
                        wait_ms = wait_ms.min(rem.max(50));
                    }
                }
            }
            wait_ms
        };
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, poll_ms) };
        if rc > 0 {
            if (fds[1].revents & libc::POLLIN) != 0 {
                let mut sink = [0u8; 64];
                while unsafe {
                    libc::read(wake_rd.as_raw_fd(), sink.as_mut_ptr() as *mut _, 64)
                } > 0
                {}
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
                let ed_sz = app.editor_area_sz(sz);
                let hbar_row = app.hscroll_layout(ed_sz).map(|(hr, ..)| hr);
                let top_term = app.has_top_term();
                let split_div = app.split_layout(sz).map(|(d, _, _)| d);
                for ev in evs {
                    let is_doc_scroll = match ev {
                        Event::Mouse {
                            kind:
                                MouseKind::ScrollUp
                                | MouseKind::ScrollDown
                                | MouseKind::ScrollLeft
                                | MouseKind::ScrollRight,
                            row,
                            ..
                        } => {
                            !top_term
                                && row > 0
                                && split_div.is_none_or(|d| row < d)
                        }
                        _ => false,
                    };
                    if is_doc_scroll {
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
                    }
                    if matches!(ev, Event::ColorScheme { .. }) {
                        seen_color_scheme = true;
                        term.query_theme();
                    }
                    let (keep, changed) = app.handle_event(ev, sz);
                    if !keep || app.should_quit {
                        app.should_quit = true;
                        break;
                    }
                    if changed {
                        dirty = true;
                    }
                }
                if app.should_quit {
                    break;
                }
                if scroll_v != 0 || scroll_h != 0 {
                    let body_h = app.body_height(ed_sz).max(1);
                    let max_x = app.max_scroll_x(ed_sz);
                    let sb = app.settings.scroll_beyond_last_line;
                    let mag = if scroll_v.abs() == 1 {
                        2
                    } else {
                        (scroll_v.abs() * 3).min(body_h as isize)
                    };
                    let dy = if scroll_v < 0 { -mag } else { mag };
                    let dx = scroll_h * 4;
                    if let Some(d_idx) = app.top_doc_idx() {
                        if let Some(doc) = app.docs.get_mut(d_idx) {
                            let prev = (doc.scroll_y, doc.scroll_x);
                            doc.scroll_by_opts(dy, dx, body_h, max_x, sb);
                            if (doc.scroll_y, doc.scroll_x) != prev {
                                dirty = true;
                            }
                        }
                    }
                }
            }
        }
        if input_buf.as_slice() == b"\x1b" && last_input_at.elapsed() >= Duration::from_millis(25) {
            input_buf.clear();
            let (keep, changed) = app.handle_event(Event::Key(Key::Esc, Modifiers::default()), sz);
            if !keep || app.should_quit {
                app.should_quit = true;
                break;
            }
            if changed {
                dirty = true;
            }
        }
    }

    // Autosave any dirty tabs cleanly on pane close
    if app.settings.autosave {
        let mut saved_on_exit = Vec::new();
        for d in &mut app.docs {
            if d.dirty && !d.disk_conflict {
                if d.save(false).is_ok() {
                    saved_on_exit.push(d.path.clone());
                }
            }
        }
        for p in saved_on_exit {
            app.notify_siblings_saved(&p);
        }
    }
    clear_open_tabs(&app.rex_block);
    unregister_window_editor(&app.window_id, &app.rex_block);
    let _ = save_settings(&app.settings);
    if let Some(p) = sock_path {
        let _ = fs::remove_file(p);
    }
    drop(app);
    drop(wake_wr);
    drop(wake_rd);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_edit_undo_indent_comment() {
        let dir = std::env::temp_dir().join(format!("rexbench-ed-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("app.py");
        fs::write(&file, "def greet():\n    return 1\n").unwrap();

        let mut doc = Doc::open(file.clone(), &dir, Some("edit"), None);
        doc.move_to(0, 12, false);
        doc.newline_smart();
        assert_eq!(doc.line_str(1), "    ");
        doc.insert_str("x = 2");
        assert_eq!(doc.line_str(1), "    x = 2");
        assert!(doc.undo());
        assert_eq!(doc.line_str(1), "    ");
        assert!(doc.redo());
        assert_eq!(doc.line_str(1), "    x = 2");
        doc.toggle_comment();
        assert_eq!(doc.line_str(1), "    # x = 2");
        doc.toggle_comment();
        assert_eq!(doc.line_str(1), "    x = 2");
        doc.save(false).unwrap();
        assert!(!doc.dirty);
        assert!(fs::read_to_string(&file).unwrap().contains("x = 2"));

        // Verify mouse-wheel scroll detaches from cursor and does NOT snap back
        let big = dir.join("big.txt");
        let content: String = (0..100)
            .map(|i| format!("line {i} {}\n", "x".repeat(160)))
            .collect();
        fs::write(&big, content).unwrap();
        let mut big_doc = Doc::open(big, &dir, Some("edit"), None);
        assert_eq!(big_doc.row, 0);
        assert!(big_doc.max_line_w >= 165);
        big_doc.scroll_by(15, 0, 20, 120);
        assert!(!big_doc.follow_cursor);
        assert_eq!(big_doc.scroll_y, 15);
        big_doc.scroll_by(500, 0, 20, 120);
        assert!(big_doc.scroll_y < 100);
        // Horizontal scroll clamps to max_x and detaches from cursor
        big_doc.scroll_by(0, 40, 20, 120);
        assert_eq!(big_doc.scroll_x, 40);
        big_doc.scroll_by(0, 500, 20, 120);
        assert_eq!(big_doc.scroll_x, 120);
        big_doc.scroll_by(0, -30, 20, 120);
        assert_eq!(big_doc.scroll_x, 90);
        big_doc.move_to(2, 0, false);
        assert!(big_doc.follow_cursor);

        // Verify Find & Replace (case-insensitive + case-sensitive + single-step undo)
        let rfile = dir.join("repl.txt");
        fs::write(&rfile, "Foo foo FOO bar\nfoo\n").unwrap();
        let mut rdoc = Doc::open(rfile, &dir, Some("edit"), None);
        assert_eq!(rdoc.replace_all_matches("foo", "baz", true), 2);
        assert_eq!(rdoc.rope.to_string(), "Foo baz FOO bar\nbaz\n");
        assert!(rdoc.undo());
        assert_eq!(rdoc.rope.to_string(), "Foo foo FOO bar\nfoo\n");
        assert_eq!(rdoc.replace_all_matches("foo", "baz", false), 4);
        assert_eq!(rdoc.rope.to_string(), "baz baz baz bar\nbaz\n");

        // Verify inline git hunk revert + undo
        let hfile = dir.join("hunk.txt");
        let base = "alpha\nbeta\ngamma\ndelta\n";
        fs::write(&hfile, "alpha\nBETA_EDITED\nEXTRA\ngamma\ndelta\n").unwrap();
        let mut hdoc = Doc::open(hfile, &dir, Some("edit"), None);
        let hunk = hunk_at_line(base, &hdoc.rope.to_string(), 1).unwrap();
        assert!(hdoc.revert_hunk(&hunk));
        assert_eq!(hdoc.rope.to_string(), base);
        assert!(hdoc.undo());
        assert!(hdoc.rope.to_string().contains("BETA_EDITED"));

        // Verify external file outside workspace opens read-only by default
        let ext_dir = std::env::temp_dir().join(format!("rexbench-ext-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&ext_dir);
        fs::create_dir_all(&ext_dir).unwrap();
        let ext_file = ext_dir.join("outside.txt");
        fs::write(&ext_file, "external\n").unwrap();
        let ext_doc = Doc::open(ext_file, &dir, Some("edit"), None);
        assert!(ext_doc.external && ext_doc.read_only);
        assert!(!hdoc.external && !hdoc.read_only);
        let _ = fs::remove_dir_all(&ext_dir);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_reopen_closed_tab_restores_cursor_and_scroll() {
        let dir = std::env::temp_dir().join(format!("rexbench-reopen-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let f1 = dir.join("one.rs");
        let f2 = dir.join("two.rs");
        let body: String = (1..=80).map(|i| format!("let line_{i} = {i};\n")).collect();
        fs::write(&f1, &body).unwrap();
        fs::write(&f2, &body).unwrap();

        let mut pfd = [0i32; 2];
        assert_eq!(unsafe { libc::pipe(pfd.as_mut_ptr()) }, 0);
        let _wrd = unsafe { OwnedFd::from_raw_fd(pfd[0]) };
        let wwr = Arc::new(unsafe { OwnedFd::from_raw_fd(pfd[1]) });
        let (_tx, rx) = mpsc::channel::<(IpcMsg, Vec<OwnedFd>)>();
        let mut app = EditorApp::new(dir.clone(), Vec::new(), rx, wwr);
        app.open_file(&f1, Some(30), Some(5), Some("edit"), None);
        app.cur_mut().unwrap().scroll_y = 22;
        app.open_file(&f2, Some(12), Some(3), Some("edit"), None);
        app.cur_mut().unwrap().scroll_y = 6;

        // Close f2, then close f1 (leaving welcome screen)
        app.close_tab(1);
        assert_eq!(app.docs.len(), 1);
        assert_eq!(app.closed_tabs.len(), 1);
        app.close_tab(0);
        assert!(app.docs.is_empty());
        assert_eq!(app.closed_tabs.len(), 2);

        // Reopen LIFO: f1 comes back first at line 30, col 5, scroll 22
        app.reopen_closed_tab();
        assert_eq!(app.docs.len(), 1);
        let d1 = app.cur().unwrap();
        assert!(d1.path.ends_with("one.rs"));
        assert_eq!(d1.row, 29);
        assert_eq!(d1.col, 4);
        assert_eq!(d1.scroll_y, 22);

        // Reopen again: f2 comes back at line 12, col 3, scroll 6
        app.reopen_closed_tab();
        assert_eq!(app.docs.len(), 2);
        let d2 = app.cur().unwrap();
        assert!(d2.path.ends_with("two.rs"));
        assert_eq!(d2.row, 11);
        assert_eq!(d2.col, 2);
        assert_eq!(d2.scroll_y, 6);
        assert!(app.closed_tabs.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_block_indent_hunk_jump_and_diag_peek() {
        let dir = std::env::temp_dir().join(format!("rexbench-polish-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let f = dir.join("demo.rs");
        let base = "fn a() {\n    let x = 1;\n}\n\nfn b() {\n    let y = 2;\n}\n";
        let edited = "fn a() {\n    let x = 10;\n}\n\nfn b() {\n    let y = 20;\n}\n";
        fs::write(&f, edited).unwrap();

        let mut pfd = [0i32; 2];
        assert_eq!(unsafe { libc::pipe(pfd.as_mut_ptr()) }, 0);
        let _wrd = unsafe { OwnedFd::from_raw_fd(pfd[0]) };
        let wwr = Arc::new(unsafe { OwnedFd::from_raw_fd(pfd[1]) });
        let (_tx, rx) = mpsc::channel::<(IpcMsg, Vec<OwnedFd>)>();
        let mut app = EditorApp::new(dir.clone(), Vec::new(), rx, wwr);
        app.open_file(&f, Some(1), Some(1), Some("edit"), None);

        // 1. Multi-line block indent & unindent preserving selection & excluding col-0 trailing line
        {
            let doc = app.cur_mut().unwrap();
            doc.anchor = Some((0, 0));
            doc.row = 3;
            doc.col = 0; // stops at start of line 3, so only lines 0..=2 should indent
            doc.indent(false);
            assert!(doc.line_str(0).starts_with("    fn a()"));
            assert!(doc.line_str(2).starts_with("    }"));
            assert_eq!(doc.line_str(3), "");
            assert_eq!(doc.anchor, Some((0, 4)));
            doc.indent(true);
            assert_eq!(doc.line_str(0), "fn a() {");
            assert_eq!(doc.anchor, Some((0, 0)));
            doc.anchor = None;
        }

        // 2. Next / Prev git hunk navigation wraps cleanly across multiple hunks
        {
            let doc = app.cur_mut().unwrap();
            doc.head_text = Some(base.to_string());
            doc.gutter_marks = compute_gutter_marks(base, &doc.rope.to_string());
            doc.move_to(0, 0, false);
        }
        app.jump_hunk(true);
        assert_eq!(app.cur().unwrap().row, 1);
        app.jump_hunk(true);
        assert_eq!(app.cur().unwrap().row, 5);
        app.jump_hunk(true); // wraps to first hunk
        assert_eq!(app.cur().unwrap().row, 1);
        app.jump_hunk(false); // wraps backward to last hunk
        assert_eq!(app.cur().unwrap().row, 5);

        // 3. Diagnostic navigation & InfoPeek inspection
        {
            let doc = app.cur_mut().unwrap();
            doc.diagnostics = vec![
                Diagnostic { line: 1, is_error: true, message: "unused variable `x`".into() },
                Diagnostic { line: 5, is_error: false, message: "consider using `const`".into() },
            ];
            doc.move_to(0, 0, false);
        }
        app.jump_diagnostic(true);
        assert_eq!(app.cur().unwrap().row, 1);
        assert!(app.info_peek.as_ref().is_some_and(|p| p.is_error && p.lines[0].contains("unused variable")));
        app.jump_diagnostic(true);
        assert_eq!(app.cur().unwrap().row, 5);
        assert!(app.info_peek.as_ref().is_some_and(|p| !p.is_error && p.lines[0].contains("const")));
        app.jump_diagnostic(false);
        assert_eq!(app.cur().unwrap().row, 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_unified_multi_file_and_embedded_terminal_tabs() {
        let dir = std::env::temp_dir().join(format!("rexbench-unified-tabs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let files: Vec<PathBuf> = (1..=5)
            .map(|i| {
                let p = dir.join(format!("file_{i}.rs"));
                fs::write(&p, format!("fn f{i}() {{}}\n")).unwrap();
                p
            })
            .collect();

        let mut pipe_fds = [0i32; 2];
        assert_eq!(unsafe { libc::pipe(pipe_fds.as_mut_ptr()) }, 0);
        let wake_rd = unsafe { OwnedFd::from_raw_fd(pipe_fds[0]) };
        let wake_wr = Arc::new(unsafe { OwnedFd::from_raw_fd(pipe_fds[1]) });
        let (_tx, rx) = mpsc::channel::<(IpcMsg, Vec<OwnedFd>)>();
        let mut app = EditorApp::new(dir.clone(), Vec::new(), rx, Arc::clone(&wake_wr));
        let sz = TermSize {
            cols: 68,
            rows: 24,
            px_w: 544,
            px_h: 384,
        };

        // Open 3 files, then spawn an embedded terminal tab, then open 2 more files
        app.open_file(&files[0], None, None, Some("edit"), None);
        app.open_file(&files[1], None, None, Some("edit"), None);
        app.open_file(&files[2], None, None, Some("edit"), None);
        app.spawn_term_tab(sz);
        assert_eq!(app.terms.len(), 1);
        assert!(app.has_top_term());
        let tid = app.terms[0].id;
        app.open_file(&files[3], None, None, Some("edit"), None);
        app.open_file(&files[4], None, None, Some("edit"), None);

        let d0 = app.docs[0].id;
        let d2 = app.docs[2].id;
        let d3 = app.docs[3].id;
        let d4 = app.docs[4].id;
        assert_eq!(app.docs.len(), 5);
        assert_eq!(app.tab_order.len(), 6);
        assert!(!app.has_top_term());
        assert_eq!(app.tab_order[3], UnifiedTab::Term(tid));
        assert_eq!(app.active_unified_index(), Some(5));

        // Closing doc 1 removes it cleanly using stable Doc IDs without shifting other IDs
        app.close_tab(1);
        assert_eq!(app.docs.len(), 4);
        assert_eq!(app.tab_order.len(), 5);
        assert_eq!(app.tab_order[0], UnifiedTab::Doc(d0));
        assert_eq!(app.tab_order[1], UnifiedTab::Doc(d2));
        assert_eq!(app.tab_order[2], UnifiedTab::Term(tid));
        assert_eq!(app.tab_order[3], UnifiedTab::Doc(d3));
        assert_eq!(app.tab_order[4], UnifiedTab::Doc(d4));

        // Switching to terminal tab & toggling split is instant in-memory
        app.select_term_tab(tid);
        assert!(app.has_top_term());
        assert_eq!(app.focused_term_id(), Some(tid));

        app.toggle_split_term(sz);
        assert!(app.split_term_open);
        assert!(app.split_layout(sz).is_some());
        assert!(!app.has_top_term());
        assert_eq!(app.bot_tabs, vec![UnifiedTab::Term(tid)]);
        assert!(!app.tab_order.contains(&UnifiedTab::Term(tid)));

        // Adding a new terminal from Row 0 (`in_bottom_split = false`) while split is open
        // opens it in the TOP pane while keeping the original terminal in the BOTTOM split!
        app.spawn_term_tab_in(sz, false);
        assert_eq!(app.terms.len(), 2);
        let tid2 = app.terms[1].id;
        assert!(app.split_term_open);
        assert_eq!(app.bot_term_id(), Some(tid));
        assert_eq!(app.top_term_id(), Some(tid2));
        assert_eq!(app.focused_term_id(), Some(tid2));

        app.close_term_tab(tid2);
        // Collapsing split merges docked terminal cleanly back into Row 0 (zero hidden state!)
        app.toggle_split_term(sz);
        assert!(!app.split_term_open);
        assert!(app.bot_tabs.is_empty());
        assert!(app.tab_order.contains(&UnifiedTab::Term(tid)));

        // Tapping `⬓` again uses soft memory to snap the still-open terminal right back to bottom!
        app.toggle_split_term(sz);
        assert!(app.split_term_open);
        assert_eq!(app.bot_tabs, vec![UnifiedTab::Term(tid)]);

        // Closing terminal tab cleans up and auto-closes empty bottom split
        app.close_term_tab(tid);
        assert!(app.terms.is_empty());
        assert!(!app.split_term_open);
        assert_eq!(app.tab_order.len(), 4);

        drop(app);
        drop(wake_wr);
        drop(wake_rd);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_general_bottom_split_files_and_terminals_with_soft_memory() {
        let dir = std::env::temp_dir().join(format!("rexbench-gensplit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let f1 = dir.join("top.py");
        let f2 = dir.join("bottom.py");
        fs::write(&f1, "x = 1\n").unwrap();
        fs::write(&f2, "y = 2\n").unwrap();

        let mut pfd = [0i32; 2];
        assert_eq!(unsafe { libc::pipe(pfd.as_mut_ptr()) }, 0);
        let _wrd = unsafe { OwnedFd::from_raw_fd(pfd[0]) };
        let wwr = Arc::new(unsafe { OwnedFd::from_raw_fd(pfd[1]) });
        let (_tx, rx) = mpsc::channel::<(IpcMsg, Vec<OwnedFd>)>();
        let mut app = EditorApp::new(dir.clone(), Vec::new(), rx, wwr);
        let sz = TermSize { cols: 80, rows: 24, px_w: 640, px_h: 384 };

        app.open_file(&f1, None, None, Some("edit"), None);
        app.open_file(&f2, None, None, Some("edit"), None);
        let id1 = app.docs[0].id;
        let id2 = app.docs[1].id;

        // Dock file 2 into bottom split alongside a live terminal
        app.dock_tab_bottom(UnifiedTab::Doc(id2), sz);
        assert!(app.split_term_open);
        assert_eq!(app.top_doc_idx(), Some(0));
        assert_eq!(app.bot_doc_idx(), Some(1));
        assert_eq!(app.active, 1); // bottom focused -> active synced to bottom doc!
        // Editing while bottom doc is focused edits bottom.py!
        app.handle_key(Key::Char('#'), Modifiers::default(), sz);
        assert!(app.docs[1].line_str(0).starts_with('#'));
        assert_eq!(app.docs[0].line_str(0), "x = 1");

        // Add a terminal in bottom split too -> both file and terminal coexist in bot_tabs!
        app.spawn_term_tab_in(sz, true);
        let tid = app.terms[0].id;
        assert_eq!(app.bot_tabs, vec![UnifiedTab::Doc(id2), UnifiedTab::Term(tid)]);

        // Collapse split -> BOTH bottom.py and terminal merge cleanly into Row 0 (zero hidden tabs!)
        app.collapse_split(sz);
        assert!(!app.split_term_open);
        assert!(app.bot_tabs.is_empty());
        assert_eq!(
            app.tab_order,
            vec![UnifiedTab::Doc(id1), UnifiedTab::Doc(id2), UnifiedTab::Term(tid)]
        );

        // Close the terminal from Row 0, then toggle `⬓` again -> soft memory restores ONLY bottom.py!
        app.close_term_tab(tid);
        app.toggle_split_term(sz);
        assert!(app.split_term_open);
        assert_eq!(app.bot_tabs, vec![UnifiedTab::Doc(id2)]);
        assert_eq!(app.tab_order, vec![UnifiedTab::Doc(id1)]);

        // Closing the last top tab auto-promotes bottom.py up and closes bottom split!
        app.close_doc_by_id(id1);
        assert!(!app.split_term_open);
        assert!(app.bot_tabs.is_empty());
        assert_eq!(app.tab_order, vec![UnifiedTab::Doc(id2)]);
        assert_eq!(app.top_doc_idx(), Some(0));

        drop(app);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_tab_drag_reorder_and_dock_promote() {
        let dir = std::env::temp_dir().join(format!("rexbench-drag-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let f1 = dir.join("a.rs");
        let f2 = dir.join("b.rs");
        fs::write(&f1, "fn a() {}\n").unwrap();
        fs::write(&f2, "fn b() {}\n").unwrap();

        let mut pfd = [0i32; 2];
        assert_eq!(unsafe { libc::pipe(pfd.as_mut_ptr()) }, 0);
        let _wrd = unsafe { OwnedFd::from_raw_fd(pfd[0]) };
        let wwr = Arc::new(unsafe { OwnedFd::from_raw_fd(pfd[1]) });
        let (_tx, rx) = mpsc::channel::<(IpcMsg, Vec<OwnedFd>)>();
        let mut app = EditorApp::new(dir.clone(), Vec::new(), rx, wwr);
        let sz = TermSize { cols: 80, rows: 24, px_w: 640, px_h: 384 };

        app.open_file(&f1, None, None, Some("edit"), None);
        app.open_file(&f2, None, None, Some("edit"), None);
        let id1 = app.docs[0].id;
        let id2 = app.docs[1].id;
        assert_eq!(app.tab_order, vec![UnifiedTab::Doc(id1), UnifiedTab::Doc(id2)]);

        // Reorder tabs via `reorder_tab`
        app.reorder_tab(DragSourceBar::Top, UnifiedTab::Doc(id2), 0);
        assert_eq!(app.tab_order, vec![UnifiedTab::Doc(id2), UnifiedTab::Doc(id1)]);

        // Simulate dragging b.rs from Row 0 downward into bottom zone -> docks in bottom split!
        app.tab_drag = Some(TabDrag {
            item: UnifiedTab::Doc(id2),
            source_bar: DragSourceBar::Top,
            start_row: 0,
            start_col: 10,
            cur_row: 0,
            cur_col: 10,
            active: false,
        });
        app.handle_event(
            Event::Mouse {
                kind: MouseKind::Drag(MouseBtn::Left),
                col: 20,
                row: 18,
                mods: Modifiers::default(),
            },
            sz,
        );
        assert_eq!(app.intra_drop_hint(sz), Some(IntraDropHint::DockBottom));
        app.handle_event(
            Event::Mouse {
                kind: MouseKind::Up(MouseBtn::Left),
                col: 20,
                row: 18,
                mods: Modifiers::default(),
            },
            sz,
        );
        assert!(app.split_term_open);
        assert_eq!(app.bot_tabs, vec![UnifiedTab::Doc(id2)]);
        assert_eq!(app.tab_order, vec![UnifiedTab::Doc(id1)]);

        // Simulate dragging b.rs from bottom divider upward -> promotes back to Row 0!
        let (div_row, _, _) = app.split_layout(sz).unwrap();
        app.tab_drag = Some(TabDrag {
            item: UnifiedTab::Doc(id2),
            source_bar: DragSourceBar::Bottom,
            start_row: div_row,
            start_col: 15,
            cur_row: div_row,
            cur_col: 15,
            active: false,
        });
        app.handle_event(
            Event::Mouse {
                kind: MouseKind::Drag(MouseBtn::Left),
                col: 20,
                row: 2,
                mods: Modifiers::default(),
            },
            sz,
        );
        assert_eq!(app.intra_drop_hint(sz), Some(IntraDropHint::PromoteTop));
        app.handle_event(
            Event::Mouse {
                kind: MouseKind::Up(MouseBtn::Left),
                col: 20,
                row: 2,
                mods: Modifiers::default(),
            },
            sz,
        );
        assert!(!app.split_term_open);
        assert!(app.bot_tabs.is_empty());
        assert_eq!(app.tab_order, vec![UnifiedTab::Doc(id1), UnifiedTab::Doc(id2)]);

        drop(app);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_cross_pane_transfer_and_smart_survivor_merge() {
        let dir = std::env::temp_dir().join(format!("rexbench-xfer-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let f1 = dir.join("alpha.py");
        let f2 = dir.join("beta.py");
        fs::write(&f1, "print('alpha')\n").unwrap();
        fs::write(&f2, "print('beta')\n").unwrap();

        let sz = TermSize { cols: 80, rows: 24, px_w: 640, px_h: 384 };
        let make_app = |root: &Path| {
            let mut pfd = [0i32; 2];
            assert_eq!(unsafe { libc::pipe(pfd.as_mut_ptr()) }, 0);
            let wrd = unsafe { OwnedFd::from_raw_fd(pfd[0]) };
            let wwr = Arc::new(unsafe { OwnedFd::from_raw_fd(pfd[1]) });
            let (_tx, rx) = mpsc::channel::<(IpcMsg, Vec<OwnedFd>)>();
            let app = EditorApp::new(root.to_path_buf(), Vec::new(), rx, Arc::clone(&wwr));
            (app, wrd, wwr)
        };

        // Left pane = 2 Python files (with unsaved edit!), 0 terminals
        // Right pane = 2 live bash terminals, 0 files
        let (mut left, _lrd, _lwr) = make_app(&dir);
        let (mut right, _rrd, _rwr) = make_app(&dir);
        left.open_file(&f1, None, None, Some("edit"), None);
        left.open_file(&f2, None, None, Some("edit"), None);
        left.docs[1].insert_str("# unsaved ");
        assert!(left.docs[1].dirty);

        right.spawn_term_tab(sz);
        right.spawn_term_tab(sz);
        assert_eq!(right.terms.len(), 2);
        let right_tids: Vec<u64> = right.terms.iter().map(|t| t.id).collect();

        // Smart Survivor: Left packs its files and sends `SmartMergeFromTarget` into Right
        // with `DropZone::BottomSplit` -> Right keeps its 2 live PTYs untouched in bot_tabs,
        // and places Left's 2 Python files (including unsaved edit!) in top_tabs!
        let left_items = left.all_items_ordered();
        let active_doc = left.top_doc_idx();
        let (docs, terms, fds) = left.extract_items_for_transfer(&left_items);
        right.handle_smart_merge_from_target(
            "left-blk".into(),
            DropZone::BottomSplit,
            docs,
            terms,
            fds,
            active_doc,
            None,
            sz,
        );

        assert!(right.split_term_open);
        assert_eq!(right.docs.len(), 2);
        assert_eq!(right.tab_order.len(), 2);
        assert_eq!(right.bot_tabs.len(), 2);
        // Right's original live PTYs stayed in-process with identical IDs!
        assert_eq!(
            right.bot_tabs,
            vec![UnifiedTab::Term(right_tids[0]), UnifiedTab::Term(right_tids[1])]
        );
        // Unsaved edit in beta.py survived intact!
        let beta = right.docs.iter().find(|d| d.path.ends_with("beta.py")).unwrap();
        assert!(beta.dirty);
        assert!(beta.line_str(0).starts_with("# unsaved "));
        // Top active tab preserved beta.py!
        assert_eq!(right.top_active, Some(UnifiedTab::Doc(beta.id)));

        // Also verify direct PTY transfer (`extract_items_for_transfer` -> `import_transferred_items`)
        // moving a single live terminal tab into a fresh pane!
        let (mut third, _trd, _twr) = make_app(&dir);
        let one_term = UnifiedTab::Term(right_tids[0]);
        let (tdocs, tterms, tfds) = right.extract_items_for_transfer(&[one_term]);
        assert_eq!(tterms.len(), 1);
        assert_eq!(tfds.len(), 1);
        assert_eq!(right.terms.len(), 1);
        third.import_transferred_items(DropZone::TopTabs, tdocs, tterms, tfds, false, sz);
        assert_eq!(third.terms.len(), 1);
        assert!(third.has_top_term());

        drop(third);
        drop(right);
        drop(left);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_bottom_divider_move_mode_targets_bottom_group_and_single_tab() {
        let dir = std::env::temp_dir().join(format!("rexbench-botmove-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let f1 = dir.join("top.py");
        fs::write(&f1, "x = 1\n").unwrap();

        let mut pfd = [0i32; 2];
        assert_eq!(unsafe { libc::pipe(pfd.as_mut_ptr()) }, 0);
        let _wrd = unsafe { OwnedFd::from_raw_fd(pfd[0]) };
        let wwr = Arc::new(unsafe { OwnedFd::from_raw_fd(pfd[1]) });
        let (_tx, rx) = mpsc::channel::<(IpcMsg, Vec<OwnedFd>)>();
        let mut app = EditorApp::new(dir.clone(), Vec::new(), rx, wwr);
        let sz = TermSize { cols: 80, rows: 24, px_w: 640, px_h: 384 };

        app.open_file(&f1, None, None, Some("edit"), None);
        app.spawn_term_tab_in(sz, true);
        app.spawn_term_tab_in(sz, true);
        let t1 = app.terms[0].id;
        let t2 = app.terms[1].id;
        // Focus top file, then tap bottom-divider `⇄`: must still target the bottom group!
        app.split_focus_term = false;
        app.run_hit(TabHit::ToggleBottomMoveMode, sz);
        let om = app.outgoing_move.as_ref().expect("bottom move mode active");
        assert_eq!(om.origin, MoveBarOrigin::Bottom);
        assert!(om.all_tabs);
        assert_eq!(
            app.outgoing_move_items(om),
            vec![UnifiedTab::Term(t1), UnifiedTab::Term(t2)]
        );

        // Switching scope to Single targets only the active bottom tab (t2), leaving t1 docked
        app.run_hit(TabHit::MoveScopeSingle, sz);
        let om2 = app.outgoing_move.as_ref().unwrap();
        assert!(!om2.all_tabs);
        assert_eq!(app.outgoing_move_items(om2), vec![UnifiedTab::Term(t2)]);

        // Promoting Single moves only t2 to top, keeping t1 in bottom split
        app.run_hit(TabHit::MoveSingleDock, sz);
        assert!(app.split_term_open);
        assert_eq!(app.bot_tabs, vec![UnifiedTab::Term(t1)]);
        assert!(app.tab_order.contains(&UnifiedTab::Term(t2)));

        // Re-dock t2, trigger bottom `⇄` (All Bottom), and click `▲ Top` -> promotes whole group!
        app.dock_tab_bottom(UnifiedTab::Term(t2), sz);
        app.run_hit(TabHit::ToggleBottomMoveMode, sz);
        app.run_hit(TabHit::MoveSingleDock, sz);
        assert!(!app.split_term_open);
        assert!(app.bot_tabs.is_empty());
        assert_eq!(app.tab_order.len(), 3);

        drop(app);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_empty_pane_move_mode_tiling_and_close() {
        let dir = std::env::temp_dir().join(format!("rexbench-emptytile-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let mut pfd = [0i32; 2];
        assert_eq!(unsafe { libc::pipe(pfd.as_mut_ptr()) }, 0);
        let _wrd = unsafe { OwnedFd::from_raw_fd(pfd[0]) };
        let wwr = Arc::new(unsafe { OwnedFd::from_raw_fd(pfd[1]) });
        let (_tx, rx) = mpsc::channel::<(IpcMsg, Vec<OwnedFd>)>();
        let mut app = EditorApp::new(dir.clone(), Vec::new(), rx, wwr);
        let sz = TermSize { cols: 80, rows: 24, px_w: 640, px_h: 384 };

        // Empty pane can still enter Move Mode (1-pane tiling split controls)
        assert_eq!(app.total_tab_count(), 0);
        app.run_hit(TabHit::ToggleMoveMode, sz);
        let om = app.outgoing_move.as_ref().expect("empty pane enters move mode");
        assert_eq!(om.origin, MoveBarOrigin::Top);
        assert!(om.single_item.is_none());

        // With no siblings, MoveCloseEmptyPane must NOT close the last pane
        app.run_hit(TabHit::MoveCloseEmptyPane, sz);
        assert!(!app.should_quit);

        // With a sibling pane, MoveCloseEmptyPane cleanly closes the empty secondary pane
        app.outgoing_move = Some(OutgoingMove {
            origin: MoveBarOrigin::Top,
            all_tabs: true,
            single_item: None,
            siblings: vec!["other-blk".into()],
            expires_at: Instant::now() + Duration::from_secs(20),
        });
        app.run_hit(TabHit::MoveCloseEmptyPane, sz);
        assert!(app.should_quit);

        // Sibling receiving an empty-pane MoveOffer (tab_count == 0) renders 5 spatial tiling zones!
        app.should_quit = false;
        app.incoming_offer = Some(IncomingOffer {
            source_block: "empty-blk".into(),
            tab_count: 0,
            single_label: String::new(),
            all_tabs: true,
            whole_pane: true,
            term_count: 0,
            expires_at: Instant::now() + Duration::from_secs(20),
        });
        let mut rows_out = Vec::new();
        let t = app.theme.clone();
        app.hits.clear();
        app.draw_incoming_drop_overlay(&mut rows_out, 80, 24, &t);
        assert!(app.hits.iter().any(|h| h.action == TabHit::DropPaneMove("above")));
        assert!(app.hits.iter().any(|h| h.action == TabHit::DropPaneMove("below")));
        assert!(app.hits.iter().any(|h| h.action == TabHit::DropPaneMove("left")));
        assert!(app.hits.iter().any(|h| h.action == TabHit::DropPaneMove("right")));
        assert!(app.hits.iter().any(|h| h.action == TabHit::DropPaneMove("swap")));
        assert!(!app.hits.iter().any(|h| matches!(h.action, TabHit::DropAccept(_))));

        drop(app);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_agent_pill_and_action_bar() {
        let dir = std::env::temp_dir().join(format!("rexbench-agentpill-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let mut pfd = [0i32; 2];
        assert_eq!(unsafe { libc::pipe(pfd.as_mut_ptr()) }, 0);
        let _wrd = unsafe { OwnedFd::from_raw_fd(pfd[0]) };
        let wwr = Arc::new(unsafe { OwnedFd::from_raw_fd(pfd[1]) });
        let (_tx, rx) = mpsc::channel::<(IpcMsg, Vec<OwnedFd>)>();
        let mut app = EditorApp::new(dir.clone(), Vec::new(), rx, wwr);
        let sz = TermSize { cols: 100, rows: 24, px_w: 800, px_h: 384 };

        app.ext_terms = vec![ExternalTermInfo {
            block_id: "block:agent-1".into(),
            name: "claude".into(),
            placement: "minimized".into(),
            status: "blocked".into(),
            layer_id: "layer:9".into(),
        }];

        // Opening the agent menu switches Row 0 to the inline Float/Minimize/Dock action bar
        app.run_hit(TabHit::AgentMenu("block:agent-1".into()), sz);
        assert_eq!(app.agent_menu_block.as_deref(), Some("block:agent-1"));
        let t = app.theme.clone();
        app.hits.clear();
        let row = app.draw_agent_menu_bar(0, 100, &t);
        assert!(row.contains("claude"));
        assert!(app.hits.iter().any(|h| h.action == TabHit::AgentAction("block:agent-1".into(), "float")));
        assert!(app.hits.iter().any(|h| h.action == TabHit::AgentAction("block:agent-1".into(), "minimize")));
        assert!(app.hits.iter().any(|h| h.action == TabHit::AgentAction("block:agent-1".into(), "dock-right")));
        assert!(app.hits.iter().any(|h| h.action == TabHit::AgentAction("block:agent-1".into(), "dock-below")));
        assert!(app.hits.iter().any(|h| h.action == TabHit::AgentMenuCancel));

        // Esc cleanly closes the inline Agent Action Bar
        app.handle_key(Key::Esc, Modifiers::default(), sz);
        assert!(app.agent_menu_block.is_none());

        // In-place Ctrl+Q cleanly requests exit back to shell
        app.inplace = true;
        let keep = app.handle_key(
            Key::Char('q'),
            Modifiers { ctrl: true, alt: false, shift: false, cmd: false },
            sz,
        );
        assert!(!keep);
        assert!(app.should_quit);

        drop(app);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_word_nav_line_ops_shift_click_and_rex_alt_bf() {
        let dir = std::env::temp_dir().join(format!("rexbench-navops-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let f = dir.join("demo.rs");
        fs::write(&f, "    foo.bar(baz);\nline_two\nline_three\n").unwrap();

        let mut pfd = [0i32; 2];
        assert_eq!(unsafe { libc::pipe(pfd.as_mut_ptr()) }, 0);
        let _wrd = unsafe { OwnedFd::from_raw_fd(pfd[0]) };
        let wwr = Arc::new(unsafe { OwnedFd::from_raw_fd(pfd[1]) });
        let (_tx, rx) = mpsc::channel::<(IpcMsg, Vec<OwnedFd>)>();
        let mut app = EditorApp::new(dir.clone(), Vec::new(), rx, wwr);
        let sz = TermSize { cols: 80, rows: 24, px_w: 640, px_h: 384 };
        app.open_file(&f, None, None, Some("edit"), None);

        // Rex Mac App sends `\x1b[102;3u` (Alt+f) for Option+Right and `\x1b[98;3u` (Alt+b) for Option+Left
        let mut wire = b"\x1b[102;3u".to_vec();
        let evs = crate::term::parse_events(&mut wire);
        app.handle_event(evs[0].clone(), sz);
        assert_eq!((app.docs[0].row, app.docs[0].col), (0, 7)); // "    foo|"
        app.handle_key(Key::Char('f'), Modifiers { alt: true, ..Default::default() }, sz);
        assert_eq!(app.docs[0].col, 8); // "    foo.|"
        app.handle_key(Key::Char('f'), Modifiers { alt: true, ..Default::default() }, sz);
        assert_eq!(app.docs[0].col, 11); // "    foo.bar|"

        // Alt+Shift+b selects backward word, plain Left collapses selection to its left edge
        app.handle_key(
            Key::Char('b'),
            Modifiers { alt: true, shift: true, ..Default::default() },
            sz,
        );
        assert_eq!(app.docs[0].selected_text().as_deref(), Some("bar"));
        app.handle_key(Key::Left, Modifiers::default(), sz);
        assert!(app.docs[0].anchor.is_none());
        assert_eq!(app.docs[0].col, 8);

        // Cmd+Left (and Rex Mac App's Ctrl+A) toggles smart Home (indent -> col 0);
        // Cmd+Right (and Rex Mac App's Ctrl+E) jumps to EOL; Option+A (Alt+A) selects all!
        app.handle_key(Key::Char('a'), Modifiers { ctrl: true, ..Default::default() }, sz);
        assert_eq!(app.docs[0].col, 4);
        app.handle_key(Key::Char('a'), Modifiers { ctrl: true, ..Default::default() }, sz);
        assert_eq!(app.docs[0].col, 0);
        app.handle_key(Key::Char('e'), Modifiers { ctrl: true, ..Default::default() }, sz);
        assert_eq!(app.docs[0].col, 17);
        app.handle_key(Key::Char('a'), Modifiers { alt: true, ..Default::default() }, sz);
        assert!(app.docs[0].selected_text().unwrap().contains("line_three"));
        app.handle_key(Key::Right, Modifiers::default(), sz); // collapse selection
        app.docs[0].move_to(0, 17, false);

        // Option+Backspace deletes punctuation run ");" then word "baz" cleanly
        app.handle_key(Key::Backspace, Modifiers { alt: true, ..Default::default() }, sz);
        assert_eq!(app.docs[0].line_str(0), "    foo.bar(baz");
        app.handle_key(Key::Backspace, Modifiers { alt: true, ..Default::default() }, sz);
        assert_eq!(app.docs[0].line_str(0), "    foo.bar(");

        // Option+Down moves line 0 below line 1; Option+Shift+Down duplicates it
        app.handle_key(Key::Down, Modifiers { alt: true, ..Default::default() }, sz);
        assert_eq!(app.docs[0].line_str(0), "line_two");
        assert_eq!(app.docs[0].line_str(1), "    foo.bar(");
        assert_eq!(app.docs[0].row, 1);
        app.handle_key(
            Key::Down,
            Modifiers { alt: true, shift: true, ..Default::default() },
            sz,
        );
        assert_eq!(app.docs[0].line_str(1), "    foo.bar(");
        assert_eq!(app.docs[0].line_str(2), "    foo.bar(");
        assert_eq!(app.docs[0].row, 2);

        // Option+Click (SGR btn=8, which Rex Mac App forwards even though it reserves Shift+Click
        // for native terminal selection bypass) extends selection from bottom (row 3) up to line 0!
        app.docs[0].move_to(3, 5, false); // "line_|three"
        app.docs[0].scroll_y = 0;
        let gw = EditorApp::gutter_width(&app.docs[0]);
        let opt_click = format!("\x1b[<8;{};2M\x1b[<8;{};2m", gw + 1, gw + 1);
        let mut opt_bytes = opt_click.into_bytes();
        for ev in crate::term::parse_events(&mut opt_bytes) {
            app.handle_event(ev, sz);
        }
        assert_eq!(app.docs[0].selection_ordered(), Some(((0, 0), (3, 5))));

        // Shift+Click via Kitty Left Shift press (`\x1b[57441;2u`) + SGR click also works when forwarded
        app.docs[0].move_to(3, 5, false);
        let click_seq = format!("\x1b[57441;2u\x1b[<0;{};2M\x1b[<0;{};2m\x1b[57441;1:3u", gw + 1, gw + 1);
        let mut click_bytes = click_seq.into_bytes();
        for ev in crate::term::parse_events(&mut click_bytes) {
            app.handle_event(ev, sz);
        }
        assert!(!app.shift_held());
        assert_eq!(app.docs[0].selection_ordered(), Some(((0, 0), (3, 5))));

        // And Cmd+/ comments the entire Shift+Clicked range at once!
        app.handle_key(Key::Char('/'), Modifiers { cmd: true, ..Default::default() }, sz);
        assert!(app.docs[0].line_str(0).starts_with("// "));
        assert!(app.docs[0].line_str(1).starts_with("// "));
        assert!(app.docs[0].line_str(2).starts_with("// "));
        assert!(app.docs[0].line_str(3).starts_with("// "));

        // Find/Replace bar ALSO handles Alt+b (`\x1b[98;3u`) cleanly
        app.open_find_bar(false);
        if let Some(ref mut fb) = app.find_bar {
            fb.query = LineInput::new("one two");
        }
        let mut wire2 = b"\x1b[98;3u".to_vec();
        let evs2 = crate::term::parse_events(&mut wire2);
        app.handle_event(evs2[0].clone(), sz);
        assert_eq!(app.find_bar.as_ref().unwrap().query.cursor, 4);

        drop(app);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_smart_comments_auto_close_and_comment_continuation() {
        let dir = std::env::temp_dir().join(format!("rexbench-smartedit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let rs = dir.join("code.rs");
        fs::write(&rs, "    \n").unwrap();

        // 1. Blank / indented blank line Cmd+/ inserts comment at indent & moves cursor right after!
        let mut doc = Doc::open(rs.clone(), &dir, Some("edit"), None);
        doc.move_to(0, 4, false);
        doc.toggle_comment_opts(true);
        assert_eq!(doc.line_str(0), "    // ");
        assert_eq!(doc.col, 7);
        // Pressing Cmd+/ again removes it cleanly back to original indent!
        doc.toggle_comment_opts(true);
        assert_eq!(doc.line_str(0), "    ");
        assert_eq!(doc.col, 4);

        // 2. Aligned multi-line comment skips blank lines and excludes trailing col-0 line
        let rs2 = dir.join("block.rs");
        fs::write(&rs2, "    if x {\n        work();\n\n    }\nafter();\n").unwrap();
        let mut doc2 = Doc::open(rs2.clone(), &dir, Some("edit"), None);
        doc2.anchor = Some((0, 0));
        doc2.row = 4;
        doc2.col = 0; // trailing col-0 line ("after();") must NOT be commented!
        doc2.toggle_comment_opts(true);
        assert_eq!(doc2.line_str(0), "    // if x {");
        assert_eq!(doc2.line_str(1), "    //     work();");
        assert_eq!(doc2.line_str(2), "");
        assert_eq!(doc2.line_str(3), "    // }");
        assert_eq!(doc2.line_str(4), "after();");
        // Uncommenting restores exact original text
        doc2.toggle_comment_opts(true);
        assert_eq!(doc2.line_str(0), "    if x {");
        assert_eq!(doc2.line_str(1), "        work();");
        assert_eq!(doc2.line_str(3), "    }");

        // 3. HTML block-comment wrapping & unwrapping (including empty line)
        let html = dir.join("page.html");
        fs::write(&html, "<div>hi</div>\n\n").unwrap();
        let mut hdoc = Doc::open(html.clone(), &dir, Some("edit"), None);
        hdoc.move_to(0, 5, false);
        hdoc.toggle_comment_opts(true);
        assert_eq!(hdoc.line_str(0), "<!-- <div>hi</div> -->");
        hdoc.toggle_comment_opts(true);
        assert_eq!(hdoc.line_str(0), "<div>hi</div>");
        hdoc.move_to(1, 0, false);
        hdoc.toggle_comment_opts(true);
        assert_eq!(hdoc.line_str(1), "<!--  -->");
        assert_eq!(hdoc.col, 5);

        // 4. Auto-close pairs: insert, skip-over, backspace empty pair, wrap selection, & Rust lifetime safety
        let ac = dir.join("pairs.rs");
        fs::write(&ac, "").unwrap();
        let mut pdoc = Doc::open(ac.clone(), &dir, Some("edit"), None);
        pdoc.insert_char_smart('(', true);
        assert_eq!(pdoc.line_str(0), "()");
        assert_eq!(pdoc.col, 1);
        pdoc.insert_char_smart(')', true); // skips over ')'
        assert_eq!(pdoc.line_str(0), "()");
        assert_eq!(pdoc.col, 2);
        pdoc.move_to(0, 1, false);
        pdoc.backspace_opts(true); // deletes empty pair ()
        assert_eq!(pdoc.line_str(0), "");
        assert_eq!(pdoc.col, 0);

        // Wrap selection with quotes
        pdoc.insert_str("hello");
        pdoc.anchor = Some((0, 0));
        pdoc.col = 5;
        pdoc.insert_char_smart('"', true);
        assert_eq!(pdoc.line_str(0), "\"hello\"");
        assert_eq!(pdoc.selected_text().as_deref(), Some("hello"));

        // Apostrophe inside word & Rust lifetime &'a must NOT auto-close
        pdoc.move_to(0, 7, false);
        pdoc.insert_str(" don");
        pdoc.insert_char_smart('\'', true);
        assert_eq!(pdoc.line_str(0), "\"hello\" don'");
        pdoc.insert_str(" &");
        pdoc.insert_char_smart('\'', true);
        assert_eq!(pdoc.line_str(0), "\"hello\" don' &'");

        // 5. Comment continuation on Enter + clean exit on empty comment line
        let cc = dir.join("cont.rs");
        fs::write(&cc, "    // first line\n").unwrap();
        let mut cdoc = Doc::open(cc.clone(), &dir, Some("edit"), None);
        cdoc.move_to(0, 17, false);
        cdoc.newline_smart_opts(true);
        assert_eq!(cdoc.line_str(1), "    // ");
        assert_eq!((cdoc.row, cdoc.col), (1, 7));
        // Pressing Enter again on the empty `    // ` cleanly exits the comment!
        cdoc.newline_smart_opts(true);
        assert_eq!(cdoc.line_str(1), "    ");
        assert_eq!((cdoc.row, cdoc.col), (1, 4));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_settings_tab_toggle_persist_and_open_json() {
        let _guard = crate::ipc::TEST_STATE_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("rexbench-settingstab-{}", std::process::id()));
        let state = dir.join("state");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&state).unwrap();
        let prev_state = std::env::var("REXBENCH_STATE").ok();
        unsafe {
            std::env::set_var("REXBENCH_STATE", &state);
        }

        let mut pfd = [0i32; 2];
        assert_eq!(unsafe { libc::pipe(pfd.as_mut_ptr()) }, 0);
        let _wrd = unsafe { OwnedFd::from_raw_fd(pfd[0]) };
        let wwr = Arc::new(unsafe { OwnedFd::from_raw_fd(pfd[1]) });
        let (_tx, rx) = mpsc::channel::<(IpcMsg, Vec<OwnedFd>)>();
        let mut app = EditorApp::new(dir.clone(), Vec::new(), rx, wwr);
        let sz = TermSize { cols: 90, rows: 30, px_w: 720, px_h: 480 };

        // Opening Settings twice reuses the single Settings tab
        app.run_hit(TabHit::OpenSettings, sz);
        app.run_hit(TabHit::OpenSettings, sz);
        assert_eq!(app.docs.len(), 1);
        assert_eq!(app.docs[0].mode, DocMode::Settings);

        // Render Settings body and verify subtabs, toggle hitboxes, and JSON button exist
        let mut out = Vec::new();
        let t = app.theme.clone();
        app.hits.clear();
        app.draw_settings_body_at(0, 1, &mut out, 90, 26, &t);
        assert!(app.hits.iter().any(|h| h.action == TabHit::SettingsOpenJson));
        assert!(app.hits.iter().any(|h| h.action == TabHit::SettingsSubTab(0)));
        assert!(app.hits.iter().any(|h| h.action == TabHit::SettingsSubTab(1)));
        assert!(app.hits.iter().any(|h| h.action == TabHit::SettingsToggle(3)));

        // Switch to `⌨ Keyboard & Rex Notes` subtab and verify Rex quirks documentation renders
        app.run_hit(TabHit::SettingsSubTab(1), sz);
        let mut kbd_out = Vec::new();
        app.draw_settings_body_at(0, 1, &mut kbd_out, 96, 40, &t);
        let kbd_text = kbd_out.join("\n");
        assert!(kbd_text.contains("src/keymap.rs"));
        assert!(kbd_text.contains("Option+A"));
        assert!(kbd_text.contains("WHY SOME KEYS DIFFER IN REX"));
        app.run_hit(TabHit::SettingsSubTab(0), sz);

        // Toggle Auto-Close Pairs (#3) via hit and Subword Nav (#6) via keyboard
        assert!(app.settings.auto_close_pairs);
        app.run_hit(TabHit::SettingsToggle(3), sz);
        assert!(!app.settings.auto_close_pairs);
        app.settings_cursor = 6;
        app.handle_key(Key::Char(' '), Modifiers::default(), sz);
        assert!(app.settings.subword_navigation);

        // Persisted immediately to isolated settings.json
        let reloaded = load_settings();
        assert!(!reloaded.auto_close_pairs);
        assert!(reloaded.subword_navigation);

        // Open settings.json button opens an editable JSON tab
        app.run_hit(TabHit::SettingsOpenJson, sz);
        assert_eq!(app.docs.len(), 2);
        let json_doc = app.cur().unwrap();
        assert_eq!(json_doc.mode, DocMode::Edit);
        assert!(!json_doc.read_only);
        assert!(json_doc.path.ends_with("settings.json"));

        // Closing Settings tab does NOT pollute closed_tabs reopen history
        let s_idx = app.docs.iter().position(|d| d.mode == DocMode::Settings).unwrap();
        app.close_tab(s_idx);
        assert!(app.closed_tabs.is_empty());

        drop(app);
        match prev_state {
            Some(v) => unsafe { std::env::set_var("REXBENCH_STATE", v) },
            None => unsafe { std::env::remove_var("REXBENCH_STATE") },
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_markdown_clickable_relative_links_and_scroll_beyond_eof() {
        let dir = std::env::temp_dir().join(format!("rexbench-mdlink-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("notes")).unwrap();
        let a = dir.join("notes/index.md");
        let b = dir.join("notes/target.md");
        fs::write(
            &a,
            "# Overview\n\nSee [the target note](./target.md#second-section) for details.\n",
        )
        .unwrap();
        fs::write(
            &b,
            "# Target Note\n\nIntro line 1.\n\nIntro line 2.\n\n## Second Section\n\nReached!\n",
        )
        .unwrap();

        let mut pfd = [0i32; 2];
        assert_eq!(unsafe { libc::pipe(pfd.as_mut_ptr()) }, 0);
        let _wrd = unsafe { OwnedFd::from_raw_fd(pfd[0]) };
        let wwr = Arc::new(unsafe { OwnedFd::from_raw_fd(pfd[1]) });
        let (_tx, rx) = mpsc::channel::<(IpcMsg, Vec<OwnedFd>)>();
        let mut app = EditorApp::new(dir.clone(), Vec::new(), rx, wwr);
        let sz = TermSize { cols: 120, rows: 24, px_w: 960, px_h: 384 };

        app.open_file(&a, None, None, None, None);
        assert_eq!(app.docs[0].mode, DocMode::MarkdownPreview);

        // Render preview: must register a clickable MarkdownLink hit AND center content on wide screens
        let mut rows_out = Vec::new();
        let t = app.theme.clone();
        app.hits.clear();
        app.draw_markdown_body_at(0, 1, &mut rows_out, 120, 20, &t);
        let link_hit = app
            .hits
            .iter()
            .find(|h| matches!(h.action, TabHit::MarkdownLink { .. }))
            .cloned()
            .expect("expected MarkdownLink hitbox");
        // Centered on 120-col screen (content_w=96 -> pad_left=12, not clamped to 4!)
        assert!(link_hit.x0 >= 12, "expected centered markdown link, got x0={}", link_hit.x0);
        // End-of-document indicator rendered below content
        assert!(rows_out.iter().any(|r| r.contains("end of document")));

        // Single-clicking plain non-link preview text stays in MarkdownPreview (never yanks to Edit!)
        app.handle_event(
            Event::Mouse {
                kind: MouseKind::Down(MouseBtn::Left),
                col: 1,
                row: 2,
                mods: Modifiers::default(),
            },
            sz,
        );
        assert_eq!(app.docs[0].mode, DocMode::MarkdownPreview);

        // Clicking the relative link opens target.md in Preview, scrolls to #second-section, & pushes Back!
        app.handle_event(
            Event::Mouse {
                kind: MouseKind::Down(MouseBtn::Left),
                col: link_hit.x0,
                row: link_hit.row,
                mods: Modifiers::default(),
            },
            sz,
        );
        assert_eq!(app.docs.len(), 2);
        let cur = app.cur().unwrap();
        assert!(cur.path.ends_with("target.md"));
        assert_eq!(cur.mode, DocMode::MarkdownPreview);
        assert!(cur.scroll_y > 0, "expected anchor scroll to #second-section");
        assert_eq!(app.back_stack.len(), 1);

        // Clicking `◀ Back` returns to index.md!
        app.go_back();
        assert!(app.cur().unwrap().path.ends_with("index.md"));

        // Scroll Beyond Last Line in Edit mode renders `~` past EOF and respects the setting toggle
        let code = dir.join("short.rs");
        fs::write(&code, "fn a() {}\nfn b() {}\nfn c() {}\n").unwrap();
        app.open_file(&code, None, None, Some("edit"), None);
        let ed_idx = app.active;
        app.settings.scroll_beyond_last_line = true;
        app.docs[ed_idx].scroll_by_opts(10, 0, 20, 0, true);
        assert_eq!(app.docs[ed_idx].scroll_y, 2); // scrolled all the way to last line (row 2)!
        let mut edit_rows = Vec::new();
        app.draw_edit_body_at(ed_idx, 1, &mut edit_rows, 80, 10, &t);
        assert!(edit_rows[2].contains("~"), "expected ~ EOF indicator on virtual row past EOF");

        // Turning scroll_beyond_last_line OFF clamps scroll_y back to 0 for a 3-line file
        app.docs[ed_idx].scroll_by_opts(10, 0, 20, 0, false);
        assert_eq!(app.docs[ed_idx].scroll_y, 0);

        drop(app);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_unified_split_menu_pill_and_actions() {
        let dir = std::env::temp_dir().join(format!("rexbench-splitmenu-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let f1 = dir.join("one.rs");
        let f2 = dir.join("two.rs");
        fs::write(&f1, "fn one() {}\n").unwrap();
        fs::write(&f2, "fn two() {}\n").unwrap();

        let (_tx, rx) = std::sync::mpsc::channel();
        let mut p = [0 as libc::c_int; 2];
        assert_eq!(unsafe { libc::pipe(p.as_mut_ptr()) }, 0);
        let _wrd = unsafe { OwnedFd::from_raw_fd(p[0]) };
        let wwr = Arc::new(unsafe { OwnedFd::from_raw_fd(p[1]) });
        let mut app = EditorApp::new(dir.clone(), Vec::new(), rx, wwr);
        let sz = TermSize { cols: 100, rows: 24, px_w: 800, px_h: 480 };
        let t = app.theme.clone();

        // Even with 1 tab open, the unified `◫ ▾` split menu pill is present on the status bar
        app.open_file(&f1, None, None, Some("edit"), None);
        app.hits.clear();
        let mut srows = Vec::new();
        app.draw_status_bar(&mut srows, 23, 100, &t);
        assert!(
            app.hits.iter().any(|h| h.action == TabHit::ToggleSplitMenu),
            "expected always-visible ToggleSplitMenu pill at 1 tab"
        );

        // Clicking ToggleSplitMenu opens the Row-0 split bar with Duplicate →, Duplicate ↓, New Split, × (no Move → at 1 tab)
        app.run_hit(TabHit::ToggleSplitMenu, sz);
        assert!(app.split_menu_open);
        app.hits.clear();
        let bar1 = app.draw_split_menu_bar(0, 100, &t);
        assert!(bar1.contains("Duplicate"));
        assert!(app.hits.iter().any(|h| h.action == TabHit::DuplicateSplitRight));
        assert!(app.hits.iter().any(|h| h.action == TabHit::DuplicateSplitBelow));
        assert!(app.hits.iter().any(|h| h.action == TabHit::NewEmptySplit));
        assert!(app.hits.iter().any(|h| h.action == TabHit::SplitMenuCancel));
        assert!(!app.hits.iter().any(|h| h.action == TabHit::PopOut));

        // With 2 tabs open, Move → (`PopOut`) also appears inside the same unified split bar
        app.open_file(&f2, None, None, Some("edit"), None);
        app.hits.clear();
        let _ = app.draw_split_menu_bar(0, 100, &t);
        assert!(app.hits.iter().any(|h| h.action == TabHit::PopOut));

        // Esc cleanly dismisses the split menu bar
        app.handle_key(Key::Esc, Modifiers::default(), sz);
        assert!(!app.split_menu_open);

        drop(app);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_reload_preserving_cache_minimal_diff_and_conflict_guard() {
        let dir = std::env::temp_dir().join(format!("rexbench-syncsave-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let f = dir.join("long.rs");
        let mut content = String::new();
        for i in 1..=40 {
            content.push_str(&format!("let line_{i} = {i};\n"));
        }
        fs::write(&f, &content).unwrap();

        let (_tx, rx) = std::sync::mpsc::channel();
        let mut p = [0 as libc::c_int; 2];
        assert_eq!(unsafe { libc::pipe(p.as_mut_ptr()) }, 0);
        let _wrd = unsafe { OwnedFd::from_raw_fd(p[0]) };
        let wwr = Arc::new(unsafe { OwnedFd::from_raw_fd(p[1]) });
        let mut app = EditorApp::new(dir.clone(), Vec::new(), rx, wwr);
        let t = app.theme.clone();
        app.open_file(&f, Some(3), Some(1), Some("edit"), None);
        let idx = app.active;
        app.docs[idx].head_text = Some(content.clone());
        app.docs[idx].diagnostics.push(Diagnostic {
            line: 2,
            is_error: false,
            message: "unused".into(),
        });
        app.docs[idx].scroll_y = 0;

        // Render initial 10-line viewport (lines 1..=10) into ScreenDiff
        let mut rows_before = Vec::new();
        app.draw_edit_body_at(idx, 1, &mut rows_before, 80, 10, &t);
        let mut diff = ScreenDiff::default();
        let _ = diff.diff(80, rows_before);

        // Simulate sibling pane saving an edit FAR BELOW this viewport (line 35)
        let updated = content.replace("let line_35 = 35;", "let line_35 = 999;");
        fs::write(&f, &updated).unwrap();
        assert!(app.docs[idx].reload_preserving_cache(&dir));

        // Cached HEAD, diagnostics, cursor, scroll, and synchronous gutter marks are all preserved!
        assert!(app.docs[idx].head_text.is_some());
        assert_eq!(app.docs[idx].diagnostics.len(), 1);
        assert_eq!(app.docs[idx].scroll_y, 0);
        assert_eq!(app.docs[idx].row, 2);
        assert!(app.docs[idx].gutter_marks.contains_key(&34));
        assert!(!app.docs[idx].disk_conflict);

        // Because the edit was outside lines 1..=10, ScreenDiff emits ZERO bytes for the editor body!
        let mut rows_after = Vec::new();
        app.draw_edit_body_at(idx, 1, &mut rows_after, 80, 10, &t);
        let wire = diff.diff(80, rows_after);
        assert!(wire.is_empty(), "expected 0 body bytes for off-viewport save, got {} bytes", wire.len());

        // If this pane has unsaved edits, sibling save must flag disk_conflict and NOT clobber local buffer
        app.docs[idx].insert_str("// local unsaved ");
        assert!(app.docs[idx].dirty);
        let updated2 = updated.replace("let line_36 = 36;", "let line_36 = 777;");
        fs::write(&f, &updated2).unwrap();
        assert!(app.docs[idx].reload_preserving_cache(&dir));
        assert!(app.docs[idx].disk_conflict);
        assert!(app.docs[idx].rope.to_string().contains("// local unsaved "));

        drop(app);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_markdown_anchor_in_edit_mode_and_cross_pane_back_fallback() {
        let dir = std::env::temp_dir().join(format!("rexbench-mdedit-anchor-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let doc_a = dir.join("a.md");
        let doc_b = dir.join("b.md");
        fs::write(&doc_a, "# Intro\n\nSee [details](b.md#deep-dive)\n").unwrap();
        fs::write(&doc_b, "# Top\n\nline 3\nline 4\nline 5\n\n## Deep Dive\n\nTarget text.\n").unwrap();

        let (_tx, rx) = std::sync::mpsc::channel();
        let mut p = [0 as libc::c_int; 2];
        assert_eq!(unsafe { libc::pipe(p.as_mut_ptr()) }, 0);
        let _wrd = unsafe { OwnedFd::from_raw_fd(p[0]) };
        let wwr = Arc::new(unsafe { OwnedFd::from_raw_fd(p[1]) });
        let mut app = EditorApp::new(dir.clone(), Vec::new(), rx, wwr);
        let sz = TermSize { cols: 80, rows: 20, px_w: 640, px_h: 320 };

        // Open b.md in Edit mode and scroll to `#deep-dive`
        app.open_file(&doc_b, None, None, Some("edit"), None);
        let idx = app.active;
        assert!(app.scroll_to_md_anchor(idx, "deep-dive", sz));
        assert_eq!(app.docs[idx].row, 6); // 0-indexed line of `## Deep Dive`

        // Cross-pane BackSpot pointing at a closed/unreachable pane gracefully falls back to opening locally
        app.back_stack.push(BackSpot {
            block_id: Some("block:dead-pane-99999".into()),
            path: doc_a.clone(),
            line: 3,
            col: 5,
        });
        app.go_back();
        let cur = app.cur().unwrap();
        assert!(cur.path.ends_with("a.md"));
        assert_eq!(cur.row, 2);

        // Verify Option+Click / Middle-click / Right-click on a MarkdownLink routes to a live sibling pane!
        let _state_guard = crate::ipc::TEST_STATE_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let test_state = dir.join("state");
        fs::create_dir_all(&test_state).unwrap();
        let prev_state = std::env::var("REXBENCH_STATE").ok();
        unsafe { std::env::set_var("REXBENCH_STATE", &test_state) };

        let sib_blk = format!("blk-side-test-{}", std::process::id());
        let sib_sock = pane_socket(&sib_blk);
        let (sib_tx, sib_rx) = std::sync::mpsc::channel();
        spawn_socket_server_with_fds(sib_sock.clone(), sib_tx, None).unwrap();

        app.rex_block = format!("blk-src-test-{}", std::process::id());
        app.window_id = format!("win-side-test-{}", std::process::id());
        app.sibling_editor_ids = vec![app.rex_block.clone(), sib_blk.clone()];
        app.open_file(&doc_a, None, None, None, None);
        let a_idx = app.active;
        let mut md_rows = Vec::new();
        let t = app.theme.clone();
        app.hits.clear();
        app.draw_markdown_body_at(a_idx, 1, &mut md_rows, 80, 20, &t);
        let link_hit = app
            .hits
            .iter()
            .find(|h| matches!(h.action, TabHit::MarkdownLink { .. }))
            .cloned()
            .expect("expected MarkdownLink hitbox");

        // Option+LeftClick on `[details](b.md#deep-dive)` opens b.md in sib_blk without leaving a.md!
        app.handle_event(
            Event::Mouse {
                kind: MouseKind::Down(MouseBtn::Left),
                col: link_hit.x0,
                row: link_hit.row,
                mods: Modifiers { alt: true, ..Default::default() },
            },
            sz,
        );
        let (msg, _) = sib_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        match msg {
            IpcMsg::Open { path, anchor, back_spot, .. } => {
                assert!(path.ends_with("b.md"));
                assert_eq!(anchor.as_deref(), Some("deep-dive"));
                assert_eq!(back_spot.as_ref().map(|b| b.block_id.as_str()), Some(app.rex_block.as_str()));
            }
            other => panic!("expected IpcMsg::Open, got {other:?}"),
        }
        // Current pane stayed untouched on a.md!
        assert!(app.cur().unwrap().path.ends_with("a.md"));

        // Right-click on the same MarkdownLink also opens in the sibling pane!
        app.handle_event(
            Event::Mouse {
                kind: MouseKind::Down(MouseBtn::Right),
                col: link_hit.x0,
                row: link_hit.row,
                mods: Modifiers::default(),
            },
            sz,
        );
        let (msg2, _) = sib_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(matches!(msg2, IpcMsg::Open { ref path, .. } if path.ends_with("b.md")));

        // Middle-click on the same MarkdownLink also opens in the sibling pane!
        app.handle_event(
            Event::Mouse {
                kind: MouseKind::Down(MouseBtn::Middle),
                col: link_hit.x0,
                row: link_hit.row,
                mods: Modifiers::default(),
            },
            sz,
        );
        let (msg3, _) = sib_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(matches!(msg3, IpcMsg::Open { ref path, .. } if path.ends_with("b.md")));

        let _ = fs::remove_file(&sib_sock);
        clear_open_tabs(&app.rex_block);
        unregister_window_editor(&app.window_id, &app.rex_block);
        match prev_state {
            Some(v) => unsafe { std::env::set_var("REXBENCH_STATE", v) },
            None => unsafe { std::env::remove_var("REXBENCH_STATE") },
        }
        drop(app);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_external_markdown_link_osc8_and_fallback_banner() {
        let dir = std::env::temp_dir().join(format!("rexbench-extlink-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let md = dir.join("paper.md");
        fs::write(&md, "See [arXiv paper](https://arxiv.org/abs/2601.00001) and [local](paper.md).\n").unwrap();

        let (_tx, rx) = std::sync::mpsc::channel();
        let mut p = [0 as libc::c_int; 2];
        assert_eq!(unsafe { libc::pipe(p.as_mut_ptr()) }, 0);
        let _wrd = unsafe { OwnedFd::from_raw_fd(p[0]) };
        let wwr = Arc::new(unsafe { OwnedFd::from_raw_fd(p[1]) });
        let mut app = EditorApp::new(dir.clone(), Vec::new(), rx, wwr);
        let sz = TermSize { cols: 100, rows: 20, px_w: 800, px_h: 400 };
        let t = app.theme.clone();

        app.open_file(&md, None, None, None, None);
        let mut rows = Vec::new();
        app.draw_markdown_body_at(0, 1, &mut rows, 100, 16, &t);
        let joined = rows.join("\n");
        // External HTTPS link emits native OSC 8 hyperlink for Cmd+Click without Remote Control!
        assert!(
            joined.contains("\x1b]8;;https://arxiv.org/abs/2601.00001\x1b\\"),
            "expected OSC 8 hyperlink on external markdown link"
        );
        // Relative local link does NOT emit OSC 8
        assert!(!joined.contains("\x1b]8;;paper.md\x1b\\"));

        // External link fallback banner renders clickable OSC 8 URL + Cmd+Click hint + explicit Copy & dismiss pills
        app.ext_link_banner = Some(("https://arxiv.org/abs/2601.00001".into(), None));
        let mut srows = Vec::new();
        app.hits.clear();
        app.draw_status_bar(&mut srows, 19, 100, &t);
        assert!(srows[0].contains("\x1b]8;;https://arxiv.org/abs/2601.00001\x1b\\"));
        assert!(srows[0].contains("Cmd+Click"));
        assert!(app.hits.iter().any(|h| h.action == TabHit::CopyExtLink));
        assert!(app.hits.iter().any(|h| h.action == TabHit::DismissExtLink));

        // Esc dismisses the banner cleanly
        app.handle_key(Key::Esc, Modifiers::default(), sz);
        assert!(app.ext_link_banner.is_none());

        drop(app);
        let _ = fs::remove_dir_all(&dir);
    }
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

fn split_path_line_col(s: &str) -> (String, Option<usize>, Option<usize>) {
    let parts: Vec<&str> = s.rsplitn(3, ':').collect();
    if parts.len() == 3 {
        if let (Ok(col), Ok(line)) = (parts[0].parse::<usize>(), parts[1].parse::<usize>()) {
            return (parts[2].to_string(), Some(line), Some(col));
        }
    }
    if parts.len() >= 2 {
        if let Ok(line) = parts[0].parse::<usize>() {
            let prefix = s.strip_suffix(&format!(":{}", parts[0])).unwrap_or(s);
            return (prefix.to_string(), Some(line), None);
        }
    }
    (s.to_string(), None, None)
}
