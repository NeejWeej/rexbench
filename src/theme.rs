//! Refined, calm live light/dark theme derived from Rex's terminal colors,
//! plus Nerd Font icons and high-speed diff-friendly 24-bit ANSI row rendering.

use std::fmt::Write as _;
use unicode_width::UnicodeWidthChar;

use crate::term::{Key, Modifiers};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Rgb(pub u8, pub u8, pub u8);

impl Rgb {
    pub const fn hex(v: u32) -> Self {
        Self(((v >> 16) & 0xff) as u8, ((v >> 8) & 0xff) as u8, (v & 0xff) as u8)
    }

    pub fn mix(self, other: Rgb, t: f32) -> Rgb {
        let lerp = |a: u8, b: u8| -> u8 {
            ((a as f32) + ((b as f32) - (a as f32)) * t)
                .round()
                .clamp(0.0, 255.0) as u8
        };
        Rgb(lerp(self.0, other.0), lerp(self.1, other.1), lerp(self.2, other.2))
    }

    pub fn luminance(self) -> f32 {
        (0.2126 * self.0 as f32 + 0.7152 * self.1 as f32 + 0.722 * self.2 as f32) / 255.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Style {
    pub fg: Option<Rgb>,
    pub bg: Option<Rgb>,
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: bool,
    pub underline_color: Option<Rgb>,
    pub strike: bool,
}

impl Style {
    pub const fn new() -> Self {
        Self {
            fg: None,
            bg: None,
            bold: false,
            dim: false,
            italic: false,
            underline: false,
            underline_color: None,
            strike: false,
        }
    }

    pub const fn fg(mut self, c: Rgb) -> Self {
        self.fg = Some(c);
        self
    }

    pub const fn bg(mut self, c: Rgb) -> Self {
        self.bg = Some(c);
        self
    }

    pub const fn bold(mut self) -> Self {
        self.bold = true;
        self
    }

    pub const fn italic(mut self) -> Self {
        self.italic = true;
        self
    }

    pub const fn underline(mut self) -> Self {
        self.underline = true;
        self
    }

    pub const fn strike(mut self) -> Self {
        self.strike = true;
        self
    }

    /// Emit minimal SGR escape codes relative to `prev` to slash bytes written over the wire.
    pub fn write_sgr_diff(
        &self,
        out: &mut String,
        prev: Option<Style>,
        default_fg: Rgb,
        default_bg: Rgb,
    ) {
        let fg = self.fg.unwrap_or(default_fg);
        let bg = self.bg.unwrap_or(default_bg);
        if let Some(p) = prev {
            let attrs_match = self.bold == p.bold
                && self.dim == p.dim
                && self.italic == p.italic
                && self.underline == p.underline
                && self.underline_color == p.underline_color
                && self.strike == p.strike;
            if attrs_match {
                let pfg = p.fg.unwrap_or(default_fg);
                let pbg = p.bg.unwrap_or(default_bg);
                match (fg != pfg, bg != pbg) {
                    (false, false) => return,
                    (true, false) => {
                        let _ = write!(out, "\x1b[38;2;{};{};{}m", fg.0, fg.1, fg.2);
                        return;
                    }
                    (false, true) => {
                        let _ = write!(out, "\x1b[48;2;{};{};{}m", bg.0, bg.1, bg.2);
                        return;
                    }
                    (true, true) => {
                        let _ = write!(
                            out,
                            "\x1b[38;2;{};{};{};48;2;{};{};{}m",
                            fg.0, fg.1, fg.2, bg.0, bg.1, bg.2
                        );
                        return;
                    }
                }
            }
        }
        let _ = write!(
            out,
            "\x1b[0;38;2;{};{};{};48;2;{};{};{}",
            fg.0, fg.1, fg.2, bg.0, bg.1, bg.2
        );
        if self.bold {
            out.push_str(";1");
        }
        if self.dim {
            out.push_str(";2");
        }
        if self.italic {
            out.push_str(";3");
        }
        if self.underline || self.underline_color.is_some() {
            out.push_str(";4");
        }
        if let Some(uc) = self.underline_color {
            let _ = write!(out, ";58;2;{};{};{}", uc.0, uc.1, uc.2);
        }
        if self.strike {
            out.push_str(";9");
        }
        out.push('m');
    }
}

#[derive(Debug, Clone)]
pub struct Theme {
    pub light: bool,
    pub bg: Rgb,
    pub fg: Rgb,
    pub sidebar_bg: Rgb,
    pub bar_bg: Rgb,
    pub tab_active_bg: Rgb,
    pub pill_bg: Rgb,
    pub pill_hover_bg: Rgb,
    pub pill_active_bg: Rgb,
    pub hover_bg: Rgb,
    pub sel_bg: Rgb,
    pub row_sel_bg: Rgb,
    pub caret_row_bg: Rgb,
    pub code_bg: Rgb,
    pub border: Rgb,
    pub guide_fg: Rgb,
    pub gutter_fg: Rgb,
    pub dim_fg: Rgb,
    pub muted_fg: Rgb,
    pub heading_fg: Rgb,
    pub accent: Rgb,
    pub accent_fg: Rgb,
    pub link: Rgb,
    pub saved_fg: Rgb,
    pub unsaved_fg: Rgb,
    pub warn_fg: Rgb,
    pub err_fg: Rgb,
    pub err_bg: Rgb,
    pub warn_bg: Rgb,
    pub add_bg: Rgb,
    pub del_bg: Rgb,
    pub hunk_bg: Rgb,
    pub hunk_fg: Rgb,
    pub find_bg: Rgb,
    pub thumb_fg: Rgb,
    // Git colors (calm IntelliJ / Zed inspired)
    pub git_added: Rgb,
    pub git_modified: Rgb,
    pub git_untracked: Rgb,
    pub git_deleted: Rgb,
    pub git_conflict: Rgb,
    pub git_ignored: Rgb,
    // Syntax colors
    pub syn_keyword: Rgb,
    pub syn_string: Rgb,
    pub syn_comment: Rgb,
    pub syn_number: Rgb,
    pub syn_func: Rgb,
    pub syn_type: Rgb,
    pub syn_const: Rgb,
    pub syn_attr: Rgb,
    pub syn_macro: Rgb,
    pub syn_tag: Rgb,
}

impl Theme {
    pub fn from_terminal(bg: Option<Rgb>, fg: Option<Rgb>, force_light: Option<bool>) -> Self {
        let light = force_light.unwrap_or_else(|| bg.map(|c| c.luminance() > 0.5).unwrap_or(false));
        let bg = bg.unwrap_or(if light { Rgb::hex(0xFAF9F7) } else { Rgb::hex(0x1B1C1F) });
        let fg = fg.unwrap_or(if light { Rgb::hex(0x1C1E24) } else { Rgb::hex(0xD5D8E0) });
        // Calm, refined Zed/Linear slate-blue accent (never screaming neon)
        let accent = if light { Rgb::hex(0x2563EB) } else { Rgb::hex(0x7AA2F7) };

        if light {
            Self {
                light: true,
                bg,
                fg,
                sidebar_bg: bg.mix(fg, 0.028),
                bar_bg: bg.mix(fg, 0.048),
                tab_active_bg: bg,
                pill_bg: bg.mix(fg, 0.07),
                pill_hover_bg: bg.mix(accent, 0.14),
                pill_active_bg: accent,
                hover_bg: bg.mix(fg, 0.055),
                sel_bg: bg.mix(accent, 0.22),
                row_sel_bg: bg.mix(accent, 0.13),
                caret_row_bg: bg.mix(fg, 0.03),
                code_bg: bg.mix(fg, 0.045),
                border: bg.mix(fg, 0.14),
                guide_fg: bg.mix(fg, 0.10),
                gutter_fg: bg.mix(fg, 0.34),
                dim_fg: bg.mix(fg, 0.48),
                muted_fg: bg.mix(fg, 0.64),
                heading_fg: Rgb::hex(0x111318),
                accent,
                accent_fg: Rgb::hex(0xFFFFFF),
                link: Rgb::hex(0x2563EB),
                saved_fg: Rgb::hex(0x1D7F42),
                unsaved_fg: Rgb::hex(0xC26D10),
                warn_fg: Rgb::hex(0xB4690E),
                err_fg: Rgb::hex(0xCF222E),
                err_bg: bg.mix(Rgb::hex(0xE03131), 0.10),
                warn_bg: bg.mix(Rgb::hex(0xF08C00), 0.10),
                add_bg: bg.mix(Rgb::hex(0x2F9E44), 0.12),
                del_bg: bg.mix(Rgb::hex(0xE03131), 0.11),
                hunk_bg: bg.mix(accent, 0.09),
                hunk_fg: Rgb::hex(0x2563EB),
                find_bg: bg.mix(Rgb::hex(0xFAB005), 0.35),
                thumb_fg: bg.mix(fg, 0.22),
                git_added: Rgb::hex(0x16793B),
                git_modified: Rgb::hex(0x1E56C5),
                git_untracked: Rgb::hex(0xBC472A),
                git_deleted: Rgb::hex(0x767880),
                git_conflict: Rgb::hex(0xB81D6B),
                git_ignored: Rgb::hex(0x88844A),
                syn_keyword: Rgb::hex(0x7C3AED),
                syn_string: Rgb::hex(0x157347),
                syn_comment: Rgb::hex(0x8A8F99),
                syn_number: Rgb::hex(0x0369A1),
                syn_func: Rgb::hex(0x1D4ED8),
                syn_type: Rgb::hex(0x0F766E),
                syn_const: Rgb::hex(0x9333EA),
                syn_attr: Rgb::hex(0xA16207),
                syn_macro: Rgb::hex(0x6D28D9),
                syn_tag: Rgb::hex(0x1D4ED8),
            }
        } else {
            Self {
                light: false,
                bg,
                fg,
                sidebar_bg: bg.mix(Rgb::hex(0x000000), 0.16),
                bar_bg: bg.mix(fg, 0.042),
                tab_active_bg: bg,
                pill_bg: bg.mix(fg, 0.075),
                pill_hover_bg: bg.mix(accent, 0.22),
                pill_active_bg: accent,
                hover_bg: bg.mix(fg, 0.055),
                sel_bg: bg.mix(accent, 0.28),
                row_sel_bg: bg.mix(accent, 0.18),
                caret_row_bg: bg.mix(fg, 0.036),
                code_bg: bg.mix(fg, 0.045),
                border: bg.mix(fg, 0.13),
                guide_fg: bg.mix(fg, 0.09),
                gutter_fg: bg.mix(fg, 0.32),
                dim_fg: bg.mix(fg, 0.46),
                muted_fg: bg.mix(fg, 0.66),
                heading_fg: Rgb::hex(0xEEF0F6),
                accent,
                accent_fg: Rgb::hex(0x13151A),
                link: Rgb::hex(0x7AA2F7),
                saved_fg: Rgb::hex(0x73C991),
                unsaved_fg: Rgb::hex(0xE0AF68),
                warn_fg: Rgb::hex(0xE0AF68),
                err_fg: Rgb::hex(0xF7768E),
                err_bg: bg.mix(Rgb::hex(0xF7768E), 0.14),
                warn_bg: bg.mix(Rgb::hex(0xE0AF68), 0.12),
                add_bg: bg.mix(Rgb::hex(0x73C991), 0.14),
                del_bg: bg.mix(Rgb::hex(0xF7768E), 0.15),
                hunk_bg: bg.mix(accent, 0.11),
                hunk_fg: Rgb::hex(0x89B4FA),
                find_bg: bg.mix(Rgb::hex(0xE0AF68), 0.30),
                thumb_fg: bg.mix(fg, 0.20),
                git_added: Rgb::hex(0x73C991),
                git_modified: Rgb::hex(0x7AA2F7),
                git_untracked: Rgb::hex(0xE07A6B),
                git_deleted: Rgb::hex(0x6E7380),
                git_conflict: Rgb::hex(0xF7768E),
                git_ignored: Rgb::hex(0x7B7D54),
                syn_keyword: Rgb::hex(0xBB9AF7),
                syn_string: Rgb::hex(0x9ECE6A),
                syn_comment: Rgb::hex(0x6B7280),
                syn_number: Rgb::hex(0xFF9E64),
                syn_func: Rgb::hex(0x7AA2F7),
                syn_type: Rgb::hex(0x2AC3DE),
                syn_const: Rgb::hex(0xFF9E64),
                syn_attr: Rgb::hex(0xE0AF68),
                syn_macro: Rgb::hex(0x7DCFFF),
                syn_tag: Rgb::hex(0x7AA2F7),
            }
        }
    }
}

/// Display width of a string in terminal cells.
pub fn str_width(s: &str) -> usize {
    if s.is_ascii() {
        return s.len();
    }
    s.chars().map(|c| UnicodeWidthChar::width(c).unwrap_or(0)).sum()
}

/// Truncate a string to fit within `max_cols` terminal cells, adding `…` if cut.
pub fn truncate(s: &str, max_cols: usize) -> String {
    if max_cols == 0 {
        return String::new();
    }
    if str_width(s) <= max_cols {
        return s.to_string();
    }
    let mut out = String::new();
    let mut w = 0;
    let limit = max_cols.saturating_sub(1);
    for ch in s.chars() {
        let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
        if w + cw > limit {
            break;
        }
        out.push(ch);
        w += cw;
    }
    out.push('…');
    out
}

/// Nerd Font icon + subtle accent RGB for a filename or directory.
pub fn icon_for(name: &str, is_dir: bool, is_open: bool, light: bool) -> (&'static str, Rgb) {
    if is_dir {
        let c = if light { Rgb::hex(0x4F74B8) } else { Rgb::hex(0x7AA2F7) };
        return (if is_open { "\u{f07c}" } else { "\u{f07b}" }, c);
    }
    let lower = name.to_ascii_lowercase();
    match lower.as_str() {
        "cargo.toml" | "cargo.lock" => return ("\u{e7a8}", Rgb::hex(0xDE6B48)),
        "dockerfile" | "containerfile" => return ("\u{f308}", Rgb::hex(0x389BFF)),
        "makefile" | "gnumakefile" => return ("\u{e673}", Rgb::hex(0xC97D42)),
        ".gitignore" | ".gitattributes" | ".gitmodules" => return ("\u{e702}", Rgb::hex(0xE06C5A)),
        "readme.md" | "agents.md" | "claude.md" => return ("\u{f48a}", Rgb::hex(0x6EA8D6)),
        "license" | "license.md" | "license.txt" => return ("\u{f0219}", Rgb::hex(0xD4A72C)),
        "package.json" | "package-lock.json" => return ("\u{e718}", Rgb::hex(0x73B86E)),
        "pyproject.toml" => return ("\u{e73c}", Rgb::hex(0x5E9CD3)),
        _ => {}
    }
    if lower.starts_with("dockerfile.") {
        return ("\u{f308}", Rgb::hex(0x389BFF));
    }
    let ext = lower.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    match ext {
        "rs" => ("\u{e7a8}", Rgb::hex(0xDE6B48)),
        "py" | "pyi" | "pyw" => ("\u{e73c}", Rgb::hex(0x5E9CD3)),
        "js" | "mjs" | "cjs" => ("\u{e74e}", Rgb::hex(0xE0AF68)),
        "ts" | "mts" | "cts" => ("\u{e628}", Rgb::hex(0x4B8BBE)),
        "jsx" | "tsx" => ("\u{e7ba}", Rgb::hex(0x61DAFB)),
        "go" => ("\u{e627}", Rgb::hex(0x2AC3DE)),
        "zig" => ("\u{e6a9}", Rgb::hex(0xF7A41D)),
        "java" => ("\u{e738}", Rgb::hex(0xCC6633)),
        "kt" | "kts" => ("\u{e634}", Rgb::hex(0xBB9AF7)),
        "c" | "h" => ("\u{e61e}", Rgb::hex(0x7AA2F7)),
        "cpp" | "cc" | "cxx" | "hpp" => ("\u{e61d}", Rgb::hex(0x7AA2F7)),
        "lua" => ("\u{e620}", Rgb::hex(0x7AA2F7)),
        "sh" | "bash" | "zsh" | "fish" => ("\u{f489}", Rgb::hex(0x9ECE6A)),
        "md" | "markdown" | "mdx" => ("\u{e73e}", Rgb::hex(0x6EA8D6)),
        "json" | "jsonl" => ("\u{e60b}", Rgb::hex(0xE0AF68)),
        "yaml" | "yml" => ("\u{e6a8}", Rgb::hex(0xDF7A7A)),
        "toml" | "ini" | "conf" | "cfg" => ("\u{e6b2}", Rgb::hex(0x9C9EA8)),
        "html" | "htm" => ("\u{e736}", Rgb::hex(0xE4684B)),
        "css" | "scss" | "sass" => ("\u{e749}", Rgb::hex(0x5CA8F5)),
        "sql" => ("\u{e706}", Rgb::hex(0xE0AF68)),
        "xml" | "svg" => ("\u{f05c0}", Rgb::hex(0xE38B4F)),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "ico" | "bmp" => ("\u{f1c5}", Rgb::hex(0xBB9AF7)),
        "pdf" => ("\u{f1c1}", Rgb::hex(0xF7768E)),
        "lock" => ("\u{f023}", Rgb::hex(0x8A8D96)),
        "txt" | "log" => ("\u{f15c}", Rgb::hex(0x8D95A5)),
        _ => ("\u{f15b}", if light { Rgb::hex(0x6B7280) } else { Rgb::hex(0x8A91A0) }),
    }
}

/// High-speed styled row builder with minimal diff SGR codes.
pub struct RowBuf {
    pub out: String,
    pub used: usize,
    pub cols: usize,
    pub default_fg: Rgb,
    pub default_bg: Rgb,
    last_style: Option<Style>,
}

impl RowBuf {
    pub fn new(row_1based: usize, cols: usize, default_fg: Rgb, default_bg: Rgb) -> Self {
        let mut out = String::with_capacity(cols * 2);
        let _ = write!(out, "\x1b[{row_1based};1H");
        Self {
            out,
            used: 0,
            cols,
            default_fg,
            default_bg,
            last_style: None,
        }
    }

    pub fn push(&mut self, text: &str, style: Style) {
        if self.used >= self.cols || text.is_empty() {
            return;
        }
        if self.last_style != Some(style) {
            style.write_sgr_diff(&mut self.out, self.last_style, self.default_fg, self.default_bg);
            self.last_style = Some(style);
        }
        if text.is_ascii() {
            let avail = self.cols - self.used;
            let bytes = text.as_bytes();
            let take = bytes.len().min(avail);
            for &b in &bytes[..take] {
                if b < 0x20 || b == 0x7f {
                    self.out.push(' ');
                } else {
                    self.out.push(b as char);
                }
            }
            self.used += take;
            return;
        }
        for ch in text.chars() {
            let cw = if ch == '\t' {
                1
            } else {
                UnicodeWidthChar::width(ch).unwrap_or(0)
            };
            if self.used + cw > self.cols {
                break;
            }
            if ch.is_control() {
                self.out.push(' ');
                self.used += 1;
            } else {
                self.out.push(ch);
                self.used += cw;
            }
        }
    }

    /// Push styled text wrapped in a safe OSC 8 terminal hyperlink (`http://` or `https://` only).
    /// Allows native Rex Cmd/Ctrl+Click link opening to target the exact URL (e.g. a file path).
    pub fn push_link(&mut self, text: &str, url: &str, style: Style) {
        if self.used >= self.cols {
            return;
        }
        let valid_url = (url.starts_with("http://") || url.starts_with("https://"))
            && !url.chars().any(|c| c.is_control() || c.is_whitespace());
        if !valid_url {
            self.push(text, style);
            return;
        }
        let _ = write!(self.out, "\x1b]8;;{url}\x1b\\");
        self.push(text, style);
        self.out.push_str("\x1b]8;;\x1b\\");
    }

    pub fn pad(&mut self, bg: Rgb) {
        if self.used < self.cols {
            let st = Style::new().bg(bg);
            if self.last_style != Some(st) {
                st.write_sgr_diff(&mut self.out, self.last_style, self.default_fg, self.default_bg);
                self.last_style = Some(st);
            }
            // BCE (Background Color Erase): 3 bytes instead of up to 120 spaces!
            self.out.push_str("\x1b[K");
            self.used = self.cols;
        }
    }

    pub fn finish(mut self, bg: Rgb) -> String {
        self.pad(bg);
        self.out.push_str("\x1b[0m");
        self.out
    }
}

/// Diff-based screen composer with hardware ANSI scroll-region support (DECSTBM).
/// Only emits changed rows — and on vertical scroll shifts the terminal's GPU buffer
/// in ~14 bytes so only the 1-3 newly exposed lines travel over the wire!
#[derive(Default)]
pub struct ScreenDiff {
    prev: Vec<String>,
    last_cols: usize,
}

impl ScreenDiff {
    pub fn invalidate(&mut self) {
        self.prev.clear();
    }

    /// Emit a hardware scroll region shift for rows `[top_0based..bot_0based_excl]`
    /// and update `self.prev` in lockstep so `diff()` only sends newly exposed lines.
    /// `delta > 0` scrolls content UP (viewport moves down); `delta < 0` scrolls content DOWN.
    pub fn scroll_region(
        &mut self,
        cols: usize,
        total_rows: usize,
        top_0based: usize,
        bot_0based_excl: usize,
        delta: isize,
    ) -> String {
        let h = bot_0based_excl.saturating_sub(top_0based);
        let mag = delta.unsigned_abs();
        if self.last_cols != cols
            || self.prev.len() != total_rows
            || self.prev.len() < bot_0based_excl
            || mag == 0
            || mag * 2 >= h
            || h < 4
        {
            return String::new();
        }
        // Shift cached rows in memory to match what the terminal will have on screen
        if delta > 0 {
            for r in top_0based..bot_0based_excl - mag {
                self.prev[r] = std::mem::take(&mut self.prev[r + mag]);
                // Rewrite the 1-based cursor address prefix `\x1b[ROW;1H` in the shifted row
                // so it matches the new row string if unchanged!
                rewrite_row_prefix(&mut self.prev[r], r + 1);
            }
            for r in bot_0based_excl - mag..bot_0based_excl {
                self.prev[r].clear();
            }
            format!("\x1b[{};{}r\x1b[{}S\x1b[r", top_0based + 1, bot_0based_excl, mag)
        } else {
            for r in (top_0based + mag..bot_0based_excl).rev() {
                self.prev[r] = std::mem::take(&mut self.prev[r - mag]);
                rewrite_row_prefix(&mut self.prev[r], r + 1);
            }
            for r in top_0based..top_0based + mag {
                self.prev[r].clear();
            }
            format!("\x1b[{};{}r\x1b[{}T\x1b[r", top_0based + 1, bot_0based_excl, mag)
        }
    }

    pub fn diff(&mut self, cols: usize, rows: Vec<String>) -> String {
        if self.last_cols != cols || self.prev.len() != rows.len() {
            self.prev.clear();
            self.last_cols = cols;
        }
        let mut out = String::new();
        for (i, line) in rows.iter().enumerate() {
            if self.prev.get(i) != Some(line) {
                out.push_str(line);
            }
        }
        self.prev = rows;
        out
    }
}

fn rewrite_row_prefix(row_str: &mut String, new_row_1based: usize) {
    if let Some(h_pos) = row_str.find('H') {
        let new_prefix = format!("\x1b[{new_row_1based};1H");
        row_str.replace_range(..=h_pos, &new_prefix);
    }
}

/// Fast, zero-jitter single-line text input with full keyboard cursor movement,
/// word jumping, selection, and mouse click/drag/double-click/triple-click support.
#[derive(Debug, Clone, Default)]
pub struct LineInput {
    pub text: String,
    /// Cursor position as a character index (`0..=char_len()`).
    pub cursor: usize,
    /// Selection anchor as a character index.
    pub anchor: Option<usize>,
    /// Horizontal viewport scroll offset in display columns.
    pub scroll: usize,
}

impl LineInput {
    pub fn new(initial: impl Into<String>) -> Self {
        let text = initial.into();
        let cursor = text.chars().count();
        Self {
            text,
            cursor,
            anchor: None,
            scroll: 0,
        }
    }

    pub fn as_str(&self) -> &str {
        &self.text
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn char_len(&self) -> usize {
        self.text.chars().count()
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
        self.anchor = None;
        self.scroll = 0;
    }

    pub fn selection(&self) -> Option<(usize, usize)> {
        let a = self.anchor?;
        if a == self.cursor {
            None
        } else if a < self.cursor {
            Some((a, self.cursor))
        } else {
            Some((self.cursor, a))
        }
    }

    pub fn selected_text(&self) -> Option<String> {
        let (lo, hi) = self.selection()?;
        let b0 = self.char_to_byte(lo);
        let b1 = self.char_to_byte(hi);
        Some(self.text[b0..b1].to_string())
    }

    fn char_to_byte(&self, ci: usize) -> usize {
        self.text
            .char_indices()
            .nth(ci)
            .map(|(b, _)| b)
            .unwrap_or(self.text.len())
    }

    fn is_word_char(c: char) -> bool {
        c.is_alphanumeric() || c == '_'
    }

    fn word_left(&self, from: usize) -> usize {
        let chars: Vec<char> = self.text.chars().collect();
        let mut i = from.min(chars.len());
        while i > 0 && !Self::is_word_char(chars[i - 1]) {
            i -= 1;
        }
        while i > 0 && Self::is_word_char(chars[i - 1]) {
            i -= 1;
        }
        i
    }

    fn word_right(&self, from: usize) -> usize {
        let chars: Vec<char> = self.text.chars().collect();
        let n = chars.len();
        let mut i = from.min(n);
        while i < n && !Self::is_word_char(chars[i]) {
            i += 1;
        }
        while i < n && Self::is_word_char(chars[i]) {
            i += 1;
        }
        i
    }

    fn delete_selection(&mut self) -> bool {
        let Some((lo, hi)) = self.selection() else {
            return false;
        };
        let b0 = self.char_to_byte(lo);
        let b1 = self.char_to_byte(hi);
        self.text.replace_range(b0..b1, "");
        self.cursor = lo;
        self.anchor = None;
        true
    }

    fn move_cursor(&mut self, target: usize, extend: bool) {
        let target = target.min(self.char_len());
        if extend {
            if self.anchor.is_none() {
                self.anchor = Some(self.cursor);
            }
        } else {
            self.anchor = None;
        }
        self.cursor = target;
        if self.anchor == Some(self.cursor) {
            self.anchor = None;
        }
    }

    pub fn insert_char(&mut self, ch: char) -> bool {
        self.delete_selection();
        let b = self.char_to_byte(self.cursor);
        self.text.insert(b, ch);
        self.cursor += 1;
        true
    }

    pub fn insert_str(&mut self, raw: &str) -> bool {
        let clean = raw.replace(['\r', '\n'], " ");
        if clean.is_empty() && self.selection().is_none() {
            return false;
        }
        self.delete_selection();
        let b = self.char_to_byte(self.cursor);
        self.text.insert_str(b, &clean);
        self.cursor += clean.chars().count();
        true
    }

    pub fn select_all(&mut self) {
        let len = self.char_len();
        if len > 0 {
            self.anchor = Some(0);
            self.cursor = len;
        } else {
            self.anchor = None;
            self.cursor = 0;
        }
    }

    /// Map a column offset relative to the start of the rendered input text to a char index.
    pub fn col_to_char(&self, rel_col: usize) -> usize {
        let target_col = self.scroll + rel_col;
        let mut acc = 0usize;
        for (i, ch) in self.text.chars().enumerate() {
            let w = UnicodeWidthChar::width(ch).unwrap_or(1).max(1);
            if target_col < acc + w {
                return i;
            }
            acc += w;
        }
        self.char_len()
    }

    pub fn click(&mut self, rel_col: usize, extend: bool) {
        let ci = self.col_to_char(rel_col);
        self.move_cursor(ci, extend);
    }

    pub fn drag(&mut self, rel_col: usize) {
        let ci = self.col_to_char(rel_col);
        self.move_cursor(ci, true);
    }

    pub fn select_word_at(&mut self, rel_col: usize) {
        let chars: Vec<char> = self.text.chars().collect();
        if chars.is_empty() {
            self.cursor = 0;
            self.anchor = None;
            return;
        }
        let idx = self.col_to_char(rel_col).min(chars.len().saturating_sub(1));
        let is_w = Self::is_word_char(chars[idx]);
        let mut lo = idx;
        while lo > 0 && Self::is_word_char(chars[lo - 1]) == is_w {
            lo -= 1;
        }
        let mut hi = idx + 1;
        while hi < chars.len() && Self::is_word_char(chars[hi]) == is_w {
            hi += 1;
        }
        self.anchor = Some(lo);
        self.cursor = hi;
    }

    /// Handle a keyboard event. Returns `(handled, text_changed)`.
    /// Cursor movement returns `(true, false)` so callers skip expensive re-searches!
    pub fn handle_key(&mut self, key: Key, mods: Modifiers) -> (bool, bool) {
        let len = self.char_len();
        match key {
            Key::Left => {
                if !mods.shift && !mods.alt && !mods.ctrl && !mods.cmd {
                    if let Some((lo, _)) = self.selection() {
                        self.move_cursor(lo, false);
                        return (true, false);
                    }
                }
                let target = if mods.cmd {
                    0
                } else if mods.alt || mods.ctrl {
                    self.word_left(self.cursor)
                } else {
                    self.cursor.saturating_sub(1)
                };
                self.move_cursor(target, mods.shift);
                (true, false)
            }
            Key::Right => {
                if !mods.shift && !mods.alt && !mods.ctrl && !mods.cmd {
                    if let Some((_, hi)) = self.selection() {
                        self.move_cursor(hi, false);
                        return (true, false);
                    }
                }
                let target = if mods.cmd {
                    len
                } else if mods.alt || mods.ctrl {
                    self.word_right(self.cursor)
                } else {
                    (self.cursor + 1).min(len)
                };
                self.move_cursor(target, mods.shift);
                (true, false)
            }
            Key::Home => {
                self.move_cursor(0, mods.shift);
                (true, false)
            }
            Key::End => {
                self.move_cursor(len, mods.shift);
                (true, false)
            }
            Key::Char('a') if mods.ctrl => {
                self.move_cursor(0, mods.shift);
                (true, false)
            }
            Key::Char('a') if mods.cmd => {
                self.select_all();
                (true, false)
            }
            Key::Char('e') if mods.ctrl => {
                self.move_cursor(len, mods.shift);
                (true, false)
            }
            Key::Backspace => {
                if self.delete_selection() {
                    return (true, true);
                }
                if self.cursor == 0 {
                    return (true, false);
                }
                let start = if mods.cmd {
                    0
                } else if mods.alt || mods.ctrl {
                    self.word_left(self.cursor)
                } else {
                    self.cursor - 1
                };
                let b0 = self.char_to_byte(start);
                let b1 = self.char_to_byte(self.cursor);
                self.text.replace_range(b0..b1, "");
                self.cursor = start;
                (true, true)
            }
            Key::Delete => {
                if self.delete_selection() {
                    return (true, true);
                }
                if self.cursor >= len {
                    return (true, false);
                }
                let end = if mods.alt || mods.ctrl {
                    self.word_right(self.cursor)
                } else {
                    self.cursor + 1
                };
                let b0 = self.char_to_byte(self.cursor);
                let b1 = self.char_to_byte(end);
                self.text.replace_range(b0..b1, "");
                (true, true)
            }
            Key::Char('w') if mods.ctrl => {
                if self.delete_selection() {
                    return (true, true);
                }
                if self.cursor == 0 {
                    return (true, false);
                }
                let start = self.word_left(self.cursor);
                let b0 = self.char_to_byte(start);
                let b1 = self.char_to_byte(self.cursor);
                self.text.replace_range(b0..b1, "");
                self.cursor = start;
                (true, true)
            }
            Key::Char('u') if mods.ctrl => {
                if self.text.is_empty() {
                    return (true, false);
                }
                if self.cursor > 0 {
                    let b1 = self.char_to_byte(self.cursor);
                    self.text.replace_range(..b1, "");
                    self.cursor = 0;
                    self.anchor = None;
                } else {
                    self.clear();
                }
                (true, true)
            }
            Key::Char('k') if mods.ctrl => {
                if self.cursor >= len {
                    return (true, false);
                }
                let b0 = self.char_to_byte(self.cursor);
                self.text.truncate(b0);
                self.anchor = None;
                (true, true)
            }
            Key::Char(ch) if !mods.ctrl && !mods.cmd && !mods.alt => {
                self.insert_char(ch);
                (true, true)
            }
            _ => (false, false),
        }
    }

    /// Render the input into `rb` within `max_w` columns with zero-jitter cursor highlighting
    /// (steady cell positions when moving left/right or clicking) and automatic horizontal scroll.
    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &mut self,
        rb: &mut RowBuf,
        max_w: usize,
        focused: bool,
        placeholder: &str,
        text_st: Style,
        ph_st: Style,
        cur_st: Style,
        sel_st: Style,
        bar_st: Style,
    ) {
        if max_w == 0 {
            return;
        }
        if self.text.is_empty() {
            self.scroll = 0;
            let mut used = 0usize;
            if focused {
                rb.push("▏", bar_st);
                used = 1;
            }
            if !placeholder.is_empty() && max_w > used {
                rb.push(&truncate(placeholder, max_w - used), ph_st);
            }
            return;
        }

        // Compute display column of cursor and adjust horizontal scroll viewport
        let mut cursor_col = 0usize;
        for (i, ch) in self.text.chars().enumerate() {
            if i == self.cursor {
                break;
            }
            cursor_col += UnicodeWidthChar::width(ch).unwrap_or(1).max(1);
        }
        let vis_w = max_w.max(1);
        if cursor_col < self.scroll {
            self.scroll = cursor_col;
        } else if cursor_col + 1 > self.scroll + vis_w {
            self.scroll = cursor_col + 1 - vis_w;
        }

        let sel = self.selection();
        let mut acc = 0usize;
        let mut emitted = 0usize;
        let mut buf = [0u8; 4];
        for (i, ch) in self.text.chars().enumerate() {
            let w = UnicodeWidthChar::width(ch).unwrap_or(1).max(1);
            let next = acc + w;
            if next <= self.scroll {
                acc = next;
                continue;
            }
            if emitted + w > vis_w {
                break;
            }
            let in_sel = sel.is_some_and(|(lo, hi)| i >= lo && i < hi);
            let is_cur = focused && i == self.cursor;
            let st = if is_cur {
                cur_st
            } else if in_sel {
                sel_st
            } else {
                text_st
            };
            rb.push(ch.encode_utf8(&mut buf), st);
            emitted += w;
            acc = next;
        }
        if focused && self.cursor == self.char_len() && emitted < vis_w {
            rb.push("▏", bar_st);
        }
    }

    /// Visual column offset (0-based) of the caret inside the rendered viewport of width `max_w`.
    pub fn cursor_screen_offset(&self, max_w: usize) -> usize {
        if self.text.is_empty() || max_w == 0 {
            return 0;
        }
        let mut cursor_col = 0usize;
        for (i, ch) in self.text.chars().enumerate() {
            if i == self.cursor {
                break;
            }
            cursor_col += UnicodeWidthChar::width(ch).unwrap_or(1).max(1);
        }
        cursor_col
            .saturating_sub(self.scroll)
            .min(max_w.saturating_sub(1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_screen_diff_scroll_region_sends_only_exposed_rows() {
        let mut sd = ScreenDiff::default();
        let make = |offset: usize| -> Vec<String> {
            let mut rows = vec!["\x1b[1;1HTAB".to_string()];
            for i in 0..10 {
                rows.push(format!("\x1b[{};1Hline {}", i + 2, offset + i));
            }
            rows.push("\x1b[12;1HSTATUS".to_string());
            rows
        };
        let first = sd.diff(40, make(0));
        assert!(first.contains("line 0"));
        assert!(first.contains("line 9"));

        let scroll_seq = sd.scroll_region(40, 12, 1, 11, 2);
        assert_eq!(scroll_seq, "\x1b[2;11r\x1b[2S\x1b[r");
        let second = sd.diff(40, make(2));
        // Only newly exposed lines 10 & 11 should be emitted!
        assert!(!second.contains("line 2"));
        assert!(!second.contains("line 9"));
        assert!(second.contains("line 10"));
        assert!(second.contains("line 11"));
    }

    #[test]
    fn test_line_input_cursor_selection_and_mouse() {
        let mut inp = LineInput::new("hello world");
        assert_eq!(inp.cursor, 11);

        // Arrow left does NOT mutate text (text_changed == false)
        assert_eq!(inp.handle_key(Key::Left, Modifiers::default()), (true, false));
        assert_eq!(inp.cursor, 10);

        // Option+Left jumps to start of "world"
        assert_eq!(
            inp.handle_key(Key::Left, Modifiers { alt: true, ..Default::default() }),
            (true, false)
        );
        assert_eq!(inp.cursor, 6);

        // Insert in the middle
        assert_eq!(inp.handle_key(Key::Char('!'), Modifiers::default()), (true, true));
        assert_eq!(inp.as_str(), "hello !world");
        assert_eq!(inp.cursor, 7);

        // Delete forward
        assert_eq!(inp.handle_key(Key::Delete, Modifiers::default()), (true, true));
        assert_eq!(inp.as_str(), "hello !orld");

        // Mouse click & drag selection + replace
        inp.click(0, false);
        assert_eq!(inp.cursor, 0);
        inp.drag(5);
        assert_eq!(inp.selected_text().as_deref(), Some("hello"));
        assert_eq!(inp.insert_str("hi"), true);
        assert_eq!(inp.as_str(), "hi !orld");

        // Double-click selects word cleanly
        inp.select_word_at(0);
        assert_eq!(inp.selected_text().as_deref(), Some("hi"));
        assert_eq!(inp.handle_key(Key::Backspace, Modifiers::default()), (true, true));
        assert_eq!(inp.as_str(), " !orld");
    }
}
