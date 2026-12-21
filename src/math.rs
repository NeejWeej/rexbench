//! Pure-Rust, zero-dependency LaTeX math → clean Unicode renderer for terminal
//! Markdown previews and offline fallbacks in the browser Markdown viewer.
//!
//! Designed for readability in monospace terminals:
//! - Converts common LaTeX macros (Greek, logic, set theory, relations, calculus,
//!   blackboard bold, script, fraktur, operators, delimiters, spacing) to Unicode.
//! - Converts superscripts/subscripts to Unicode ONLY when every character has a
//!   clean monospace glyph, falling back to tidy `_pf` / `_(a+b)` / `^(x+1)`
//!   rather than producing half-converted mojibake.
//! - Extracts top-level `\boxed{...}` and `\tag{...}` in display math so
//!   `src/markdown.rs` can draw a crisp Unicode box and right-aligned equation tags.

/// Result of rendering a display math block (`$$ ... $$`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayMathRender {
    /// One or more rendered math lines (multiple for `aligned`/`cases`/`\\`).
    pub lines: Vec<String>,
    /// True when the entire display expression was wrapped in `\boxed{...}`.
    pub boxed: bool,
    /// Optional equation tag extracted from `\tag{...}` (formatted e.g. `(1)`)
    /// or `\tag*{...}` (unparenthesized).
    pub tag: Option<String>,
}

/// Render inline LaTeX math (`$...$`) into a clean single-line Unicode string.
pub fn render_inline_math(tex: &str) -> String {
    let cleaned = tex.trim();
    if cleaned.is_empty() {
        return String::new();
    }
    let mut p = Parser::new(cleaned);
    let raw = p.parse_until_end(false);
    normalize_math_spacing(&raw)
}

/// Render display LaTeX math (`$$...$$`) with `\boxed{...}`, `\tag{...}`,
/// and multi-line environment (`aligned`, `align*`, `cases`, `gather`, `\\`) support.
pub fn render_display_math(tex: &str) -> DisplayMathRender {
    let (body_no_tag, tag) = extract_tag(tex.trim());
    let (inner, boxed) = unwrap_top_level_boxed(body_no_tag.trim());

    let (env_name, env_body) = unwrap_top_level_env(inner.trim());
    let is_cases = matches!(env_name, Some("cases" | "dcases" | "rcases"));
    let raw_rows = split_top_level_rows(env_body);

    let mut lines = Vec::with_capacity(raw_rows.len().max(1));
    for (idx, row) in raw_rows.iter().enumerate() {
        let trimmed = row.trim();
        if trimmed.is_empty() && raw_rows.len() > 1 {
            continue;
        }
        let rendered = if is_cases {
            let cols = split_top_level_amp(trimmed);
            let joined = cols
                .iter()
                .map(|c| {
                    let mut p = Parser::new(c.trim());
                    normalize_math_spacing(&p.parse_until_end(false))
                })
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("   ");
            let prefix = if raw_rows.len() == 1 {
                "{ "
            } else if idx == 0 {
                "⎧ "
            } else if idx + 1 == raw_rows.len() {
                "⎩ "
            } else {
                "⎨ "
            };
            format!("{prefix}{joined}")
        } else {
            // Strip `&` alignment markers in align/aligned/gather/split while keeping clean spacing
            let cols = split_top_level_amp(trimmed);
            let joined = cols
                .iter()
                .map(|c| {
                    let mut p = Parser::new(c.trim());
                    normalize_math_spacing(&p.parse_until_end(false))
                })
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            joined
        };
        if !rendered.is_empty() || raw_rows.len() == 1 {
            lines.push(rendered);
        }
    }

    if lines.is_empty() {
        lines.push(String::new());
    }

    DisplayMathRender { lines, boxed, tag }
}

/// Extract the last top-level `\tag{...}` or `\tag*{...}` from a display math expression.
fn extract_tag(s: &str) -> (String, Option<String>) {
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut depth = 0usize;
    let mut out = String::with_capacity(s.len());
    let mut found_tag: Option<String> = None;

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' {
            if depth == 0 && s[i..].starts_with("\\tag") {
                let after_cmd = i + 4;
                let next_is_alpha = bytes
                    .get(after_cmd)
                    .is_some_and(|c| c.is_ascii_alphabetic());
                if !next_is_alpha {
                    let mut j = after_cmd;
                    let starred = bytes.get(j) == Some(&b'*');
                    if starred {
                        j += 1;
                    }
                    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    if bytes.get(j) == Some(&b'{') {
                        if let Some((arg, next_idx)) = read_braced_slice(s, j) {
                            let rendered = render_inline_math(arg);
                            found_tag = Some(if starred {
                                rendered
                            } else {
                                format!("({rendered})")
                            });
                            i = next_idx;
                            continue;
                        }
                    }
                }
            }
            // Copy escaped char or macro verbatim
            let start = i;
            i += 1;
            if i < bytes.len() {
                if bytes[i].is_ascii_alphabetic() {
                    while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                        i += 1;
                    }
                } else {
                    let ch = s[i..].chars().next().unwrap();
                    i += ch.len_utf8();
                }
            }
            out.push_str(&s[start..i]);
            continue;
        }
        if b == b'{' {
            depth += 1;
        } else if b == b'}' {
            depth = depth.saturating_sub(1);
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    (out, found_tag)
}

/// If `s` is strictly `\boxed{...}` at the top level, unwrap it and return `(inner, true)`.
fn unwrap_top_level_boxed(s: &str) -> (&str, bool) {
    let trimmed = s.trim();
    if let Some(rest) = trimmed.strip_prefix("\\boxed") {
        let rest_ws = rest.trim_start();
        if rest_ws.starts_with('{') {
            if let Some((inner, next_idx)) = read_braced_slice(rest_ws, 0) {
                if rest_ws[next_idx..].trim().is_empty() {
                    return (inner, true);
                }
            }
        }
    }
    (trimmed, false)
}

/// Unwrap top-level `\begin{env}...\end{env}` for known multi-line math environments.
fn unwrap_top_level_env(s: &str) -> (Option<&str>, &str) {
    let trimmed = s.trim();
    let Some(after_begin) = trimmed.strip_prefix("\\begin") else {
        return (None, trimmed);
    };
    let after_begin = after_begin.trim_start();
    if !after_begin.starts_with('{') {
        return (None, trimmed);
    }
    let Some((env, body_start)) = read_braced_slice(after_begin, 0) else {
        return (None, trimmed);
    };
    let supported = matches!(
        env,
        "aligned"
            | "align"
            | "align*"
            | "gather"
            | "gather*"
            | "gathered"
            | "split"
            | "equation"
            | "equation*"
            | "multline"
            | "multline*"
            | "cases"
            | "dcases"
            | "rcases"
    );
    if !supported {
        return (None, trimmed);
    }
    let end_marker = format!("\\end{{{env}}}");
    let rest = &after_begin[body_start..];
    if let Some(body) = rest.trim_end().strip_suffix(&end_marker) {
        return (Some(env), body.trim());
    }
    (None, trimmed)
}

/// Split a display math body on top-level `\\` (handling optional `[4pt]` spacing args).
fn split_top_level_rows(s: &str) -> Vec<&str> {
    let bytes = s.as_bytes();
    let mut rows = Vec::new();
    let mut start = 0;
    let mut i = 0;
    let mut brace_depth = 0usize;
    let mut env_depth = 0usize;

    while i < bytes.len() {
        if bytes[i] == b'\\' {
            if brace_depth == 0 && env_depth == 0 && bytes.get(i + 1) == Some(&b'\\') {
                rows.push(&s[start..i]);
                i += 2;
                if bytes.get(i) == Some(&b'*') {
                    i += 1;
                }
                // Optional spacing argument like `\\[4pt]`
                let mut j = i;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if bytes.get(j) == Some(&b'[') {
                    if let Some(close) = s[j..].find(']') {
                        i = j + close + 1;
                    }
                }
                start = i;
                continue;
            }
            if s[i..].starts_with("\\begin{") {
                env_depth += 1;
                i += 7;
                continue;
            }
            if s[i..].starts_with("\\end{") {
                env_depth = env_depth.saturating_sub(1);
                i += 5;
                continue;
            }
            i += 1;
            if i < bytes.len() {
                let ch = s[i..].chars().next().unwrap();
                i += ch.len_utf8();
            }
            continue;
        }
        if bytes[i] == b'{' {
            brace_depth += 1;
        } else if bytes[i] == b'}' {
            brace_depth = brace_depth.saturating_sub(1);
        }
        let ch = s[i..].chars().next().unwrap();
        i += ch.len_utf8();
    }
    rows.push(&s[start..]);
    rows
}

/// Split a row on top-level `&` alignment tabs (ignoring `\&` and nested braces/envs).
fn split_top_level_amp(s: &str) -> Vec<&str> {
    let bytes = s.as_bytes();
    let mut cols = Vec::new();
    let mut start = 0;
    let mut i = 0;
    let mut brace_depth = 0usize;
    let mut env_depth = 0usize;

    while i < bytes.len() {
        if bytes[i] == b'\\' {
            if s[i..].starts_with("\\begin{") {
                env_depth += 1;
                i += 7;
                continue;
            }
            if s[i..].starts_with("\\end{") {
                env_depth = env_depth.saturating_sub(1);
                i += 5;
                continue;
            }
            i += 1;
            if i < bytes.len() {
                let ch = s[i..].chars().next().unwrap();
                i += ch.len_utf8();
            }
            continue;
        }
        if bytes[i] == b'{' {
            brace_depth += 1;
        } else if bytes[i] == b'}' {
            brace_depth = brace_depth.saturating_sub(1);
        } else if bytes[i] == b'&' && brace_depth == 0 && env_depth == 0 {
            cols.push(&s[start..i]);
            i += 1;
            start = i;
            continue;
        }
        let ch = s[i..].chars().next().unwrap();
        i += ch.len_utf8();
    }
    cols.push(&s[start..]);
    cols
}

fn read_braced_slice(s: &str, open_idx: usize) -> Option<(&str, usize)> {
    let bytes = s.as_bytes();
    if bytes.get(open_idx) != Some(&b'{') {
        return None;
    }
    let mut i = open_idx + 1;
    let mut depth = 1usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 1;
            if i < bytes.len() {
                let ch = s[i..].chars().next().unwrap();
                i += ch.len_utf8();
            }
            continue;
        }
        if bytes[i] == b'{' {
            depth += 1;
        } else if bytes[i] == b'}' {
            depth -= 1;
            if depth == 0 {
                return Some((&s[open_idx + 1..i], i + 1));
            }
        }
        let ch = s[i..].chars().next().unwrap();
        i += ch.len_utf8();
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FontStyle {
    Normal,
    Blackboard,
    Calligraphic,
    Fraktur,
    Text,
}

struct Parser<'a> {
    src: &'a str,
    pos: usize,
}

impl<'a> Parser<'a> {
    fn new(src: &'a str) -> Self {
        Self { src, pos: 0 }
    }

    fn peek(&self) -> Option<char> {
        self.src[self.pos..].chars().next()
    }

    fn next_char(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += ch.len_utf8();
        Some(ch)
    }

    fn skip_ws(&mut self) {
        while let Some(ch) = self.peek() {
            if ch.is_whitespace() {
                self.pos += ch.len_utf8();
            } else {
                break;
            }
        }
    }

    fn parse_until_end(&mut self, in_text: bool) -> String {
        self.parse_seq(None, FontStyle::Normal, in_text)
    }

    fn parse_seq(&mut self, stop_char: Option<char>, mut style: FontStyle, in_text: bool) -> String {
        let mut out = String::new();
        while let Some(ch) = self.peek() {
            if Some(ch) == stop_char {
                self.next_char();
                break;
            }
            match ch {
                '{' => {
                    self.next_char();
                    let inner = self.parse_seq(Some('}'), style, in_text);
                    out.push_str(&inner);
                }
                '}' => {
                    self.next_char();
                    break;
                }
                '\\' => {
                    self.next_char();
                    self.parse_backslash(&mut out, &mut style, in_text);
                }
                '^' if !in_text => {
                    self.next_char();
                    let arg = self.parse_script_arg();
                    out.push_str(&format_superscript(&arg));
                }
                '_' if !in_text => {
                    self.next_char();
                    let arg = self.parse_script_arg();
                    out.push_str(&format_subscript(&arg));
                }
                '\'' if !in_text => {
                    self.next_char();
                    out.push('′');
                }
                '~' => {
                    self.next_char();
                    out.push(' ');
                }
                '\n' | '\r' | '\t' => {
                    self.next_char();
                    if !out.ends_with(' ') && !out.is_empty() {
                        out.push(' ');
                    }
                }
                ' ' => {
                    self.next_char();
                    if in_text {
                        out.push(' ');
                    } else if !out.ends_with(' ') && !out.is_empty() {
                        out.push(' ');
                    }
                }
                _ => {
                    self.next_char();
                    out.push(apply_font_char(ch, style));
                }
            }
        }
        out
    }

    fn parse_script_arg(&mut self) -> String {
        self.skip_ws();
        match self.peek() {
            Some('{') => {
                self.next_char();
                self.parse_seq(Some('}'), FontStyle::Normal, false)
            }
            Some('\\') => {
                self.next_char();
                let mut tmp = String::new();
                let mut st = FontStyle::Normal;
                self.parse_backslash(&mut tmp, &mut st, false);
                tmp
            }
            Some(ch) => {
                self.next_char();
                if ch == '\'' {
                    "′".to_string()
                } else {
                    ch.to_string()
                }
            }
            None => String::new(),
        }
    }

    fn read_arg(&mut self, style: FontStyle, in_text: bool) -> String {
        self.skip_ws();
        match self.peek() {
            Some('{') => {
                self.next_char();
                self.parse_seq(Some('}'), style, in_text)
            }
            Some('\\') => {
                self.next_char();
                let mut tmp = String::new();
                let mut st = style;
                self.parse_backslash(&mut tmp, &mut st, in_text);
                tmp
            }
            Some(ch) => {
                self.next_char();
                apply_font_char(ch, style).to_string()
            }
            None => String::new(),
        }
    }

    fn read_optional_bracket_arg(&mut self) -> Option<String> {
        let save = self.pos;
        self.skip_ws();
        if self.peek() == Some('[') {
            self.next_char();
            let s = self.parse_seq(Some(']'), FontStyle::Normal, false);
            Some(s)
        } else {
            self.pos = save;
            None
        }
    }

    fn parse_backslash(&mut self, out: &mut String, style: &mut FontStyle, in_text: bool) {
        let Some(ch) = self.peek() else {
            return;
        };
        if !ch.is_ascii_alphabetic() {
            self.next_char();
            match ch {
                '{' => out.push('{'),
                '}' => out.push('}'),
                '%' => out.push('%'),
                '#' => out.push('#'),
                '$' => out.push('$'),
                '&' => out.push('&'),
                '_' => out.push('_'),
                '|' => out.push('‖'),
                '\\' => out.push_str("; "),
                ',' | ':' | ';' | ' ' => {
                    if !out.ends_with(' ') && !out.is_empty() {
                        out.push(' ');
                    }
                }
                '!' => {} // negative thin space
                _ => out.push(ch),
            }
            return;
        }

        let start = self.pos;
        while let Some(c) = self.peek() {
            if c.is_ascii_alphabetic() {
                self.pos += 1;
            } else {
                break;
            }
        }
        let cmd = &self.src[start..self.pos];
        // Handle starred variants like `\operatorname*`
        let _starred = if self.peek() == Some('*') && matches!(cmd, "operatorname" | "tag") {
            self.next_char();
            true
        } else {
            false
        };

        // 1. Group-scoped TeX switches (`{\rm pf}`, `{\bf x}`, `{\cal A}`, `{\it foo}`)
        match cmd {
            "rm" | "bf" | "it" | "sf" | "tt" | "sl" | "sc" | "normalfont" | "displaystyle"
            | "textstyle" | "scriptstyle" | "scriptscriptstyle" | "limits" | "nolimits" => {
                self.skip_ws();
                return;
            }
            "cal" => {
                *style = FontStyle::Calligraphic;
                self.skip_ws();
                return;
            }
            "frak" => {
                *style = FontStyle::Fraktur;
                self.skip_ws();
                return;
            }
            "bb" => {
                *style = FontStyle::Blackboard;
                self.skip_ws();
                return;
            }
            _ => {}
        }

        // 2. Delimiter sizing prefixes — strip cleanly (handle `\left.` / `\right.` invisible delims)
        if matches!(
            cmd,
            "left"
                | "right"
                | "middle"
                | "big"
                | "Big"
                | "bigg"
                | "Bigg"
                | "bigl"
                | "bigr"
                | "Bigl"
                | "Bigr"
                | "biggl"
                | "biggr"
                | "Biggl"
                | "Biggr"
                | "bigm"
                | "Bigm"
                | "biggm"
                | "Biggm"
        ) {
            self.skip_ws();
            if self.peek() == Some('.') {
                self.next_char();
            }
            return;
        }

        // 3. Explicit wide spacing
        if cmd == "quad" {
            out.push_str("\u{2002}\u{2002}"); // preserve 2 spaces across normalization
            return;
        }
        if cmd == "qquad" {
            out.push_str("\u{2002}\u{2002}\u{2002}\u{2002}"); // preserve 4 spaces
            return;
        }
        if matches!(cmd, "enspace" | "thinspace" | "medspace" | "thickspace") {
            if !out.ends_with(' ') && !out.is_empty() {
                out.push(' ');
            }
            return;
        }
        if matches!(cmd, "negthinspace" | "negmedspace" | "negthickspace" | "!" | "notag" | "nonumber") {
            return;
        }

        // 4. Font / text wrappers
        match cmd {
            "text" | "textrm" | "textit" | "textbf" | "textsf" | "texttt" | "mbox" | "hbox" => {
                let arg = self.read_arg(FontStyle::Text, true);
                out.push_str(&arg);
                return;
            }
            "mathrm" | "mathbf" | "mathit" | "mathsf" | "mathtt" | "mathnormal" | "boldsymbol"
            | "bm" | "operatorname" | "mathord" | "mathbin" | "mathrel" | "mathopen"
            | "mathclose" | "mathpunct" | "mathinner" => {
                let arg = self.read_arg(FontStyle::Normal, false);
                out.push_str(&arg);
                return;
            }
            "mathbb" | "Bbb" => {
                let arg = self.read_arg(FontStyle::Blackboard, false);
                out.push_str(&arg);
                return;
            }
            "mathcal" | "mathscr" => {
                let arg = self.read_arg(FontStyle::Calligraphic, false);
                out.push_str(&arg);
                return;
            }
            "mathfrak" => {
                let arg = self.read_arg(FontStyle::Fraktur, false);
                out.push_str(&arg);
                return;
            }
            "boxed" => {
                let arg = self.read_arg(FontStyle::Normal, false);
                out.push('[');
                out.push_str(arg.trim());
                out.push(']');
                return;
            }
            "phantom" | "hphantom" | "vphantom" | "label" | "hspace" | "vspace" | "kern" => {
                let _ = self.read_arg(FontStyle::Normal, true);
                return;
            }
            "color" => {
                let _ = self.read_arg(FontStyle::Normal, true);
                return;
            }
            "textcolor" | "colorbox" => {
                let _ = self.read_arg(FontStyle::Normal, true);
                let arg = self.read_arg(*style, in_text);
                out.push_str(&arg);
                return;
            }
            _ => {}
        }

        // 5. Structural math macros
        match cmd {
            "frac" | "dfrac" | "tfrac" | "cfrac" => {
                let num = self.read_arg(FontStyle::Normal, false);
                let den = self.read_arg(FontStyle::Normal, false);
                let n = wrap_if_compound(num.trim());
                let d = wrap_if_compound(den.trim());
                out.push_str(&format!("{n}/{d}"));
                return;
            }
            "binom" | "dbinom" | "tbinom" | "choose" => {
                let n = self.read_arg(FontStyle::Normal, false);
                let k = self.read_arg(FontStyle::Normal, false);
                out.push_str(&format!("binom({}, {})", n.trim(), k.trim()));
                return;
            }
            "sqrt" => {
                let root = self.read_optional_bracket_arg();
                let inner = self.read_arg(FontStyle::Normal, false);
                let inner = inner.trim();
                if let Some(r) = root {
                    let rt = r.trim();
                    if let Some(sup) = to_unicode_superscript(rt) {
                        out.push_str(&sup);
                    } else {
                        out.push_str(rt);
                    }
                }
                if inner.chars().count() == 1 && !inner.contains(' ') {
                    out.push('√');
                    out.push_str(inner);
                } else {
                    out.push_str(&format!("√({inner})"));
                }
                return;
            }
            "bar" | "overline" => {
                let arg = self.read_arg(FontStyle::Normal, false);
                apply_combining_or_wrap(out, arg.trim(), '\u{0304}', "bar");
                return;
            }
            "hat" | "widehat" => {
                let arg = self.read_arg(FontStyle::Normal, false);
                apply_combining_or_wrap(out, arg.trim(), '\u{0302}', "hat");
                return;
            }
            "tilde" | "widetilde" => {
                let arg = self.read_arg(FontStyle::Normal, false);
                apply_combining_or_wrap(out, arg.trim(), '\u{0303}', "tilde");
                return;
            }
            "vec" | "overrightarrow" => {
                let arg = self.read_arg(FontStyle::Normal, false);
                apply_combining_or_wrap(out, arg.trim(), '\u{20D7}', "vec");
                return;
            }
            "dot" => {
                let arg = self.read_arg(FontStyle::Normal, false);
                apply_combining_or_wrap(out, arg.trim(), '\u{0307}', "dot");
                return;
            }
            "ddot" => {
                let arg = self.read_arg(FontStyle::Normal, false);
                apply_combining_or_wrap(out, arg.trim(), '\u{0308}', "ddot");
                return;
            }
            "underline" => {
                let arg = self.read_arg(FontStyle::Normal, false);
                out.push_str(arg.trim());
                return;
            }
            "pmod" => {
                let arg = self.read_arg(FontStyle::Normal, false);
                out.push_str(&format!(" (mod {})", arg.trim()));
                return;
            }
            "pod" => {
                let arg = self.read_arg(FontStyle::Normal, false);
                out.push_str(&format!(" ({})", arg.trim()));
                return;
            }
            "overset" | "stackrel" => {
                let top = self.read_arg(FontStyle::Normal, false);
                let base = self.read_arg(FontStyle::Normal, false);
                out.push_str(base.trim());
                out.push_str(&format_superscript(top.trim()));
                return;
            }
            "underset" => {
                let bot = self.read_arg(FontStyle::Normal, false);
                let base = self.read_arg(FontStyle::Normal, false);
                out.push_str(base.trim());
                out.push_str(&format_subscript(bot.trim()));
                return;
            }
            "begin" => {
                let env = self.read_arg(FontStyle::Normal, true);
                let end_marker = format!("\\end{{{env}}}");
                if let Some(rel_end) = self.src[self.pos..].find(&end_marker) {
                    let body = &self.src[self.pos..self.pos + rel_end];
                    self.pos += rel_end + end_marker.len();
                    let rendered = render_inline_matrix_or_env(&env, body);
                    out.push_str(&rendered);
                    return;
                }
                return;
            }
            "not" => {
                self.skip_ws();
                if self.peek() == Some('\\') {
                    self.next_char();
                    let s2 = self.pos;
                    while let Some(c) = self.peek() {
                        if c.is_ascii_alphabetic() {
                            self.pos += 1;
                        } else {
                            break;
                        }
                    }
                    let next_cmd = &self.src[s2..self.pos];
                    let negated = match next_cmd {
                        "in" => Some("∉"),
                        "subset" => Some("⊄"),
                        "subseteq" => Some("⊈"),
                        "supset" => Some("⊅"),
                        "supseteq" => Some("⊉"),
                        "equiv" => Some("≢"),
                        "sim" => Some("≁"),
                        "approx" => Some("≉"),
                        "cong" => Some("≇"),
                        "mid" => Some("∤"),
                        "parallel" => Some("∦"),
                        "le" | "leq" => Some("≰"),
                        "ge" | "geq" => Some("≱"),
                        "prec" => Some("⊀"),
                        "succ" => Some("⊁"),
                        _ => None,
                    };
                    if let Some(sym) = negated {
                        out.push_str(sym);
                    } else {
                        out.push('¬');
                        if let Some(sym) = lookup_symbol(next_cmd) {
                            out.push_str(sym);
                        } else {
                            out.push_str(next_cmd);
                        }
                    }
                } else if let Some(c) = self.next_char() {
                    match c {
                        '=' => out.push('≠'),
                        '<' => out.push('≮'),
                        '>' => out.push('≯'),
                        _ => {
                            out.push('¬');
                            out.push(c);
                        }
                    }
                }
                return;
            }
            _ => {}
        }

        // 6. Standard math symbol table
        if let Some(sym) = lookup_symbol(cmd) {
            // If a named word operator (like `\min`, `\max`, `\log`) immediately follows
            // an alphanumeric char, insert a space so `x\min` doesn't glue together.
            let is_word_op = sym.chars().all(|c| c.is_ascii_alphabetic());
            if is_word_op && out.chars().last().is_some_and(|c| c.is_alphanumeric()) {
                out.push(' ');
            }
            out.push_str(sym);
            // If followed by an identifier (e.g. `\forall m`, `\min x`, `\sin x`), keep a space
            if (is_word_op || matches!(sym, "∀" | "∃" | "∄"))
                && self.peek().is_some_and(|c| c.is_alphanumeric())
            {
                out.push(' ');
            }
            return;
        }

        // Unknown macro: drop the leading backslash for clean plain readability
        out.push_str(cmd);
    }
}

fn render_inline_matrix_or_env(env: &str, body: &str) -> String {
    let (open, close) = match env {
        "pmatrix" => ("(", ")"),
        "bmatrix" => ("[", "]"),
        "Bmatrix" => ("{", "}"),
        "vmatrix" => ("|", "|"),
        "Vmatrix" => ("‖", "‖"),
        "cases" | "dcases" => ("{ ", ""),
        _ => ("", ""),
    };
    let rows = split_top_level_rows(body);
    let rendered_rows: Vec<String> = rows
        .iter()
        .map(|r| {
            split_top_level_amp(r.trim())
                .iter()
                .map(|c| render_inline_math(c))
                .collect::<Vec<_>>()
                .join(", ")
        })
        .filter(|r| !r.is_empty())
        .collect();
    format!("{open}{}{close}", rendered_rows.join("; "))
}

fn wrap_if_compound(s: &str) -> String {
    if s.len() <= 1 {
        return s.to_string();
    }
    let simple = s.chars().all(|c| {
        c.is_alphanumeric()
            || matches!(
                c,
                '_' | '^' | '′' | '.' | '⁰'..='⁹' | '₀'..='₉' | 'ᵃ'..='ᶻ'
            )
    });
    if simple {
        s.to_string()
    } else {
        format!("({s})")
    }
}

fn apply_combining_or_wrap(out: &mut String, arg: &str, combining: char, name: &str) {
    if arg.chars().count() == 1 {
        out.push_str(arg);
        out.push(combining);
    } else {
        out.push_str(&format!("{name}({arg})"));
    }
}

fn format_superscript(arg: &str) -> String {
    let t = arg.trim();
    if t.is_empty() {
        return String::new();
    }
    if let Some(sup) = to_unicode_superscript(t) {
        return sup;
    }
    if is_simple_script_token(t) {
        format!("^{t}")
    } else {
        format!("^({t})")
    }
}

fn format_subscript(arg: &str) -> String {
    let t = arg.trim();
    if t.is_empty() {
        return String::new();
    }
    if let Some(sub) = to_unicode_subscript(t) {
        return sub;
    }
    if is_simple_script_token(t) {
        format!("_{t}")
    } else {
        format!("_({t})")
    }
}

fn is_simple_script_token(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_alphanumeric() || c == '′')
}

fn to_unicode_superscript(s: &str) -> Option<String> {
    let mut out = String::with_capacity(s.len() * 3);
    for ch in s.chars() {
        let mapped = match ch {
            '0' => '⁰',
            '1' => '¹',
            '2' => '²',
            '3' => '³',
            '4' => '⁴',
            '5' => '⁵',
            '6' => '⁶',
            '7' => '⁷',
            '8' => '⁸',
            '9' => '⁹',
            '+' => '⁺',
            '-' | '−' => '⁻',
            '=' => '⁼',
            '(' => '⁽',
            ')' => '⁾',
            'a' => 'ᵃ',
            'b' => 'ᵇ',
            'c' => 'ᶜ',
            'd' => 'ᵈ',
            'e' => 'ᵉ',
            'f' => 'ᶠ',
            'g' => 'ᵍ',
            'h' => 'ʰ',
            'i' => 'ⁱ',
            'j' => 'ʲ',
            'k' => 'ᵏ',
            'l' => 'ˡ',
            'm' => 'ᵐ',
            'n' => 'ⁿ',
            'o' => 'ᵒ',
            'p' => 'ᵖ',
            'r' => 'ʳ',
            's' => 'ˢ',
            't' => 'ᵗ',
            'u' => 'ᵘ',
            'v' => 'ᵛ',
            'w' => 'ʷ',
            'x' => 'ˣ',
            'y' => 'ʸ',
            'z' => 'ᶻ',
            '\'' | '′' => '′',
            '*' | '∗' => '⁎',
            ' ' => continue,
            _ => return None,
        };
        out.push(mapped);
    }
    if out.is_empty() { None } else { Some(out) }
}

fn to_unicode_subscript(s: &str) -> Option<String> {
    let mut out = String::with_capacity(s.len() * 3);
    for ch in s.chars() {
        let mapped = match ch {
            '0' => '₀',
            '1' => '₁',
            '2' => '₂',
            '3' => '₃',
            '4' => '₄',
            '5' => '₅',
            '6' => '₆',
            '7' => '₇',
            '8' => '₈',
            '9' => '₉',
            '+' => '₊',
            '-' | '−' => '₋',
            '=' => '₌',
            '(' => '₍',
            ')' => '₎',
            'a' => 'ₐ',
            'e' => 'ₑ',
            'h' => 'ₕ',
            'i' => 'ᵢ',
            'j' => 'ⱼ',
            'k' => 'ₖ',
            'l' => 'ₗ',
            'm' => 'ₘ',
            'n' => 'ₙ',
            'o' => 'ₒ',
            'p' => 'ₚ',
            'r' => 'ᵣ',
            's' => 'ₛ',
            't' => 'ₜ',
            'u' => 'ᵤ',
            'v' => 'ᵥ',
            'x' => 'ₓ',
            ' ' => continue,
            _ => return None,
        };
        out.push(mapped);
    }
    if out.is_empty() { None } else { Some(out) }
}

fn apply_font_char(ch: char, style: FontStyle) -> char {
    match style {
        FontStyle::Normal | FontStyle::Text => ch,
        FontStyle::Blackboard => match ch {
            'C' => 'ℂ',
            'H' => 'ℍ',
            'N' => 'ℕ',
            'P' => 'ℙ',
            'Q' => 'ℚ',
            'R' => 'ℝ',
            'Z' => 'ℤ',
            'A'..='Z' => {
                // Mathematical Double-Struck Capital A..Z starts at U+1D538
                char::from_u32(0x1D538 + (ch as u32 - 'A' as u32)).unwrap_or(ch)
            }
            '0'..='9' => char::from_u32(0x1D7D8 + (ch as u32 - '0' as u32)).unwrap_or(ch),
            _ => ch,
        },
        FontStyle::Calligraphic => match ch {
            'B' => 'ℬ',
            'E' => 'ℰ',
            'F' => 'ℱ',
            'H' => 'ℋ',
            'I' => 'ℐ',
            'L' => 'ℒ',
            'M' => 'ℳ',
            'R' => 'ℛ',
            'A'..='Z' => char::from_u32(0x1D49C + (ch as u32 - 'A' as u32)).unwrap_or(ch),
            _ => ch,
        },
        FontStyle::Fraktur => match ch {
            'C' => 'ℭ',
            'H' => 'ℌ',
            'I' => 'ℑ',
            'R' => 'ℜ',
            'Z' => 'ℨ',
            'A'..='Z' => char::from_u32(0x1D504 + (ch as u32 - 'A' as u32)).unwrap_or(ch),
            'a'..='z' => char::from_u32(0x1D51E + (ch as u32 - 'a' as u32)).unwrap_or(ch),
            _ => ch,
        },
    }
}

fn lookup_symbol(cmd: &str) -> Option<&'static str> {
    Some(match cmd {
        // Greek lowercase
        "alpha" => "α",
        "beta" => "β",
        "gamma" => "γ",
        "delta" => "δ",
        "epsilon" => "ϵ",
        "varepsilon" => "ε",
        "zeta" => "ζ",
        "eta" => "η",
        "theta" => "θ",
        "vartheta" => "ϑ",
        "iota" => "ι",
        "kappa" => "κ",
        "lambda" => "λ",
        "mu" => "μ",
        "nu" => "ν",
        "xi" => "ξ",
        "pi" => "π",
        "varpi" => "ϖ",
        "rho" => "ρ",
        "varrho" => "ϱ",
        "sigma" => "σ",
        "varsigma" => "ς",
        "tau" => "τ",
        "upsilon" => "υ",
        "phi" => "ϕ",
        "varphi" => "φ",
        "chi" => "χ",
        "psi" => "ψ",
        "omega" => "ω",
        // Greek uppercase
        "Gamma" => "Γ",
        "Delta" => "Δ",
        "Theta" => "Θ",
        "Lambda" => "Λ",
        "Xi" => "Ξ",
        "Pi" => "Π",
        "Sigma" => "Σ",
        "Upsilon" => "Υ",
        "Phi" => "Φ",
        "Psi" => "Ψ",
        "Omega" => "Ω",
        // Logic & quantifiers
        "forall" => "∀",
        "exists" => "∃",
        "nexists" => "∄",
        "neg" | "lnot" => "¬",
        "land" | "wedge" => "∧",
        "lor" | "vee" => "∨",
        "bigwedge" => "⋀",
        "bigvee" => "⋁",
        "implies" | "Longrightarrow" => "⟹",
        "impliedby" | "Longleftarrow" => "⟸",
        "iff" | "Longleftrightarrow" => "⟺",
        "to" | "rightarrow" => "→",
        "gets" | "leftarrow" => "←",
        "leftrightarrow" => "↔",
        "longrightarrow" => "⟶",
        "longleftarrow" => "⟵",
        "longleftrightarrow" => "⟷",
        "mapsto" => "↦",
        "longmapsto" => "⟼",
        "Rightarrow" => "⇒",
        "Leftarrow" => "⇐",
        "Leftrightarrow" => "⇔",
        "uparrow" => "↑",
        "downarrow" => "↓",
        "updownarrow" => "↕",
        "Uparrow" => "⇑",
        "Downarrow" => "⇓",
        "nearrow" => "↗",
        "searrow" => "↘",
        "hookrightarrow" => "↪",
        "hookleftarrow" => "↩",
        "twoheadrightarrow" => "↠",
        "vdash" => "⊢",
        "dashv" => "⊣",
        "models" => "⊨",
        "Vdash" => "⊩",
        "nvdash" => "⊬",
        "nvDash" => "⊭",
        "bot" => "⊥",
        "top" => "⊤",
        "therefore" => "∴",
        "because" => "∵",
        // Relations
        "le" | "leq" | "leqslant" => "≤",
        "ge" | "geq" | "geqslant" => "≥",
        "ne" | "neq" => "≠",
        "approx" => "≈",
        "equiv" => "≡",
        "sim" => "∼",
        "simeq" => "≃",
        "cong" => "≅",
        "propto" => "∝",
        "ll" => "≪",
        "gg" => "≫",
        "prec" => "≺",
        "succ" => "≻",
        "preceq" => "≼",
        "succeq" => "≽",
        "mid" | "vert" => "∣",
        "nmid" => "∤",
        "parallel" | "Vert" => "∥",
        "perp" => "⊥",
        "asymp" => "≍",
        "doteq" => "≐",
        "triangleq" => "≜",
        "coloneqq" => "≔",
        "eqqcolon" => "≕",
        // Sets
        "in" => "∈",
        "notin" => "∉",
        "ni" | "owns" => "∋",
        "subset" => "⊂",
        "supset" => "⊃",
        "subseteq" => "⊆",
        "supseteq" => "⊇",
        "subsetneq" => "⊊",
        "supsetneq" => "⊋",
        "sqsubset" => "⊏",
        "sqsupset" => "⊐",
        "sqsubseteq" => "⊑",
        "sqsupseteq" => "⊒",
        "cup" => "∪",
        "cap" => "∩",
        "bigcup" => "⋃",
        "bigcap" => "⋂",
        "sqcup" => "⊔",
        "sqcap" => "⊓",
        "bigsqcup" => "⨆",
        "uplus" => "⊎",
        "setminus" | "smallsetminus" => "∖",
        "emptyset" | "varnothing" => "∅",
        "triangleleft" => "◁",
        "triangleright" => "▷",
        // Operators & calculus
        "times" => "×",
        "cdot" | "centerdot" => "·",
        "cdots" => "⋯",
        "ldots" | "dots" | "dotsb" | "dotsc" | "dotsm" | "dotso" => "…",
        "vdots" => "⋮",
        "ddots" => "⋱",
        "pm" => "±",
        "mp" => "∓",
        "div" => "÷",
        "ast" => "∗",
        "star" => "⋆",
        "circ" => "∘",
        "bullet" => "∙",
        "oplus" => "⊕",
        "ominus" => "⊖",
        "otimes" => "⊗",
        "oslash" => "⊘",
        "odot" => "⊙",
        "bigoplus" => "⨁",
        "bigotimes" => "⨂",
        "sum" => "∑",
        "prod" => "∏",
        "coprod" => "∐",
        "int" => "∫",
        "iint" => "∬",
        "iiint" => "∭",
        "oint" => "∮",
        "partial" => "∂",
        "nabla" => "∇",
        "infty" => "∞",
        "aleph" => "ℵ",
        "beth" => "ℶ",
        "hbar" => "ℏ",
        "ell" => "ℓ",
        "wp" => "℘",
        "Re" => "ℜ",
        "Im" => "ℑ",
        "angle" => "∠",
        "triangle" => "△",
        "square" | "Box" => "□",
        "blacksquare" | "qed" => "∎",
        "diamond" | "Diamond" => "◇",
        "dagger" => "†",
        "ddagger" => "‡",
        "prime" => "′",
        "backprime" => "‵",
        "surd" => "√",
        "flat" => "♭",
        "natural" => "♮",
        "sharp" => "♯",
        "checkmark" => "✓",
        "degree" => "°",
        // Delimiters
        "langle" => "⟨",
        "rangle" => "⟩",
        "lfloor" => "⌊",
        "rfloor" => "⌋",
        "lceil" => "⌈",
        "rceil" => "⌉",
        "lbrace" => "{",
        "rbrace" => "}",
        "lbrack" => "[",
        "rbrack" => "]",
        "backslash" => "\\",
        // Named functions / operators
        "min" => "min",
        "max" => "max",
        "inf" => "inf",
        "sup" => "sup",
        "lim" => "lim",
        "limsup" => "lim sup",
        "liminf" => "lim inf",
        "log" => "log",
        "ln" => "ln",
        "exp" => "exp",
        "sin" => "sin",
        "cos" => "cos",
        "tan" => "tan",
        "cot" => "cot",
        "sec" => "sec",
        "csc" => "csc",
        "arcsin" => "arcsin",
        "arccos" => "arccos",
        "arctan" => "arctan",
        "sinh" => "sinh",
        "cosh" => "cosh",
        "tanh" => "tanh",
        "coth" => "coth",
        "det" => "det",
        "dim" => "dim",
        "ker" => "ker",
        "deg" => "deg",
        "gcd" => "gcd",
        "lcm" => "lcm",
        "arg" => "arg",
        "hom" => "hom",
        "Pr" => "Pr",
        "mod" | "bmod" => " mod ",
        "colon" => ": ",
        "And" => " and ",
        _ => return None,
    })
}

fn is_spaced_relation(ch: char) -> bool {
    matches!(
        ch,
        '=' | '<'
            | '>'
            | '≤'
            | '≥'
            | '≠'
            | '≈'
            | '≡'
            | '∼'
            | '≃'
            | '≅'
            | '∝'
            | '≪'
            | '≫'
            | '≺'
            | '≻'
            | '≼'
            | '≽'
            | '∈'
            | '∉'
            | '∋'
            | '⊂'
            | '⊃'
            | '⊆'
            | '⊇'
            | '⊊'
            | '⊋'
            | '∪'
            | '∩'
            | '∖'
            | '→'
            | '←'
            | '↔'
            | '⟶'
            | '⟵'
            | '⟷'
            | '⇒'
            | '⇐'
            | '⇔'
            | '⟹'
            | '⟸'
            | '⟺'
            | '↦'
            | '⟼'
            | '⊢'
            | '⊨'
            | '∧'
            | '∨'
            | '⊕'
            | '⊗'
    )
}

/// Normalize whitespace and add clean spacing around binary relations while
/// preserving intentional `\quad` / `\qquad` (`\u{2002}`) wide gaps.
fn normalize_math_spacing(raw: &str) -> String {
    let chars: Vec<char> = raw.chars().collect();
    let mut out = String::with_capacity(raw.len() + 16);

    for (i, &ch) in chars.iter().enumerate() {
        if ch == '\u{2002}' {
            // Convert sentinel en-space from \quad/\qquad into literal space without collapsing
            out.push(' ');
            continue;
        }
        if ch.is_whitespace() {
            if !out.is_empty() && !out.ends_with(' ') {
                out.push(' ');
            }
            continue;
        }
        if is_spaced_relation(ch) {
            if !out.is_empty() && !out.ends_with(' ') && !out.ends_with('(') && !out.ends_with('{') && !out.ends_with('[') {
                out.push(' ');
            }
            out.push(ch);
            if let Some(&next) = chars.get(i + 1) {
                if !next.is_whitespace()
                    && next != '\u{2002}'
                    && !matches!(next, ')' | '}' | ']' | ',' | '.' | ';')
                {
                    out.push(' ');
                }
            }
            continue;
        }
        if ch == ':' {
            // In set-builder notation `{c ≥ 0 : ∀ m ≥ 1}`, give `:` breathing room when non-adjacent to `=`
            let prev = out.chars().last();
            let next = chars.get(i + 1).copied();
            if next != Some('=') && prev != Some('=') && prev != Some(':') {
                if prev.is_some_and(|p| p != ' ' && p != '(' && p != '{' && p != '[') {
                    // Keep `f: A` compact for single-letter function colon; space for expressions like `c ≥ 0 : ...`
                    if out.contains(' ') {
                        out.push(' ');
                    }
                }
                out.push(':');
                if next.is_some_and(|n| !n.is_whitespace() && n != '\u{2002}') {
                    out.push(' ');
                }
                continue;
            }
        }
        if ch == ',' {
            // Remove stray space before comma, ensure single space after comma unless followed by space/closing delim
            if out.ends_with(' ') && !chars.get(i.saturating_sub(1)).is_some_and(|&c| c == '\u{2002}') {
                out.pop();
            }
            out.push(',');
            if let Some(&next) = chars.get(i + 1) {
                if !next.is_whitespace()
                    && next != '\u{2002}'
                    && !matches!(next, ')' | '}' | ']' | '.')
                {
                    out.push(' ');
                }
            }
            continue;
        }
        if matches!(ch, ')' | '}' | ']' | '.') {
            if out.ends_with(' ') {
                out.pop();
            }
            out.push(ch);
            continue;
        }
        if matches!(ch, '(' | '{' | '[') {
            out.push(ch);
            continue;
        }
        // Avoid stray space right after opening delimiter
        if out.ends_with("( ") || out.ends_with("{ ") || out.ends_with("[ ") {
            out.pop();
        }
        out.push(ch);
    }

    out.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_inline_and_display_busy_beaver_equations() {
        assert_eq!(render_inline_math(r"x=\Omega"), "x = Ω");
        assert_eq!(render_inline_math(r"d_P(m)"), "d_P(m)");
        assert_eq!(render_inline_math(r"B^x(l)"), "Bˣ(l)");
        assert_eq!(render_inline_math(r"a,b"), "a, b");

        let d1 = render_display_math(
            r"C(P)=\min\{c\ge0:\forall m\ge1,\ d_P(m)\le B^x(m+c)\}.",
        );
        assert!(!d1.boxed);
        assert_eq!(d1.tag, None);
        assert_eq!(
            d1.lines,
            vec!["C(P) = min{c ≥ 0 : ∀ m ≥ 1, d_P(m) ≤ Bˣ(m+c)}."]
        );

        let d2 = render_display_math(
            r"L(t)=\max\big(\{0\}\cup\{s\ge1:D(s)\le s+t\}\big).",
        );
        assert_eq!(
            d2.lines,
            vec!["L(t) = max({0} ∪ {s ≥ 1 : D(s) ≤ s+t})."]
        );

        let d3 = render_display_math(
            r"\boxed{B^{0''}_{\rm pf}(t)<L(t+a),\qquad L(t)<B^{0''}_{\rm pf}(t+b).} \tag{1}",
        );
        assert!(d3.boxed);
        assert_eq!(d3.tag.as_deref(), Some("(1)"));
        assert_eq!(
            d3.lines,
            vec!["B⁰′′_pf(t) < L(t+a),    L(t) < B⁰′′_pf(t+b)."]
        );
    }

    #[test]
    fn test_fractions_roots_fonts_and_environments() {
        assert_eq!(render_inline_math(r"\frac{1}{2}"), "1/2");
        assert_eq!(render_inline_math(r"\frac{a+b}{c+d}"), "(a+b)/(c+d)");
        assert_eq!(render_inline_math(r"\sqrt{x+1}"), "√(x+1)");
        assert_eq!(render_inline_math(r"\sqrt[3]{8}"), "³√8");
        assert_eq!(
            render_inline_math(r"\mathbb{R} \to \mathbb{N}"),
            "ℝ → ℕ"
        );
        assert_eq!(render_inline_math(r"x_1 + x_2 = y^n"), "x₁ + x₂ = yⁿ");
        assert_eq!(render_inline_math(r"\bar{x} + \hat{y}"), "x\u{0304} + y\u{0302}");

        let cases = render_display_math(
            r"\begin{cases} 1 & \text{if } x > 0 \\ 0 & \text{otherwise} \end{cases}",
        );
        assert_eq!(cases.lines.len(), 2);
        assert!(cases.lines[0].contains("1   if x > 0"), "got {:?}", cases.lines);
        assert!(cases.lines[1].contains("0   otherwise"), "got {:?}", cases.lines);
    }
}
