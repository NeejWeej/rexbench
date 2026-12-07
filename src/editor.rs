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
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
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
    IpcMsg, Settings, load_settings, pane_socket, save_current_file, save_focused_editor,
    save_settings, send_msg, spawn_socket_server,
};
use crate::lsp::{
    Diagnostic, LspClient, find_symbol_definition, lint_python_file, server_label_for, word_at_col,
};
use crate::markdown::{RenderedLine, render_markdown};
use crate::rex::{LABEL_SIDEBAR, session_view, whoami, window_blocks};
use crate::syntax::{
    Lang, LexState, Span, advance_lex_state, highlight_line, highlight_line_with_state,
};
use crate::term::{
    Event, Key, Modifiers, MouseBtn, MouseKind, RawTerminal, TermSize, clipboard_get,
    clipboard_set, drain_stdin, parse_events_opts, take_resized,
};
use crate::theme::{LineInput, Rgb, RowBuf, ScreenDiff, Style, Theme, icon_for, str_width, truncate};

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
        } else if lang == Lang::Markdown && req_mode != Some("edit") {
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
        if self.last_disk_check.elapsed() < Duration::from_secs(1) {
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
            let rendered = render_markdown(&self.rope.to_string(), width, theme);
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
    let raw = file_diff(&repo, &rel, base_ref, false);
    if raw.is_empty() {
        vec!["(No differences)".to_string()]
    } else {
        raw.lines().map(String::from).collect()
    }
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
    wake_fd: i32,
    ipc_rx: Receiver<IpcMsg>,
    lint_tx: Sender<PathBuf>,
    diag_rx: Receiver<(PathBuf, Vec<Diagnostic>)>,
    git_tx: Sender<(PathBuf, PathBuf, Option<String>, bool)>,
    git_rx: Receiver<(PathBuf, Option<String>, Option<Vec<String>>)>,
    screen: ScreenDiff,
    had_image: bool,
    last_drawn_view: Option<(PathBuf, DocMode, usize, usize, bool)>,
}

impl EditorApp {
    fn new(
        root: PathBuf,
        initial_files: Vec<(PathBuf, Option<usize>, Option<usize>)>,
        ipc_rx: Receiver<IpcMsg>,
        wake_fd: i32,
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
                    libc::write(wake_fd, &b as *const u8 as *const libc::c_void, 1);
                }
            }
        });

        // Background git HEAD & diff loader so opening files renders in < 1 ms!
        let (git_tx, git_req_rx) = mpsc::channel::<(PathBuf, PathBuf, Option<String>, bool)>();
        let (git_res_tx, git_rx) = mpsc::channel::<(PathBuf, Option<String>, Option<Vec<String>>)>();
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
                    libc::write(wake_fd, &b as *const u8 as *const libc::c_void, 1);
                }
            }
        });

        let (lsp_tx, lsp_rx) = mpsc::channel::<(String, Option<LspClient>)>();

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
            screen: ScreenDiff::default(),
            had_image: false,
            last_drawn_view: None,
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
        let wake_fd = self.wake_fd;
        thread::spawn(move || {
            let client = LspClient::start_for(&root, &ext, &overrides);
            let _ = tx.send((ext, client));
            unsafe {
                let b = 1u8;
                libc::write(wake_fd, &b as *const u8 as *const libc::c_void, 1);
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
            self.queue_git(&p, diff_base, want_diff);
            self.queue_lint(&p, lang);
            self.warm_lsp_for(&p);
        }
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
        let doc = self.docs.remove(idx);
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
                "Closed {fname} · click ↺ Reopen or press Ctrl+Shift+T to undo"
            ));
        }
        if self.active >= self.docs.len() {
            self.active = self.docs.len().saturating_sub(1);
        }
        self.publish_active();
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

    fn bottom_bar_rows(&self) -> usize {
        if self.find_bar.as_ref().is_some_and(|fb| fb.show_replace) {
            2
        } else {
            1
        }
    }

    fn peek_rows(&self, sz: TermSize) -> usize {
        let max_peek = sz.rows.saturating_sub(self.bottom_bar_rows() + 5).min(8);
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
        let bbar = self.bottom_bar_rows();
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
        let bbar = self.bottom_bar_rows();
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
        let showing_image = self.cur().is_some_and(|d| d.mode == DocMode::Image && d.image.is_some());
        if !showing_image && self.had_image {
            prefix.push_str("\x1b_Ga=d,d=a,q=2\x1b\\");
            self.had_image = false;
            self.screen.invalidate();
        } else if showing_image {
            self.had_image = true;
        }

        // Row 0: Clean modern tab strip (active tab melts into canvas with accent bar; no harsh │ dividers)
        if rows >= 1 {
            let mut rb = RowBuf::new(1, cols, t.fg, t.bar_bg);

            let mut right_pills: Vec<(String, TabHit, bool)> = Vec::new();
            if !self.closed_tabs.is_empty() {
                let lbl = if cols >= 64 { " ↺ Reopen " } else { " ↺ " };
                right_pills.push((lbl.into(), TabHit::ReopenTab, false));
            }
            if let Some(spot) = self.back_stack.last() {
                let fname = spot
                    .path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("back");
                right_pills.push((format!(" ◀ {fname}:{} ", spot.line), TabHit::GoBack, true));
            }
            if let Some(d) = self.cur() {
                if d.read_only {
                    right_pills.push((" Unlock Edit ".into(), TabHit::UnlockEdit, true));
                } else if !self.is_trusted() {
                    right_pills.push((" \u{f023} Trust ".into(), TabHit::TrustWorkspace, true));
                }
                if d.lang == Lang::Markdown {
                    let lbl = if d.mode == DocMode::MarkdownPreview {
                        " Edit "
                    } else {
                        " Preview "
                    };
                    right_pills.push((lbl.into(), TabHit::TogglePreview, false));
                }
                if d.mode == DocMode::Edit {
                    right_pills.push((" Wrap ".into(), TabHit::ToggleWrap, self.settings.soft_wrap));
                }
                if d.mode != DocMode::Image && d.mode != DocMode::Binary {
                    let is_diff = d.mode == DocMode::Diff;
                    let has_changes = !d.gutter_marks.is_empty()
                        || (is_diff && d.diff_lines.iter().any(|l| l.starts_with("@@ ")));
                    if has_changes {
                        right_pills.push((" ▲ ".into(), TabHit::HunkPrev, false));
                        right_pills.push((" ▼ ".into(), TabHit::HunkNext, false));
                    }
                    right_pills.push((" Diff ".into(), TabHit::ToggleDiff, is_diff));
                }
                if self.docs.len() > 1 {
                    right_pills.push((" ◫ ".into(), TabHit::PopOut, false));
                }
            }
            let right_w: usize = right_pills.iter().map(|(s, _, _)| str_width(s) + 1).sum();
            let tabs_budget = cols.saturating_sub(right_w + 1);

            for (i, d) in self.docs.iter().enumerate() {
                if rb.used >= tabs_budget {
                    break;
                }
                let is_active = i == self.active;
                let tab_bg = if is_active { t.tab_active_bg } else { t.bar_bg };
                let x0 = rb.used;
                let fname = d
                    .path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("untitled");
                let (glyph, icon_rgb) = icon_for(fname, false, false, t.light);
                let name_st = if is_active {
                    Style::new().fg(t.heading_fg).bg(tab_bg).bold()
                } else {
                    Style::new().fg(t.dim_fg).bg(tab_bg)
                };
                if is_active {
                    rb.push("▎", Style::new().fg(t.accent).bg(tab_bg));
                } else {
                    rb.push(" ", Style::new().bg(tab_bg));
                }
                rb.push(glyph, Style::new().fg(if is_active { icon_rgb } else { t.dim_fg }).bg(tab_bg));
                rb.push(" ", Style::new().bg(tab_bg));
                let max_name = tabs_budget.saturating_sub(rb.used + 5).min(26);
                rb.push(&truncate(fname, max_name), name_st);
                if d.dirty {
                    rb.push(" ●", Style::new().fg(t.unsaved_fg).bg(tab_bg));
                }
                let close_x0 = rb.used;
                rb.push(
                    " × ",
                    Style::new()
                        .fg(if is_active { t.muted_fg } else { t.gutter_fg })
                        .bg(tab_bg),
                );
                let x1 = rb.used;
                self.hits.push(HitBox {
                    row: 0,
                    x0,
                    x1: close_x0,
                    action: TabHit::SelectTab(i),
                });
                self.hits.push(HitBox {
                    row: 0,
                    x0: close_x0,
                    x1,
                    action: TabHit::CloseTab(i),
                });
                rb.push(" ", Style::new().bg(t.bar_bg));
            }

            if cols > rb.used + right_w {
                rb.push(&" ".repeat(cols - rb.used - right_w), Style::new().bg(t.bar_bg));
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

        // Body rows: 1 .. 1 + body_h (reserving rows for bottom bar, optional hunk peek, or horizontal scrollbar)
        let bbar_rows = self.bottom_bar_rows();
        let peek_h = self.peek_rows(sz);
        let hscroll = self.hscroll_layout(sz);
        let has_hscroll = hscroll.is_some();
        let body_h = rows.saturating_sub(1 + bbar_rows + peek_h + if has_hscroll { 1 } else { 0 });
        let mut cursor_screen: Option<(usize, usize)> = None;
        self.wrap_rows.clear();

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

        // Bottom status bar (or 1-row Find / 2-row Find & Replace bar)
        if rows >= 2 {
            let bar_start = rows.saturating_sub(bbar_rows);
            self.draw_status_bar(&mut screen_rows, bar_start, cols, &t);
        }

        // Hardware GPU scroll-region acceleration (DECSTBM) when vertically scrolling the same doc!
        let cur_view = self.cur().map(|d| {
            (
                d.path.clone(),
                d.mode,
                d.scroll_y,
                d.scroll_x,
                has_hscroll || self.settings.soft_wrap || peek_h > 0 || bbar_rows > 1,
            )
        });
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

        let diff_body = self.screen.diff(cols, screen_rows);

        // Show or hide terminal caret
        if let Some((cy, cx)) = cursor_screen {
            suffix.push_str(&format!("\x1b[{};{}H\x1b[5 q\x1b[?25h", cy + 1, cx + 1));
        } else {
            suffix.push_str("\x1b[?25l");
        }

        if !prefix.is_empty() || !diff_body.is_empty() || !suffix.is_empty() {
            let mut frame = String::with_capacity(prefix.len() + diff_body.len() + suffix.len());
            frame.push_str(&prefix);
            frame.push_str(&diff_body);
            frame.push_str(&suffix);
            let _ = term.write_all(&frame);
        }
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
                    for ch in sp.text.chars() {
                        if is_caret_row && char_i == doc.col {
                            cursor_x = gw + vis_col.saturating_sub(doc.scroll_x);
                        }
                        let ch_str: String = if ch == '\t' {
                            "    ".to_string()
                        } else {
                            ch.to_string()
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
                            rb.push(&ch_str, st);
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
                rb.push(&" ".repeat(gw), Style::new().bg(t.bg));
            }

            if cols > 1 {
                let target_pad = cols - 1;
                if rb.used < target_pad {
                    rb.push(&" ".repeat(target_pad - rb.used), Style::new().bg(if line_idx < total { row_bg } else { t.bg }));
                }
                let on_thumb = thumb_h > 0 && i >= thumb_y && i < thumb_y + thumb_h;
                rb.push(
                    if on_thumb { "┃" } else { " " },
                    Style::new().fg(t.thumb_fg).bg(t.bg),
                );
            }
            rows_out.push(rb.finish(t.bg));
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
                let mut rb = RowBuf::new(screen_i + 2, cols, t.fg, t.bg);
                if cols > 1 {
                    let target_pad = cols - 1;
                    rb.push(&" ".repeat(target_pad), Style::new().bg(t.bg));
                    let on_thumb = thumb_h > 0 && screen_i >= thumb_y && screen_i < thumb_y + thumb_h;
                    rb.push(
                        if on_thumb { "┃" } else { " " },
                        Style::new().fg(t.thumb_fg).bg(t.bg),
                    );
                }
                rows_out.push(rb.finish(t.bg));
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
                    if pad > 0 {
                        rb.push(&" ".repeat(pad), Style::new().bg(row_bg));
                    }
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

                if cols > 1 {
                    let target_pad = cols - 1;
                    if rb.used < target_pad {
                        rb.push(&" ".repeat(target_pad - rb.used), Style::new().bg(row_bg));
                    }
                    let on_thumb = thumb_h > 0 && screen_i >= thumb_y && screen_i < thumb_y + thumb_h;
                    rb.push(
                        if on_thumb { "┃" } else { " " },
                        Style::new().fg(t.thumb_fg).bg(t.bg),
                    );
                }
                rows_out.push(rb.finish(t.bg));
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
        let doc = &mut self.docs[self.active];
        let total = doc.diff_lines.len();
        let text_w = cols.saturating_sub(2).max(1);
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
            if let Some(line) = doc.diff_lines.get(doc.scroll_y + i) {
                let spans = highlight_line(line, Lang::Diff, t);
                row_bg = spans.first().and_then(|s| s.style.bg).unwrap_or(t.bg);
                rb.push(" ", Style::new().bg(row_bg));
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
            if cols > 1 {
                let target_pad = cols - 1;
                if rb.used < target_pad {
                    rb.push(&" ".repeat(target_pad - rb.used), Style::new().bg(row_bg));
                }
                let on_thumb = thumb_h > 0 && i >= thumb_y && i < thumb_y + thumb_h;
                rb.push(
                    if on_thumb { "┃" } else { " " },
                    Style::new().fg(t.thumb_fg).bg(t.bg),
                );
            }
            rows_out.push(rb.finish(t.bg));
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
            if let Some(seq) = render_kitty_image(img, (self.active as u32) + 10, 0, 1, cols, body_h, cell_px) {
                suffix.push_str(&seq);
            }
        } else {
            let mut rb = RowBuf::new(body_h / 2 + 2, cols, t.dim_fg, t.bg);
            rb.push("  Unable to preview image (install ImageMagick for non-PNG formats)", Style::new().fg(t.dim_fg).bg(t.bg));
            if let Some(slot) = rows_out.get_mut(body_h / 2) {
                *slot = rb.finish(t.bg);
            }
        }
    }

    fn draw_status_bar(&mut self, rows_out: &mut Vec<String>, row_idx: usize, cols: usize, t: &Theme) {
        if let Some(mut fb) = self.find_bar.take() {
            let (cur_m, total_m) = self.count_find_matches(fb.query.as_str(), fb.case_sensitive);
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
                rb.push(" ", Style::new().bg(t.bar_bg));
                rb.push(
                    &truncate(msg, cols.saturating_sub(2)),
                    Style::new().fg(t.heading_fg).bg(t.bar_bg),
                );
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

        let right = if doc.mode == DocMode::Image {
            if let Some(ref img) = doc.image {
                format!("{}×{}  Image ", img.width, img.height)
            } else {
                "Image ".into()
            }
        } else if doc.mode == DocMode::MarkdownPreview {
            "Preview · click Edit to edit ".into()
        } else if doc.mode == DocMode::Diff {
            "Git Diff ".into()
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

        let left_budget = cols.saturating_sub(rb.used + str_width(&right) + 3);
        if let Some(d) = cur_diag {
            rb.push("· ", Style::new().fg(t.dim_fg).bg(t.bar_bg));
            rb.push(
                &truncate(&d.message, left_budget),
                Style::new()
                    .fg(if d.is_error { t.err_fg } else { t.warn_fg })
                    .bg(t.bar_bg),
            );
        } else if left_budget > 4 {
            rb.push("· ", Style::new().fg(t.dim_fg).bg(t.bar_bg));
            rb.push(
                &truncate(&rel, left_budget),
                Style::new().fg(t.muted_fg).bg(t.bar_bg),
            );
        }

        let rw = str_width(&right);
        if cols > rb.used + rw {
            rb.push(&" ".repeat(cols - rb.used - rw), Style::new().bg(t.bar_bg));
            rb.push(&right, Style::new().fg(t.dim_fg).bg(t.bar_bg));
        }

        rows_out.push(rb.finish(t.bar_bg));
        if let Some(h) = diag_hit {
            self.hits.push(h);
        }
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
                if let Some(ref mut fb) = self.find_bar {
                    if fb.focus_replace {
                        fb.replace.insert_str(&text);
                    } else if fb.query.insert_str(&text) {
                        self.find_next(true);
                    }
                } else if let Some(doc) = self.cur_mut() {
                    if doc.mode == DocMode::Edit {
                        if doc.read_only {
                            self.set_msg("External file is read-only · click [ Unlock Edit ] to edit");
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
                match kind {
                    MouseKind::Move => return (true, false),
                    MouseKind::ScrollUp => {
                        let body_h = self.body_height(sz);
                        let max_x = self.max_scroll_x(sz);
                        let on_hbar = self.hscroll_layout(sz).is_some_and(|(hr, ..)| row == hr);
                        if let Some(doc) = self.cur_mut() {
                            if mods.shift || on_hbar {
                                doc.scroll_by(0, -4, body_h, max_x);
                            } else {
                                doc.scroll_by(-1, 0, body_h, max_x);
                            }
                        }
                    }
                    MouseKind::ScrollDown => {
                        let body_h = self.body_height(sz);
                        let max_x = self.max_scroll_x(sz);
                        let on_hbar = self.hscroll_layout(sz).is_some_and(|(hr, ..)| row == hr);
                        if let Some(doc) = self.cur_mut() {
                            if mods.shift || on_hbar {
                                doc.scroll_by(0, 4, body_h, max_x);
                            } else {
                                doc.scroll_by(1, 0, body_h, max_x);
                            }
                        }
                    }
                    MouseKind::ScrollLeft => {
                        let body_h = self.body_height(sz);
                        let max_x = self.max_scroll_x(sz);
                        if let Some(doc) = self.cur_mut() {
                            doc.scroll_by(0, -4, body_h, max_x);
                        }
                    }
                    MouseKind::ScrollRight => {
                        let body_h = self.body_height(sz);
                        let max_x = self.max_scroll_x(sz);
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
                                if let TabHit::SelectTab(i) | TabHit::CloseTab(i) = hit.action {
                                    self.close_tab(i);
                                }
                            }
                        }
                    }
                    MouseKind::Down(MouseBtn::Right) => {
                        let body_end = 1 + self.body_height(sz);
                        if row >= 1 && row < body_end {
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
                            self.run_hit(hit.action);
                            return (true, true);
                        }
                        // Click on bottom horizontal scrollbar (arrows or track)
                        if let Some((hrow, left_x, track_x0, track_x1, _, max_x)) = self.hscroll_layout(sz) {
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
                                self.jump_hscrollbar(col, sz);
                                self.dragging_hscrollbar = true;
                                return (true, true);
                            }
                        }
                        let body_end = 1 + self.body_height(sz);
                        if row >= 1 && row < body_end && !self.docs.is_empty() {
                            // Click on right-edge scrollbar jumps directly to that spot in the file
                            if col + 1 >= sz.cols {
                                self.jump_scrollbar(row, sz);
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
                            self.jump_hscrollbar(col, sz);
                            return (true, true);
                        }
                        if self.dragging_scrollbar && !self.docs.is_empty() {
                            self.jump_scrollbar(row, sz);
                            return (true, true);
                        }
                        let body_end = 1 + self.body_height(sz);
                        if self.dragging && row >= 1 && row < body_end && !self.docs.is_empty() {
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
                        let was_hdrag = self.dragging_hscrollbar;
                        self.dragging = false;
                        self.dragging_scrollbar = false;
                        self.dragging_hscrollbar = false;
                        if let Some(ref mut fb) = self.find_bar {
                            fb.dragging = false;
                        }
                        return (true, was_hdrag);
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

    fn run_hit(&mut self, action: TabHit) {
        match action {
            TabHit::SelectTab(i) => {
                if i < self.docs.len() {
                    self.active = i;
                    self.hunk_peek = None;
                    self.info_peek = None;
                    self.publish_active();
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
        }
    }

    fn handle_key(&mut self, key: Key, mods: Modifiers, sz: TermSize) -> bool {
        let primary = mods.cmd || mods.ctrl;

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
            self.run_hit(TabHit::ToggleWrap);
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
                    if !self.docs.is_empty() {
                        self.active = (self.active + self.docs.len() - 1) % self.docs.len();
                        self.publish_active();
                    }
                    return true;
                }
                Key::PageDown => {
                    if !self.docs.is_empty() {
                        self.active = (self.active + 1) % self.docs.len();
                        self.publish_active();
                    }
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

    // Disable 1003h any-event mouse tracking in editor: eliminates 120Hz mouse-move network spam
    // over remote Rex while keeping click, drag (1002h), double/triple-click, right-click & wheel!
    let term = RawTerminal::enter(true, false)?;
    let mut app = EditorApp::new(root, initial_files, ipc_rx, pipe_fds[1]);
    let mut sz = TermSize::query(libc::STDIN_FILENO);
    let mut input_buf = Vec::new();
    let mut dirty = true;
    let mut last_theme_poll = Instant::now();
    let mut last_input_at = Instant::now();

    loop {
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
                _ => {}
            }
        }

        // Autosave + debounced gutter diff + disk reload check
        let autosave = app.settings.autosave;
        let root_clone = app.root.clone();
        let mut to_lint = Vec::new();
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
                    dirty = true;
                }
            }
            if d.check_disk(&root_clone) {
                dirty = true;
            }
        }
        for (p, lang) in to_lint {
            app.queue_lint(&p, lang);
        }

        // Always verify live terminal size (<1µs ioctl) so missed SIGWINCH can never stale-clamp scroll!
        let cur_sz = TermSize::query(libc::STDIN_FILENO);
        if take_resized() || cur_sz != sz {
            sz = cur_sz;
            app.screen.invalidate();
            dirty = true;
        }
        // Only poll OSC 10/11 when idle so replies never interleave with active scrolling!
        if last_theme_poll.elapsed() >= Duration::from_secs(3)
            && last_input_at.elapsed() >= Duration::from_millis(500)
        {
            last_theme_poll = Instant::now();
            term.query_theme();
        }
        if dirty {
            app.draw(&term, sz);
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
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, 250) };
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
                let hbar_row = app.hscroll_layout(sz).map(|(hr, ..)| hr);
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
                        term.query_theme();
                    }
                    let (keep, changed) = app.handle_event(ev, sz);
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
                    let body_h = app.body_height(sz).max(1);
                    let max_x = app.max_scroll_x(sz);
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
    unsafe {
        libc::close(pipe_fds[0]);
        libc::close(pipe_fds[1]);
    }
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

        let (_tx, rx) = mpsc::channel::<IpcMsg>();
        let mut app = EditorApp::new(dir.clone(), Vec::new(), rx, -1);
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

        let (_tx, rx) = mpsc::channel::<IpcMsg>();
        let mut app = EditorApp::new(dir.clone(), Vec::new(), rx, -1);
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
}
