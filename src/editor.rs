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
    IpcMsg, Settings, is_sidebar_collapsed, load_settings, pane_socket, save_current_file,
    save_focused_editor, save_settings, send_msg, spawn_socket_server,
};
use crate::liveserver::LiveServer;
use crate::lsp::{
    Diagnostic, LspClient, find_symbol_definition, lint_python_file, server_label_for, word_at_col,
};
use crate::markdown::{RenderedLine, render_markdown};
use crate::rex::{LABEL_SIDEBAR, open_url, session_view, whoami, window_blocks};
use crate::syntax::{
    Lang, LexState, Span, advance_lex_state, highlight_line, highlight_line_with_state,
};
use crate::term::{
    Event, Key, Modifiers, MouseBtn, MouseKind, RawTerminal, TermSize, clipboard_get,
    clipboard_set, drain_stdin, parse_events_opts, take_resized,
};
use crate::theme::{
    CursorState, LineInput, Rgb, RowBuf, ScreenDiff, Style, Theme, icon_for, str_width, truncate,
};
use crate::vterm::{EmbeddedTerm, encode_key, encode_mouse_sgr};

const MAX_EDIT_BYTES: u64 = 4 * 1024 * 1024;
const AUTOSAVE_DELAY: Duration = Duration::from_millis(1000);
const HISTORY_THROTTLE: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocMode {
    Edit,
    MarkdownPreview,
    Diff,
    Image,
    Binary,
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
    SelectTab(usize),
    CloseTab(usize),
    ReopenTab,
    GoBack,
    ToggleWrap,
    TogglePreview,
    ToggleDiff,
    TrustWorkspace,
    UnlockEdit,
    PopOut,
    WelcomeFind,
    WelcomeSearch,
    WelcomeGit,
    WelcomeHelp,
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
    // Unified Row 0 Tabs (files + embedded terminals) & Bottom Split Terminal Panel
    ToggleSidebar,
    TabScrollLeft,
    TabScrollRight,
    TermSelect(u64),
    TermClose(u64),
    TermNew,
    TermToggleSplit,
    SplitTermSelect(u64),
    SplitTermNew,
    SplitGrow,
    SplitShrink,
    SplitClose,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnifiedTab {
    Doc(usize),
    Term(u64),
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

    pub fn insert_char(&mut self, ch: char) {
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

    pub fn newline_smart(&mut self) {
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

    pub fn backspace(&mut self) {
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
        // Smart dedent if cursor is in leading spaces
        let line = self.line_str(self.row);
        let before: String = line.chars().take(self.col).collect();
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
            let idx = self.pos_to_char_idx(self.row, self.col);
            self.rope.remove(idx - del..idx);
            self.col -= del;
        } else {
            let idx = self.pos_to_char_idx(self.row, self.col);
            if idx > 0 {
                self.rope.remove(idx - 1..idx);
                let (r, c) = self.char_idx_to_pos(idx - 1);
                self.row = r;
                self.col = c;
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

    pub fn toggle_comment(&mut self) {
        let prefix = self.lang.comment_prefix();
        let trimmed_prefix = prefix.trim_end();
        let (r0, r1) = match self.selection_ordered() {
            Some((a, b)) => (a.0, b.0),
            None => (self.row, self.row),
        };
        let all_commented = (r0..=r1).all(|r| {
            let l = self.line_str(r);
            l.trim().is_empty() || l.trim_start().starts_with(trimmed_prefix)
        });
        self.before_mutate(false);
        for r in (r0..=r1).rev() {
            let l = self.line_str(r);
            if l.trim().is_empty() {
                continue;
            }
            let lead = l.chars().take_while(|c| c.is_whitespace()).count();
            let start = self.rope.line_to_char(r) + lead;
            if all_commented {
                let rest: String = l.chars().skip(lead).collect();
                let rem = if rest.starts_with(prefix) {
                    prefix.chars().count()
                } else if rest.starts_with(trimmed_prefix) {
                    trimmed_prefix.chars().count()
                } else {
                    0
                };
                if rem > 0 {
                    self.rope.remove(start..start + rem);
                }
            } else {
                self.rope.insert(start, prefix);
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

    pub fn scroll_by(&mut self, dy: isize, dx: isize, body_h: usize, max_x: usize) {
        self.follow_cursor = false;
        let max_y = match self.mode {
            DocMode::Edit => self.line_count().saturating_sub(body_h.min(self.line_count()).saturating_sub(3).max(1)),
            DocMode::Diff => self.diff_lines.len().saturating_sub(body_h),
            DocMode::MarkdownPreview => self
                .md_cache
                .as_ref()
                .map(|c| c.3.len().saturating_sub(body_h))
                .unwrap_or(usize::MAX),
            _ => 0,
        };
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

    pub fn move_word(&mut self, dir: isize, select: bool) {
        let line = self.line_str(self.row);
        let chars: Vec<char> = line.chars().collect();
        let mut c = self.col.min(chars.len());
        if dir > 0 {
            if c >= chars.len() && self.row + 1 < self.line_count() {
                self.move_to(self.row + 1, 0, select);
                return;
            }
            while c < chars.len() && is_word(chars[c]) {
                c += 1;
            }
            while c < chars.len() && !is_word(chars[c]) {
                c += 1;
            }
        } else {
            if c == 0 && self.row > 0 {
                let prev_len = self.line_len_chars(self.row - 1);
                self.move_to(self.row - 1, prev_len, select);
                return;
            }
            while c > 0 && !is_word(chars[c - 1]) {
                c -= 1;
            }
            while c > 0 && is_word(chars[c - 1]) {
                c -= 1;
            }
        }
        self.move_to(self.row, c, select);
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
        if self.mode == DocMode::Image || self.mode == DocMode::Binary {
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
        // Reload unmodified file seamlessly when modified externally on disk
        self.reload(root);
        true
    }

    pub fn reload(&mut self, root: &Path) {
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
    theme: Theme,
    term_bg: Option<Rgb>,
    term_fg: Option<Rgb>,
    hits: Vec<HitBox>,
    hover: Option<(usize, usize)>,
    find_bar: Option<FindBar>,
    hunk_peek: Option<HunkPeek>,
    info_peek: Option<InfoPeek>,
    wrap_rows: Vec<(usize, usize)>,
    status_msg: Option<(String, Instant)>,
    rex_block: String,
    session_id: String,
    window_id: String,
    last_click: (usize, usize, Instant, u8),
    dragging: bool,
    dragging_scrollbar: bool,
    dragging_hscrollbar: bool,
    lsp_clients: HashMap<String, LspClient>,
    lsp_starting: HashSet<String>,
    lsp_failed: HashSet<String>,
    lsp_tx: Sender<(String, Option<LspClient>)>,
    lsp_rx: Receiver<(String, Option<LspClient>)>,
    wake_fd: Arc<OwnedFd>,
    ipc_rx: Receiver<IpcMsg>,
    lint_tx: Sender<PathBuf>,
    diag_rx: Receiver<(PathBuf, Vec<Diagnostic>)>,
    git_tx: Sender<(PathBuf, PathBuf, Option<String>, bool)>,
    git_rx: Receiver<(PathBuf, Option<String>, Option<Vec<String>>)>,
    live_server: Option<LiveServer>,
    live_url: Option<String>,
    live_remote_control_off: bool,
    live_open_tx: Sender<(String, Result<(), String>)>,
    live_open_rx: Receiver<(String, Result<(), String>)>,
    // Unified normal tabs (files + real embedded PTY terminals) & optional bottom split panel
    tab_order: Vec<UnifiedTab>,
    tab_scroll: usize,
    tab_follow_active: bool,
    terms: Vec<EmbeddedTerm>,
    next_term_id: u64,
    active_term: Option<u64>,
    split_term_open: bool,
    split_term_id: Option<u64>,
    split_term_frac: f32,
    split_focus_term: bool,
    dragging_split_divider: bool,
    dragging_term_scrollbar: bool,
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
}

impl EditorApp {
    fn new(
        root: PathBuf,
        initial_files: Vec<(PathBuf, Option<usize>, Option<usize>)>,
        ipc_rx: Receiver<IpcMsg>,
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
        let (live_open_tx, live_open_rx) = mpsc::channel::<(String, Result<(), String>)>();
        let (term_out_tx, term_out_rx) = mpsc::sync_channel::<(u64, Vec<u8>)>(64);

        let sidebar_collapsed = is_sidebar_collapsed(&window_id);
        let mut app = Self {
            root,
            docs: Vec::new(),
            active: 0,
            back_stack: Vec::new(),
            closed_tabs: Vec::new(),
            settings: load_settings(),
            theme: Theme::from_terminal(None, None, None),
            term_bg: None,
            term_fg: None,
            hits: Vec::new(),
            hover: None,
            find_bar: None,
            hunk_peek: None,
            info_peek: None,
            wrap_rows: Vec::new(),
            status_msg: None,
            rex_block,
            session_id,
            window_id,
            last_click: (0, 0, Instant::now(), 0),
            dragging: false,
            dragging_scrollbar: false,
            dragging_hscrollbar: false,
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
            live_open_tx,
            live_open_rx,
            tab_order: Vec::new(),
            tab_scroll: 0,
            tab_follow_active: true,
            terms: Vec::new(),
            next_term_id: 1,
            active_term: None,
            split_term_open: false,
            split_term_id: None,
            split_term_frac: 0.36,
            split_focus_term: false,
            dragging_split_divider: false,
            dragging_term_scrollbar: false,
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
        };

        for (p, line, col) in initial_files {
            app.open_file(&p, line, col, None, None);
        }
        app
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
                    if mode == Some("edit") && doc.mode == DocMode::MarkdownPreview {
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
            self.docs.push(doc);
            self.active = self.docs.len() - 1;
            self.tab_order.push(UnifiedTab::Doc(self.active));
            self.queue_git(&p, diff_base, want_diff);
            self.queue_lint(&p, lang);
            self.warm_lsp_for(&p);
        }
        self.active_term = None;
        self.split_focus_term = false;
        self.tab_follow_active = true;
        self.publish_active();
    }

    fn publish_active(&self) {
        let rex_block = self.rex_block.clone();
        let path = self.cur().map(|d| d.path.clone());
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

    fn close_tab(&mut self, idx: usize) {
        self.close_tab_inner(idx, true);
    }

    fn close_tab_inner(&mut self, idx: usize, record_closed: bool) {
        if idx >= self.docs.len() {
            return;
        }
        if self.docs[idx].dirty {
            let _ = self.docs[idx].save(false);
        }
        let prev_u_idx = self.tab_order.iter().position(|t| *t == UnifiedTab::Doc(idx));
        let doc = self.docs.remove(idx);
        self.tab_order.retain(|t| *t != UnifiedTab::Doc(idx));
        for t in &mut self.tab_order {
            if let UnifiedTab::Doc(j) = t {
                if *j > idx {
                    *j -= 1;
                }
            }
        }
        if record_closed {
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
        if self.active >= self.docs.len() {
            self.active = self.docs.len().saturating_sub(1);
        }
        if self.active_term.is_none() && self.docs.is_empty() {
            if let Some(u_idx) = prev_u_idx {
                if let Some(&UnifiedTab::Term(tid)) = self
                    .tab_order
                    .get(u_idx.min(self.tab_order.len().saturating_sub(1)))
                {
                    if !self.split_term_open {
                        self.active_term = Some(tid);
                    }
                }
            }
        }
        self.tab_scroll = self.tab_scroll.min(self.tab_order.len().saturating_sub(1));
        self.tab_follow_active = true;
        self.publish_active();
    }

    fn has_top_term(&self) -> bool {
        self.active_term
            .is_some_and(|id| self.terms.iter().any(|t| t.id == id))
    }

    fn split_layout(&self, sz: TermSize) -> Option<(usize, usize, usize)> {
        if !self.split_term_open || sz.rows < 8 {
            return None;
        }
        let tid = self.split_term_id?;
        if !self.terms.iter().any(|t| t.id == tid) {
            return None;
        }
        let max_th = sz.rows.saturating_sub(5).max(3);
        let term_rows = ((sz.rows as f32) * self.split_term_frac)
            .round()
            .clamp(3.0, max_th as f32) as usize;
        let divider_row = sz.rows.saturating_sub(term_rows + 1);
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
            self.split_term_id
                .filter(|id| self.terms.iter().any(|t| t.id == *id))
        } else {
            self.active_term
                .filter(|id| self.terms.iter().any(|t| t.id == *id))
        }
    }

    fn term_by_id(&self, id: u64) -> Option<&EmbeddedTerm> {
        self.terms.iter().find(|t| t.id == id)
    }

    fn term_by_id_mut(&mut self, id: u64) -> Option<&mut EmbeddedTerm> {
        self.terms.iter_mut().find(|t| t.id == id)
    }

    fn active_unified_index(&self) -> Option<usize> {
        if let Some(tid) = self.active_term {
            return self.tab_order.iter().position(|t| *t == UnifiedTab::Term(tid));
        }
        if !self.docs.is_empty() {
            return self
                .tab_order
                .iter()
                .position(|t| *t == UnifiedTab::Doc(self.active));
        }
        if let Some(tid) = self.split_term_id {
            return self.tab_order.iter().position(|t| *t == UnifiedTab::Term(tid));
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
            .map(|(_, _, th)| th.max(1))
            .unwrap_or(top_rows);
        let split_id = if self.split_term_open {
            self.split_term_id
        } else {
            None
        };
        let top_id = self.active_term;
        for tm in &mut self.terms {
            tm.vt.set_theme_colors(self.theme.fg, self.theme.bg);
            let target_rows = if split_id == Some(tm.id) && top_id != Some(tm.id) {
                bot_rows
            } else {
                top_rows
            };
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
                .unwrap_or_else(|| sz.rows.saturating_sub(2).max(1))
        } else {
            ed_sz.rows.saturating_sub(2).max(1)
        };
        match EmbeddedTerm::spawn(
            id,
            &self.root,
            term_cols,
            term_rows,
            self.theme.fg,
            self.theme.bg,
            self.term_out_tx.clone(),
            Arc::clone(&self.wake_fd),
        ) {
            Ok(tm) => {
                self.terms.push(tm);
                self.tab_order.push(UnifiedTab::Term(id));
                if in_bottom_split {
                    self.split_term_open = true;
                    self.split_term_id = Some(id);
                    self.split_focus_term = true;
                } else {
                    self.active_term = Some(id);
                    self.split_focus_term = false;
                }
                self.hunk_peek = None;
                self.info_peek = None;
                self.find_bar = None;
                self.tab_follow_active = true;
                self.sync_term_sizes(sz);
                self.screen.invalidate();
            }
            Err(e) => {
                self.set_msg(format!("Could not start terminal: {e}"));
            }
        }
    }

    fn select_term_tab(&mut self, id: u64) {
        if !self.terms.iter().any(|t| t.id == id) {
            return;
        }
        // Selecting a terminal tab in Row 0 ALWAYS opens it in the TOP pane!
        if self.split_term_open && self.split_term_id == Some(id) {
            if let Some(other) = self.terms.iter().find(|t| t.id != id).map(|t| t.id) {
                self.split_term_id = Some(other);
            } else {
                // Only one terminal exists: pop it cleanly into full top view instead of duplicating
                self.split_term_open = false;
            }
        }
        self.active_term = Some(id);
        self.split_focus_term = false;
        self.hunk_peek = None;
        self.info_peek = None;
        self.find_bar = None;
        self.tab_follow_active = true;
        self.sync_term_sizes(self.last_sz);
        self.screen.invalidate();
    }

    fn select_split_term_tab(&mut self, id: u64) {
        if !self.terms.iter().any(|t| t.id == id) {
            return;
        }
        self.split_term_open = true;
        self.split_term_id = Some(id);
        self.split_focus_term = true;
        if self.active_term == Some(id) {
            self.active_term = None;
        }
        self.sync_term_sizes(self.last_sz);
        self.screen.invalidate();
    }

    fn close_term_tab(&mut self, id: u64) {
        let prev_u_idx = self.tab_order.iter().position(|t| *t == UnifiedTab::Term(id));
        self.terms.retain(|t| t.id != id);
        self.tab_order.retain(|t| *t != UnifiedTab::Term(id));
        if self.split_term_id == Some(id) {
            let next = self
                .terms
                .iter()
                .rev()
                .find(|t| Some(t.id) != self.active_term)
                .or_else(|| self.terms.last())
                .map(|t| t.id);
            if let Some(nid) = next {
                self.split_term_id = Some(nid);
                if self.active_term == Some(nid) {
                    self.active_term = None;
                }
            } else {
                self.split_term_id = None;
                self.split_term_open = false;
                self.split_focus_term = false;
            }
        }
        if self.active_term == Some(id) {
            self.active_term = None;
            if let Some(u_idx) = prev_u_idx {
                if !self.tab_order.is_empty() {
                    let target = u_idx.saturating_sub(1).min(self.tab_order.len() - 1);
                    match self.tab_order[target] {
                        UnifiedTab::Doc(di) => {
                            self.active = di.min(self.docs.len().saturating_sub(1));
                        }
                        UnifiedTab::Term(tid) => {
                            if !self.split_term_open || self.split_term_id != Some(tid) {
                                self.active_term = Some(tid);
                            }
                        }
                    }
                }
            }
        }
        self.tab_scroll = self.tab_scroll.min(self.tab_order.len().saturating_sub(1));
        self.tab_follow_active = true;
        self.sync_term_sizes(self.last_sz);
        self.screen.invalidate();
    }

    fn toggle_split_term(&mut self, sz: TermSize) {
        self.last_sz = sz;
        if self.split_term_open {
            self.split_term_open = false;
            self.split_focus_term = false;
            // If no files and no top terminal are shown, show the split terminal full-screen
            if self.docs.is_empty() && self.active_term.is_none() {
                self.active_term = self.split_term_id.or_else(|| self.terms.first().map(|t| t.id));
            }
        } else {
            let tid = self
                .split_term_id
                .filter(|id| self.terms.iter().any(|t| t.id == *id) && self.active_term != Some(*id))
                .or_else(|| self.active_term)
                .or_else(|| self.terms.last().map(|t| t.id));
            self.split_term_open = true;
            if let Some(id) = tid {
                self.split_term_id = Some(id);
                if self.active_term == Some(id) {
                    self.active_term = None;
                }
                self.split_focus_term = true;
            } else {
                self.spawn_term_tab_in(sz, true);
            }
        }
        self.sync_term_sizes(sz);
        self.screen.invalidate();
    }

    fn cycle_unified_tab(&mut self, delta: isize) {
        if self.tab_order.is_empty() {
            return;
        }
        let len = self.tab_order.len();
        let cur = self.active_unified_index().unwrap_or(0);
        let next = ((cur as isize + delta).rem_euclid(len as isize)) as usize;
        match self.tab_order[next] {
            UnifiedTab::Doc(di) => {
                if di < self.docs.len() {
                    self.active = di;
                    self.active_term = None;
                    self.split_focus_term = false;
                    self.hunk_peek = None;
                    self.info_peek = None;
                    self.publish_active();
                }
            }
            UnifiedTab::Term(tid) => {
                self.select_term_tab(tid);
            }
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

    fn pop_out_current(&mut self) {
        if self.docs.len() <= 1 {
            self.set_msg("This file already has the pane to itself — click Split for a second pane");
            return;
        }
        let doc = &mut self.docs[self.active];
        if doc.dirty {
            let _ = doc.save(false);
        }
        let spec = format!("{}:{}:{}", doc.path.display(), doc.row + 1, doc.col + 1);
        self.close_tab_inner(self.active, false);
        self.spawn_cli(&["split", &spec]);
    }

    fn goto_definition(&mut self) {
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
            self.back_stack.push(BackSpot {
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
        self.open_file(&spot.path, Some(spot.line), Some(spot.col), Some("edit"), None);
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
                    lines.push("Press F12 or Option/Ctrl+Click to jump to definition".to_string());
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
            let _ = tx.send((open_target, res));
            unsafe {
                let b = 1u8;
                libc::write(wake_fd.as_raw_fd(), &b as *const u8 as *const libc::c_void, 1);
            }
        });
        // Keep the status-bar link pill steady in place (zero toast swap jitter).
        self.status_msg = None;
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
        let doc = self.cur()?;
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

    fn draw(&mut self, term: &RawTerminal, sz: TermSize) {
        self.hits.clear();
        let cols = sz.cols;
        let rows = sz.rows;
        let t = self.theme.clone();
        let mut screen_rows: Vec<String> = Vec::with_capacity(rows);
        let mut prefix = String::new();
        let mut suffix = String::new();

        // Only send Kitty graphics clear ONCE when transitioning away from an image tab!
        let top_term = self.has_top_term();
        let showing_image = !top_term
            && self.cur().is_some_and(|d| d.mode == DocMode::Image && d.image.is_some());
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

        // Row 0: Clean, horizontally scrollable VS Code-style unified tab bar (files + embedded terminals!)
        if rows >= 1 {
            let mut rb = RowBuf::new(1, cols, t.fg, t.bar_bg);

            // Keep Row 0 right pills ultra-lean so tabs ALWAYS get 80-94% of the width (even on 68-col iPad!)
            let mut right_pills: Vec<(String, TabHit, bool)> = Vec::new();
            if let Some(ref srv) = self.live_server {
                right_pills.push((
                    format!(" ● :{} ↗ ", srv.port()),
                    TabHit::LiveStartOrOpen,
                    true,
                ));
                let stop_lbl = if cols >= 96 { " ■ Stop " } else { " ■ " };
                right_pills.push((stop_lbl.into(), TabHit::LiveStop, false));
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
                    right_pills.push((lbl, TabHit::GoBack, true));
                }
                if let Some(d) = self.cur() {
                    if d.read_only {
                        let lbl = if cols >= 84 { " Unlock " } else { " \u{f09c} " };
                        right_pills.push((lbl.into(), TabHit::UnlockEdit, true));
                    } else if !self.is_trusted() {
                        let lbl = if cols >= 84 { " \u{f023} Trust " } else { " \u{f023} " };
                        right_pills.push((lbl.into(), TabHit::TrustWorkspace, true));
                    }
                    if self.live_server.is_none() {
                        if d.mode == DocMode::Diff && !d.external {
                            let lbl = if cols >= 86 { " ↗ Browser " } else { " ↗ Web " };
                            right_pills.push((lbl.into(), TabHit::OpenDiffBrowser, false));
                        } else if !d.external && LiveServer::is_previewable(&d.path) {
                            let lbl = if LiveServer::is_media(&d.path) {
                                if cols >= 86 { " ↗ Browser " } else { " ↗ Web " }
                            } else {
                                " Live ↗ "
                            };
                            right_pills.push((lbl.into(), TabHit::LiveStartOrOpen, false));
                        }
                    }
                    if d.lang == Lang::Markdown || is_mermaid_path(&d.path) {
                        let lbl = if d.mode == DocMode::MarkdownPreview {
                            " Edit "
                        } else {
                            " Preview "
                        };
                        right_pills.push((lbl.into(), TabHit::TogglePreview, false));
                    }
                }
            }
            right_pills.push((" ⬓ ".into(), TabHit::TermToggleSplit, is_split));

            let right_w: usize = right_pills.iter().map(|(s, _, _)| str_width(s) + 1).sum();
            let plus_lbl = if self.terms.is_empty() && cols >= 54 { " + ❯ " } else { " + " };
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

            // Precompute display metrics for every unified tab (files + embedded terminals in open order)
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
                    UnifiedTab::Doc(i) => {
                        let Some(d) = self.docs.get(i) else {
                            continue;
                        };
                        let active = !top_term && i == self.active;
                        let fname = d
                            .path
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("untitled");
                        let (glyph, icon_rgb) = icon_for(fname, false, false, t.light);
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
                        let active = self.active_term == Some(tid);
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
                // Always show a clear Welcome tab on Row 0 so the top bar is unmistakable (e.g. Cmd+Shift+B!)
                if tabs_area_w >= 10 {
                    rb.push("▎", Style::new().fg(t.accent).bg(t.tab_active_bg));
                    rb.push(" Welcome ", Style::new().fg(t.heading_fg).bg(t.tab_active_bg).bold());
                    rb.push(" ", Style::new().bg(t.bar_bg));
                }
            } else {
                // Keep active tab visible when switching/opening tabs, while letting `◀`/`▶` scroll freely!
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
                    // Pull scroll left if extra room opened up (e.g. after closing tabs)
                    while self.tab_scroll > 0 {
                        let candidate = self.tab_scroll - 1;
                        let left_arrow = if candidate > 0 { 2 } else { 0 };
                        let avail = tabs_area_w.saturating_sub(left_arrow);
                        let total_from_cand: usize = specs[candidate..].iter().map(|s| s.width).sum();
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

                let mut drawn_end = self.tab_scroll;
                for idx in self.tab_scroll..specs.len() {
                    let s = &specs[idx];
                    let has_more_after = idx + 1 < specs.len();
                    let right_arrow_need = if has_more_after { 2 } else { 0 };
                    let rem = tabs_end.saturating_sub(rb.used + right_arrow_need);
                    if idx > self.tab_scroll && s.width > rem {
                        break;
                    }
                    let tab_bg = if s.active { t.tab_active_bg } else { t.bar_bg };
                    let x0 = rb.used;
                    if s.active {
                        rb.push("▎", Style::new().fg(t.accent).bg(tab_bg));
                    } else {
                        rb.push(" ", Style::new().bg(tab_bg));
                    }
                    rb.push(
                        s.glyph,
                        Style::new()
                            .fg(if s.active { s.glyph_rgb } else { t.dim_fg })
                            .bg(tab_bg),
                    );
                    rb.push(" ", Style::new().bg(tab_bg));
                    let name_cap = tabs_end
                        .saturating_sub(rb.used + right_arrow_need + 4)
                        .max(3);
                    let shown_lbl = truncate(&s.label, name_cap);
                    let name_st = if s.active {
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
                            .fg(if s.active { t.muted_fg } else { t.gutter_fg })
                            .bg(tab_bg),
                    );
                    let x1 = rb.used;
                    let (sel_act, close_act) = match s.item {
                        UnifiedTab::Doc(i) => (TabHit::SelectTab(i), TabHit::CloseTab(i)),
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
            for (lbl, act, active) in right_pills {
                let x0 = rb.used;
                let st = if active {
                    Style::new().fg(t.accent_fg).bg(t.pill_active_bg).bold()
                } else {
                    Style::new().fg(t.muted_fg).bg(t.pill_bg)
                };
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

        // Top area: rows 1 .. ed_sz.rows (can show EITHER a top embedded terminal tab OR a file/Welcome!)
        let mut cursor_screen: Option<(usize, usize)> = None;
        let mut top_is_term_cursor = false;
        self.wrap_rows.clear();

        if top_term {
            let top_h = ed_sz.rows.saturating_sub(2);
            let top_focused = !is_split || !self.split_focus_term;
            if let Some(tid) = self.active_term {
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
                                // scroll_offset increases when scrolling UP into scrollback -> content moves DOWN (delta < 0)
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

            if self.docs.is_empty() {
                self.draw_welcome(&mut screen_rows, cols, body_h, &t);
            } else {
                let mode = self.docs[self.active].mode;
                match mode {
                    DocMode::Edit => {
                        if self.settings.soft_wrap {
                            cursor_screen = self.draw_edit_body_wrapped(&mut screen_rows, cols, body_h, &t);
                        } else {
                            cursor_screen = self.draw_edit_body(&mut screen_rows, cols, body_h, &t);
                        }
                    }
                    DocMode::MarkdownPreview => {
                        self.draw_markdown_body(&mut screen_rows, cols, body_h, &t);
                    }
                    DocMode::Diff => {
                        self.draw_diff_body(&mut screen_rows, cols, body_h, &t);
                    }
                    DocMode::Image => {
                        self.draw_image_body(&mut screen_rows, &mut suffix, cols, body_h, sz.cell_px(), &t);
                    }
                    DocMode::Binary => {
                        for r in 0..body_h {
                            let mut rb = RowBuf::new(r + 2, cols, t.dim_fg, t.bg);
                            if r == body_h / 2 {
                                let msg = self.docs[self.active].line_str(0);
                                let pad = cols.saturating_sub(str_width(&msg)) / 2;
                                rb.push(&" ".repeat(pad), Style::new().bg(t.bg));
                                rb.push(&msg, Style::new().fg(t.muted_fg).bg(t.bg));
                            }
                            screen_rows.push(rb.finish(t.bg));
                        }
                    }
                }
            }

            // Inline Git Gutter Hunk Peek or Diagnostic/Hover Info Peek (above bottom bar)
            if peek_h > 0 {
                let peek_start_row = 1 + body_h;
                if self.hunk_peek.is_some() {
                    self.draw_hunk_peek(&mut screen_rows, peek_start_row, peek_h, cols, &t);
                } else if self.info_peek.is_some() {
                    self.draw_info_peek(&mut screen_rows, peek_start_row, peek_h, cols, &t);
                }
            }

            // Bottom horizontal scrollbar (directly above bottom bar when document overflows horizontally)
            if let Some(hl) = hscroll {
                self.draw_hscrollbar(&mut screen_rows, hl, cols, &t);
            }

            // Bottom status bar (or 1-row Find / 2-row Find & Replace bar) for the top editor half
            if ed_sz.rows >= 2 {
                let bar_start = ed_sz.rows.saturating_sub(bbar_rows);
                self.draw_status_bar(&mut screen_rows, bar_start, cols, &t);
            }

            // Hardware GPU scroll-region acceleration (DECSTBM) when vertically scrolling the same doc!
            let cur_view = if is_split {
                None
            } else {
                self.cur().map(|d| {
                    (
                        d.path.clone(),
                        d.mode,
                        d.scroll_y,
                        d.scroll_x,
                        body_h,
                    )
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
                    && *m1 != DocMode::Image
                    && *m1 != DocMode::Binary
                    && y0 != y1
                    && body_h >= 4
                {
                    let delta = (*y1 as isize) - (*y0 as isize);
                    prefix.push_str(&self.screen.scroll_region(cols, rows, 1, 1 + body_h, delta));
                }
            }
            self.last_drawn_view = cur_view;
        }

        // Optional VS Code-style Bottom Split Terminal Panel (works below a file OR below a top terminal!)
        let mut term_cursor_screen: Option<(usize, usize)> = None;
        if let Some((div_row, term_top, term_h)) = split_info {
            self.draw_split_divider(&mut screen_rows, div_row, cols, &t);
            if let Some(tid) = self.split_term_id {
                let mut scroll_delta: isize = 0;
                let prev_v = self.last_split_term_view;
                let mut next_v = None;
                if let Some(tm) = self.term_by_id_mut(tid) {
                    let cur_v = (tid, term_h, tm.vt.scroll_offset, tm.vt.in_alt);
                    let pushed = tm.vt.take_pending_scroll_up();
                    if let Some((t0, h0, sb0, alt0)) = prev_v {
                        if t0 == tid && h0 == term_h && !alt0 && !tm.vt.in_alt && term_h >= 4 {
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
                        term_top,
                        term_top + term_h,
                        scroll_delta,
                    ));
                }
                term_cursor_screen = self.draw_term_rows(
                    &mut screen_rows,
                    tid,
                    term_top,
                    cols,
                    term_h,
                    &t,
                    self.split_focus_term,
                );
            } else {
                self.last_split_term_view = None;
            }
        } else {
            self.last_split_term_view = None;
        }

        // Show or hide terminal caret (Find bar > bottom split terminal > top pane!)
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
            match term_cursor_screen {
                Some((cy, cx)) => CursorState::Visible { row: cy, col: cx, shape: 2 },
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
        let mut rb = RowBuf::new(row_idx + 1, cols, t.fg, t.bar_bg);
        let focus_fg = if self.split_focus_term { t.accent } else { t.muted_fg };
        let hdr = if cols >= 64 { " ⬓ TERMINAL " } else { " ⬓ " };
        rb.push(hdr, Style::new().fg(focus_fg).bg(t.bar_bg).bold());
        // Right controls: ` ▲ ` ` ▼ ` ` × ` (13 cols) so iPad touch users can resize in 1 tap!
        let right_w = 13usize;
        let budget = cols.saturating_sub(right_w + 4);
        for tm in &self.terms {
            if rb.used + 8 >= budget {
                break;
            }
            let active = self.split_term_id == Some(tm.id);
            let bg = if active { t.tab_active_bg } else { t.bar_bg };
            let x0 = rb.used;
            if active {
                rb.push("▎", Style::new().fg(t.accent).bg(bg));
            } else {
                rb.push(" ", Style::new().bg(bg));
            }
            rb.push("❯ ", Style::new().fg(if active { t.accent } else { t.dim_fg }).bg(bg));
            let title = truncate(&tm.display_title(), budget.saturating_sub(rb.used + 4).min(12));
            rb.push(
                &title,
                if active {
                    Style::new().fg(t.heading_fg).bg(bg).bold()
                } else {
                    Style::new().fg(t.muted_fg).bg(bg)
                },
            );
            let cx0 = rb.used;
            rb.push(" ×", Style::new().fg(t.muted_fg).bg(bg));
            let x1 = rb.used;
            self.hits.push(HitBox {
                row: row_idx,
                x0,
                x1: cx0,
                action: TabHit::SplitTermSelect(tm.id),
            });
            self.hits.push(HitBox {
                row: row_idx,
                x0: cx0,
                x1,
                action: TabHit::TermClose(tm.id),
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
        if let Some(tm) = self.active_term.and_then(|id| self.term_by_id(id)) {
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

    fn draw_edit_body(
        &mut self,
        rows_out: &mut Vec<String>,
        cols: usize,
        body_h: usize,
        t: &Theme,
    ) -> Option<(usize, usize)> {
        let doc = &mut self.docs[self.active];
        let gw = Self::gutter_width(doc);
        let text_w = cols.saturating_sub(gw + 1).max(1);
        let total = doc.line_count();
        let max_scroll_y = total.saturating_sub(body_h.min(total).saturating_sub(3).max(1));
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

        let thumb_h = if total <= body_h {
            0
        } else {
            ((body_h * body_h) / total).clamp(1, body_h)
        };
        let thumb_y = if total <= body_h || body_h <= thumb_h {
            0
        } else {
            (doc.scroll_y * (body_h - thumb_h)) / (total - body_h).max(1)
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
            let screen_row = i + 1;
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
                rb.push_spaces(gw, t.bg);
            }

            let on_thumb = thumb_h > 0 && i >= thumb_y && i < thumb_y + thumb_h;
            let fill_bg = if line_idx < total { row_bg } else { t.bg };
            rows_out.push(rb.finish_with_scrollbar(fill_bg, t.bg, on_thumb, t.thumb_fg));
        }

        cursor_pos
    }

    fn draw_edit_body_wrapped(
        &mut self,
        rows_out: &mut Vec<String>,
        cols: usize,
        body_h: usize,
        t: &Theme,
    ) -> Option<(usize, usize)> {
        let doc = &mut self.docs[self.active];
        let gw = Self::gutter_width(doc);
        let text_w = cols.saturating_sub(gw + 1).max(1);
        let total = doc.line_count();
        let max_scroll_y = total.saturating_sub(body_h.min(total).saturating_sub(3).max(1));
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

        let thumb_h = if total <= body_h {
            0
        } else {
            ((body_h * body_h) / total).clamp(1, body_h)
        };
        let thumb_y = if total <= body_h || body_h <= thumb_h {
            0
        } else {
            (doc.scroll_y * (body_h - thumb_h)) / (total - body_h).max(1)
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
                let rb = RowBuf::new(screen_i + 2, cols, t.fg, t.bg);
                let on_thumb = thumb_h > 0 && screen_i >= thumb_y && screen_i < thumb_y + thumb_h;
                rows_out.push(rb.finish_with_scrollbar(t.bg, t.bg, on_thumb, t.thumb_fg));
                self.wrap_rows.push((total.saturating_sub(1), 0));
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
                let screen_row = screen_i + 1;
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
                self.wrap_rows.push((line_idx, c_start));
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

    fn draw_markdown_body(&mut self, rows_out: &mut Vec<String>, cols: usize, body_h: usize, t: &Theme) {
        let doc = &mut self.docs[self.active];
        let content_w = cols.saturating_sub(6).clamp(28, 96);
        let pad_left = (cols.saturating_sub(content_w) / 2).min(4);
        let total = doc.ensure_md(content_w, t).len();
        let max_scroll = total.saturating_sub(body_h);
        if doc.scroll_y > max_scroll {
            doc.scroll_y = max_scroll;
        }
        let scroll = doc.scroll_y;
        let lines = doc.ensure_md(content_w, t);

        for i in 0..body_h {
            let mut rb = RowBuf::new(i + 2, cols, t.fg, t.bg);
            if let Some(rl) = lines.get(scroll + i) {
                let row_bg = rl.bg.unwrap_or(t.bg);
                if pad_left > 0 {
                    rb.push(&" ".repeat(pad_left), Style::new().bg(t.bg));
                }
                for seg in &rl.segs {
                    rb.push(&seg.text, seg.style);
                }
                rows_out.push(rb.finish(row_bg));
            } else {
                rows_out.push(rb.finish(t.bg));
            }
        }
    }

    fn draw_diff_body(&mut self, rows_out: &mut Vec<String>, cols: usize, body_h: usize, t: &Theme) {
        enum DiffRow<'a> {
            Banner { rel: String, adds: usize, dels: usize, base: String },
            Hunk { new_ln: usize, ctx: String },
            Line { old_ln: Option<usize>, new_ln: Option<usize>, sign: char, code: &'a str },
            Info(&'a str),
        }

        let doc = &mut self.docs[self.active];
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
        let max_scroll = total.saturating_sub(body_h);
        if doc.scroll_y > max_scroll {
            doc.scroll_y = max_scroll;
        }
        let max_x = doc
            .content_max_width()
            .saturating_sub(text_w.saturating_sub(4).max(1));
        if doc.scroll_x > max_x {
            doc.scroll_x = max_x;
        }
        let thumb_h = if total <= body_h {
            0
        } else {
            ((body_h * body_h) / total).clamp(1, body_h)
        };
        let thumb_y = if total <= body_h || body_h <= thumb_h {
            0
        } else {
            (doc.scroll_y * (body_h - thumb_h)) / (total - body_h).max(1)
        };

        for i in 0..body_h {
            let mut rb = RowBuf::new(i + 2, cols, t.fg, t.bg);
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
        let doc = &self.docs[self.active];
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

    fn draw_image_body(
        &mut self,
        rows_out: &mut Vec<String>,
        suffix: &mut String,
        cols: usize,
        body_h: usize,
        cell_px: (f32, f32),
        t: &Theme,
    ) {
        for i in 0..body_h {
            let rb = RowBuf::new(i + 2, cols, t.fg, t.bg);
            rows_out.push(rb.finish(t.bg));
        }
        if let Some(ref img) = self.docs[self.active].image {
            let img_id = (self.active as u32) + 10;
            let key = (
                img.png_path.clone(),
                self.docs[self.active].disk_mtime,
                img_id,
                cols,
                body_h,
                cell_px.0.to_bits(),
                cell_px.1.to_bits(),
            );
            // Cache Kitty graphics upload: never re-read/re-base64/re-transmit MBs on every redraw!
            if self.last_image_key.as_ref() != Some(&key) {
                if let Some(seq) = render_kitty_image(img, img_id, 0, 1, cols, body_h, cell_px) {
                    suffix.push_str(&seq);
                    self.last_image_key = Some(key);
                }
            }
        } else {
            let mid = body_h / 2;
            let name = self.docs[self.active]
                .path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("image")
                .to_string();
            let can_web = !self.docs[self.active].external
                && LiveServer::is_previewable(&self.docs[self.active].path);
            let mut rb = RowBuf::new(mid + 2, cols, t.dim_fg, t.bg);
            let msg = format!("  {name} · Inline preview needs ImageMagick/sips");
            rb.push(&truncate(&msg, cols.saturating_sub(2)), Style::new().fg(t.dim_fg).bg(t.bg));
            if let Some(slot) = rows_out.get_mut(mid) {
                *slot = rb.finish(t.bg);
            }
            if can_web && mid + 2 < body_h {
                let btn_row = mid + 2;
                let mut rb2 = RowBuf::new(btn_row + 2, cols, t.fg, t.bg);
                rb2.push("  ", Style::new().bg(t.bg));
                let bx0 = rb2.used;
                rb2.push(
                    " ↗ Open in Browser ",
                    Style::new().fg(t.accent_fg).bg(t.accent).bold(),
                );
                let bx1 = rb2.used;
                self.hits.push(HitBox {
                    row: btn_row + 1,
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

        let Some(doc) = self.cur() else {
            rb.push(
                " Ready · Click a file on the left or press Cmd+Shift+O",
                Style::new().fg(t.dim_fg).bg(t.bar_bg),
            );
            rows_out.push(rb.finish(t.bar_bg));
            return;
        };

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
        if doc.mode == DocMode::Image && !doc.external && LiveServer::is_previewable(&doc.path) {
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
        if self.docs.len() > 1 && cols >= 64 {
            bar_pills.push((" ◫ ", TabHit::PopOut, false));
        }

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
        if let Some(d) = cur_diag {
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
            Event::Mouse { kind, col, row, mods } => {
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
                // Helper: is `row` inside an active embedded terminal body (TOP OR BOTTOM split)?
                // Returns `Some((tid, term_row, term_h, is_bottom_split))`
                let term_region = |r: usize| -> Option<(u64, usize, usize, bool)> {
                    if let Some((_, ttop, th)) = split_info {
                        if r >= ttop && r < ttop + th {
                            let tid = self.split_term_id?;
                            return Some((tid, r - ttop, th, true));
                        }
                    }
                    if top_term {
                        let tid = self.active_term?;
                        let th = ed_sz.rows.saturating_sub(2);
                        if r >= 1 && r < 1 + th {
                            return Some((tid, r - 1, th, false));
                        }
                    }
                    None
                };

                match kind {
                    MouseKind::Move => return (true, false),
                    MouseKind::ScrollUp => {
                        if row == 0 {
                            self.tab_follow_active = false;
                            self.tab_scroll = self.tab_scroll.saturating_sub(1);
                            return (true, true);
                        }
                        // Swipe/scroll UP on the split divider grows the bottom terminal (iPad-friendly!)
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
                        let body_h = self.body_height(ed_sz);
                        let max_x = self.max_scroll_x(ed_sz);
                        let on_hbar = self.hscroll_layout(ed_sz).is_some_and(|(hr, ..)| row == hr);
                        if let Some(doc) = self.cur_mut() {
                            if mods.shift || on_hbar {
                                doc.scroll_by(0, -4, body_h, max_x);
                            } else {
                                doc.scroll_by(-1, 0, body_h, max_x);
                            }
                        }
                    }
                    MouseKind::ScrollDown => {
                        if row == 0 {
                            self.tab_follow_active = false;
                            if self.tab_scroll + 1 < self.tab_order.len() {
                                self.tab_scroll += 1;
                            }
                            return (true, true);
                        }
                        // Swipe/scroll DOWN on the split divider shrinks the bottom terminal (iPad-friendly!)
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
                        let body_h = self.body_height(ed_sz);
                        let max_x = self.max_scroll_x(ed_sz);
                        let on_hbar = self.hscroll_layout(ed_sz).is_some_and(|(hr, ..)| row == hr);
                        if let Some(doc) = self.cur_mut() {
                            if mods.shift || on_hbar {
                                doc.scroll_by(0, 4, body_h, max_x);
                            } else {
                                doc.scroll_by(1, 0, body_h, max_x);
                            }
                        }
                    }
                    MouseKind::ScrollLeft => {
                        if row == 0 {
                            self.tab_follow_active = false;
                            self.tab_scroll = self.tab_scroll.saturating_sub(1);
                            return (true, true);
                        }
                        let body_h = self.body_height(ed_sz);
                        let max_x = self.max_scroll_x(ed_sz);
                        if let Some(doc) = self.cur_mut() {
                            doc.scroll_by(0, -4, body_h, max_x);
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
                        let body_h = self.body_height(ed_sz);
                        let max_x = self.max_scroll_x(ed_sz);
                        if let Some(doc) = self.cur_mut() {
                            doc.scroll_by(0, 4, body_h, max_x);
                        }
                    }
                    MouseKind::Down(MouseBtn::Middle) => {
                        if row == 0 {
                            if let Some(hit) = self
                                .hits
                                .iter()
                                .find(|h| h.row == 0 && col >= h.x0 && col < h.x1)
                                .cloned()
                            {
                                match hit.action {
                                    TabHit::SelectTab(i) | TabHit::CloseTab(i) => self.close_tab(i),
                                    TabHit::TermSelect(id) | TabHit::TermClose(id) => {
                                        self.close_term_tab(id);
                                    }
                                    _ => {}
                                }
                            }
                        } else if let Some((tid, tr, _, _)) = term_region(row) {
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
                        let body_end = 1 + self.body_height(ed_sz);
                        if !top_term && row >= 1 && row < body_end {
                            self.split_focus_term = false;
                            self.click_body_pos(row, col);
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
                                            inp.click(rel, mods.shift);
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
                            self.run_hit(hit.action, sz);
                            return (true, true);
                        }
                        // Dragging the bottom split terminal divider bar smoothly resizes the panel!
                        if let Some((div_row, _, _)) = split_info {
                            if row == div_row {
                                self.dragging_split_divider = true;
                                self.split_focus_term = true;
                                return (true, true);
                            }
                        }
                        // Click inside embedded terminal body (TOP pane OR BOTTOM split)
                        if let Some((tid, tr, th, is_bot)) = term_region(row) {
                            self.split_focus_term = is_bot;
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
                                let sid = self.session_id.clone();
                                let wid = self.window_id.clone();
                                let blk = self.rex_block.clone();
                                thread::spawn(move || {
                                    let _ = open_url(
                                        &url,
                                        (!sid.is_empty()).then_some(sid.as_str()),
                                        (!wid.is_empty()).then_some(wid.as_str()),
                                        (!blk.is_empty()).then_some(blk.as_str()),
                                    );
                                });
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
                        if top_term {
                            return (true, false);
                        }
                        self.split_focus_term = false;
                        // Click on bottom horizontal scrollbar (arrows or track)
                        if let Some((hrow, left_x, track_x0, track_x1, _, max_x)) = self.hscroll_layout(ed_sz) {
                            if row == hrow && !self.docs.is_empty() {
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
                        if row >= 1 && row < body_end && !self.docs.is_empty() {
                            // Click on right-edge scrollbar jumps directly to that spot in the file
                            if col + 1 >= sz.cols {
                                self.jump_scrollbar(row, ed_sz);
                                self.dragging_scrollbar = true;
                                return (true, true);
                            }
                            if self.docs[self.active].mode == DocMode::MarkdownPreview {
                                self.docs[self.active].mode = DocMode::Edit;
                            }
                            if self.docs[self.active].mode == DocMode::Edit {
                                // Clicking a git gutter mark (`▎` / `▁`) opens inline Hunk Peek + Revert!
                                let gw = Self::gutter_width(&self.docs[self.active]);
                                if col < gw {
                                    let clicked_line = if self.settings.soft_wrap {
                                        self.wrap_rows
                                            .get(row.saturating_sub(1))
                                            .map(|(l, _)| *l)
                                    } else {
                                        Some(self.docs[self.active].scroll_y + row - 1)
                                    };
                                    if let Some(line_idx) = clicked_line {
                                        let has_diag = self.docs[self.active]
                                            .diagnostics
                                            .iter()
                                            .any(|d| d.line == line_idx);
                                        if has_diag && col <= 1 {
                                            if self.open_diag_peek_for_line(line_idx) {
                                                return (true, true);
                                            }
                                        }
                                        if self.docs[self.active].gutter_marks.contains_key(&line_idx) {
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
                                self.click_body_pos(row, col);
                                if mods.ctrl || mods.cmd || mods.alt {
                                    self.goto_definition();
                                } else if clicks == 2 {
                                    let r = self.docs[self.active].row;
                                    let c = self.docs[self.active].col;
                                    self.docs[self.active].select_word_at(r, c);
                                } else if clicks == 3 {
                                    let r = self.docs[self.active].row;
                                    let len = self.docs[self.active].line_len_chars(r);
                                    self.docs[self.active].anchor = Some((r, 0));
                                    self.docs[self.active].col = len;
                                } else {
                                    self.dragging = true;
                                }
                            }
                        }
                    }
                    MouseKind::Drag(MouseBtn::Left) => {
                        if self.dragging_split_divider && sz.rows >= 8 {
                            let new_term_rows = sz.rows.saturating_sub(row + 1).max(3);
                            let frac = (new_term_rows as f32 / sz.rows as f32).clamp(0.15, 0.78);
                            self.split_term_frac = frac;
                            self.sync_term_sizes(sz);
                            return (true, true);
                        }
                        if self.dragging_term_scrollbar {
                            if let Some(tid) = self.focused_term_id().or(self.split_term_id) {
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
                        if let Some(tid) = self.focused_term_id().or(self.split_term_id) {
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
                        if self.dragging_hscrollbar && !self.docs.is_empty() {
                            self.jump_hscrollbar(col, ed_sz);
                            return (true, true);
                        }
                        if self.dragging_scrollbar && !self.docs.is_empty() {
                            self.jump_scrollbar(row, ed_sz);
                            return (true, true);
                        }
                        let body_end = 1 + self.body_height(ed_sz);
                        if self.dragging && !top_term && row >= 1 && row < body_end && !self.docs.is_empty() {
                            let target = self.screen_to_doc_pos(row, col);
                            if let Some((target_r, target_c)) = target {
                                let doc = &mut self.docs[self.active];
                                if doc.mode == DocMode::Edit {
                                    doc.move_to(target_r, target_c, true);
                                }
                            }
                        }
                    }
                    MouseKind::Up(MouseBtn::Left) => {
                        let was_hdrag = self.dragging_hscrollbar || self.dragging_split_divider;
                        self.dragging = false;
                        self.dragging_scrollbar = false;
                        self.dragging_hscrollbar = false;
                        self.dragging_split_divider = false;
                        self.dragging_term_scrollbar = false;
                        let mut copied_msg = false;
                        if let Some(tid) = self.focused_term_id().or(self.split_term_id) {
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

    fn jump_scrollbar(&mut self, row: usize, sz: TermSize) {
        let body_h = self.body_height(sz).max(1);
        let frac = row.saturating_sub(1).min(body_h.saturating_sub(1)) as f64
            / body_h.saturating_sub(1).max(1) as f64;
        if let Some(doc) = self.cur_mut() {
            doc.follow_cursor = false;
            let max_y = match doc.mode {
                DocMode::Edit => doc.line_count().saturating_sub(body_h.min(doc.line_count()).saturating_sub(3).max(1)),
                DocMode::Diff => doc.diff_lines.len().saturating_sub(body_h),
                DocMode::MarkdownPreview => doc
                    .md_cache
                    .as_ref()
                    .map(|c| c.3.len().saturating_sub(body_h))
                    .unwrap_or(0),
                _ => 0,
            };
            doc.scroll_y = (frac * max_y as f64).round() as usize;
        }
    }

    fn jump_hscrollbar(&mut self, col: usize, sz: TermSize) {
        let Some((_, _, track_x0, track_x1, _, max_x)) = self.hscroll_layout(sz) else {
            return;
        };
        let track_len = track_x1.saturating_sub(track_x0).max(1);
        let pos = col.saturating_sub(track_x0).min(track_len.saturating_sub(1));
        let frac = pos as f64 / track_len.saturating_sub(1).max(1) as f64;
        if let Some(doc) = self.cur_mut() {
            doc.follow_cursor = false;
            doc.scroll_x = (frac * max_x as f64).round() as usize;
        }
    }

    fn screen_to_doc_pos(&self, row: usize, col: usize) -> Option<(usize, usize)> {
        let doc = self.cur()?;
        if doc.mode != DocMode::Edit {
            return None;
        }
        let gw = Self::gutter_width(doc);
        if self.settings.soft_wrap {
            let &(line_idx, c_start) = self.wrap_rows.get(row.saturating_sub(1))?;
            let target_r = line_idx.min(doc.line_count().saturating_sub(1));
            let target_c = c_start + col.saturating_sub(gw);
            Some((target_r, target_c))
        } else {
            let target_r = (doc.scroll_y + row - 1).min(doc.line_count().saturating_sub(1));
            let target_c = doc.scroll_x + col.saturating_sub(gw);
            Some((target_r, target_c))
        }
    }

    fn click_body_pos(&mut self, row: usize, col: usize) {
        if let Some((target_r, target_c)) = self.screen_to_doc_pos(row, col) {
            if let Some(doc) = self.cur_mut() {
                doc.move_to(target_r, target_c, false);
            }
        }
    }

    fn run_hit(&mut self, action: TabHit, sz: TermSize) {
        match action {
            TabHit::SelectTab(i) => {
                if i < self.docs.len() {
                    self.active = i;
                    self.active_term = None;
                    self.split_focus_term = false;
                    self.tab_follow_active = true;
                    self.hunk_peek = None;
                    self.info_peek = None;
                    self.publish_active();
                }
            }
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
            TabHit::CloseTab(i) => self.close_tab(i),
            TabHit::ReopenTab => self.reopen_closed_tab(),
            TabHit::GoBack => self.go_back(),
            TabHit::ToggleWrap => {
                self.settings.soft_wrap = !self.settings.soft_wrap;
                let _ = save_settings(&self.settings);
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
            TabHit::WelcomeFind => self.spawn_cli(&["palette"]),
            TabHit::WelcomeSearch => self.spawn_cli(&["grep"]),
            TabHit::WelcomeGit => self.spawn_cli(&["git"]),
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
            TabHit::TermSelect(id) => self.select_term_tab(id),
            TabHit::TermClose(id) => self.close_term_tab(id),
            TabHit::ToggleSidebar => self.spawn_cli(&["sidebar"]),
            TabHit::TermNew => self.spawn_term_tab_in(sz, false),
            TabHit::TermToggleSplit => self.toggle_split_term(sz),
            TabHit::SplitTermSelect(id) => self.select_split_term_tab(id),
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
            TabHit::SplitClose => {
                self.split_term_open = false;
                self.split_focus_term = false;
                self.sync_term_sizes(sz);
                self.screen.invalidate();
            }
        }
    }

    fn handle_key(&mut self, key: Key, mods: Modifiers, sz: TermSize) -> bool {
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
        // Esc dismisses inline Hunk Peek or Info Peek if open
        if key == Key::Esc && (self.hunk_peek.is_some() || self.info_peek.is_some()) {
            self.hunk_peek = None;
            self.info_peek = None;
            return true;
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
                    self.spawn_term_tab(sz);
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
                Key::Char('a') => {
                    if let Some(doc) = self.cur_mut() {
                        if doc.mode == DocMode::Edit {
                            let last_r = doc.line_count().saturating_sub(1);
                            let last_c = doc.line_len_chars(last_r);
                            doc.anchor = Some((0, 0));
                            doc.row = last_r;
                            doc.col = last_c;
                        }
                    }
                    return true;
                }
                Key::Char('d') => {
                    if let Some(doc) = self.cur_mut() {
                        if doc.mode == DocMode::Edit {
                            doc.duplicate();
                        }
                    }
                    return true;
                }
                Key::Char('/') => {
                    if let Some(doc) = self.cur_mut() {
                        if doc.mode == DocMode::Edit {
                            doc.toggle_comment();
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
            self.goto_definition();
            return true;
        }

        let Some(mode) = self.cur().map(|d| d.mode) else {
            return true;
        };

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

        if self.cur().is_some_and(|d| d.read_only) {
            if matches!(key, Key::Enter | Key::Tab | Key::Backspace | Key::Delete)
                || matches!(key, Key::Char(_) if !mods.ctrl && !mods.cmd && !mods.alt)
            {
                self.set_msg("External file is read-only · click [ Unlock Edit ] to edit");
                return true;
            }
        }
        // Edit mode keys
        let page = sz.rows.saturating_sub(4).max(1);
        let doc = &mut self.docs[self.active];
        match key {
            Key::Esc => {
                doc.anchor = None;
            }
            Key::Up => {
                if doc.row > 0 {
                    doc.move_to(doc.row - 1, doc.col, mods.shift);
                }
            }
            Key::Down => {
                if doc.row + 1 < doc.line_count() {
                    doc.move_to(doc.row + 1, doc.col, mods.shift);
                }
            }
            Key::Left => {
                if mods.alt {
                    doc.move_word(-1, mods.shift);
                } else if doc.col > 0 {
                    doc.move_to(doc.row, doc.col - 1, mods.shift);
                } else if doc.row > 0 {
                    let prev_len = doc.line_len_chars(doc.row - 1);
                    doc.move_to(doc.row - 1, prev_len, mods.shift);
                }
            }
            Key::Right => {
                if mods.alt {
                    doc.move_word(1, mods.shift);
                } else if doc.col < doc.line_len_chars(doc.row) {
                    doc.move_to(doc.row, doc.col + 1, mods.shift);
                } else if doc.row + 1 < doc.line_count() {
                    doc.move_to(doc.row + 1, 0, mods.shift);
                }
            }
            Key::Home => {
                let first_non_ws = doc
                    .line_str(doc.row)
                    .chars()
                    .take_while(|c| c.is_whitespace())
                    .count();
                let target = if doc.col == first_non_ws { 0 } else { first_non_ws };
                doc.move_to(doc.row, target, mods.shift);
            }
            Key::End => {
                let len = doc.line_len_chars(doc.row);
                doc.move_to(doc.row, len, mods.shift);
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
            Key::Enter => doc.newline_smart(),
            Key::Tab => doc.indent(mods.shift),
            Key::Backspace => doc.backspace(),
            Key::Delete => doc.delete_fwd(),
            Key::Char(ch) if !mods.ctrl && !mods.cmd && !mods.alt => {
                doc.insert_char(ch);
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
        let _ = spawn_socket_server(p.clone(), ipc_tx, Some(wake_wr.as_raw_fd()));
        Some(p)
    } else {
        None
    };

    // Disable 1003h any-event mouse tracking in editor: eliminates 120Hz mouse-move network spam
    // over remote Rex while keeping click, drag (1002h), double/triple-click, right-click & wheel!
    let term = RawTerminal::enter(true, false)?;
    let mut app = EditorApp::new(root, initial_files, ipc_rx, Arc::clone(&wake_wr));
    let mut sz = TermSize::query(libc::STDIN_FILENO);
    let mut input_buf = Vec::new();
    let mut dirty = true;
    let mut pty_dirty = false;
    let mut last_pty_draw = Instant::now() - Duration::from_secs(1);
    let mut last_theme_poll = Instant::now();
    let mut seen_color_scheme = false;
    let mut last_input_at = Instant::now();

    // If launched with no files and `REXBENCH_INIT_TERM=1` (e.g. `rexbench new`), open a ready
    // integrated terminal tab immediately so the user sees live normal tabs on Row 0 right away!
    if app.docs.is_empty() && std::env::var("REXBENCH_INIT_TERM").ok().as_deref() == Some("1") {
        app.spawn_term_tab(sz);
    }

    loop {
        while let Ok((url, res)) = app.live_open_rx.try_recv() {
            match res {
                Ok(()) => {
                    if app.live_remote_control_off {
                        app.live_remote_control_off = false;
                        dirty = true;
                    }
                }
                Err(err) => {
                    if err.contains("not accepting actions") || err.contains("Remote Control") {
                        // Steady, non-jittering status-bar hint instead of a flashing toast!
                        if !app.live_remote_control_off {
                            app.live_remote_control_off = true;
                            dirty = true;
                        }
                    } else {
                        app.set_msg(format!("Live Server {url} · {err}"));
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
                let is_visible = app.active_term == Some(tid)
                    || (app.split_term_open && app.split_term_id == Some(tid));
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
        while let Ok(msg) = app.ipc_rx.try_recv() {
            match msg {
                IpcMsg::Open {
                    path,
                    line,
                    col,
                    mode,
                    diff_base,
                    ..
                } => {
                    app.open_file(Path::new(&path), line, col, mode.as_deref(), diff_base);
                    dirty = true;
                }
                IpcMsg::Reload { path } => {
                    let root = app.root.clone();
                    for d in &mut app.docs {
                        if path.as_deref().is_none_or(|p| d.path == Path::new(p)) {
                            d.reload(&root);
                        }
                    }
                    dirty = true;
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
                IpcMsg::RefreshTerms => {}
                _ => {}
            }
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
                    if !keep {
                        if let Some(p) = sock_path {
                            let _ = fs::remove_file(p);
                        }
                        drop(app);
                        drop(wake_wr);
                        drop(wake_rd);
                        return Ok(());
                    }
                    if changed {
                        dirty = true;
                    }
                }
                if scroll_v != 0 || scroll_h != 0 {
                    let body_h = app.body_height(ed_sz).max(1);
                    let max_x = app.max_scroll_x(ed_sz);
                    let mag = if scroll_v.abs() == 1 {
                        2
                    } else {
                        (scroll_v.abs() * 3).min(body_h as isize)
                    };
                    let dy = if scroll_v < 0 { -mag } else { mag };
                    let dx = scroll_h * 4;
                    if let Some(doc) = app.cur_mut() {
                        let prev = (doc.scroll_y, doc.scroll_x);
                        doc.scroll_by(dy, dx, body_h, max_x);
                        if (doc.scroll_y, doc.scroll_x) != prev {
                            dirty = true;
                        }
                    }
                }
            }
        }
        if input_buf.as_slice() == b"\x1b" && last_input_at.elapsed() >= Duration::from_millis(25) {
            input_buf.clear();
            let (keep, changed) = app.handle_event(Event::Key(Key::Esc, Modifiers::default()), sz);
            if !keep {
                if let Some(p) = sock_path {
                    let _ = fs::remove_file(p);
                }
                drop(app);
                drop(wake_wr);
                drop(wake_rd);
                return Ok(());
            }
            if changed {
                dirty = true;
            }
        }
    }

    // Autosave any dirty tabs cleanly on pane close
    if app.settings.autosave {
        for d in &mut app.docs {
            if d.dirty && !d.disk_conflict {
                let _ = d.save(false);
            }
        }
    }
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
        let (_tx, rx) = mpsc::channel::<IpcMsg>();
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
        let (_tx, rx) = mpsc::channel::<IpcMsg>();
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
        let (_tx, rx) = mpsc::channel::<IpcMsg>();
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

        assert_eq!(app.docs.len(), 5);
        assert_eq!(app.tab_order.len(), 6);
        assert!(!app.has_top_term());
        assert_eq!(app.tab_order[3], UnifiedTab::Term(tid));
        assert_eq!(app.active_unified_index(), Some(5));

        // Closing doc 1 cleanly shifts doc indices in `tab_order` while preserving terminal tab
        app.close_tab(1);
        assert_eq!(app.docs.len(), 4);
        assert_eq!(app.tab_order.len(), 5);
        assert_eq!(app.tab_order[2], UnifiedTab::Term(tid));
        assert_eq!(app.tab_order[3], UnifiedTab::Doc(2));
        assert_eq!(app.tab_order[4], UnifiedTab::Doc(3));

        // Switching to terminal tab & toggling split is instant in-memory
        app.select_term_tab(tid);
        assert!(app.has_top_term());
        assert_eq!(app.focused_term_id(), Some(tid));

        app.toggle_split_term(sz);
        assert!(app.split_term_open);
        assert!(app.split_layout(sz).is_some());
        assert!(!app.has_top_term());

        // Adding a new terminal from Row 0 (`in_bottom_split = false`) while split is open
        // opens it in the TOP pane while keeping the original terminal in the BOTTOM split!
        app.spawn_term_tab_in(sz, false);
        assert_eq!(app.terms.len(), 2);
        let tid2 = app.terms[1].id;
        assert!(app.split_term_open);
        assert_eq!(app.split_term_id, Some(tid));
        assert_eq!(app.active_term, Some(tid2));
        assert_eq!(app.focused_term_id(), Some(tid2));

        app.close_term_tab(tid2);
        app.toggle_split_term(sz);
        assert!(!app.split_term_open);
        assert!(!app.has_top_term());

        // Closing terminal tab cleans up cleanly
        app.close_term_tab(tid);
        assert!(app.terms.is_empty());
        assert_eq!(app.tab_order.len(), 4);

        drop(app);
        drop(wake_wr);
        drop(wake_rd);
        let _ = fs::remove_dir_all(&dir);
    }
}
