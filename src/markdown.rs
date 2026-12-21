//! Native CommonMark + GFM Markdown renderer using `pulldown-cmark`.
//! Renders clean headings, nested bullet/numbered/task lists, blockquotes,
//! properly wrapped bordered tables, bounded syntax-highlighted code cards,
//! and pure-Rust Unicode LaTeX math (`$...$` / `$$...$$`).

use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use unicode_width::UnicodeWidthChar;

use crate::math::{render_display_math, render_inline_math};
use crate::syntax::{Lang, highlight_line};
use crate::theme::{Style, Theme, str_width};

/// Shared GitHub-style heading anchor slugifier used by both terminal Markdown
/// preview and the browser Markdown viewer (`/__rexbench_md`).
pub fn slugify_heading(s: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in s.trim().chars() {
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
            prev_dash = false;
        } else if ch == '-' || ch == '_' || ch.is_whitespace() {
            if !out.is_empty() && !prev_dash {
                out.push('-');
                prev_dash = true;
            }
        }
    }
    out.trim_end_matches('-').to_string()
}

#[derive(Debug, Clone)]
pub struct StyledSeg {
    pub text: String,
    pub style: Style,
    pub link: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RenderedLine {
    pub segs: Vec<StyledSeg>,
    pub bg: Option<crate::theme::Rgb>,
}

fn push_blank(lines: &mut Vec<RenderedLine>) {
    if lines.last().is_some_and(|l| !l.segs.is_empty()) {
        lines.push(RenderedLine {
            segs: Vec::new(),
            bg: None,
        });
    }
}

pub fn render_markdown(src: &str, width: usize, theme: &Theme) -> Vec<RenderedLine> {
    let width = width.clamp(28, 104);
    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_TABLES);
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    opts.insert(Options::ENABLE_TASKLISTS);
    opts.insert(Options::ENABLE_MATH);

    let parser = Parser::new_ext(src, opts);
    let mut lines: Vec<RenderedLine> = Vec::new();
    let mut cur_segs: Vec<StyledSeg> = Vec::new();
    let mut bold = false;
    let mut italic = false;
    let mut strike = false;
    let mut in_heading: Option<HeadingLevel> = None;
    let mut in_quote = 0usize;
    let mut list_stack: Vec<Option<u64>> = Vec::new();
    let mut cur_link: Option<String> = None;
    let mut in_code_block: Option<(Lang, String, String)> = None; // (lang, label, buffer)
    let mut in_table = false;
    let mut table_rows: Vec<Vec<String>> = Vec::new();
    let mut cur_row: Vec<String> = Vec::new();
    let mut cur_cell = String::new();
    let mut pending_bullet: Option<String> = None;

    let flush = |cur_segs: &mut Vec<StyledSeg>,
                 lines: &mut Vec<RenderedLine>,
                 in_quote: usize,
                 list_stack: &[Option<u64>],
                 pending_bullet: &mut Option<String>| {
        if cur_segs.is_empty() {
            return;
        }
        let (fp, cp) = build_prefixes(in_quote, list_stack, pending_bullet.take(), theme);
        let segs = std::mem::take(cur_segs);
        for w in wrap_segs(segs, fp, cp, width) {
            lines.push(RenderedLine { segs: w, bg: None });
        }
    };

    for ev in parser {
        // Inside fenced / indented code block
        if let Some((lang, ref info_label, ref mut code_buf)) = in_code_block {
            match ev {
                Event::Text(t) | Event::Code(t) => code_buf.push_str(&t),
                Event::End(TagEnd::CodeBlock) => {
                    let code = std::mem::take(code_buf);
                    let label = info_label.clone();
                    in_code_block = None;
                    if label.eq_ignore_ascii_case("mermaid") {
                        let indent = " ".repeat(in_quote * 2 + list_stack.len() * 2);
                        if let Some(diag_lines) =
                            crate::mermaid::render_mermaid(&code, &indent, width, theme)
                        {
                            lines.extend(diag_lines);
                            push_blank(&mut lines);
                            continue;
                        }
                    }
                    render_code_card(&code, lang, &label, in_quote, list_stack.len(), width, theme, &mut lines);
                    push_blank(&mut lines);
                }
                _ => {}
            }
            continue;
        }

        // Inside GFM table
        if in_table {
            match ev {
                Event::Start(Tag::TableRow) | Event::Start(Tag::TableHead) => {
                    cur_row.clear();
                }
                Event::Start(Tag::TableCell) => {
                    cur_cell.clear();
                }
                Event::Text(t) | Event::Code(t) => {
                    cur_cell.push_str(&t);
                }
                Event::InlineMath(t) | Event::DisplayMath(t) => {
                    cur_cell.push_str(&render_inline_math(&t));
                }
                Event::SoftBreak | Event::HardBreak => {
                    cur_cell.push(' ');
                }
                Event::End(TagEnd::TableCell) => {
                    cur_row.push(std::mem::take(&mut cur_cell).trim().to_string());
                }
                Event::End(TagEnd::TableRow) | Event::End(TagEnd::TableHead) => {
                    if !cur_row.is_empty() {
                        table_rows.push(std::mem::take(&mut cur_row));
                    }
                }
                Event::End(TagEnd::Table) => {
                    in_table = false;
                    render_table(&table_rows, width, theme, &mut lines);
                    table_rows.clear();
                    push_blank(&mut lines);
                }
                _ => {}
            }
            continue;
        }

        match ev {
            Event::Start(Tag::Heading { level, .. }) => {
                flush(&mut cur_segs, &mut lines, in_quote, &list_stack, &mut pending_bullet);
                push_blank(&mut lines);
                in_heading = Some(level);
            }
            Event::End(TagEnd::Heading(_)) => {
                let lvl = in_heading.take().unwrap_or(HeadingLevel::H1);
                let style = match lvl {
                    HeadingLevel::H1 => Style::new().fg(theme.heading_fg).bold(),
                    HeadingLevel::H2 => Style::new().fg(theme.heading_fg).bold(),
                    _ => Style::new().fg(theme.accent).bold(),
                };
                for s in &mut cur_segs {
                    if s.style.bg.is_none() {
                        s.style = style;
                    }
                }
                let segs = std::mem::take(&mut cur_segs);
                for w in wrap_segs(segs, vec![], vec![], width) {
                    lines.push(RenderedLine { segs: w, bg: None });
                }
                if lvl == HeadingLevel::H1 {
                    lines.push(RenderedLine {
                        segs: vec![StyledSeg {
                            text: "─".repeat(width),
                            style: Style::new().fg(theme.border),
                            link: None,
                        }],
                        bg: None,
                    });
                }
                push_blank(&mut lines);
            }
            Event::Start(Tag::Paragraph) => {}
            Event::End(TagEnd::Paragraph) => {
                flush(&mut cur_segs, &mut lines, in_quote, &list_stack, &mut pending_bullet);
                if list_stack.is_empty() {
                    push_blank(&mut lines);
                }
            }
            Event::Start(Tag::BlockQuote(_)) => {
                flush(&mut cur_segs, &mut lines, in_quote, &list_stack, &mut pending_bullet);
                in_quote += 1;
            }
            Event::End(TagEnd::BlockQuote(_)) => {
                flush(&mut cur_segs, &mut lines, in_quote, &list_stack, &mut pending_bullet);
                in_quote = in_quote.saturating_sub(1);
                push_blank(&mut lines);
            }
            Event::Start(Tag::List(start)) => {
                // CRITICAL: flush parent list item text BEFORE descending into a nested list!
                flush(&mut cur_segs, &mut lines, in_quote, &list_stack, &mut pending_bullet);
                list_stack.push(start);
            }
            Event::End(TagEnd::List(_)) => {
                flush(&mut cur_segs, &mut lines, in_quote, &list_stack, &mut pending_bullet);
                list_stack.pop();
                if list_stack.is_empty() {
                    push_blank(&mut lines);
                }
            }
            Event::Start(Tag::Item) => {
                flush(&mut cur_segs, &mut lines, in_quote, &list_stack, &mut pending_bullet);
                let depth = list_stack.len().saturating_sub(1);
                let bullet = match list_stack.last_mut() {
                    Some(Some(n)) => {
                        let s = format!("{n}. ");
                        *n += 1;
                        s
                    }
                    _ => match depth {
                        0 => "• ".to_string(),
                        1 => "◦ ".to_string(),
                        _ => "▪ ".to_string(),
                    },
                };
                pending_bullet = Some(bullet);
            }
            Event::End(TagEnd::Item) => {
                flush(&mut cur_segs, &mut lines, in_quote, &list_stack, &mut pending_bullet);
            }
            Event::TaskListMarker(checked) => {
                pending_bullet = Some(if checked { "☑ ".to_string() } else { "☐ ".to_string() });
            }
            Event::Start(Tag::Strong) => bold = true,
            Event::End(TagEnd::Strong) => bold = false,
            Event::Start(Tag::Emphasis) => italic = true,
            Event::End(TagEnd::Emphasis) => italic = false,
            Event::Start(Tag::Strikethrough) => strike = true,
            Event::End(TagEnd::Strikethrough) => strike = false,
            Event::Start(Tag::Link { dest_url, .. }) => {
                cur_link = Some(dest_url.to_string());
            }
            Event::End(TagEnd::Link) => {
                cur_link = None;
            }
            Event::Start(Tag::CodeBlock(kind)) => {
                flush(&mut cur_segs, &mut lines, in_quote, &list_stack, &mut pending_bullet);
                let (lang, label) = match kind {
                    CodeBlockKind::Fenced(info) => {
                        let tok = info.split_whitespace().next().unwrap_or("");
                        (Lang::from_name(tok), tok.to_string())
                    }
                    CodeBlockKind::Indented => (Lang::Plain, String::new()),
                };
                in_code_block = Some((lang, label, String::new()));
            }
            Event::Start(Tag::Table(_)) => {
                flush(&mut cur_segs, &mut lines, in_quote, &list_stack, &mut pending_bullet);
                in_table = true;
                table_rows.clear();
            }
            Event::Rule => {
                flush(&mut cur_segs, &mut lines, in_quote, &list_stack, &mut pending_bullet);
                lines.push(RenderedLine {
                    segs: vec![StyledSeg {
                        text: "─".repeat(width),
                        style: Style::new().fg(theme.border),
                        link: None,
                    }],
                    bg: None,
                });
                push_blank(&mut lines);
            }
            Event::SoftBreak => {
                if !cur_segs.is_empty() {
                    cur_segs.push(StyledSeg {
                        text: " ".to_string(),
                        style: Style::new().fg(theme.fg),
                        link: cur_link.clone(),
                    });
                }
            }
            Event::HardBreak => {
                flush(&mut cur_segs, &mut lines, in_quote, &list_stack, &mut pending_bullet);
            }
            Event::InlineMath(tex) => {
                let rendered = render_inline_math(&tex);
                if !rendered.is_empty() {
                    let math_fg = if cur_link.is_some() {
                        theme.link
                    } else {
                        theme.heading_fg.mix(theme.syn_type, 0.42)
                    };
                    let mut st = Style::new().fg(math_fg).italic();
                    if bold {
                        st = st.bold();
                    }
                    if strike {
                        st = st.strike();
                    }
                    if cur_link.is_some() {
                        st = st.underline();
                    }
                    cur_segs.push(StyledSeg {
                        text: rendered,
                        style: st,
                        link: cur_link.clone(),
                    });
                }
            }
            Event::DisplayMath(tex) => {
                flush(&mut cur_segs, &mut lines, in_quote, &list_stack, &mut pending_bullet);
                push_blank(&mut lines);
                render_display_math_block(&tex, in_quote, list_stack.len(), width, theme, &mut lines);
                push_blank(&mut lines);
            }
            Event::Code(code) => {
                cur_segs.push(StyledSeg {
                    text: code.to_string(),
                    style: Style::new().fg(theme.syn_string).bg(theme.code_bg),
                    link: cur_link.clone(),
                });
            }
            Event::Text(text) => {
                let mut st = Style::new().fg(if cur_link.is_some() {
                    theme.link
                } else if in_quote > 0 {
                    theme.muted_fg
                } else if bold {
                    theme.heading_fg
                } else {
                    theme.fg
                });
                if bold {
                    st = st.bold();
                }
                if italic || in_quote > 0 {
                    st = st.italic();
                }
                if strike {
                    st = st.strike();
                }
                if cur_link.is_some() {
                    st = st.underline();
                }
                cur_segs.push(StyledSeg {
                    text: text.to_string(),
                    style: st,
                    link: cur_link.clone(),
                });
            }
            _ => {}
        }
    }

    flush(&mut cur_segs, &mut lines, in_quote, &list_stack, &mut pending_bullet);
    // Trim trailing blank line
    while lines.last().is_some_and(|l| l.segs.is_empty()) {
        lines.pop();
    }
    lines
}

fn render_display_math_block(
    tex: &str,
    in_quote: usize,
    list_depth: usize,
    width: usize,
    theme: &Theme,
    lines: &mut Vec<RenderedLine>,
) {
    let dm = render_display_math(tex);
    let prefix_segs: Vec<StyledSeg> = {
        let mut p = Vec::new();
        for _ in 0..in_quote {
            p.push(StyledSeg {
                text: "▌ ".to_string(),
                style: Style::new().fg(theme.accent),
                link: None,
            });
        }
        let indent = "  ".repeat(list_depth);
        if !indent.is_empty() {
            p.push(StyledSeg {
                text: indent,
                style: Style::new(),
                link: None,
            });
        }
        p
    };
    let prefix_w: usize = prefix_segs.iter().map(|s| str_width(&s.text)).sum();
    let avail = width.saturating_sub(prefix_w).max(20);
    let math_st = Style::new().fg(theme.heading_fg);
    let box_st = Style::new().fg(theme.accent.mix(theme.border, 0.45));
    let tag_st = Style::new().fg(theme.muted_fg);

    let tag_str = dm.tag.as_deref().unwrap_or("");
    let tag_w = str_width(tag_str);
    let tag_reserve = if tag_w > 0 { tag_w + 2 } else { 0 };

    if dm.boxed {
        // Wrap lines to fit comfortably inside the box with 2-space inner padding
        let max_inner = avail.saturating_sub(tag_reserve + 6).max(16);
        let mut wrapped: Vec<String> = Vec::new();
        for raw in &dm.lines {
            if str_width(raw) <= max_inner {
                wrapped.push(raw.clone());
            } else {
                wrapped.extend(wrap_plain(raw, max_inner));
            }
        }
        if wrapped.is_empty() {
            wrapped.push(String::new());
        }
        let inner_w = wrapped.iter().map(|l| str_width(l)).max().unwrap_or(0);
        let box_w = inner_w + 6; // "│  " + inner + "  │"
        let left_pad = avail
            .saturating_sub(box_w)
            .saturating_div(2)
            .min(avail.saturating_sub(box_w + tag_reserve));
        let mid_row = wrapped.len() / 2;

        // Top border
        let mut top_segs = prefix_segs.clone();
        if left_pad > 0 {
            top_segs.push(StyledSeg {
                text: " ".repeat(left_pad),
                style: Style::new(),
                link: None,
            });
        }
        top_segs.push(StyledSeg {
            text: format!("┌{}┐", "─".repeat(inner_w + 4)),
            style: box_st,
            link: None,
        });
        lines.push(RenderedLine { segs: top_segs, bg: None });

        // Content rows
        for (ri, row) in wrapped.iter().enumerate() {
            let rw = str_width(row);
            let pad_l = inner_w.saturating_sub(rw) / 2;
            let pad_r = inner_w.saturating_sub(rw).saturating_sub(pad_l);
            let mut segs = prefix_segs.clone();
            if left_pad > 0 {
                segs.push(StyledSeg {
                    text: " ".repeat(left_pad),
                    style: Style::new(),
                    link: None,
                });
            }
            segs.push(StyledSeg {
                text: "│".to_string(),
                style: box_st,
                link: None,
            });
            segs.push(StyledSeg {
                text: format!("  {}{row}{}  ", " ".repeat(pad_l), " ".repeat(pad_r)),
                style: math_st.bg(theme.code_bg),
                link: None,
            });
            segs.push(StyledSeg {
                text: "│".to_string(),
                style: box_st,
                link: None,
            });
            if ri == mid_row && !tag_str.is_empty() {
                let used = left_pad + box_w;
                let gap = avail.saturating_sub(used + tag_w).max(2);
                segs.push(StyledSeg {
                    text: " ".repeat(gap),
                    style: Style::new(),
                    link: None,
                });
                segs.push(StyledSeg {
                    text: tag_str.to_string(),
                    style: tag_st,
                    link: None,
                });
            }
            lines.push(RenderedLine { segs, bg: None });
        }

        // Bottom border
        let mut bot_segs = prefix_segs;
        if left_pad > 0 {
            bot_segs.push(StyledSeg {
                text: " ".repeat(left_pad),
                style: Style::new(),
                link: None,
            });
        }
        bot_segs.push(StyledSeg {
            text: format!("└{}┘", "─".repeat(inner_w + 4)),
            style: box_st,
            link: None,
        });
        lines.push(RenderedLine { segs: bot_segs, bg: None });
        return;
    }

    // Unboxed centered display math
    let max_line = avail.saturating_sub(tag_reserve + 2).max(16);
    let mut wrapped: Vec<String> = Vec::new();
    for raw in &dm.lines {
        if str_width(raw) <= max_line {
            wrapped.push(raw.clone());
        } else {
            wrapped.extend(wrap_plain(raw, max_line));
        }
    }
    if wrapped.is_empty() {
        wrapped.push(String::new());
    }
    let mid_row = wrapped.len() / 2;
    for (ri, row) in wrapped.iter().enumerate() {
        let rw = str_width(row);
        let left_pad = avail
            .saturating_sub(rw)
            .saturating_div(2)
            .min(avail.saturating_sub(rw + tag_reserve));
        let mut segs = prefix_segs.clone();
        if left_pad > 0 {
            segs.push(StyledSeg {
                text: " ".repeat(left_pad),
                style: Style::new(),
                link: None,
            });
        }
        segs.push(StyledSeg {
            text: row.clone(),
            style: math_st,
            link: None,
        });
        if ri == mid_row && !tag_str.is_empty() {
            let used = left_pad + rw;
            let gap = avail.saturating_sub(used + tag_w).max(2);
            segs.push(StyledSeg {
                text: " ".repeat(gap),
                style: Style::new(),
                link: None,
            });
            segs.push(StyledSeg {
                text: tag_str.to_string(),
                style: tag_st,
                link: None,
            });
        }
        lines.push(RenderedLine { segs, bg: None });
    }
}

fn render_code_card(
    code: &str,
    lang: Lang,
    label: &str,
    in_quote: usize,
    list_depth: usize,
    width: usize,
    theme: &Theme,
    lines: &mut Vec<RenderedLine>,
) {
    let indent = " ".repeat(in_quote * 2 + list_depth * 2);
    let inner_max = width.saturating_sub(indent.len() + 3).max(20);
    let raw_lines: Vec<&str> = code.trim_end_matches('\n').split('\n').collect();
    let max_line_w = raw_lines
        .iter()
        .map(|l| str_width(&l.replace('\t', "    ")))
        .max()
        .unwrap_or(0);
    let card_inner = max_line_w.clamp(24, inner_max);

    // Subtle language label header (no heavy ASCII box borders that fight with diagram text!)
    if !label.is_empty() && label != "text" {
        lines.push(RenderedLine {
            segs: vec![
                StyledSeg { text: indent.clone(), style: Style::new(), link: None },
                StyledSeg {
                    text: format!("▎ {label}{}", " ".repeat(card_inner.saturating_sub(str_width(label)) + 1)),
                    style: Style::new().fg(theme.dim_fg).bg(theme.code_bg).italic(),
                    link: None,
                },
            ],
            bg: None,
        });
    }

    for raw in raw_lines {
        let expanded = raw.replace('\t', "    ");
        let mut segs = vec![
            StyledSeg { text: indent.clone(), style: Style::new(), link: None },
            StyledSeg {
                text: "▎ ".to_string(),
                style: Style::new().fg(theme.border).bg(theme.code_bg),
                link: None,
            },
        ];
        let mut used = 0usize;
        for sp in highlight_line(&expanded, lang, theme) {
            let mut clipped = String::new();
            for ch in sp.text.chars() {
                let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
                if used + cw > card_inner {
                    break;
                }
                clipped.push(ch);
                used += cw;
            }
            if !clipped.is_empty() {
                segs.push(StyledSeg {
                    text: clipped,
                    style: sp.style.bg(theme.code_bg),
                    link: None,
                });
            }
        }
        let pad = card_inner.saturating_sub(used) + 1;
        segs.push(StyledSeg {
            text: " ".repeat(pad),
            style: Style::new().bg(theme.code_bg),
            link: None,
        });
        lines.push(RenderedLine { segs, bg: None });
    }
}

fn build_prefixes(
    in_quote: usize,
    list_stack: &[Option<u64>],
    bullet: Option<String>,
    theme: &Theme,
) -> (Vec<StyledSeg>, Vec<StyledSeg>) {
    let mut fp = Vec::new();
    let mut cp = Vec::new();
    for _ in 0..in_quote {
        let s = StyledSeg {
            text: "▌ ".to_string(),
            style: Style::new().fg(theme.accent),
            link: None,
        };
        fp.push(s.clone());
        cp.push(s);
    }
    let indent = "  ".repeat(list_stack.len().saturating_sub(1));
    if !indent.is_empty() {
        fp.push(StyledSeg {
            text: indent.clone(),
            style: Style::new(),
            link: None,
        });
        cp.push(StyledSeg {
            text: indent,
            style: Style::new(),
            link: None,
        });
    }
    if let Some(b) = bullet {
        let bw = str_width(&b);
        let color = if b.starts_with('☑') {
            theme.saved_fg
        } else {
            theme.accent
        };
        fp.push(StyledSeg {
            text: b,
            style: Style::new().fg(color).bold(),
            link: None,
        });
        cp.push(StyledSeg {
            text: " ".repeat(bw),
            style: Style::new(),
            link: None,
        });
    }
    (fp, cp)
}

fn wrap_segs(
    segs: Vec<StyledSeg>,
    first_prefix: Vec<StyledSeg>,
    cont_prefix: Vec<StyledSeg>,
    width: usize,
) -> Vec<Vec<StyledSeg>> {
    let mut out = Vec::new();
    let mut cur = first_prefix;
    let mut cur_w: usize = cur.iter().map(|s| str_width(&s.text)).sum();
    let cont_w: usize = cont_prefix.iter().map(|s| str_width(&s.text)).sum();

    for seg in segs {
        for piece in split_words(&seg.text) {
            let pw = str_width(piece);
            if piece.trim().is_empty() {
                if cur_w > cont_w && cur_w + pw <= width {
                    cur.push(StyledSeg {
                        text: piece.to_string(),
                        style: seg.style,
                        link: seg.link.clone(),
                    });
                    cur_w += pw;
                }
                continue;
            }
            if cur_w > cont_w && cur_w + pw > width {
                out.push(cur);
                cur = cont_prefix.clone();
                cur_w = cont_w;
            }
            cur.push(StyledSeg {
                text: piece.to_string(),
                style: seg.style,
                link: seg.link.clone(),
            });
            cur_w += pw;
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn split_words(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut in_space = false;
    for (i, ch) in s.char_indices() {
        let sp = ch.is_whitespace();
        if i == 0 {
            in_space = sp;
        } else if sp != in_space {
            out.push(&s[start..i]);
            start = i;
            in_space = sp;
        }
    }
    if start < s.len() {
        out.push(&s[start..]);
    }
    out
}

fn wrap_plain(text: &str, max_w: usize) -> Vec<String> {
    let max_w = max_w.max(4);
    let mut lines = Vec::new();
    let mut cur = String::new();
    let mut cur_w = 0usize;
    for word in text.split_whitespace() {
        let ww = str_width(word);
        if cur_w > 0 && cur_w + 1 + ww > max_w {
            lines.push(std::mem::take(&mut cur));
            cur_w = 0;
        }
        if cur_w > 0 {
            cur.push(' ');
            cur_w += 1;
        }
        if ww > max_w {
            // Hard-break long unbreakable token
            for ch in word.chars() {
                let cw = UnicodeWidthChar::width(ch).unwrap_or(1);
                if cur_w + cw > max_w && cur_w > 0 {
                    lines.push(std::mem::take(&mut cur));
                    cur_w = 0;
                }
                cur.push(ch);
                cur_w += cw;
            }
        } else {
            cur.push_str(word);
            cur_w += ww;
        }
    }
    if !cur.is_empty() || lines.is_empty() {
        lines.push(cur);
    }
    lines
}

fn render_table(rows: &[Vec<String>], width: usize, theme: &Theme, lines: &mut Vec<RenderedLine>) {
    if rows.is_empty() {
        return;
    }
    let ncols = rows.iter().map(|r| r.len()).max().unwrap_or(0);
    if ncols == 0 {
        return;
    }

    // Natural column widths
    let mut nat = vec![3usize; ncols];
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            nat[i] = nat[i].max(str_width(cell));
        }
    }

    // Fit columns proportionally inside `width` accounting for borders ("│ " .. " │ " .. " │")
    let overhead = ncols * 3 + 1;
    let avail = width.saturating_sub(overhead).max(ncols * 6);
    let total_nat: usize = nat.iter().sum();
    let widths: Vec<usize> = if total_nat <= avail {
        nat
    } else {
        let mut w: Vec<usize> = nat
            .iter()
            .map(|&n| ((n * avail) / total_nat.max(1)).max(6))
            .collect();
        while w.iter().sum::<usize>() > avail {
            if let Some((idx, _)) = w.iter().enumerate().max_by_key(|(_, v)| **v) {
                if w[idx] <= 6 {
                    break;
                }
                w[idx] -= 1;
            } else {
                break;
            }
        }
        w
    };

    let border_st = Style::new().fg(theme.border);
    let hline = |left: &str, mid: &str, right: &str| -> RenderedLine {
        let parts: Vec<String> = widths.iter().map(|&w| "─".repeat(w + 2)).collect();
        RenderedLine {
            segs: vec![StyledSeg {
                text: format!("{left}{}{right}", parts.join(mid)),
                style: border_st,
                link: None,
            }],
            bg: None,
        }
    };

    lines.push(hline("┌", "┬", "┐"));
    for (ri, row) in rows.iter().enumerate() {
        let wrapped_cols: Vec<Vec<String>> = (0..ncols)
            .map(|ci| {
                let cell = row.get(ci).map(|s| s.as_str()).unwrap_or("");
                wrap_plain(cell, widths[ci])
            })
            .collect();
        let row_h = wrapped_cols.iter().map(|c| c.len()).max().unwrap_or(1);
        for sub in 0..row_h {
            let mut segs = vec![StyledSeg {
                text: "│".to_string(),
                style: border_st,
                link: None,
            }];
            for ci in 0..ncols {
                let txt = wrapped_cols[ci].get(sub).map(|s| s.as_str()).unwrap_or("");
                let tw = str_width(txt);
                let padded = format!(" {txt}{} ", " ".repeat(widths[ci].saturating_sub(tw)));
                segs.push(StyledSeg {
                    text: padded,
                    style: if ri == 0 {
                        Style::new().fg(theme.heading_fg).bold()
                    } else {
                        Style::new().fg(theme.fg)
                    },
                    link: None,
                });
                segs.push(StyledSeg {
                    text: "│".to_string(),
                    style: border_st,
                    link: None,
                });
            }
            lines.push(RenderedLine { segs, bg: None });
        }
        if ri == 0 {
            lines.push(hline("├", "┼", "┤"));
        }
    }
    lines.push(hline("└", "┴", "┘"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_markdown_renders_elements_and_nested_lists_and_tables() {
        let theme = Theme::from_terminal(None, None, Some(false));
        let md = "\
# Title

- **Parent**:
  - Child one
  - Child two
- [x] Done
- [ ] Todo

| Shortcut | Action |
|---|---|
| `Cmd+Shift+E` | Open, focus, or hide the file tree in any Rex tab |

```rust
fn main() {}
```
";
        let out = render_markdown(md, 56, &theme);
        let rendered_lines: Vec<String> = out
            .iter()
            .map(|l| l.segs.iter().map(|s| s.text.as_str()).collect::<String>())
            .collect();
        let all = rendered_lines.join("\n");
        assert!(all.contains("Title"));
        assert!(all.contains("☑"));
        assert!(all.contains("☐"));
        assert!(all.contains("◦ Child one"));
        assert!(all.contains("┌"));
        assert!(all.contains("└"));
        assert!(all.contains("▎ rust"));
        // Parent and child must be on SEPARATE lines!
        assert!(rendered_lines.iter().any(|l| l.contains("Parent:") && !l.contains("Child one")));
        // Table rows must stay bounded cleanly inside width
        for l in rendered_lines.iter().filter(|l| l.starts_with('│')) {
            assert!(str_width(l) <= 58, "table row overflowed: {l}");
        }
    }

    #[test]
    fn test_markdown_renders_mermaid_code_block() {
        let theme = Theme::from_terminal(None, None, None);
        let md = "# Pipeline\n\n```mermaid\nflowchart TD\n    A[\"Step One<br/>(init)\"] --> B[\"Step Two<br/>(finish)\"]\n```\n";
        let out = render_markdown(md, 64, &theme);
        let all = out
            .iter()
            .map(|l| l.segs.iter().map(|s| s.text.as_str()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(all.contains("◈ mermaid"), "got:\n{all}");
        assert!(all.contains("Step One") && all.contains("(init)"));
        assert!(all.contains("Step Two") && all.contains("(finish)"));
        assert!(all.contains('▼'));
    }

    #[test]
    fn test_markdown_renders_inline_and_display_latex_math() {
        let theme = Theme::from_terminal(None, None, Some(false));
        let md = r#"Take the [deadline problem](../docs/third-jump.md#three-quantities-and-two-length-conventions). Let $x=\Omega$. Ask for $m$ copies of $P(k)$, with $d_P(m)$ and $B^x(l)$. Put
$$
C(P)=\min\{c\ge0:\forall m\ge1,\ d_P(m)\le B^x(m+c)\}.
$$
Call the rule successful if that set is nonempty.

**Result.** For some constants $a,b$, for all sufficiently large $t$,
$$
\boxed{B^{0''}_{\rm pf}(t)<L(t+a),\qquad L(t)<B^{0''}_{\rm pf}(t+b).} \tag{1}
$$
"#;
        let out = render_markdown(md, 80, &theme);
        let rendered: Vec<String> = out
            .iter()
            .map(|l| l.segs.iter().map(|s| s.text.as_str()).collect::<String>())
            .collect();
        let all = rendered.join("\n");
        assert!(all.contains("x = Ω"), "missing inline Omega:\n{all}");
        assert!(all.contains("d_P(m)"), "missing d_P(m):\n{all}");
        assert!(all.contains("Bˣ(l)"), "missing B^x(l):\n{all}");
        assert!(
            all.contains("C(P) = min{c ≥ 0 : ∀ m ≥ 1, d_P(m) ≤ Bˣ(m+c)}."),
            "missing display C(P):\n{all}"
        );
        assert!(all.contains("┌─"), "missing boxed top border:\n{all}");
        assert!(all.contains("└─"), "missing boxed bottom border:\n{all}");
        assert!(
            all.contains("B⁰′′_pf(t) < L(t+a),    L(t) < B⁰′′_pf(t+b)."),
            "missing boxed result:\n{all}"
        );
        assert!(all.contains("(1)"), "missing right-aligned tag (1):\n{all}");
        assert!(!all.contains(r"\boxed"), "raw \\boxed leaked:\n{all}");
        assert!(!all.contains("$$"), "raw $$ leaked:\n{all}");
        // Link must remain intact alongside math
        assert!(out.iter().any(|l| l.segs.iter().any(|s| s.link.as_deref()
            == Some("../docs/third-jump.md#three-quantities-and-two-length-conventions"))));
    }
}
