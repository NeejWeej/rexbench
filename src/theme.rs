//! Refined, calm live light/dark theme derived from Rex's terminal colors,
//! plus Nerd Font icons and high-speed diff-friendly 24-bit ANSI row rendering.

use std::fmt::Write as _;
use unicode_width::UnicodeWidthChar;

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
}
