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

#[inline]
fn push_u8(out: &mut String, mut n: u8) {
    if n >= 100 {
        out.push((b'0' + n / 100) as char);
        n %= 100;
        out.push((b'0' + n / 10) as char);
        out.push((b'0' + n % 10) as char);
    } else if n >= 10 {
        out.push((b'0' + n / 10) as char);
        out.push((b'0' + n % 10) as char);
    } else {
        out.push((b'0' + n) as char);
    }
}

#[inline]
fn push_usize(out: &mut String, n: usize) {
    if n < 10 {
        out.push((b'0' + n as u8) as char);
        return;
    }
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    let mut v = n;
    while v > 0 {
        i -= 1;
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
    }
    if let Ok(s) = std::str::from_utf8(&buf[i..]) {
        out.push_str(s);
    }
}

#[inline]
fn push_rgb_params(out: &mut String, c: Rgb) {
    push_u8(out, c.0);
    out.push(';');
    push_u8(out, c.1);
    out.push(';');
    push_u8(out, c.2);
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

    /// Emit minimal incremental SGR escape codes relative to `prev` to slash bytes over the wire.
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
            let pfg = p.fg.unwrap_or(default_fg);
            let pbg = p.bg.unwrap_or(default_bg);
            let u_now = self.underline || self.underline_color.is_some();
            let u_prev = p.underline || p.underline_color.is_some();
            let intensity_reset = (p.bold && !self.bold) || (p.dim && !self.dim);

            let start_len = out.len();
            let sep = |buf: &mut String| {
                if buf.len() == start_len {
                    buf.push_str("\x1b[");
                } else {
                    buf.push(';');
                }
            };

            if intensity_reset {
                sep(out);
                out.push_str("22");
                if self.bold {
                    out.push_str(";1");
                }
                if self.dim {
                    out.push_str(";2");
                }
            } else {
                if self.bold && !p.bold {
                    sep(out);
                    out.push('1');
                }
                if self.dim && !p.dim {
                    sep(out);
                    out.push('2');
                }
            }
            if self.italic != p.italic {
                sep(out);
                out.push_str(if self.italic { "3" } else { "23" });
            }
            if u_now != u_prev {
                sep(out);
                out.push_str(if u_now { "4" } else { "24" });
            }
            if self.underline_color != p.underline_color {
                sep(out);
                if let Some(uc) = self.underline_color {
                    out.push_str("58;2;");
                    push_rgb_params(out, uc);
                } else {
                    out.push_str("59");
                }
            }
            if self.strike != p.strike {
                sep(out);
                out.push_str(if self.strike { "9" } else { "29" });
            }
            if fg != pfg {
                sep(out);
                out.push_str("38;2;");
                push_rgb_params(out, fg);
            }
            if bg != pbg {
                sep(out);
                out.push_str("48;2;");
                push_rgb_params(out, bg);
            }
            if out.len() > start_len {
                out.push('m');
            }
            return;
        }

        out.push_str("\x1b[0;38;2;");
        push_rgb_params(out, fg);
        out.push_str(";48;2;");
        push_rgb_params(out, bg);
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
            out.push_str(";58;2;");
            push_rgb_params(out, uc);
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

/// Character class for VS Code-style word boundary navigation.
#[derive(Clone, Copy, PartialEq, Eq)]
enum WordCharClass {
    Space,
    Word,
    Punct,
}

fn word_char_class(c: char) -> WordCharClass {
    if c.is_whitespace() {
        WordCharClass::Space
    } else if c.is_alphanumeric() || c == '_' {
        WordCharClass::Word
    } else {
        WordCharClass::Punct
    }
}

/// Move one word (or camelCase/snake_case subword when `subword == true`) left within `chars`.
/// Stops cleanly on word tokens and punctuation runs instead of blasting across symbols.
pub fn word_left_col(chars: &[char], col: usize, subword: bool) -> usize {
    let mut i = col.min(chars.len());
    while i > 0 && word_char_class(chars[i - 1]) == WordCharClass::Space {
        i -= 1;
    }
    if i == 0 {
        return 0;
    }
    match word_char_class(chars[i - 1]) {
        WordCharClass::Punct => {
            while i > 0 && word_char_class(chars[i - 1]) == WordCharClass::Punct {
                i -= 1;
            }
        }
        WordCharClass::Word => {
            if !subword {
                while i > 0 && word_char_class(chars[i - 1]) == WordCharClass::Word {
                    i -= 1;
                }
            } else {
                while i > 0 && chars[i - 1] == '_' {
                    i -= 1;
                }
                if i == 0 || word_char_class(chars[i - 1]) != WordCharClass::Word {
                    return i;
                }
                if chars[i - 1].is_uppercase() {
                    while i > 0 && chars[i - 1].is_uppercase() {
                        i -= 1;
                    }
                } else {
                    while i > 0 && chars[i - 1].is_alphanumeric() && !chars[i - 1].is_uppercase() {
                        i -= 1;
                    }
                    if i > 0 && chars[i - 1].is_uppercase() {
                        i -= 1;
                    }
                }
            }
        }
        WordCharClass::Space => {}
    }
    i
}

/// Move one word (or camelCase/snake_case subword when `subword == true`) right within `chars`.
/// Stops cleanly on word ends and punctuation runs (VS Code macOS Option+Right style).
pub fn word_right_col(chars: &[char], col: usize, subword: bool) -> usize {
    let n = chars.len();
    let mut i = col.min(n);
    while i < n && word_char_class(chars[i]) == WordCharClass::Space {
        i += 1;
    }
    if i >= n {
        return n;
    }
    match word_char_class(chars[i]) {
        WordCharClass::Punct => {
            while i < n && word_char_class(chars[i]) == WordCharClass::Punct {
                i += 1;
            }
        }
        WordCharClass::Word => {
            if !subword {
                while i < n && word_char_class(chars[i]) == WordCharClass::Word {
                    i += 1;
                }
            } else {
                while i < n && chars[i] == '_' {
                    i += 1;
                }
                if i >= n || word_char_class(chars[i]) != WordCharClass::Word {
                    return i;
                }
                if chars[i].is_uppercase() {
                    if i + 1 < n && chars[i + 1].is_uppercase() {
                        while i < n && chars[i].is_uppercase() {
                            i += 1;
                        }
                        if i < n && chars[i].is_lowercase() {
                            i -= 1;
                        }
                    } else {
                        i += 1;
                        while i < n && chars[i].is_alphanumeric() && !chars[i].is_uppercase() {
                            i += 1;
                        }
                    }
                } else {
                    while i < n && chars[i].is_alphanumeric() && !chars[i].is_uppercase() {
                        i += 1;
                    }
                }
            }
        }
        WordCharClass::Space => {}
    }
    i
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
        let mut out = String::with_capacity(cols.saturating_mul(2).max(32));
        out.push_str("\x1b[");
        push_usize(&mut out, row_1based);
        out.push_str(";1H");
        Self {
            out,
            used: 0,
            cols,
            default_fg,
            default_bg,
            last_style: None,
        }
    }

    /// Emit `count` spaces with `bg` without allocating a temporary `String` or changing `fg`.
    pub fn push_spaces(&mut self, count: usize, bg: Rgb) {
        if count == 0 || self.used >= self.cols {
            return;
        }
        let take = count.min(self.cols - self.used);
        self.apply_space_bg(bg);
        const SPACES: &str = "                                                                ";
        let mut rem = take;
        while rem > 0 {
            let n = rem.min(SPACES.len());
            self.out.push_str(&SPACES[..n]);
            rem -= n;
        }
        self.used += take;
    }

    /// Emit `count` copies of `ch` (width 1) with `style` without heap allocation.
    pub fn push_repeat(&mut self, ch: char, count: usize, style: Style) {
        if count == 0 || self.used >= self.cols {
            return;
        }
        if ch == ' ' && !style.underline && style.underline_color.is_none() && !style.strike {
            self.push_spaces(count, style.bg.unwrap_or(self.default_bg));
            return;
        }
        let cw = UnicodeWidthChar::width(ch).unwrap_or(1).max(1);
        let avail_reps = (self.cols - self.used) / cw;
        let take = count.min(avail_reps);
        if take == 0 {
            return;
        }
        if self.last_style != Some(style) {
            style.write_sgr_diff(&mut self.out, self.last_style, self.default_fg, self.default_bg);
            self.last_style = Some(style);
        }
        let mut buf = [0u8; 4];
        let s = ch.encode_utf8(&mut buf);
        for _ in 0..take {
            self.out.push_str(s);
        }
        self.used += take * cw;
    }

    #[inline]
    fn apply_space_bg(&mut self, bg: Rgb) {
        if let Some(mut p) = self.last_style {
            let p_clean = !p.underline && p.underline_color.is_none() && !p.strike;
            if p_clean {
                let pbg = p.bg.unwrap_or(self.default_bg);
                if pbg != bg {
                    self.out.push_str("\x1b[48;2;");
                    push_rgb_params(&mut self.out, bg);
                    self.out.push('m');
                    p.bg = Some(bg);
                    self.last_style = Some(p);
                }
                return;
            }
        }
        let st = Style::new().bg(bg);
        st.write_sgr_diff(&mut self.out, self.last_style, self.default_fg, self.default_bg);
        self.last_style = Some(st);
    }

    pub fn push(&mut self, text: &str, style: Style) {
        if self.used >= self.cols || text.is_empty() {
            return;
        }
        if text.is_ascii() {
            let avail = self.cols - self.used;
            let bytes = text.as_bytes();
            let take = bytes.len().min(avail);
            let slice = &bytes[..take];
            let all_spaces = slice.iter().all(|&b| b == b' ');
            if all_spaces && !style.underline && style.underline_color.is_none() && !style.strike {
                self.apply_space_bg(style.bg.unwrap_or(self.default_bg));
                // Safe because every byte is 0x20 (ASCII space)
                self.out.push_str(&text[..take]);
                self.used += take;
                return;
            }
            if self.last_style != Some(style) {
                style.write_sgr_diff(&mut self.out, self.last_style, self.default_fg, self.default_bg);
                self.last_style = Some(style);
            }
            if slice.iter().all(|&b| b >= 0x20 && b != 0x7f) {
                self.out.push_str(&text[..take]);
            } else {
                for &b in slice {
                    if b < 0x20 || b == 0x7f {
                        self.out.push(' ');
                    } else {
                        self.out.push(b as char);
                    }
                }
            }
            self.used += take;
            return;
        }
        if self.last_style != Some(style) {
            style.write_sgr_diff(&mut self.out, self.last_style, self.default_fg, self.default_bg);
            self.last_style = Some(style);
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

    /// Push styled text wrapped in a safe OSC 8 terminal hyperlink (`http://`, `https://`, or `mailto:`).
    /// Allows native Rex Cmd/Ctrl+Click link opening to target the exact URL without Remote Control.
    pub fn push_link(&mut self, text: &str, url: &str, style: Style) {
        if self.used >= self.cols {
            return;
        }
        let valid_url = (url.starts_with("http://")
            || url.starts_with("https://")
            || url.starts_with("mailto:"))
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
            // BCE (`\x1b[K`) only uses the active background color — never reset fg/attrs!
            match self.last_style {
                Some(mut p) => {
                    if p.bg.unwrap_or(self.default_bg) != bg {
                        self.out.push_str("\x1b[48;2;");
                        push_rgb_params(&mut self.out, bg);
                        self.out.push('m');
                        p.bg = Some(bg);
                        self.last_style = Some(p);
                    }
                }
                None => {
                    self.out.push_str("\x1b[0;48;2;");
                    push_rgb_params(&mut self.out, bg);
                    self.out.push('m');
                    // Note: fg wasn't emitted, so keep `last_style = None` if anything follows.
                }
            }
            self.out.push_str("\x1b[K");
            self.used = self.cols;
        }
    }

    /// Finish a row with a 1-column right-edge scrollbar using BCE (`\x1b[K`) + CHA (`\x1b[colG`)
    /// instead of emitting up to 100+ literal space bytes!
    pub fn finish_with_scrollbar(
        mut self,
        row_bg: Rgb,
        bar_bg: Rgb,
        on_thumb: bool,
        thumb_fg: Rgb,
    ) -> String {
        if self.cols <= 1 {
            return self.finish(row_bg);
        }
        if !on_thumb && row_bg == bar_bg {
            return self.finish(bar_bg);
        }
        let target_pad = self.cols - 1;
        if self.used < target_pad {
            let gap = target_pad - self.used;
            if gap <= 8 {
                self.push_spaces(gap, row_bg);
            } else {
                // BCE erases the entire remainder of the line in 3 bytes, then CHA jumps to last col!
                self.pad(row_bg);
                self.out.push_str("\x1b[");
                push_usize(&mut self.out, self.cols);
                self.out.push('G');
                self.used = target_pad;
            }
        }
        if self.used < self.cols {
            if on_thumb {
                self.push("┃", Style::new().fg(thumb_fg).bg(bar_bg));
            } else {
                self.push_spaces(1, bar_bg);
            }
        }
        self.out
    }

    pub fn finish(mut self, bg: Rgb) -> String {
        self.pad(bg);
        self.out
    }
}

/// Terminal hardware cursor state tracked across frames to suppress redundant cursor escapes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorState {
    Hidden,
    Visible { row: usize, col: usize, shape: u8 },
}

/// Diff-based screen composer with hardware ANSI scroll-region support (DECSTBM)
/// and cursor-state deduplication. Only emits changed rows — and on vertical scroll shifts
/// the terminal's GPU buffer in ~14 bytes so only newly exposed lines travel over the wire.
#[derive(Default)]
pub struct ScreenDiff {
    prev: Vec<String>,
    last_cols: usize,
    last_cursor: Option<CursorState>,
    last_shape: Option<u8>,
}

impl ScreenDiff {
    pub fn invalidate(&mut self) {
        self.prev.clear();
        self.last_cursor = None;
        self.last_shape = None;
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
        if !out.is_empty() {
            out.push_str("\x1b[0m");
        }
        self.prev = rows;
        out
    }

    /// Compose a complete minimal wire frame from optional `prefix`, new `rows`, optional
    /// `suffix_extra` (e.g. Kitty graphics), and target `cursor`. Returns an empty string
    /// (zero bytes transmitted!) when nothing visually changed.
    pub fn compose_frame(
        &mut self,
        cols: usize,
        prefix: &str,
        rows: Vec<String>,
        suffix_extra: &str,
        cursor: CursorState,
    ) -> String {
        let diff_body = self.diff(cols, rows);
        let body_changed = !prefix.is_empty() || !diff_body.is_empty() || !suffix_extra.is_empty();
        let cursor_changed = self.last_cursor != Some(cursor);
        if !body_changed && !cursor_changed {
            return String::new();
        }
        let mut out = String::with_capacity(prefix.len() + diff_body.len() + suffix_extra.len() + 24);
        out.push_str(prefix);
        out.push_str(&diff_body);
        out.push_str(suffix_extra);
        match cursor {
            CursorState::Hidden => {
                if self.last_cursor != Some(CursorState::Hidden) {
                    out.push_str("\x1b[?25l");
                }
            }
            CursorState::Visible { row, col, shape } => {
                // Always reposition if cursor moved or drawing moved the terminal cursor.
                out.push_str("\x1b[");
                push_usize(&mut out, row + 1);
                out.push(';');
                push_usize(&mut out, col + 1);
                out.push('H');
                if self.last_shape != Some(shape) {
                    out.push_str("\x1b[");
                    push_u8(&mut out, shape);
                    out.push_str(" q");
                    self.last_shape = Some(shape);
                }
                if !matches!(self.last_cursor, Some(CursorState::Visible { .. })) {
                    out.push_str("\x1b[?25h");
                }
            }
        }
        self.last_cursor = Some(cursor);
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
        word_left_col(&chars, from, false)
    }

    fn word_right(&self, from: usize) -> usize {
        let chars: Vec<char> = self.text.chars().collect();
        word_right_col(&chars, from, false)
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
        if let Some(act) = crate::keymap::resolve_editor_compat(&key, mods, true) {
            match act {
                crate::keymap::CompatAction::WordLeft { select } => {
                    let target = self.word_left(self.cursor);
                    self.move_cursor(target, select);
                    return (true, false);
                }
                crate::keymap::CompatAction::WordRight { select } => {
                    let target = self.word_right(self.cursor);
                    self.move_cursor(target, select);
                    return (true, false);
                }
                crate::keymap::CompatAction::DeleteWordRight => {
                    if self.delete_selection() {
                        return (true, true);
                    }
                    if self.cursor >= len {
                        return (true, false);
                    }
                    let end = self.word_right(self.cursor);
                    let b0 = self.char_to_byte(self.cursor);
                    let b1 = self.char_to_byte(end);
                    self.text.replace_range(b0..b1, "");
                    return (true, true);
                }
                crate::keymap::CompatAction::LineStart { select } => {
                    self.move_cursor(0, select);
                    return (true, false);
                }
                crate::keymap::CompatAction::LineEnd { select } => {
                    self.move_cursor(len, select);
                    return (true, false);
                }
                crate::keymap::CompatAction::DeleteToLineStart => {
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
                    return (true, true);
                }
                crate::keymap::CompatAction::DeleteToLineEnd => {
                    if self.cursor >= len {
                        return (true, false);
                    }
                    let b0 = self.char_to_byte(self.cursor);
                    self.text.truncate(b0);
                    self.anchor = None;
                    return (true, true);
                }
                crate::keymap::CompatAction::SelectAll => {
                    self.select_all();
                    return (true, false);
                }
            }
        }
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

    #[test]
    fn test_word_boundaries_subword_and_rex_alt_bf_in_line_input() {
        // VS Code-style 3-class boundaries stop cleanly at words AND punctuation runs
        let chars: Vec<char> = "foo.bar(baz_qux);".chars().collect();
        assert_eq!(word_right_col(&chars, 0, false), 3);  // foo|
        assert_eq!(word_right_col(&chars, 3, false), 4);  // foo.|
        assert_eq!(word_right_col(&chars, 4, false), 7);  // foo.bar|
        assert_eq!(word_right_col(&chars, 7, false), 8);  // foo.bar(|
        assert_eq!(word_right_col(&chars, 8, false), 15); // foo.bar(baz_qux|
        assert_eq!(word_right_col(&chars, 15, false), 17); // foo.bar(baz_qux);|
        assert_eq!(word_left_col(&chars, 17, false), 15); // foo.bar(baz_qux|);
        assert_eq!(word_left_col(&chars, 15, false), 8);  // foo.bar(|baz_qux);
        assert_eq!(word_left_col(&chars, 8, false), 7);   // foo.bar|(baz_qux);

        // Subword (camelCase / acronym / snake_case) navigation
        let sub: Vec<char> = "HTMLParser_v2".chars().collect();
        assert_eq!(word_right_col(&sub, 0, true), 4);   // HTML|Parser_v2
        assert_eq!(word_right_col(&sub, 4, true), 10);  // HTMLParser|_v2
        assert_eq!(word_right_col(&sub, 10, true), 13); // HTMLParser_v2|
        assert_eq!(word_left_col(&sub, 13, true), 11);  // HTMLParser_|v2
        assert_eq!(word_left_col(&sub, 11, true), 4);   // HTML|Parser_v2
        assert_eq!(word_left_col(&sub, 4, true), 0);    // |HTMLParser_v2

        // LineInput handles Rex Mac App Kitty Alt+b (`\x1b[98;3u`), Alt+f, Alt+Shift+b, and Alt+d
        let mut inp = LineInput::new("alpha beta gamma");
        let mut wire = b"\x1b[98;3u".to_vec();
        let evs = crate::term::parse_events(&mut wire);
        let crate::term::Event::Key(k, m) = evs[0].clone() else {
            panic!("expected key event");
        };
        assert_eq!(inp.handle_key(k, m), (true, false));
        assert_eq!(inp.cursor, 11); // before "gamma"

        // Shift+Alt+b selects previous word ("beta ")
        assert_eq!(
            inp.handle_key(
                Key::Char('b'),
                Modifiers { alt: true, shift: true, ..Default::default() }
            ),
            (true, false)
        );
        assert_eq!(inp.selected_text().as_deref(), Some("beta "));

        // Alt+f jumps forward word-by-word
        inp.click(0, false);
        assert_eq!(
            inp.handle_key(Key::Char('f'), Modifiers { alt: true, ..Default::default() }),
            (true, false)
        );
        assert_eq!(inp.cursor, 5);

        // Alt+d deletes next word forward
        assert_eq!(
            inp.handle_key(Key::Char('d'), Modifiers { alt: true, ..Default::default() }),
            (true, true)
        );
        assert_eq!(inp.as_str(), "alpha gamma");
    }

    #[test]
    fn test_incremental_sgr_and_bce_scrollbar_wire_savings() {
        let fg = Rgb(200, 210, 220);
        let bg = Rgb(20, 21, 24);
        let kw = Rgb(180, 140, 240);
        let thumb = Rgb(80, 85, 95);

        // 1. Incremental bold toggle never re-emits unchanged bg or full reset
        let mut s = String::new();
        let st_plain = Style::new().fg(fg).bg(bg);
        let st_kw = Style::new().fg(kw).bg(bg).bold();
        st_kw.write_sgr_diff(&mut s, Some(st_plain), fg, bg);
        assert_eq!(s, "\x1b[1;38;2;180;140;240m");
        assert!(!s.contains("48;2;"), "unchanged bg must not be re-emitted");
        s.clear();
        st_plain.write_sgr_diff(&mut s, Some(st_kw), fg, bg);
        assert_eq!(s, "\x1b[22;38;2;200;210;220m");

        // 2. Non-thumb row on a 120-col screen ends in bare BCE `\x1b[K` with zero trailing spaces
        let mut rb = RowBuf::new(2, 120, fg, bg);
        rb.push("fn ", st_kw);
        rb.push("main()", st_plain);
        let row = rb.finish_with_scrollbar(bg, bg, false, thumb);
        assert!(row.ends_with("\x1b[K"), "got: {row:?}");
        assert!(!row.contains("        "), "must not emit long runs of trailing spaces");
        assert!(row.len() < 120, "wire bytes should stay tiny: {}", row.len());

        // 3. Thumb row uses BCE + CHA `\x1b[120G` instead of 100 literal spaces
        let mut rb2 = RowBuf::new(3, 120, fg, bg);
        rb2.push("let x = 1;", st_plain);
        let row2 = rb2.finish_with_scrollbar(bg, bg, true, thumb);
        assert!(row2.contains("\x1b[K\x1b[120G"), "got: {row2:?}");
        assert!(row2.contains("┃"));
        assert!(!row2.contains("        "));
    }

    #[test]
    fn test_screen_diff_compose_frame_suppresses_noop_and_redundant_cursor() {
        let mut sd = ScreenDiff::default();
        let rows = vec!["\x1b[1;1Hhello\x1b[K".to_string()];
        let f1 = sd.compose_frame(
            40,
            "",
            rows.clone(),
            "",
            CursorState::Visible { row: 0, col: 5, shape: 5 },
        );
        assert!(f1.contains("hello"));
        assert!(f1.contains("\x1b[5 q\x1b[?25h"));

        // Identical frame + identical cursor -> 0 bytes!
        let f2 = sd.compose_frame(
            40,
            "",
            rows.clone(),
            "",
            CursorState::Visible { row: 0, col: 5, shape: 5 },
        );
        assert!(f2.is_empty(), "expected 0 bytes for no-op redraw, got {f2:?}");

        // Cursor moves right without changing shape/visibility -> only CUP `\x1b[1;7H`!
        let f3 = sd.compose_frame(
            40,
            "",
            rows,
            "",
            CursorState::Visible { row: 0, col: 6, shape: 5 },
        );
        assert_eq!(f3, "\x1b[1;7H");
    }
}
