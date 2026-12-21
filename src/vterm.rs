//! Zero-dependency embedded POSIX PTY + VT100/xterm-256color/truecolor terminal emulator.
//!
//! Powers VS Code-style integrated terminal tabs directly inside `rb-editor`:
//! - Instant 0ms switching between file tabs and terminal tabs (no Rex layout thrashing)
//! - Full ANSI/256-color/24-bit truecolor, alternate screen (`?1049h`), scroll regions,
//!   4,000-line scrollback, UTF-8 + wide characters, OSC 0/2 live titles, OSC 8 hyperlinks,
//!   OSC 10/11 live theme replies, DSR/DA1 replies, bracketed paste, and child TUI mouse.
//! - Async-signal-safe PTY spawning via `posix_openpt` + `CommandExt::pre_exec` (works on
//!   Linux x86_64/arm64 and macOS arm64 with zero extra crates).

use std::collections::VecDeque;
use std::ffi::CStr;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::io::RawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::SyncSender;
use std::sync::{Arc, Mutex};
use std::thread;

use serde::{Deserialize, Serialize};
use unicode_width::UnicodeWidthChar;

use crate::term::{Key, Modifiers, MouseBtn, MouseKind};
use crate::theme::{Rgb, RowBuf, Style, Theme};

const MAX_SCROLLBACK: usize = 4000;
const MAX_TRANSFER_SCROLLBACK: usize = 1500;
const MAX_OSC_LEN: usize = 4096;
const MAX_LINKS: usize = 256;
const MAX_PENDING_REPLIES: usize = 512;

static PTY_OPEN_LOCK: Mutex<()> = Mutex::new(());

const FL_BOLD: u8 = 1 << 0;
const FL_DIM: u8 = 1 << 1;
const FL_ITALIC: u8 = 1 << 2;
const FL_UNDERLINE: u8 = 1 << 3;
const FL_INVERSE: u8 = 1 << 4;
const FL_STRIKE: u8 = 1 << 5;
const FL_WIDE_CONT: u8 = 1 << 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum TermColor {
    #[default]
    Default,
    Indexed(u8),
    Rgb(u8, u8, u8),
}

impl TermColor {
    pub fn to_rgb(self, default: Rgb, theme: &Theme) -> Rgb {
        match self {
            Self::Default => default,
            Self::Rgb(r, g, b) => Rgb(r, g, b),
            Self::Indexed(idx) => indexed_color(idx, theme.light),
        }
    }
}

fn indexed_color(idx: u8, light: bool) -> Rgb {
    if idx < 16 {
        let dark_pal: [u32; 16] = [
            0x282c34, 0xe06c75, 0x98c379, 0xe5c07b, 0x61afef, 0xc678dd, 0x56b6c2, 0xd4d4d8,
            0x636d83, 0xf2777a, 0xa9dc76, 0xffd866, 0x78dce8, 0xd580ff, 0x70e1e8, 0xffffff,
        ];
        let light_pal: [u32; 16] = [
            0x24292f, 0xcf222e, 0x1a7f37, 0x9a6700, 0x0969da, 0x8250df, 0x1b7c83, 0x6e7781,
            0x57606a, 0xa40e26, 0x2da44e, 0xbf8700, 0x218bff, 0xa475f9, 0x3192aa, 0x1f2328,
        ];
        let hex = if light {
            light_pal[idx as usize]
        } else {
            dark_pal[idx as usize]
        };
        return Rgb::hex(hex);
    }
    if idx < 232 {
        let v = idx - 16;
        let r = v / 36;
        let g = (v % 36) / 6;
        let b = v % 6;
        let scale = |c: u8| if c == 0 { 0 } else { 55 + c * 40 };
        return Rgb(scale(r), scale(g), scale(b));
    }
    let g = 8 + (idx - 232) * 10;
    Rgb(g, g, g)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cell {
    pub ch: char,
    pub fg: TermColor,
    pub bg: TermColor,
    pub flags: u8,
    pub link_id: u16,
}

impl Default for Cell {
    fn default() -> Self {
        Self {
            ch: ' ',
            fg: TermColor::Default,
            bg: TermColor::Default,
            flags: 0,
            link_id: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
struct CursorSave {
    row: usize,
    col: usize,
    fg: TermColor,
    bg: TermColor,
    flags: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParseState {
    Ground,
    Esc,
    EscIgnoreOne,
    Csi,
    Osc,
    OscEsc,
    StringIgnore,
    StringIgnoreEsc,
}

/// Pure VT100 / xterm terminal emulator state machine (independent of OS PTY, easy to unit-test).
pub struct VTerm {
    pub cols: usize,
    pub rows: usize,
    grid: Vec<Vec<Cell>>,
    alt_grid: Vec<Vec<Cell>>,
    pub in_alt: bool,
    scrollback: VecDeque<Vec<Cell>>,
    pub scroll_offset: usize,

    pub cur_row: usize,
    pub cur_col: usize,
    pending_wrap: bool,
    scroll_top: usize,
    scroll_bottom: usize,

    fg: TermColor,
    bg: TermColor,
    flags: u8,
    active_link: u16,
    links: Vec<String>,

    saved: CursorSave,
    alt_saved: CursorSave,

    pub cursor_visible: bool,
    pub app_cursor_keys: bool,
    pub bracketed_paste: bool,
    pub mouse_mode: u16, // 0, 1000, 1002, 1003
    pub mouse_sgr: bool,
    auto_wrap: bool,
    origin_mode: bool,

    pub title: String,
    pub cwd: Option<PathBuf>,

    // Parser state
    state: ParseState,
    csi_buf: Vec<u8>,
    osc_buf: Vec<u8>,
    utf8_buf: [u8; 4],
    utf8_len: usize,
    utf8_need: usize,

    // Outbound responses to write back to the PTY (DSR, DA1, OSC 10/11)
    pub pending_replies: Vec<u8>,
    pub theme_fg: Rgb,
    pub theme_bg: Rgb,
    /// Full-pane primary-screen upward scroll count accumulated since last draw (for DECSTBM).
    pub pending_scroll_up: usize,
}

impl VTerm {
    pub fn new(cols: usize, rows: usize, fg: Rgb, bg: Rgb) -> Self {
        let cols = cols.max(2);
        let rows = rows.max(1);
        let blank_grid = |r, c| vec![vec![Cell::default(); c]; r];
        Self {
            cols,
            rows,
            grid: blank_grid(rows, cols),
            alt_grid: blank_grid(rows, cols),
            in_alt: false,
            scrollback: VecDeque::new(),
            scroll_offset: 0,
            cur_row: 0,
            cur_col: 0,
            pending_wrap: false,
            scroll_top: 0,
            scroll_bottom: rows - 1,
            fg: TermColor::Default,
            bg: TermColor::Default,
            flags: 0,
            active_link: 0,
            links: Vec::new(),
            saved: CursorSave::default(),
            alt_saved: CursorSave::default(),
            cursor_visible: true,
            app_cursor_keys: false,
            bracketed_paste: false,
            mouse_mode: 0,
            mouse_sgr: false,
            auto_wrap: true,
            origin_mode: false,
            title: String::new(),
            cwd: None,
            state: ParseState::Ground,
            csi_buf: Vec::with_capacity(64),
            osc_buf: Vec::with_capacity(128),
            utf8_buf: [0; 4],
            utf8_len: 0,
            utf8_need: 0,
            pending_replies: Vec::new(),
            theme_fg: fg,
            theme_bg: bg,
            pending_scroll_up: 0,
        }
    }

    pub fn take_pending_scroll_up(&mut self) -> usize {
        std::mem::take(&mut self.pending_scroll_up)
    }

    pub fn set_theme_colors(&mut self, fg: Rgb, bg: Rgb) {
        self.theme_fg = fg;
        self.theme_bg = bg;
    }

    pub fn snapshot(&self) -> VTermSnapshot {
        let trim_row = |row: &[Cell]| -> Vec<Cell> {
            let def = Cell::default();
            let end = row
                .iter()
                .rposition(|c| *c != def)
                .map(|i| i + 1)
                .unwrap_or(0);
            row[..end].to_vec()
        };
        let sb_skip = self.scrollback.len().saturating_sub(MAX_TRANSFER_SCROLLBACK);
        let scrollback: Vec<Vec<Cell>> = self
            .scrollback
            .iter()
            .skip(sb_skip)
            .map(|r| trim_row(r))
            .collect();
        VTermSnapshot {
            cols: self.cols,
            rows: self.rows,
            grid: self.grid.iter().map(|r| trim_row(r)).collect(),
            alt_grid: self.alt_grid.iter().map(|r| trim_row(r)).collect(),
            in_alt: self.in_alt,
            scrollback,
            scroll_offset: self.scroll_offset.min(MAX_TRANSFER_SCROLLBACK),
            cur_row: self.cur_row,
            cur_col: self.cur_col,
            pending_wrap: self.pending_wrap,
            scroll_top: self.scroll_top,
            scroll_bottom: self.scroll_bottom,
            fg: self.fg,
            bg: self.bg,
            flags: self.flags,
            active_link: self.active_link,
            links: self.links.clone(),
            saved: self.saved,
            alt_saved: self.alt_saved,
            cursor_visible: self.cursor_visible,
            app_cursor_keys: self.app_cursor_keys,
            bracketed_paste: self.bracketed_paste,
            mouse_mode: self.mouse_mode,
            mouse_sgr: self.mouse_sgr,
            auto_wrap: self.auto_wrap,
            origin_mode: self.origin_mode,
            title: self.title.clone(),
            cwd: self.cwd.as_ref().map(|p| p.display().to_string()),
        }
    }

    pub fn from_snapshot(snap: VTermSnapshot, fg: Rgb, bg: Rgb) -> Self {
        let cols = snap.cols.max(2);
        let rows = snap.rows.max(1);
        let pad_row = |mut r: Vec<Cell>| -> Vec<Cell> {
            r.truncate(cols);
            if r.len() < cols {
                r.resize(cols, Cell::default());
            }
            r
        };
        let mut grid: Vec<Vec<Cell>> = snap.grid.into_iter().take(rows).map(pad_row).collect();
        while grid.len() < rows {
            grid.push(vec![Cell::default(); cols]);
        }
        let mut alt_grid: Vec<Vec<Cell>> = snap.alt_grid.into_iter().take(rows).map(pad_row).collect();
        while alt_grid.len() < rows {
            alt_grid.push(vec![Cell::default(); cols]);
        }
        let scrollback: VecDeque<Vec<Cell>> = snap
            .scrollback
            .into_iter()
            .take(MAX_SCROLLBACK)
            .map(pad_row)
            .collect();
        let sb_len = scrollback.len();
        let scroll_top = snap.scroll_top.min(rows - 1);
        let scroll_bottom = snap.scroll_bottom.min(rows - 1).max(scroll_top);
        Self {
            cols,
            rows,
            grid,
            alt_grid,
            in_alt: snap.in_alt,
            scrollback,
            scroll_offset: snap.scroll_offset.min(sb_len),
            cur_row: snap.cur_row.min(rows - 1),
            cur_col: snap.cur_col.min(cols - 1),
            pending_wrap: snap.pending_wrap,
            scroll_top,
            scroll_bottom,
            fg: snap.fg,
            bg: snap.bg,
            flags: snap.flags,
            active_link: snap.active_link,
            links: snap.links,
            saved: snap.saved,
            alt_saved: snap.alt_saved,
            cursor_visible: snap.cursor_visible,
            app_cursor_keys: snap.app_cursor_keys,
            bracketed_paste: snap.bracketed_paste,
            mouse_mode: snap.mouse_mode,
            mouse_sgr: snap.mouse_sgr,
            auto_wrap: snap.auto_wrap,
            origin_mode: snap.origin_mode,
            title: snap.title,
            cwd: snap.cwd.map(PathBuf::from),
            state: ParseState::Ground,
            csi_buf: Vec::with_capacity(64),
            osc_buf: Vec::with_capacity(128),
            utf8_buf: [0; 4],
            utf8_len: 0,
            utf8_need: 0,
            pending_replies: Vec::new(),
            theme_fg: fg,
            theme_bg: bg,
            pending_scroll_up: 0,
        }
    }

    pub fn scrollback_len(&self) -> usize {
        if self.in_alt {
            0
        } else {
            self.scrollback.len()
        }
    }

    pub fn max_scroll(&self) -> usize {
        self.scrollback_len()
    }

    pub fn scroll_up(&mut self, lines: usize) {
        if self.in_alt {
            return;
        }
        self.scroll_offset = (self.scroll_offset + lines).min(self.scrollback.len());
        self.pending_scroll_up = 0;
    }

    pub fn scroll_down(&mut self, lines: usize) {
        self.scroll_offset = self.scroll_offset.saturating_sub(lines);
        self.pending_scroll_up = 0;
    }

    pub fn scroll_to_bottom(&mut self) {
        self.scroll_offset = 0;
        self.pending_scroll_up = 0;
    }

    pub fn resize(&mut self, new_cols: usize, new_rows: usize) {
        let new_cols = new_cols.max(2);
        let new_rows = new_rows.max(1);
        if new_cols == self.cols && new_rows == self.rows {
            return;
        }
        self.pending_scroll_up = 0;
        let mut cur_row = self.cur_row;
        let mut resize_grid = |g: &mut Vec<Vec<Cell>>, push_sb: Option<&mut VecDeque<Vec<Cell>>>| {
            // If shrinking height on primary screen and cursor would be pushed off bottom,
            // scroll top lines into scrollback so the prompt stays visible!
            if let Some(sb) = push_sb {
                if new_rows < g.len() && cur_row >= new_rows {
                    let drop_n = (cur_row + 1 - new_rows).min(g.len() - new_rows);
                    for _ in 0..drop_n {
                        let line = g.remove(0);
                        sb.push_back(line);
                        if sb.len() > MAX_SCROLLBACK {
                            sb.pop_front();
                        }
                    }
                    cur_row = cur_row.saturating_sub(drop_n);
                }
            }
            for row in g.iter_mut() {
                row.resize(new_cols, Cell::default());
            }
            while g.len() < new_rows {
                g.push(vec![Cell::default(); new_cols]);
            }
            g.truncate(new_rows);
        };

        if self.in_alt {
            resize_grid(&mut self.alt_grid, None);
            resize_grid(&mut self.grid, None);
        } else {
            let mut sb = std::mem::take(&mut self.scrollback);
            resize_grid(&mut self.grid, Some(&mut sb));
            self.scrollback = sb;
            resize_grid(&mut self.alt_grid, None);
        }
        self.cur_row = cur_row;

        self.cols = new_cols;
        self.rows = new_rows;
        self.cur_row = self.cur_row.min(new_rows - 1);
        self.cur_col = self.cur_col.min(new_cols - 1);
        self.pending_wrap = false;
        self.scroll_top = 0;
        self.scroll_bottom = new_rows - 1;
        self.scroll_offset = self.scroll_offset.min(self.scrollback.len());
    }

    fn active_grid(&self) -> &[Vec<Cell>] {
        if self.in_alt {
            &self.alt_grid
        } else {
            &self.grid
        }
    }

    fn active_grid_mut(&mut self) -> &mut Vec<Vec<Cell>> {
        if self.in_alt {
            &mut self.alt_grid
        } else {
            &mut self.grid
        }
    }

    fn blank_cell(&self) -> Cell {
        Cell {
            ch: ' ',
            fg: TermColor::Default,
            bg: self.bg,
            flags: 0,
            link_id: 0,
        }
    }

    pub fn link_url(&self, link_id: u16) -> Option<&str> {
        if link_id == 0 {
            return None;
        }
        self.links.get((link_id - 1) as usize).map(|s| s.as_str())
    }

    /// Return the row of cells visible at `view_row` (0..self.rows) taking `scroll_offset` into account.
    pub fn visible_row(&self, view_row: usize) -> Option<&[Cell]> {
        if view_row >= self.rows {
            return None;
        }
        if self.in_alt || self.scroll_offset == 0 {
            return self.active_grid().get(view_row).map(|r| r.as_slice());
        }
        let sb_len = self.scrollback.len();
        let start = sb_len.saturating_sub(self.scroll_offset);
        let idx = start + view_row;
        if idx < sb_len {
            self.scrollback.get(idx).map(|r| r.as_slice())
        } else {
            self.grid.get(idx - sb_len).map(|r| r.as_slice())
        }
    }

    /// Extract plain text from a viewport selection `((r0, c0), (r1, c1))` (inclusive/exclusive).
    pub fn extract_selection(&self, a: (usize, usize), b: (usize, usize)) -> String {
        let (start, end) = if a <= b { (a, b) } else { (b, a) };
        let mut lines = Vec::new();
        for r in start.0..=end.0.min(self.rows.saturating_sub(1)) {
            let Some(cells) = self.visible_row(r) else {
                continue;
            };
            let c0 = if r == start.0 { start.1 } else { 0 };
            let c1 = if r == end.0 {
                end.1.min(cells.len())
            } else {
                cells.len()
            };
            let mut s = String::new();
            for c in c0..c1 {
                if (cells[c].flags & FL_WIDE_CONT) == 0 {
                    s.push(cells[c].ch);
                }
            }
            lines.push(s.trim_end_matches(' ').to_string());
        }
        lines.join("\n")
    }

    /// Feed raw bytes from the PTY master into the terminal state machine.
    pub fn process(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.feed_byte(b);
        }
    }

    fn feed_byte(&mut self, b: u8) {
        // Handle in-progress multi-byte UTF-8 only in Ground state
        if self.state == ParseState::Ground && self.utf8_need > 0 {
            if (b & 0xC0) == 0x80 {
                self.utf8_buf[self.utf8_len] = b;
                self.utf8_len += 1;
                if self.utf8_len == self.utf8_need {
                    if let Ok(s) = std::str::from_utf8(&self.utf8_buf[..self.utf8_len]) {
                        if let Some(ch) = s.chars().next() {
                            self.put_char(ch);
                        }
                    }
                    self.utf8_len = 0;
                    self.utf8_need = 0;
                }
                return;
            } else {
                // Broken UTF-8 sequence — reset and re-process current byte
                self.utf8_len = 0;
                self.utf8_need = 0;
            }
        }

        match self.state {
            ParseState::Ground => match b {
                0x1b => self.state = ParseState::Esc,
                b'\r' => {
                    self.cur_col = 0;
                    self.pending_wrap = false;
                }
                b'\n' | 0x0b | 0x0c => self.linefeed(),
                0x08 => {
                    self.pending_wrap = false;
                    self.cur_col = self.cur_col.saturating_sub(1);
                }
                b'\t' => {
                    self.pending_wrap = false;
                    let next = ((self.cur_col / 8) + 1) * 8;
                    self.cur_col = next.min(self.cols - 1);
                }
                0x07 | 0x00 | 0x0e | 0x0f => {} // BEL, NUL, SO/SI
                0x20..=0x7e => self.put_char(b as char),
                0xC2..=0xDF => {
                    self.utf8_buf[0] = b;
                    self.utf8_len = 1;
                    self.utf8_need = 2;
                }
                0xE0..=0xEF => {
                    self.utf8_buf[0] = b;
                    self.utf8_len = 1;
                    self.utf8_need = 3;
                }
                0xF0..=0xF4 => {
                    self.utf8_buf[0] = b;
                    self.utf8_len = 1;
                    self.utf8_need = 4;
                }
                _ => {}
            },
            ParseState::Esc => match b {
                b'[' => {
                    self.csi_buf.clear();
                    self.state = ParseState::Csi;
                }
                b']' => {
                    self.osc_buf.clear();
                    self.state = ParseState::Osc;
                }
                b'P' | b'_' | b'^' | b'X' => {
                    self.state = ParseState::StringIgnore;
                }
                b'(' | b')' | b'*' | b'+' | b'#' | b'%' => {
                    self.state = ParseState::EscIgnoreOne;
                }
                b'7' => {
                    self.save_cursor();
                    self.state = ParseState::Ground;
                }
                b'8' => {
                    self.restore_cursor();
                    self.state = ParseState::Ground;
                }
                b'D' => {
                    self.linefeed();
                    self.state = ParseState::Ground;
                }
                b'E' => {
                    self.cur_col = 0;
                    self.linefeed();
                    self.state = ParseState::Ground;
                }
                b'M' => {
                    self.reverse_index();
                    self.state = ParseState::Ground;
                }
                b'c' => {
                    self.reset();
                    self.state = ParseState::Ground;
                }
                _ => {
                    self.state = ParseState::Ground;
                }
            },
            ParseState::EscIgnoreOne => {
                self.state = ParseState::Ground;
            }
            ParseState::Csi => {
                if (0x40..=0x7e).contains(&b) {
                    let params = std::mem::take(&mut self.csi_buf);
                    self.state = ParseState::Ground;
                    self.dispatch_csi(&params, b);
                } else if b == 0x1b {
                    self.csi_buf.clear();
                    self.state = ParseState::Esc;
                } else if b == 0x18 || b == 0x1a {
                    self.csi_buf.clear();
                    self.state = ParseState::Ground;
                } else if self.csi_buf.len() < 128 {
                    self.csi_buf.push(b);
                }
            }
            ParseState::Osc => match b {
                0x07 => {
                    let payload = std::mem::take(&mut self.osc_buf);
                    self.state = ParseState::Ground;
                    self.dispatch_osc(&payload);
                }
                0x1b => self.state = ParseState::OscEsc,
                _ => {
                    if self.osc_buf.len() < MAX_OSC_LEN {
                        self.osc_buf.push(b);
                    }
                }
            },
            ParseState::OscEsc => {
                if b == b'\\' {
                    let payload = std::mem::take(&mut self.osc_buf);
                    self.state = ParseState::Ground;
                    self.dispatch_osc(&payload);
                } else {
                    self.osc_buf.clear();
                    self.state = ParseState::Ground;
                    self.feed_byte(b);
                }
            }
            ParseState::StringIgnore => {
                if b == 0x1b {
                    self.state = ParseState::StringIgnoreEsc;
                } else if b == 0x07 {
                    self.state = ParseState::Ground;
                }
            }
            ParseState::StringIgnoreEsc => {
                if b == b'\\' {
                    self.state = ParseState::Ground;
                } else {
                    self.state = ParseState::StringIgnore;
                }
            }
        }
    }

    fn put_char(&mut self, ch: char) {
        let width = UnicodeWidthChar::width(ch).unwrap_or(1);
        if width == 0 {
            return;
        }
        if self.pending_wrap {
            if self.auto_wrap {
                self.cur_col = 0;
                self.linefeed();
            }
            self.pending_wrap = false;
        }
        if width == 2 && self.cur_col + 1 >= self.cols && self.auto_wrap {
            // Wide char doesn't fit on last column — wrap to next line
            let row = self.cur_row;
            let col = self.cur_col;
            let blank = self.blank_cell();
            self.active_grid_mut()[row][col] = blank;
            self.cur_col = 0;
            self.linefeed();
        }
        let r = self.cur_row;
        let c = self.cur_col;
        let cell = Cell {
            ch,
            fg: self.fg,
            bg: self.bg,
            flags: self.flags,
            link_id: self.active_link,
        };
        let cols = self.cols;
        let grid = self.active_grid_mut();
        if r < grid.len() && c < cols {
            // Clear partner cell if overwriting half of a previous wide char
            if (grid[r][c].flags & FL_WIDE_CONT) != 0 && c > 0 {
                grid[r][c - 1].ch = ' ';
                grid[r][c - 1].flags &= !FL_WIDE_CONT;
            }
            grid[r][c] = cell;
            if width == 2 && c + 1 < cols {
                grid[r][c + 1] = Cell {
                    ch: ' ',
                    fg: cell.fg,
                    bg: cell.bg,
                    flags: cell.flags | FL_WIDE_CONT,
                    link_id: cell.link_id,
                };
            }
        }
        if self.cur_col + width >= self.cols {
            self.cur_col = self.cols - 1;
            if self.auto_wrap {
                self.pending_wrap = true;
            }
        } else {
            self.cur_col += width;
        }
    }

    fn linefeed(&mut self) {
        self.pending_wrap = false;
        if self.cur_row == self.scroll_bottom {
            self.scroll_region_up(1);
        } else if self.cur_row + 1 < self.rows {
            self.cur_row += 1;
        }
    }

    fn reverse_index(&mut self) {
        self.pending_wrap = false;
        if self.cur_row == self.scroll_top {
            self.scroll_region_down(1);
        } else if self.cur_row > 0 {
            self.cur_row -= 1;
        }
    }

    fn scroll_region_up(&mut self, n: usize) {
        let top = self.scroll_top.min(self.rows.saturating_sub(1));
        let bot = self.scroll_bottom.min(self.rows.saturating_sub(1));
        if top > bot {
            return;
        }
        let count = n.min(bot - top + 1);
        let save_to_sb = !self.in_alt && top == 0 && bot == self.rows - 1;
        let cols = self.cols;
        let blank = self.blank_cell();
        for _ in 0..count {
            let removed = self.active_grid_mut().remove(top);
            if save_to_sb {
                self.scrollback.push_back(removed);
                if self.scrollback.len() > MAX_SCROLLBACK {
                    self.scrollback.pop_front();
                }
                if self.scroll_offset > 0 {
                    self.scroll_offset = (self.scroll_offset + 1).min(self.scrollback.len());
                }
            }
            self.active_grid_mut().insert(bot, vec![blank; cols]);
        }
        if save_to_sb && self.scroll_offset == 0 {
            self.pending_scroll_up = self.pending_scroll_up.saturating_add(count);
        }
    }

    fn scroll_region_down(&mut self, n: usize) {
        let top = self.scroll_top.min(self.rows.saturating_sub(1));
        let bot = self.scroll_bottom.min(self.rows.saturating_sub(1));
        if top > bot {
            return;
        }
        let count = n.min(bot - top + 1);
        let cols = self.cols;
        let blank = self.blank_cell();
        for _ in 0..count {
            self.active_grid_mut().remove(bot);
            self.active_grid_mut().insert(top, vec![blank; cols]);
        }
        self.pending_scroll_up = 0;
    }

    fn save_cursor(&mut self) {
        let s = CursorSave {
            row: self.cur_row,
            col: self.cur_col,
            fg: self.fg,
            bg: self.bg,
            flags: self.flags,
        };
        if self.in_alt {
            self.alt_saved = s;
        } else {
            self.saved = s;
        }
    }

    fn restore_cursor(&mut self) {
        let s = if self.in_alt { self.alt_saved } else { self.saved };
        self.cur_row = s.row.min(self.rows - 1);
        self.cur_col = s.col.min(self.cols - 1);
        self.fg = s.fg;
        self.bg = s.bg;
        self.flags = s.flags;
        self.pending_wrap = false;
    }

    fn reset(&mut self) {
        let cols = self.cols;
        let rows = self.rows;
        self.grid = vec![vec![Cell::default(); cols]; rows];
        self.alt_grid = vec![vec![Cell::default(); cols]; rows];
        self.in_alt = false;
        self.cur_row = 0;
        self.cur_col = 0;
        self.pending_wrap = false;
        self.scroll_top = 0;
        self.scroll_bottom = rows - 1;
        self.fg = TermColor::Default;
        self.bg = TermColor::Default;
        self.flags = 0;
        self.active_link = 0;
        self.cursor_visible = true;
        self.app_cursor_keys = false;
        self.bracketed_paste = false;
        self.mouse_mode = 0;
        self.mouse_sgr = false;
        self.auto_wrap = true;
        self.origin_mode = false;
        self.scroll_offset = 0;
    }

    fn push_reply(&mut self, bytes: &[u8]) {
        if self.pending_replies.len().saturating_add(bytes.len()) <= MAX_PENDING_REPLIES {
            self.pending_replies.extend_from_slice(bytes);
        }
    }

    fn parse_csi_nums(raw: &str) -> Vec<usize> {
        if raw.is_empty() {
            return Vec::new();
        }
        raw.split(';')
            .map(|p| {
                p.split(':')
                    .next()
                    .and_then(|s| s.parse::<usize>().ok())
                    .unwrap_or(0)
                    .min(65535)
            })
            .collect()
    }

    fn dispatch_csi(&mut self, raw: &[u8], final_b: u8) {
        let s = String::from_utf8_lossy(raw);
        let private = s.starts_with('?');
        let gt = s.starts_with('>');
        if gt {
            // Secondary DA (`CSI > c`) or Kitty kbd queries — ignore cleanly
            return;
        }
        let body = if private { &s[1..] } else { s.as_ref() };

        if private {
            let nums = Self::parse_csi_nums(body);
            match final_b {
                b'h' => {
                    for n in nums {
                        self.set_private_mode(n, true);
                    }
                }
                b'l' => {
                    for n in nums {
                        self.set_private_mode(n, false);
                    }
                }
                _ => {}
            }
            return;
        }

        // Ignore intermediate bytes like ` ` in `CSI 2 q` (DECSCUSR cursor shape)
        if body.ends_with(' ') || body.ends_with('!') || body.ends_with('"') {
            return;
        }

        let nums = Self::parse_csi_nums(body);
        let p0 = |def: usize| nums.first().copied().filter(|&v| v > 0).unwrap_or(def);
        let p1 = |def: usize| nums.get(1).copied().filter(|&v| v > 0).unwrap_or(def);

        match final_b {
            b'A' => {
                self.pending_wrap = false;
                let top = if self.cur_row >= self.scroll_top {
                    self.scroll_top
                } else {
                    0
                };
                self.cur_row = self.cur_row.saturating_sub(p0(1)).max(top);
            }
            b'B' | b'e' => {
                self.pending_wrap = false;
                let bot = if self.cur_row <= self.scroll_bottom {
                    self.scroll_bottom
                } else {
                    self.rows - 1
                };
                self.cur_row = self.cur_row.saturating_add(p0(1)).min(bot);
            }
            b'C' | b'a' => {
                self.pending_wrap = false;
                self.cur_col = self.cur_col.saturating_add(p0(1)).min(self.cols - 1);
            }
            b'D' => {
                self.pending_wrap = false;
                self.cur_col = self.cur_col.saturating_sub(p0(1));
            }
            b'E' => {
                self.pending_wrap = false;
                self.cur_row = self.cur_row.saturating_add(p0(1)).min(self.rows - 1);
                self.cur_col = 0;
            }
            b'F' => {
                self.pending_wrap = false;
                self.cur_row = self.cur_row.saturating_sub(p0(1));
                self.cur_col = 0;
            }
            b'G' | b'`' => {
                self.pending_wrap = false;
                self.cur_col = p0(1).saturating_sub(1).min(self.cols - 1);
            }
            b'd' => {
                self.pending_wrap = false;
                let base = if self.origin_mode { self.scroll_top } else { 0 };
                self.cur_row = base.saturating_add(p0(1).saturating_sub(1)).min(self.rows - 1);
            }
            b'H' | b'f' => {
                self.pending_wrap = false;
                let base = if self.origin_mode { self.scroll_top } else { 0 };
                self.cur_row = base.saturating_add(p0(1).saturating_sub(1)).min(self.rows - 1);
                self.cur_col = p1(1).saturating_sub(1).min(self.cols - 1);
            }
            b'J' => {
                let mode = nums.first().copied().unwrap_or(0);
                let blank = self.blank_cell();
                let r = self.cur_row;
                let c = self.cur_col;
                let cols = self.cols;
                let rows = self.rows;
                let grid = self.active_grid_mut();
                match mode {
                    0 => {
                        for x in c..cols {
                            grid[r][x] = blank;
                        }
                        for row in (r + 1)..rows {
                            grid[row].fill(blank);
                        }
                    }
                    1 => {
                        for row in 0..r {
                            grid[row].fill(blank);
                        }
                        for x in 0..=c.min(cols - 1) {
                            grid[r][x] = blank;
                        }
                    }
                    2 => {
                        for row in 0..rows {
                            grid[row].fill(blank);
                        }
                    }
                    3 => {
                        for row in 0..rows {
                            grid[row].fill(blank);
                        }
                        if !self.in_alt {
                            self.scrollback.clear();
                            self.scroll_offset = 0;
                        }
                    }
                    _ => {}
                }
            }
            b'K' => {
                let mode = nums.first().copied().unwrap_or(0);
                let blank = self.blank_cell();
                let r = self.cur_row;
                let c = self.cur_col;
                let cols = self.cols;
                let grid = self.active_grid_mut();
                match mode {
                    0 => {
                        for x in c..cols {
                            grid[r][x] = blank;
                        }
                    }
                    1 => {
                        for x in 0..=c.min(cols - 1) {
                            grid[r][x] = blank;
                        }
                    }
                    2 => grid[r].fill(blank),
                    _ => {}
                }
            }
            b'X' => {
                let n = p0(1);
                let blank = self.blank_cell();
                let r = self.cur_row;
                let c = self.cur_col;
                let cols = self.cols;
                let grid = self.active_grid_mut();
                for x in c..c.saturating_add(n).min(cols) {
                    grid[r][x] = blank;
                }
            }
            b'L' => {
                // Insert lines inside scroll region
                let n = p0(1);
                if self.cur_row >= self.scroll_top && self.cur_row <= self.scroll_bottom {
                    let count = n.min(self.scroll_bottom - self.cur_row + 1);
                    let cols = self.cols;
                    let blank = self.blank_cell();
                    let row = self.cur_row;
                    let bot = self.scroll_bottom;
                    let grid = self.active_grid_mut();
                    for _ in 0..count {
                        grid.remove(bot);
                        grid.insert(row, vec![blank; cols]);
                    }
                }
            }
            b'M' => {
                // Delete lines inside scroll region
                let n = p0(1);
                if self.cur_row >= self.scroll_top && self.cur_row <= self.scroll_bottom {
                    let count = n.min(self.scroll_bottom - self.cur_row + 1);
                    let cols = self.cols;
                    let blank = self.blank_cell();
                    let row = self.cur_row;
                    let bot = self.scroll_bottom;
                    let grid = self.active_grid_mut();
                    for _ in 0..count {
                        grid.remove(row);
                        grid.insert(bot, vec![blank; cols]);
                    }
                }
            }
            b'@' => {
                // Insert blank chars
                let n = p0(1);
                let blank = self.blank_cell();
                let r = self.cur_row;
                let c = self.cur_col;
                let cols = self.cols;
                let grid = self.active_grid_mut();
                let count = n.min(cols - c);
                for _ in 0..count {
                    grid[r].pop();
                    grid[r].insert(c, blank);
                }
            }
            b'P' => {
                // Delete chars
                let n = p0(1);
                let blank = self.blank_cell();
                let r = self.cur_row;
                let c = self.cur_col;
                let cols = self.cols;
                let grid = self.active_grid_mut();
                let count = n.min(cols - c);
                for _ in 0..count {
                    grid[r].remove(c);
                    grid[r].push(blank);
                }
            }
            b'S' => self.scroll_region_up(p0(1)),
            b'T' => self.scroll_region_down(p0(1)),
            b'r' => {
                let top = p0(1).saturating_sub(1).min(self.rows - 1);
                let bot = p1(self.rows).saturating_sub(1).min(self.rows - 1);
                if top < bot {
                    self.scroll_top = top;
                    self.scroll_bottom = bot;
                } else {
                    self.scroll_top = 0;
                    self.scroll_bottom = self.rows - 1;
                }
                self.cur_row = if self.origin_mode { self.scroll_top } else { 0 };
                self.cur_col = 0;
                self.pending_wrap = false;
            }
            b's' => self.save_cursor(),
            b'u' => self.restore_cursor(),
            b'm' => self.apply_sgr(body),
            b'n' => {
                let code = nums.first().copied().unwrap_or(0);
                if code == 6 {
                    let reply = format!("\x1b[{};{}R", self.cur_row + 1, self.cur_col + 1);
                    self.push_reply(reply.as_bytes());
                } else if code == 5 {
                    self.push_reply(b"\x1b[0n");
                }
            }
            b'c' => {
                if nums.first().copied().unwrap_or(0) == 0 {
                    self.push_reply(b"\x1b[?62;22c");
                }
            }
            _ => {}
        }
    }

    fn set_private_mode(&mut self, mode: usize, on: bool) {
        match mode {
            1 => self.app_cursor_keys = on,
            6 => {
                self.origin_mode = on;
                self.cur_row = if on { self.scroll_top } else { 0 };
                self.cur_col = 0;
                self.pending_wrap = false;
            }
            7 => self.auto_wrap = on,
            25 => self.cursor_visible = on,
            47 | 1047 => {
                if on && !self.in_alt {
                    self.in_alt = true;
                    self.scroll_offset = 0;
                    self.pending_scroll_up = 0;
                } else if !on && self.in_alt {
                    self.in_alt = false;
                    self.pending_scroll_up = 0;
                }
            }
            1049 => {
                if on && !self.in_alt {
                    self.save_cursor();
                    self.in_alt = true;
                    let cols = self.cols;
                    let rows = self.rows;
                    self.alt_grid = vec![vec![Cell::default(); cols]; rows];
                    self.cur_row = 0;
                    self.cur_col = 0;
                    self.pending_wrap = false;
                    self.scroll_top = 0;
                    self.scroll_bottom = rows - 1;
                    self.scroll_offset = 0;
                    self.pending_scroll_up = 0;
                } else if !on && self.in_alt {
                    self.in_alt = false;
                    self.scroll_top = 0;
                    self.scroll_bottom = self.rows - 1;
                    self.restore_cursor();
                    self.pending_scroll_up = 0;
                }
            }
            1000 | 1002 | 1003 => {
                if on {
                    self.mouse_mode = mode as u16;
                } else if self.mouse_mode == mode as u16 {
                    self.mouse_mode = 0;
                }
            }
            1006 => self.mouse_sgr = on,
            2004 => self.bracketed_paste = on,
            _ => {}
        }
    }

    fn apply_sgr(&mut self, body: &str) {
        if body.is_empty() {
            self.fg = TermColor::Default;
            self.bg = TermColor::Default;
            self.flags = 0;
            return;
        }
        let parts: Vec<&str> = body.split(';').collect();
        let mut i = 0;
        while i < parts.len() {
            let part = parts[i];
            // Handle colon sub-params (e.g., `38:2::r:g:b` or `38:5:n`)
            if part.contains(':') {
                let subs: Vec<usize> = part
                    .split(':')
                    .map(|x| x.parse::<usize>().unwrap_or(0))
                    .collect();
                if let Some(&code) = subs.first() {
                    if (code == 38 || code == 48) && subs.len() >= 3 {
                        let color = if subs[1] == 5 {
                            Some(TermColor::Indexed((subs[2] & 0xff) as u8))
                        } else if subs[1] == 2 && subs.len() >= 5 {
                            // `38:2:cs:r:g:b` (6 parts) or `38:2:r:g:b` (5 parts)
                            let off = if subs.len() >= 6 { 3 } else { 2 };
                            Some(TermColor::Rgb(
                                (subs[off] & 0xff) as u8,
                                (subs[off + 1] & 0xff) as u8,
                                (subs[off + 2] & 0xff) as u8,
                            ))
                        } else {
                            None
                        };
                        if let Some(c) = color {
                            if code == 38 {
                                self.fg = c;
                            } else {
                                self.bg = c;
                            }
                        }
                    }
                }
                i += 1;
                continue;
            }
            let code = part.parse::<usize>().unwrap_or(0);
            match code {
                0 => {
                    self.fg = TermColor::Default;
                    self.bg = TermColor::Default;
                    self.flags = 0;
                }
                1 => self.flags |= FL_BOLD,
                2 => self.flags |= FL_DIM,
                3 => self.flags |= FL_ITALIC,
                4 => self.flags |= FL_UNDERLINE,
                7 => self.flags |= FL_INVERSE,
                9 => self.flags |= FL_STRIKE,
                22 => self.flags &= !(FL_BOLD | FL_DIM),
                23 => self.flags &= !FL_ITALIC,
                24 => self.flags &= !FL_UNDERLINE,
                27 => self.flags &= !FL_INVERSE,
                29 => self.flags &= !FL_STRIKE,
                30..=37 => self.fg = TermColor::Indexed((code - 30) as u8),
                39 => self.fg = TermColor::Default,
                40..=47 => self.bg = TermColor::Indexed((code - 40) as u8),
                49 => self.bg = TermColor::Default,
                90..=97 => self.fg = TermColor::Indexed((code - 90 + 8) as u8),
                100..=107 => self.bg = TermColor::Indexed((code - 100 + 8) as u8),
                38 | 48 => {
                    if i + 1 < parts.len() {
                        let kind = parts[i + 1].parse::<usize>().unwrap_or(0);
                        if kind == 5 && i + 2 < parts.len() {
                            let idx = parts[i + 2].parse::<u8>().unwrap_or(0);
                            if code == 38 {
                                self.fg = TermColor::Indexed(idx);
                            } else {
                                self.bg = TermColor::Indexed(idx);
                            }
                            i += 2;
                        } else if kind == 2 && i + 4 < parts.len() {
                            let r = parts[i + 2].parse::<u8>().unwrap_or(0);
                            let g = parts[i + 3].parse::<u8>().unwrap_or(0);
                            let b = parts[i + 4].parse::<u8>().unwrap_or(0);
                            if code == 38 {
                                self.fg = TermColor::Rgb(r, g, b);
                            } else {
                                self.bg = TermColor::Rgb(r, g, b);
                            }
                            i += 4;
                        }
                    }
                }
                _ => {}
            }
            i += 1;
        }
    }

    fn dispatch_osc(&mut self, payload: &[u8]) {
        let s = String::from_utf8_lossy(payload);
        let Some((num_s, rest)) = s.split_once(';') else {
            return;
        };
        let Ok(num) = num_s.parse::<u32>() else {
            return;
        };
        match num {
            0 | 2 => {
                let clean: String = rest
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(64)
                    .collect();
                let trimmed = clean.trim();
                if !trimmed.is_empty() {
                    self.title = trimmed.to_string();
                }
            }
            7 => {
                // file://hostname/path
                if let Some(after) = rest.strip_prefix("file://") {
                    if let Some(idx) = after.find('/') {
                        let path = percent_decode(&after[idx..]);
                        let p = PathBuf::from(path);
                        if p.is_dir() {
                            self.cwd = Some(p);
                        }
                    }
                }
            }
            8 => {
                // OSC 8 ; params ; uri
                if let Some((_, uri)) = rest.split_once(';') {
                    if uri.is_empty() {
                        self.active_link = 0;
                    } else if (uri.starts_with("http://") || uri.starts_with("https://"))
                        && !uri.chars().any(|c| c.is_control())
                    {
                        if let Some(pos) = self.links.iter().position(|u| u == uri) {
                            self.active_link = (pos + 1) as u16;
                        } else if self.links.len() < MAX_LINKS {
                            self.links.push(uri.to_string());
                            self.active_link = self.links.len() as u16;
                        }
                    }
                }
            }
            10 if rest == "?" => {
                let c = self.theme_fg;
                let r = format!(
                    "\x1b]10;rgb:{:02x}{:02x}/{:02x}{:02x}/{:02x}{:02x}\x1b\\",
                    c.0, c.0, c.1, c.1, c.2, c.2
                );
                self.push_reply(r.as_bytes());
            }
            11 if rest == "?" => {
                let c = self.theme_bg;
                let r = format!(
                    "\x1b]11;rgb:{:02x}{:02x}/{:02x}{:02x}/{:02x}{:02x}\x1b\\",
                    c.0, c.0, c.1, c.1, c.2, c.2
                );
                self.push_reply(r.as_bytes());
            }
            // Intentionally ignore untrusted child OSC 52 clipboard writes to prevent silent clipboard
            // poisoning and main-thread clipboard subprocess stalls (user drag-copy works directly in rb-editor).
            52 => {}
            _ => {}
        }
    }

    /// Render viewport row `view_row` (0..self.rows) into a `RowBuf` at 1-based screen row `screen_y`.
    pub fn render_row(
        &self,
        view_row: usize,
        screen_y: usize,
        cols: usize,
        theme: &Theme,
        sel: Option<((usize, usize), (usize, usize))>,
        thumb: Option<(usize, usize)>, // (thumb_y, thumb_h)
        show_cursor_cell: bool,
    ) -> String {
        let mut rb = RowBuf::new(screen_y, cols, theme.fg, theme.bg);
        let text_cols = if thumb.is_some() {
            cols.saturating_sub(1)
        } else {
            cols
        };
        let Some(cells) = self.visible_row(view_row) else {
            return rb.finish(theme.bg);
        };
        let sel_ordered = sel.map(|(a, b)| if a <= b { (a, b) } else { (b, a) });
        let cursor_here = show_cursor_cell
            && self.scroll_offset == 0
            && self.cursor_visible
            && view_row == self.cur_row;

        // Trim trailing default blank cells so BCE (`\x1b[K`) erases them in 3 bytes instead of
        // emitting up to 100+ literal spaces per terminal row!
        let sel_row_end = sel_ordered.and_then(|(a, b)| {
            if view_row < a.0 || view_row > b.0 {
                None
            } else if view_row == b.0 {
                Some(b.1.min(text_cols))
            } else {
                Some(text_cols)
            }
        });
        let mut render_end = cells.len().min(text_cols);
        while render_end > 0 {
            let idx = render_end - 1;
            if cursor_here && idx == self.cur_col {
                break;
            }
            if sel_row_end.is_some_and(|e| idx < e) {
                break;
            }
            let cell = cells[idx];
            let is_default_blank = cell.ch == ' '
                && cell.fg == TermColor::Default
                && cell.bg == TermColor::Default
                && cell.flags == 0
                && cell.link_id == 0;
            if !is_default_blank {
                break;
            }
            render_end -= 1;
        }
        if cursor_here && self.cur_col < text_cols {
            render_end = render_end.max(self.cur_col + 1);
        }
        if let Some(e) = sel_row_end {
            render_end = render_end.max(e);
        }

        let mut c = 0usize;
        while c < render_end {
            let cell = cells.get(c).copied().unwrap_or_default();
            if (cell.flags & FL_WIDE_CONT) != 0 {
                c += 1;
                continue;
            }
            let in_sel = sel_ordered.is_some_and(|(a, b)| {
                if view_row < a.0 || view_row > b.0 {
                    return false;
                }
                let c0 = if view_row == a.0 { a.1 } else { 0 };
                let c1 = if view_row == b.0 { b.1 } else { usize::MAX };
                c >= c0 && c < c1
            });
            let is_cur = cursor_here && c == self.cur_col;

            let mut fg = cell.fg.to_rgb(theme.fg, theme);
            let mut bg = cell.bg.to_rgb(theme.bg, theme);
            if (cell.flags & FL_INVERSE) != 0 || is_cur {
                std::mem::swap(&mut fg, &mut bg);
            }
            if in_sel {
                bg = theme.sel_bg;
            }
            let mut st = Style::new().fg(fg).bg(bg);
            if (cell.flags & FL_BOLD) != 0 {
                st = st.bold();
            }
            if (cell.flags & FL_DIM) != 0 {
                st.dim = true;
            }
            if (cell.flags & FL_ITALIC) != 0 {
                st = st.italic();
            }
            if (cell.flags & FL_UNDERLINE) != 0 || cell.link_id != 0 {
                st = st.underline();
            }
            if (cell.flags & FL_STRIKE) != 0 {
                st = st.strike();
            }

            let mut buf = [0u8; 4];
            let s = cell.ch.encode_utf8(&mut buf);
            if let Some(url) = self.link_url(cell.link_id) {
                rb.push_link(s, url, st);
            } else {
                rb.push(s, st);
            }
            let w = UnicodeWidthChar::width(cell.ch).unwrap_or(1).max(1);
            c += w;
        }

        if let Some((ty, th)) = thumb {
            let on_thumb = th > 0 && view_row >= ty && view_row < ty + th;
            rb.finish_with_scrollbar(theme.bg, theme.bg, on_thumb, theme.thumb_fg)
        } else {
            rb.finish(theme.bg)
        }
    }
}

/// Encode a parsed `Key` + `Modifiers` into standard xterm/VT byte sequences for a child PTY.
pub fn encode_key(key: &Key, mods: Modifiers, app_cursor: bool) -> Vec<u8> {
    let mod_param = {
        let mut m = 1u8;
        if mods.shift {
            m += 1;
        }
        if mods.alt {
            m += 2;
        }
        if mods.ctrl {
            m += 4;
        }
        m
    };

    let csi_letter = |ch: char, app: bool| -> Vec<u8> {
        if mod_param > 1 {
            format!("\x1b[1;{mod_param}{ch}").into_bytes()
        } else if app {
            format!("\x1bO{ch}").into_bytes()
        } else {
            format!("\x1b[{ch}").into_bytes()
        }
    };

    let csi_tilde = |n: u8| -> Vec<u8> {
        if mod_param > 1 {
            format!("\x1b[{n};{mod_param}~").into_bytes()
        } else {
            format!("\x1b[{n}~").into_bytes()
        }
    };

    match key {
        Key::Enter => {
            if mods.alt {
                vec![0x1b, b'\r']
            } else {
                vec![b'\r']
            }
        }
        Key::Backspace => {
            if mods.alt {
                vec![0x1b, 0x7f]
            } else if mods.ctrl {
                vec![0x08]
            } else {
                vec![0x7f]
            }
        }
        Key::Tab => {
            if mods.shift {
                b"\x1b[Z".to_vec()
            } else {
                vec![b'\t']
            }
        }
        Key::Esc => vec![0x1b],
        Key::Up => csi_letter('A', app_cursor),
        Key::Down => csi_letter('B', app_cursor),
        Key::Right => csi_letter('C', app_cursor),
        Key::Left => csi_letter('D', app_cursor),
        Key::Home => csi_letter('H', app_cursor),
        Key::End => csi_letter('F', app_cursor),
        Key::Delete => csi_tilde(3),
        Key::PageUp => csi_tilde(5),
        Key::PageDown => csi_tilde(6),
        Key::F(n) => match n {
            1 => csi_letter('P', true),
            2 => csi_letter('Q', true),
            3 => csi_letter('R', true),
            4 => csi_letter('S', true),
            5 => csi_tilde(15),
            6 => csi_tilde(17),
            7 => csi_tilde(18),
            8 => csi_tilde(19),
            9 => csi_tilde(20),
            10 => csi_tilde(21),
            11 => csi_tilde(23),
            12 => csi_tilde(24),
            _ => Vec::new(),
        },
        Key::Char(ch) => {
            if mods.ctrl && !mods.cmd {
                let lower = ch.to_ascii_lowercase();
                let ctrl_byte = match lower {
                    'a'..='z' => Some((lower as u8) - b'a' + 1),
                    '@' | ' ' => Some(0),
                    '[' => Some(0x1b),
                    '\\' => Some(0x1c),
                    ']' => Some(0x1d),
                    '^' => Some(0x1e),
                    '_' | '/' => Some(0x1f),
                    _ => None,
                };
                if let Some(b) = ctrl_byte {
                    return if mods.alt { vec![0x1b, b] } else { vec![b] };
                }
            }
            let mut out = Vec::new();
            if mods.alt && !mods.cmd {
                out.push(0x1b);
            }
            let mut buf = [0u8; 4];
            let actual = if mods.shift && ch.is_ascii_lowercase() {
                ch.to_ascii_uppercase()
            } else {
                *ch
            };
            out.extend_from_slice(actual.encode_utf8(&mut buf).as_bytes());
            out
        }
    }
}

/// Encode SGR mouse event for child TUI apps that enabled mouse reporting (`?1000`/`?1002`/`?1003`).
pub fn encode_mouse_sgr(kind: MouseKind, col: usize, row: usize, mods: Modifiers) -> Option<Vec<u8>> {
    let mut cb: u32 = match kind {
        MouseKind::Down(MouseBtn::Left) | MouseKind::Up(MouseBtn::Left) => 0,
        MouseKind::Down(MouseBtn::Middle) | MouseKind::Up(MouseBtn::Middle) => 1,
        MouseKind::Down(MouseBtn::Right) | MouseKind::Up(MouseBtn::Right) => 2,
        MouseKind::Drag(MouseBtn::Left) => 32,
        MouseKind::Drag(MouseBtn::Middle) => 33,
        MouseKind::Drag(MouseBtn::Right) => 34,
        MouseKind::Move => 35,
        MouseKind::ScrollUp => 64,
        MouseKind::ScrollDown => 65,
        MouseKind::ScrollLeft => 66,
        MouseKind::ScrollRight => 67,
    };
    if mods.shift {
        cb |= 4;
    }
    if mods.alt {
        cb |= 8;
    }
    if mods.ctrl {
        cb |= 16;
    }
    let suffix = match kind {
        MouseKind::Up(_) => 'm',
        _ => 'M',
    };
    Some(format!("\x1b[<{cb};{};{}{suffix}", col + 1, row + 1).into_bytes())
}

/// Serializable snapshot of a `VTerm`'s live screen, scrollback, and modes
/// used when migrating an `EmbeddedTerm` across `rb-editor` panes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VTermSnapshot {
    pub cols: usize,
    pub rows: usize,
    pub grid: Vec<Vec<Cell>>,
    pub alt_grid: Vec<Vec<Cell>>,
    pub in_alt: bool,
    pub scrollback: Vec<Vec<Cell>>,
    pub scroll_offset: usize,
    pub cur_row: usize,
    pub cur_col: usize,
    pub pending_wrap: bool,
    pub scroll_top: usize,
    pub scroll_bottom: usize,
    pub fg: TermColor,
    pub bg: TermColor,
    pub flags: u8,
    pub active_link: u16,
    pub links: Vec<String>,
    saved: CursorSave,
    alt_saved: CursorSave,
    pub cursor_visible: bool,
    pub app_cursor_keys: bool,
    pub bracketed_paste: bool,
    pub mouse_mode: u16,
    pub mouse_sgr: bool,
    pub auto_wrap: bool,
    pub origin_mode: bool,
    pub title: String,
    pub cwd: Option<String>,
}

/// Extracted live PTY + terminal state ready to pass over a Unix domain socket (`SCM_RIGHTS`).
pub struct TransferredTerm {
    pub label: String,
    pub child_pid: i32,
    pub snapshot: VTermSnapshot,
    pub master_fd: OwnedFd,
}

/// A live embedded PTY-backed terminal tab running inside `rb-editor`.
pub struct EmbeddedTerm {
    pub id: u64,
    pub label: String,
    pub vt: VTerm,
    master_fd: Arc<OwnedFd>,
    stop: Arc<AtomicBool>,
    stop_wr: Option<OwnedFd>,
    reader_join: Option<thread::JoinHandle<()>>,
    pub exited: bool,
    pub sel_anchor: Option<(usize, usize)>,
    pub sel_cursor: Option<(usize, usize)>,
    pub dragging_sel: bool,
    child: Option<Child>,
    child_pid: libc::pid_t,
}

fn spawn_pty_reader(
    id: u64,
    master_fd: Arc<OwnedFd>,
    stop: Arc<AtomicBool>,
    out_tx: SyncSender<(u64, Vec<u8>)>,
    wake_fd: Arc<OwnedFd>,
) -> io::Result<(OwnedFd, thread::JoinHandle<()>)> {
    let mut sp = [0 as libc::c_int; 2];
    if unsafe { libc::pipe(sp.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    set_cloexec(sp[0]);
    set_cloexec(sp[1]);
    set_nonblock(sp[0]);
    set_nonblock(sp[1]);
    let stop_rd = unsafe { OwnedFd::from_raw_fd(sp[0]) };
    let stop_wr = unsafe { OwnedFd::from_raw_fd(sp[1]) };

    let handle = thread::spawn(move || {
        let mut buf = [0u8; 8192];
        let wake_raw = wake_fd.as_raw_fd();
        let read_raw = master_fd.as_raw_fd();
        let stop_raw = stop_rd.as_raw_fd();
        loop {
            if stop.load(Ordering::Acquire) {
                break;
            }
            let mut pfds = [
                libc::pollfd {
                    fd: read_raw,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: stop_raw,
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, 1000) };
            if rc == 0 {
                continue;
            }
            if rc < 0 {
                if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            if stop.load(Ordering::Acquire) || (pfds[1].revents & (libc::POLLIN | libc::POLLHUP)) != 0 {
                break;
            }
            let n = unsafe {
                libc::read(read_raw, buf.as_mut_ptr() as *mut libc::c_void, buf.len())
            };
            if n > 0 {
                if out_tx.send((id, buf[..n as usize].to_vec())).is_err() {
                    break;
                }
                let b = [1u8];
                unsafe {
                    libc::write(wake_raw, b.as_ptr() as *const libc::c_void, 1);
                }
            } else if n == 0 {
                let _ = out_tx.try_send((id, Vec::new()));
                let b = [1u8];
                unsafe {
                    libc::write(wake_raw, b.as_ptr() as *const libc::c_void, 1);
                }
                break;
            } else {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted
                    || err.kind() == io::ErrorKind::WouldBlock
                {
                    continue;
                }
                let _ = out_tx.try_send((id, Vec::new()));
                let b = [1u8];
                unsafe {
                    libc::write(wake_raw, b.as_ptr() as *const libc::c_void, 1);
                }
                break;
            }
        }
    });
    Ok((stop_wr, handle))
}

impl EmbeddedTerm {
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub fn spawn(
        id: u64,
        cwd: &Path,
        cols: usize,
        rows: usize,
        fg: Rgb,
        bg: Rgb,
        out_tx: SyncSender<(u64, Vec<u8>)>,
        wake_fd: Arc<OwnedFd>,
    ) -> io::Result<Self> {
        Self::spawn_with_rex(id, cwd, cols, rows, fg, bg, out_tx, wake_fd, "", "")
    }

    #[allow(clippy::too_many_arguments)]
    pub fn spawn_with_rex(
        id: u64,
        cwd: &Path,
        cols: usize,
        rows: usize,
        fg: Rgb,
        bg: Rgb,
        out_tx: SyncSender<(u64, Vec<u8>)>,
        wake_fd: Arc<OwnedFd>,
        session_id: &str,
        window_id: &str,
    ) -> io::Result<Self> {
        let cols = cols.max(2);
        let rows = rows.max(1);

        let (master_raw, slave_fd) = open_pty_pair(cols, rows)?;
        set_nonblock(master_raw);
        let master_fd = Arc::new(unsafe { OwnedFd::from_raw_fd(master_raw) });
        let shell = detect_shell();
        let shell_name = Path::new(&shell)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("sh")
            .to_string();

        let mut cmd = Command::new(&shell);
        cmd.current_dir(cwd)
            .env("TERM", "xterm-256color")
            .env("COLORTERM", "truecolor");
        if !session_id.is_empty() {
            cmd.env("REX_SESSION", session_id);
        }
        if !window_id.is_empty() {
            cmd.env("REXBENCH_WINDOW", window_id);
        }

        let sfd = slave_fd;
        let mfd = master_fd.as_raw_fd();
        unsafe {
            cmd.pre_exec(move || {
                // Async-signal-safe setup only (no heap allocations!)
                libc::signal(libc::SIGPIPE, libc::SIG_DFL);
                libc::signal(libc::SIGINT, libc::SIG_DFL);
                libc::signal(libc::SIGQUIT, libc::SIG_DFL);
                libc::signal(libc::SIGTSTP, libc::SIG_DFL);
                libc::signal(libc::SIGTTIN, libc::SIG_DFL);
                libc::signal(libc::SIGTTOU, libc::SIG_DFL);
                if libc::setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                let _ = libc::ioctl(sfd, libc::TIOCSCTTY as _, 0 as libc::c_int);
                if libc::dup2(sfd, 0) < 0 || libc::dup2(sfd, 1) < 0 || libc::dup2(sfd, 2) < 0 {
                    return Err(io::Error::last_os_error());
                }
                if sfd > 2 {
                    libc::close(sfd);
                }
                if mfd > 2 {
                    libc::close(mfd);
                }
                // Close any leaked non-CLOEXEC fds (e.g. macOS non-atomic socket/pipe window)
                // while keeping Rust's internal CLOEXEC exec-error pipe intact.
                for fd in 3..256 {
                    let fl = libc::fcntl(fd, libc::F_GETFD);
                    if fl >= 0 && (fl & libc::FD_CLOEXEC) == 0 {
                        libc::close(fd);
                    }
                }
                Ok(())
            });
        }

        let child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                unsafe {
                    libc::close(slave_fd);
                }
                return Err(e);
            }
        };
        unsafe {
            libc::close(slave_fd);
        }
        let child_pid = child.id() as libc::pid_t;
        let stop = Arc::new(AtomicBool::new(false));

        let (stop_wr, reader_join) = spawn_pty_reader(
            id,
            Arc::clone(&master_fd),
            Arc::clone(&stop),
            out_tx,
            wake_fd,
        )?;

        Ok(Self {
            id,
            label: shell_name,
            vt: VTerm::new(cols, rows, fg, bg),
            master_fd,
            stop,
            stop_wr: Some(stop_wr),
            reader_join: Some(reader_join),
            exited: false,
            sel_anchor: None,
            sel_cursor: None,
            dragging_sel: false,
            child: Some(child),
            child_pid,
        })
    }

    /// Reconstruct a live `EmbeddedTerm` from an FD and `VTermSnapshot` received via `SCM_RIGHTS`.
    #[allow(clippy::too_many_arguments)]
    pub fn from_transferred(
        id: u64,
        master_fd: OwnedFd,
        label: String,
        child_pid: i32,
        snapshot: VTermSnapshot,
        cols: usize,
        rows: usize,
        fg: Rgb,
        bg: Rgb,
        out_tx: SyncSender<(u64, Vec<u8>)>,
        wake_fd: Arc<OwnedFd>,
    ) -> io::Result<Self> {
        let raw = master_fd.as_raw_fd();
        set_cloexec(raw);
        set_nonblock(raw);
        let master_fd = Arc::new(master_fd);
        let stop = Arc::new(AtomicBool::new(false));
        let (stop_wr, reader_join) = spawn_pty_reader(
            id,
            Arc::clone(&master_fd),
            Arc::clone(&stop),
            out_tx,
            wake_fd,
        )?;
        let mut term = Self {
            id,
            label,
            vt: VTerm::from_snapshot(snapshot, fg, bg),
            master_fd,
            stop,
            stop_wr: Some(stop_wr),
            reader_join: Some(reader_join),
            exited: false,
            sel_anchor: None,
            sel_cursor: None,
            dragging_sel: false,
            child: None,
            child_pid: child_pid as libc::pid_t,
        };
        term.resize(cols, rows);
        Ok(term)
    }

    /// Stop this pane's PTY reader thread cleanly and detach the live PTY master FD
    /// WITHOUT sending `SIGHUP` to the running child shell.
    pub fn take_for_transfer(&mut self) -> Option<TransferredTerm> {
        if self.exited {
            return None;
        }
        self.stop.store(true, Ordering::Release);
        if let Some(ref sw) = self.stop_wr {
            let b = [1u8];
            unsafe {
                libc::write(sw.as_raw_fd(), b.as_ptr() as *const libc::c_void, 1);
            }
        }
        if let Some(handle) = self.reader_join.take() {
            let _ = handle.join();
        }
        let dup_raw = unsafe { libc::dup(self.master_fd.as_raw_fd()) };
        if dup_raw < 0 {
            return None;
        }
        set_cloexec(dup_raw);
        let transferred_fd = unsafe { OwnedFd::from_raw_fd(dup_raw) };
        let pid = self.child_pid as i32;
        // Mark detached so `Drop` never sends SIGHUP to the transferred child.
        self.child_pid = 0;
        self.exited = true;
        // If this source process stays alive, passively reap the child when it eventually exits
        // (never killing it) so it doesn't sit as a zombie.
        if let Some(mut child) = self.child.take() {
            thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Some(TransferredTerm {
            label: self.label.clone(),
            child_pid: pid,
            snapshot: self.vt.snapshot(),
            master_fd: transferred_fd,
        })
    }

    pub fn display_title(&self) -> String {
        if !self.vt.title.is_empty() {
            // Many prompts set `user@host: ~/dir` or `cmd — dir`; keep it concise for a tab
            let t = self.vt.title.trim();
            if let Some((_, right)) = t.rsplit_once(':') {
                let r = right.trim();
                if !r.is_empty() && r.len() <= 18 {
                    return r.to_string();
                }
            }
            return t.to_string();
        }
        self.label.clone()
    }

    /// Non-blocking bounded write to the child PTY so a stalled/unreading child can NEVER
    /// deadlock `rb-editor`'s main UI thread.
    pub fn write_input(&self, data: &[u8]) {
        if self.exited || data.is_empty() {
            return;
        }
        let fd = self.master_fd.as_raw_fd();
        let mut off = 0;
        let mut retries = 0u8;
        while off < data.len() {
            let n = unsafe {
                libc::write(
                    fd,
                    data[off..].as_ptr() as *const libc::c_void,
                    data.len() - off,
                )
            };
            if n > 0 {
                off += n as usize;
                retries = 0;
            } else if n < 0 {
                let kind = io::Error::last_os_error().kind();
                if kind == io::ErrorKind::Interrupted {
                    continue;
                }
                if kind == io::ErrorKind::WouldBlock && retries < 3 {
                    retries += 1;
                    let mut pfd = libc::pollfd {
                        fd,
                        events: libc::POLLOUT,
                        revents: 0,
                    };
                    let rc = unsafe { libc::poll(&mut pfd, 1, 5) };
                    if rc > 0 {
                        continue;
                    }
                }
                break;
            } else {
                break;
            }
        }
    }

    pub fn flush_replies(&mut self) {
        if !self.vt.pending_replies.is_empty() {
            let replies = std::mem::take(&mut self.vt.pending_replies);
            self.write_input(&replies);
        }
    }

    pub fn resize(&mut self, cols: usize, rows: usize) {
        let cols = cols.max(2);
        let rows = rows.max(1);
        if cols == self.vt.cols && rows == self.vt.rows {
            return;
        }
        self.vt.resize(cols, rows);
        let ws = libc::winsize {
            ws_row: rows as u16,
            ws_col: cols as u16,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        unsafe {
            libc::ioctl(self.master_fd.as_raw_fd(), libc::TIOCSWINSZ as _, &ws);
        }
    }

    pub fn selection(&self) -> Option<((usize, usize), (usize, usize))> {
        let a = self.sel_anchor?;
        let b = self.sel_cursor?;
        if a == b { None } else { Some((a, b)) }
    }
}

impl Drop for EmbeddedTerm {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(ref sw) = self.stop_wr {
            let b = [1u8];
            unsafe {
                libc::write(sw.as_raw_fd(), b.as_ptr() as *const libc::c_void, 1);
            }
        }
        if self.child_pid > 1 {
            unsafe {
                libc::kill(-self.child_pid, libc::SIGHUP);
                libc::kill(self.child_pid, libc::SIGHUP);
            }
        }
        // Note: `self.master_fd` is an `Arc<OwnedFd>` shared with the reader thread, so the OS FD
        // is automatically closed once both `EmbeddedTerm` and the reader thread exit (zero UAC race).
        if let Some(mut child) = self.child.take() {
            // Non-blocking reap first, otherwise reap in a detached thread so closing a tab is 0ms!
            if matches!(child.try_wait(), Ok(None)) {
                thread::spawn(move || {
                    for _ in 0..10 {
                        if !matches!(child.try_wait(), Ok(None)) {
                            return;
                        }
                        thread::sleep(std::time::Duration::from_millis(50));
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                });
            }
        }
    }
}

fn detect_shell() -> String {
    if let Ok(sh) = std::env::var("SHELL") {
        if !sh.is_empty() && Path::new(&sh).exists() {
            return sh;
        }
    }
    for cand in ["/bin/zsh", "/bin/bash", "/bin/sh"] {
        if Path::new(cand).exists() {
            return cand.to_string();
        }
    }
    "/bin/sh".to_string()
}

fn set_cloexec(fd: RawFd) {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        if flags >= 0 {
            libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
        }
    }
}

fn set_nonblock(fd: RawFd) {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags >= 0 {
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
}

fn open_pty_pair(cols: usize, rows: usize) -> io::Result<(RawFd, RawFd)> {
    // Guard non-reentrant `ptsname()` across threads.
    let _guard = PTY_OPEN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // Do NOT pass O_CLOEXEC to posix_openpt (macOS returns EINVAL); set via fcntl immediately after.
    let master = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY) };
    if master < 0 {
        return Err(io::Error::last_os_error());
    }
    set_cloexec(master);
    if unsafe { libc::grantpt(master) } != 0 || unsafe { libc::unlockpt(master) } != 0 {
        let err = io::Error::last_os_error();
        unsafe { libc::close(master) };
        return Err(err);
    }
    let name_ptr = unsafe { libc::ptsname(master) };
    if name_ptr.is_null() {
        let err = io::Error::last_os_error();
        unsafe { libc::close(master) };
        return Err(err);
    }
    let slave_path = unsafe { CStr::from_ptr(name_ptr) }.to_owned();
    let slave = unsafe {
        libc::open(
            slave_path.as_ptr(),
            libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
        )
    };
    if slave < 0 {
        let err = io::Error::last_os_error();
        unsafe { libc::close(master) };
        return Err(err);
    }

    let ws = libc::winsize {
        ws_row: rows as u16,
        ws_col: cols as u16,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    unsafe {
        libc::ioctl(master, libc::TIOCSWINSZ as _, &ws);
    }
    Ok((master, slave))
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

#[cfg(test)]
mod tests {
    use super::*;

    fn row_text(vt: &VTerm, r: usize) -> String {
        vt.visible_row(r)
            .unwrap()
            .iter()
            .filter(|c| (c.flags & FL_WIDE_CONT) == 0)
            .map(|c| c.ch)
            .collect::<String>()
            .trim_end()
            .to_string()
    }

    #[test]
    fn basic_text_colors_and_scrollback() {
        let mut vt = VTerm::new(20, 4, Rgb(255, 255, 255), Rgb(0, 0, 0));
        vt.process(b"\x1b[38;2;10;20;30mhello\x1b[0m\r\nline2\r\nline3\r\nline4\r\nline5");
        assert_eq!(vt.scrollback_len(), 1);
        assert_eq!(row_text(&vt, 0), "line2");
        assert_eq!(row_text(&vt, 3), "line5");
        vt.scroll_up(1);
        assert_eq!(row_text(&vt, 0), "hello");
        assert_eq!(vt.visible_row(0).unwrap()[0].fg, TermColor::Rgb(10, 20, 30));
    }

    #[test]
    fn alt_screen_and_dsr_and_osc_title() {
        let mut vt = VTerm::new(30, 5, Rgb(200, 200, 200), Rgb(20, 20, 20));
        vt.process(b"primary\x1b]2;my-shell\x07\x1b[6n");
        assert_eq!(vt.title, "my-shell");
        assert_eq!(vt.pending_replies, b"\x1b[1;8R");
        vt.pending_replies.clear();

        vt.process(b"\x1b[?1049hALT SCREEN");
        assert!(vt.in_alt);
        assert_eq!(row_text(&vt, 0), "ALT SCREEN");

        vt.process(b"\x1b[?1049l");
        assert!(!vt.in_alt);
        assert_eq!(row_text(&vt, 0), "primary");
    }

    #[test]
    fn utf8_split_and_osc8_link() {
        let mut vt = VTerm::new(20, 3, Rgb(255, 255, 255), Rgb(0, 0, 0));
        // Split 3-byte UTF-8 '❯' (E2 9D AF) across two process calls
        vt.process(&[0xe2, 0x9d]);
        vt.process(&[0xaf, b' ']);
        vt.process(b"\x1b]8;;http://127.0.0.1:8080\x1b\\open\x1b]8;;\x1b\\");
        assert_eq!(row_text(&vt, 0), "❯ open");
        let link_id = vt.visible_row(0).unwrap()[2].link_id;
        assert_eq!(vt.link_url(link_id), Some("http://127.0.0.1:8080"));
    }

    #[test]
    fn key_encoding_ctrl_and_arrows() {
        let ctrl = Modifiers {
            ctrl: true,
            ..Default::default()
        };
        assert_eq!(encode_key(&Key::Char('c'), ctrl, false), vec![0x03]);
        assert_eq!(encode_key(&Key::Up, Modifiers::default(), false), b"\x1b[A");
        assert_eq!(encode_key(&Key::Up, Modifiers::default(), true), b"\x1bOA");
    }

    #[test]
    fn live_pty_echo_roundtrip() {
        let mut pipe_fds = [0; 2];
        assert_eq!(unsafe { libc::pipe(pipe_fds.as_mut_ptr()) }, 0);
        let wake_rd = unsafe { OwnedFd::from_raw_fd(pipe_fds[0]) };
        let wake_wr = Arc::new(unsafe { OwnedFd::from_raw_fd(pipe_fds[1]) });
        let (tx, rx) = std::sync::mpsc::sync_channel(64);
        let mut term = EmbeddedTerm::spawn(
            1,
            Path::new("/tmp"),
            40,
            10,
            Rgb(255, 255, 255),
            Rgb(0, 0, 0),
            tx,
            Arc::clone(&wake_wr),
        )
        .expect("spawn pty");
        term.write_input(b"printf 'REXBENCH_PTY_OK_42\\n'\n");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let mut found = false;
        while std::time::Instant::now() < deadline {
            if let Ok((_, chunk)) = rx.recv_timeout(std::time::Duration::from_millis(100)) {
                if !chunk.is_empty() {
                    term.vt.process(&chunk);
                    term.flush_replies();
                    for r in 0..term.vt.rows {
                        if row_text(&term.vt, r).contains("REXBENCH_PTY_OK_42") {
                            found = true;
                            break;
                        }
                    }
                    if found {
                        break;
                    }
                }
            }
        }
        drop(term);
        drop(wake_wr);
        drop(wake_rd);
        assert!(found, "PTY child did not echo expected marker");
    }

    #[test]
    fn malformed_csi_overflow_and_reply_flood_safe() {
        let mut vt = VTerm::new(20, 5, Rgb(255, 255, 255), Rgb(0, 0, 0));
        // Extreme numeric CSI parameters must never panic or overflow
        vt.process(b"\x1b[18446744073709551615B\x1b[18446744073709551615C\x1b[18446744073709551615X");
        vt.process(b"\x1b[18446744073709551615;18446744073709551615H");
        assert!(vt.cur_row < vt.rows);
        assert!(vt.cur_col < vt.cols);

        // Flooding DA1/OSC 10 queries must be strictly capped
        for _ in 0..500 {
            vt.process(b"\x1b[c\x1b]10;?\x07");
        }
        assert!(vt.pending_replies.len() <= MAX_PENDING_REPLIES);
    }

    #[test]
    fn render_row_trims_trailing_blanks_and_tracks_scroll_up() {
        let mut vt = VTerm::new(100, 5, Rgb(213, 216, 224), Rgb(27, 28, 31));
        vt.process(b"$ ls\r\nline1\r\nline2\r\nline3\r\nline4\r\nline5\r\nline6");
        assert_eq!(vt.take_pending_scroll_up(), 2);
        assert_eq!(vt.take_pending_scroll_up(), 0);

        let theme = Theme::from_terminal(Some(Rgb(27, 28, 31)), Some(Rgb(213, 216, 224)), None);
        let row = vt.render_row(0, 2, 100, &theme, None, Some((0, 0)), false);
        assert!(row.contains("line2"));
        assert!(row.ends_with("\x1b[K"), "expected BCE tail, got: {row:?}");
        assert!(
            !row.contains("        "),
            "must not transmit trailing spaces on blank cells"
        );
        assert!(row.len() < 100, "wire row should stay compact: {} bytes", row.len());
    }

    #[test]
    fn vterm_snapshot_roundtrip_preserves_colors_scrollback_and_title() {
        let mut vt = VTerm::new(30, 4, Rgb(220, 220, 220), Rgb(20, 20, 20));
        vt.process(b"\x1b]2;proj-shell\x07\x1b[38;2;42;142;242mtop\x1b[0m\r\nl2\r\nl3\r\nl4\r\nl5");
        let snap = vt.snapshot();
        let json = serde_json::to_string(&snap).expect("serialize snapshot");
        let back: VTermSnapshot = serde_json::from_str(&json).expect("deserialize snapshot");
        let mut restored = VTerm::from_snapshot(back, Rgb(220, 220, 220), Rgb(20, 20, 20));
        assert_eq!(restored.title, "proj-shell");
        assert_eq!(restored.scrollback_len(), 1);
        assert_eq!(row_text(&restored, 0), "l2");
        assert_eq!(row_text(&restored, 3), "l5");
        restored.scroll_up(1);
        assert_eq!(row_text(&restored, 0), "top");
        assert_eq!(
            restored.visible_row(0).unwrap()[0].fg,
            TermColor::Rgb(42, 142, 242)
        );
    }

    #[test]
    fn live_pty_transfer_keeps_shell_state_alive() {
        let mut pipe_fds = [0; 2];
        assert_eq!(unsafe { libc::pipe(pipe_fds.as_mut_ptr()) }, 0);
        let wake_rd = unsafe { OwnedFd::from_raw_fd(pipe_fds[0]) };
        let wake_wr = Arc::new(unsafe { OwnedFd::from_raw_fd(pipe_fds[1]) });

        let (tx1, rx1) = std::sync::mpsc::sync_channel(64);
        let mut src = EmbeddedTerm::spawn(
            1,
            Path::new("/tmp"),
            40,
            10,
            Rgb(255, 255, 255),
            Rgb(0, 0, 0),
            tx1,
            Arc::clone(&wake_wr),
        )
        .expect("spawn src pty");

        src.write_input(b"RB_MIGRATE_VAR=kept_alive_777; echo READY_SRC\n");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let mut ready = false;
        while std::time::Instant::now() < deadline {
            if let Ok((_, chunk)) = rx1.recv_timeout(std::time::Duration::from_millis(50)) {
                if !chunk.is_empty() {
                    src.vt.process(&chunk);
                    if (0..src.vt.rows).any(|r| row_text(&src.vt, r).contains("READY_SRC")) {
                        ready = true;
                        break;
                    }
                }
            }
        }
        assert!(ready, "source shell did not become ready");

        let transferred = src.take_for_transfer().expect("take_for_transfer");
        // Dropping src must NOT kill the migrated shell!
        drop(src);

        let (tx2, rx2) = std::sync::mpsc::sync_channel(64);
        let mut dst = EmbeddedTerm::from_transferred(
            2,
            transferred.master_fd,
            transferred.label,
            transferred.child_pid,
            transferred.snapshot,
            50,
            12,
            Rgb(255, 255, 255),
            Rgb(0, 0, 0),
            tx2,
            Arc::clone(&wake_wr),
        )
        .expect("from_transferred");

        // Snapshot content survived before any new output
        assert!(
            (0..dst.vt.rows).any(|r| row_text(&dst.vt, r).contains("READY_SRC")),
            "previous screen text should survive migration"
        );

        dst.write_input(b"printf 'MIGRATED:%s\\n' \"$RB_MIGRATE_VAR\"\n");
        let deadline2 = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let mut found = false;
        while std::time::Instant::now() < deadline2 {
            if let Ok((_, chunk)) = rx2.recv_timeout(std::time::Duration::from_millis(50)) {
                if !chunk.is_empty() {
                    dst.vt.process(&chunk);
                    if (0..dst.vt.rows)
                        .any(|r| row_text(&dst.vt, r).contains("MIGRATED:kept_alive_777"))
                    {
                        found = true;
                        break;
                    }
                }
            }
        }
        drop(dst);
        drop(wake_wr);
        drop(wake_rd);
        assert!(found, "migrated shell did not stay alive with preserved env");
    }
}
