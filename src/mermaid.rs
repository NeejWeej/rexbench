//! Pure-Rust native in-terminal Mermaid diagram renderer (zero extra dependencies).
//! Renders `flowchart` / `graph` (TD/TB/BT/LR/RL), `sequenceDiagram`, and `stateDiagram(-v2)`
//! into crisp, theme-aware Unicode box-drawing diagrams that fit cleanly inside any terminal width.

use std::collections::HashMap;
use unicode_width::UnicodeWidthChar;

use crate::markdown::{RenderedLine, StyledSeg};
use crate::theme::{Rgb, Style, Theme, str_width};

/// Try to render a Mermaid code block into styled terminal lines.
/// Returns `None` for unsupported diagram types or empty/unparseable blocks so the caller
/// can fall back cleanly to a normal code card.
pub fn render_mermaid(
    code: &str,
    indent: &str,
    width: usize,
    theme: &Theme,
) -> Option<Vec<RenderedLine>> {
    let trimmed = code.trim();
    if trimmed.is_empty() || width < 20 {
        return None;
    }

    // Find first non-empty, non-comment header line
    let first_line = trimmed
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with("%%"))?;
    let lower = first_line.to_ascii_lowercase();

    let avail_w = width.saturating_sub(str_width(indent)).max(20);

    if lower.starts_with("flowchart") || lower.starts_with("graph") {
        let dir = parse_flow_dir(first_line);
        let graph = parse_flowchart(trimmed, dir);
        if graph.nodes.is_empty() {
            return None;
        }
        return Some(render_flow_graph(&graph, indent, avail_w, theme, "mermaid"));
    }

    if lower.starts_with("statediagram") {
        let graph = parse_state_diagram(trimmed);
        if graph.nodes.is_empty() {
            return None;
        }
        return Some(render_flow_graph(
            &graph,
            indent,
            avail_w,
            theme,
            "mermaid · state",
        ));
    }

    if lower.starts_with("sequencediagram") {
        let seq = parse_sequence_diagram(trimmed);
        if seq.participants.is_empty() {
            return None;
        }
        return Some(render_sequence(&seq, indent, avail_w, theme));
    }

    None
}

// ---------------------------------------------------------------------------
// 2D styled character canvas
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
struct CCell {
    ch: char,
    fg: Option<Rgb>,
    bg: Option<Rgb>,
    bold: bool,
    dim: bool,
    italic: bool,
    wide_cont: bool,
}

impl Default for CCell {
    fn default() -> Self {
        Self {
            ch: ' ',
            fg: None,
            bg: None,
            bold: false,
            dim: false,
            italic: false,
            wide_cont: false,
        }
    }
}

struct Canvas {
    w: usize,
    h: usize,
    cells: Vec<Vec<CCell>>,
}

impl Canvas {
    fn new(w: usize, h: usize) -> Self {
        Self {
            w,
            h,
            cells: vec![vec![CCell::default(); w]; h],
        }
    }

    fn set(&mut self, x: usize, y: usize, ch: char, st: Style) {
        if y >= self.h || x >= self.w {
            return;
        }
        let cw = UnicodeWidthChar::width(ch).unwrap_or(1).max(1);
        if x + cw > self.w {
            return;
        }
        self.cells[y][x] = CCell {
            ch,
            fg: st.fg,
            bg: st.bg,
            bold: st.bold,
            dim: st.dim,
            italic: st.italic,
            wide_cont: false,
        };
        if cw == 2 && x + 1 < self.w {
            self.cells[y][x + 1] = CCell {
                ch: ' ',
                fg: st.fg,
                bg: st.bg,
                bold: st.bold,
                dim: st.dim,
                italic: st.italic,
                wide_cont: true,
            };
        }
    }

    fn ch_at(&self, x: usize, y: usize) -> char {
        if y < self.h && x < self.w {
            self.cells[y][x].ch
        } else {
            ' '
        }
    }

    /// Merge box-drawing connector glyphs cleanly when horizontal/vertical lines meet.
    fn merge_line(&mut self, x: usize, y: usize, ch: char, st: Style) {
        if y >= self.h || x >= self.w {
            return;
        }
        let existing = self.ch_at(x, y);
        let merged = merge_box_char(existing, ch);
        self.set(x, y, merged, st);
    }

    fn put_str(&mut self, x: usize, y: usize, s: &str, st: Style) {
        if y >= self.h {
            return;
        }
        let mut cx = x;
        for ch in s.chars() {
            let cw = UnicodeWidthChar::width(ch).unwrap_or(1).max(1);
            if cx + cw > self.w {
                break;
            }
            self.set(cx, y, ch, st);
            cx += cw;
        }
    }

    fn to_rendered_lines(&self, indent: &str, theme: &Theme) -> Vec<RenderedLine> {
        let mut out = Vec::with_capacity(self.h);
        for row in &self.cells {
            // Trim trailing untouched spaces
            let mut end = row.len();
            while end > 0 {
                let c = row[end - 1];
                if !c.wide_cont && c.ch == ' ' && c.bg.is_none() {
                    end -= 1;
                } else {
                    break;
                }
            }
            let mut segs = Vec::new();
            if !indent.is_empty() && end > 0 {
                segs.push(StyledSeg {
                    text: indent.to_string(),
                    style: Style::new(),
                    link: None,
                });
            }
            let mut cur_text = String::new();
            let mut cur_style: Option<Style> = None;
            for c in &row[..end] {
                if c.wide_cont {
                    continue;
                }
                let mut st = Style::new();
                st.fg = Some(c.fg.unwrap_or(theme.fg));
                st.bg = c.bg;
                st.bold = c.bold;
                st.dim = c.dim;
                st.italic = c.italic;
                if cur_style == Some(st) {
                    cur_text.push(c.ch);
                } else {
                    if !cur_text.is_empty() {
                        segs.push(StyledSeg {
                            text: std::mem::take(&mut cur_text),
                            style: cur_style.unwrap_or_default(),
                            link: None,
                        });
                    }
                    cur_text.push(c.ch);
                    cur_style = Some(st);
                }
            }
            if !cur_text.is_empty() {
                segs.push(StyledSeg {
                    text: cur_text,
                    style: cur_style.unwrap_or_default(),
                    link: None,
                });
            }
            out.push(RenderedLine { segs, bg: None });
        }
        out
    }
}

/// Bitmask: Up=1, Right=2, Down=4, Left=8
fn box_mask(ch: char) -> Option<u8> {
    match ch {
        '│' | '┆' | '║' => Some(1 | 4),
        '─' | '╌' | '═' => Some(2 | 8),
        '┌' | '╭' => Some(2 | 4),
        '┐' | '╮' => Some(8 | 4),
        '└' | '╰' => Some(1 | 2),
        '┘' | '╯' => Some(1 | 8),
        '├' => Some(1 | 2 | 4),
        '┤' => Some(1 | 8 | 4),
        '┬' => Some(2 | 4 | 8),
        '┴' => Some(1 | 2 | 8),
        '┼' => Some(1 | 2 | 4 | 8),
        _ => None,
    }
}

fn mask_to_box(m: u8) -> char {
    match m {
        0b0101 => '│',
        0b1010 => '─',
        0b0110 => '┌',
        0b1100 => '┐',
        0b0011 => '└',
        0b1001 => '┘',
        0b0111 => '├',
        0b1101 => '┤',
        0b1110 => '┬',
        0b1011 => '┴',
        0b1111 => '┼',
        0b0001 | 0b0100 => '│',
        0b0010 | 0b1000 => '─',
        _ => '┼',
    }
}

fn merge_box_char(existing: char, incoming: char) -> char {
    if existing == ' ' {
        return incoming;
    }
    if matches!(incoming, '▼' | '▲' | '▶' | '◀') {
        return incoming;
    }
    if let (Some(a), Some(b)) = (box_mask(existing), box_mask(incoming)) {
        return mask_to_box(a | b);
    }
    incoming
}

// ---------------------------------------------------------------------------
// Flowchart / Graph & State Diagram data model + parser
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FlowDir {
    TD,
    BT,
    LR,
    RL,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NodeShape {
    Rect,
    Rounded,
    Diamond,
    Cylinder,
    Dot, // [*] in stateDiagram
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EdgeKind {
    Solid,
    Dashed,
    Thick,
    Undirected,
    Bidirectional,
}

#[derive(Debug, Clone)]
struct FlowNode {
    id: String,
    lines: Vec<String>,
    shape: NodeShape,
}

#[derive(Debug, Clone)]
struct FlowEdge {
    from: usize,
    to: usize,
    label: Option<String>,
    kind: EdgeKind,
}

#[derive(Debug, Clone)]
struct FlowGraph {
    dir: FlowDir,
    nodes: Vec<FlowNode>,
    id_map: HashMap<String, usize>,
    edges: Vec<FlowEdge>,
}

impl FlowGraph {
    fn new(dir: FlowDir) -> Self {
        Self {
            dir,
            nodes: Vec::new(),
            id_map: HashMap::new(),
            edges: Vec::new(),
        }
    }

    fn upsert_node(&mut self, id: &str, label: Option<String>, shape: Option<NodeShape>) -> usize {
        if let Some(&idx) = self.id_map.get(id) {
            if let Some(lbl) = label {
                let parsed = split_label_lines(&lbl);
                if !parsed.is_empty() {
                    self.nodes[idx].lines = parsed;
                }
            }
            if let Some(sh) = shape {
                self.nodes[idx].shape = sh;
            }
            return idx;
        }
        let idx = self.nodes.len();
        let lines = match label {
            Some(l) => {
                let p = split_label_lines(&l);
                if p.is_empty() { vec![id.to_string()] } else { p }
            }
            None => vec![id.to_string()],
        };
        self.nodes.push(FlowNode {
            id: id.to_string(),
            lines,
            shape: shape.unwrap_or(NodeShape::Rect),
        });
        self.id_map.insert(id.to_string(), idx);
        idx
    }
}

fn parse_flow_dir(header: &str) -> FlowDir {
    let tok = header
        .split_whitespace()
        .nth(1)
        .unwrap_or("TD")
        .trim_end_matches(';')
        .to_ascii_uppercase();
    match tok.as_str() {
        "LR" => FlowDir::LR,
        "RL" => FlowDir::RL,
        "BT" => FlowDir::BT,
        _ => FlowDir::TD,
    }
}

/// Strip `%%` comments outside double quotes.
fn strip_mermaid_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_quote = false;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'"' && (i == 0 || bytes[i - 1] != b'\\') {
            in_quote = !in_quote;
        } else if !in_quote && bytes[i] == b'%' && i + 1 < bytes.len() && bytes[i + 1] == b'%' {
            return &line[..i];
        }
        i += 1;
    }
    line
}

/// Join multi-line Mermaid statements (unclosed quotes/brackets or trailing arrows)
/// and split semicolon-delimited statements cleanly outside quotes.
fn collect_statements(code: &str, skip_first_header: bool) -> Vec<String> {
    let mut joined: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut in_quote = false;
    let mut bracket_depth: i32 = 0;
    let mut skipped_header = !skip_first_header;

    let ends_with_edge = |s: &str| -> bool {
        let t = s.trim_end();
        t.ends_with("-->")
            || t.ends_with("-.->")
            || t.ends_with("==>")
            || t.ends_with("---")
            || t.ends_with("<-->")
            || t.ends_with("->")
            || t.ends_with("--")
            || t.ends_with("&")
            || (t.ends_with('|')
                && (t.contains("-->|") || t.contains("-.->|") || t.contains("==>|") || t.contains("---|")))
    };

    for raw in code.lines() {
        let clean = strip_mermaid_comment(raw).trim();
        if clean.is_empty() {
            if !cur.is_empty() && !in_quote && bracket_depth <= 0 {
                joined.push(std::mem::take(&mut cur));
            }
            continue;
        }
        if !skipped_header {
            skipped_header = true;
            // Handle inline statement after header separated by `;` (e.g. `flowchart LR; A-->B`)
            if let Some((_, rest)) = clean.split_once(';') {
                if !rest.trim().is_empty() {
                    joined.push(rest.trim().to_string());
                }
            }
            continue;
        }

        if !cur.is_empty() {
            cur.push(' ');
        }
        cur.push_str(clean);

        let mut prev = '\0';
        for ch in clean.chars() {
            if ch == '"' && prev != '\\' {
                in_quote = !in_quote;
            } else if !in_quote {
                match ch {
                    '[' | '(' | '{' => bracket_depth += 1,
                    ']' | ')' | '}' => bracket_depth = (bracket_depth - 1).max(0),
                    _ => {}
                }
            }
            prev = ch;
        }

        if !in_quote && bracket_depth <= 0 && !ends_with_edge(&cur) {
            joined.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        joined.push(cur);
    }

    // Split semicolon-delimited statements outside quotes (UTF-8 safe)
    let mut final_out = Vec::new();
    for stmt in joined {
        let mut part = String::new();
        let mut iq = false;
        let mut prev = '\0';
        for ch in stmt.chars() {
            if ch == '"' && prev != '\\' {
                iq = !iq;
                part.push(ch);
            } else if !iq && ch == ';' {
                let t = part.trim();
                if !t.is_empty() {
                    final_out.push(t.to_string());
                }
                part.clear();
            } else {
                part.push(ch);
            }
            prev = ch;
        }
        let t = part.trim();
        if !t.is_empty() {
            final_out.push(t.to_string());
        }
    }
    final_out
}

fn split_label_lines(raw: &str) -> Vec<String> {
    let mut s = raw.trim().to_string();
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        s = s[1..s.len() - 1].to_string();
    } else if s.len() >= 2 && s.starts_with('`') && s.ends_with('`') {
        s = s[1..s.len() - 1].to_string();
    }
    // Normalize HTML line breaks and basic entities
    let mut norm = String::with_capacity(s.len());
    let mut rest = s.as_str();
    while !rest.is_empty() {
        let lower_prefix = rest.get(..6).unwrap_or(rest).to_ascii_lowercase();
        if lower_prefix.starts_with("<br/>") {
            norm.push('\n');
            rest = &rest[5..];
        } else if lower_prefix.starts_with("<br />") {
            norm.push('\n');
            rest = &rest[6..];
        } else if lower_prefix.starts_with("<br>") {
            norm.push('\n');
            rest = &rest[4..];
        } else if rest.starts_with("\\n") {
            norm.push('\n');
            rest = &rest[2..];
        } else if rest.starts_with("&lt;") {
            norm.push('<');
            rest = &rest[4..];
        } else if rest.starts_with("&gt;") {
            norm.push('>');
            rest = &rest[4..];
        } else if rest.starts_with("&amp;") {
            norm.push('&');
            rest = &rest[5..];
        } else if rest.starts_with("&quot;") {
            norm.push('"');
            rest = &rest[6..];
        } else if rest.starts_with("&#39;") {
            norm.push('\'');
            rest = &rest[5..];
        } else {
            let ch = rest.chars().next().unwrap();
            norm.push(ch);
            rest = &rest[ch.len_utf8()..];
        }
    }
    norm.split('\n')
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|l| !l.is_empty())
        .collect()
}

fn is_ignored_directive(stmt: &str) -> bool {
    let low = stmt.trim_start().to_ascii_lowercase();
    let first = low.split_whitespace().next().unwrap_or("");
    matches!(
        first,
        "subgraph"
            | "end"
            | "style"
            | "classdef"
            | "class"
            | "linkstyle"
            | "click"
            | "direction"
            | "acctitle"
            | "accdescr"
    )
}

/// Parse a node token (`A`, `A["Hello"]`, `B(Round)`, `C{Decide}`, `D[(DB)]`, `E([Pill])`)
/// from the start of `s`. Returns `Some((id, label, shape, rest))`.
fn parse_node_token(s: &str) -> Option<(String, Option<String>, Option<NodeShape>, &str)> {
    let s = s.trim_start();
    if s.is_empty() {
        return None;
    }
    let mut id_end = 0;
    for (i, ch) in s.char_indices() {
        if ch.is_alphanumeric() || ch == '_' || ch == '-' || ch == '.' {
            // Stop before `--` / `-.` / `->` edge operator attached directly to ID (e.g. `A-->B`)
            if ch == '-' && s[i..].starts_with("--")
                || ch == '-' && s[i..].starts_with("->")
                || ch == '-' && s[i..].starts_with("-.")
            {
                break;
            }
            id_end = i + ch.len_utf8();
        } else {
            break;
        }
    }
    if id_end == 0 {
        return None;
    }
    let id = s[..id_end].to_string();
    let mut rest = &s[id_end..];

    // Optional shape + label immediately following ID (no space, or space before `[`? Mermaid requires no space)
    let shapes: &[(&str, &str, NodeShape)] = &[
        ("([", "])", NodeShape::Rounded),
        ("[(", ")]", NodeShape::Cylinder),
        ("((", "))", NodeShape::Rounded),
        ("[[", "]]", NodeShape::Rect),
        ("{{", "}}", NodeShape::Diamond),
        ("[/", "/]", NodeShape::Rect),
        ("[\\", "\\]", NodeShape::Rect),
        ("[", "]", NodeShape::Rect),
        ("(", ")", NodeShape::Rounded),
        ("{", "}", NodeShape::Diamond),
    ];

    let mut label = None;
    let mut shape = None;
    for &(open, close, sh) in shapes {
        if let Some(after_open) = rest.strip_prefix(open) {
            if let Some((lbl, after_close)) = take_until_delim(after_open, close) {
                label = Some(lbl.to_string());
                shape = Some(sh);
                rest = after_close;
                break;
            }
        }
    }

    // Optional `:::className` suffix
    if let Some(after_cls) = rest.strip_prefix(":::") {
        let skip = after_cls
            .find(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
            .unwrap_or(after_cls.len());
        rest = &after_cls[skip..];
    }

    Some((id, label, shape, rest))
}

fn take_until_delim<'a>(s: &'a str, close: &str) -> Option<(&'a str, &'a str)> {
    let mut in_quote = false;
    let mut prev = '\0';
    for (i, ch) in s.char_indices() {
        if ch == '"' && prev != '\\' {
            in_quote = !in_quote;
        } else if !in_quote && s[i..].starts_with(close) {
            return Some((&s[..i], &s[i + close.len()..]));
        }
        prev = ch;
    }
    None
}

/// Try to parse a Mermaid flowchart edge operator + optional label from the start of `s`.
/// Returns `Some((kind, label, rest))`.
fn parse_edge_op(s: &str) -> Option<(EdgeKind, Option<String>, &str)> {
    let s = s.trim_start();
    // 1. Inline-labeled edges: `-- label -->`, `-. label .->`, `== label ==>`
    if let Some(after) = s.strip_prefix("-- ") {
        if let Some(pos) = after.find("-->") {
            let lbl = after[..pos].trim().trim_matches('"').to_string();
            return Some((
                EdgeKind::Solid,
                if lbl.is_empty() { None } else { Some(lbl) },
                &after[pos + 3..],
            ));
        }
        if let Some(pos) = after.find("---") {
            let lbl = after[..pos].trim().trim_matches('"').to_string();
            return Some((
                EdgeKind::Undirected,
                if lbl.is_empty() { None } else { Some(lbl) },
                &after[pos + 3..],
            ));
        }
    }
    if let Some(after) = s.strip_prefix("-. ") {
        if let Some(pos) = after.find(".->") {
            let lbl = after[..pos].trim().trim_matches('"').to_string();
            return Some((
                EdgeKind::Dashed,
                if lbl.is_empty() { None } else { Some(lbl) },
                &after[pos + 3..],
            ));
        }
    }
    if let Some(after) = s.strip_prefix("== ") {
        if let Some(pos) = after.find("==>") {
            let lbl = after[..pos].trim().trim_matches('"').to_string();
            return Some((
                EdgeKind::Thick,
                if lbl.is_empty() { None } else { Some(lbl) },
                &after[pos + 3..],
            ));
        }
    }

    // 2. Standard arrow operators (longest match first)
    let ops: &[(&str, EdgeKind)] = &[
        ("<-->", EdgeKind::Bidirectional),
        ("<-.->", EdgeKind::Bidirectional),
        ("<==>", EdgeKind::Bidirectional),
        ("-.->", EdgeKind::Dashed),
        ("-..->", EdgeKind::Dashed),
        ("---->", EdgeKind::Solid),
        ("--->", EdgeKind::Solid),
        ("-->", EdgeKind::Solid),
        ("===>", EdgeKind::Thick),
        ("==>", EdgeKind::Thick),
        ("----", EdgeKind::Undirected),
        ("---", EdgeKind::Undirected),
        ("->", EdgeKind::Solid),
    ];

    for &(op, kind) in ops {
        if let Some(mut rest) = s.strip_prefix(op) {
            let mut label = None;
            let trimmed_r = rest.trim_start();
            if let Some(after_pipe) = trimmed_r.strip_prefix('|') {
                if let Some((lbl, after_end)) = take_until_delim(after_pipe, "|") {
                    let clean = lbl.trim().trim_matches('"').to_string();
                    if !clean.is_empty() {
                        label = Some(clean);
                    }
                    rest = after_end;
                }
            }
            return Some((kind, label, rest));
        }
    }
    None
}

fn parse_node_group<'a>(s: &'a str, g: &mut FlowGraph) -> (Vec<usize>, &'a str) {
    let mut ids = Vec::new();
    let mut rest = s;
    loop {
        let Some((id, label, shape, next)) = parse_node_token(rest) else {
            break;
        };
        ids.push(g.upsert_node(&id, label, shape));
        rest = next.trim_start();
        if let Some(after_amp) = rest.strip_prefix('&') {
            rest = after_amp;
        } else {
            break;
        }
    }
    (ids, rest)
}

fn parse_flowchart(code: &str, dir: FlowDir) -> FlowGraph {
    let mut g = FlowGraph::new(dir);
    for stmt in collect_statements(code, true) {
        if is_ignored_directive(&stmt) {
            continue;
        }
        let (mut lhs, mut rest) = parse_node_group(&stmt, &mut g);
        if lhs.is_empty() {
            continue;
        }
        while let Some((kind, label, after_op)) = parse_edge_op(rest) {
            let (rhs, next) = parse_node_group(after_op, &mut g);
            if rhs.is_empty() {
                break;
            }
            for &u in &lhs {
                for &v in &rhs {
                    g.edges.push(FlowEdge {
                        from: u,
                        to: v,
                        label: label.clone(),
                        kind,
                    });
                }
            }
            lhs = rhs;
            rest = next;
        }
    }
    g
}

fn parse_state_diagram(code: &str) -> FlowGraph {
    let mut g = FlowGraph::new(FlowDir::TD);
    let mut dot_counter = 0usize;
    let mut map_state = |g: &mut FlowGraph, raw: &str, is_target: bool| -> usize {
        let t = raw.trim();
        if t == "[*]" {
            let id = if is_target {
                dot_counter += 1;
                format!("__end_{dot_counter}")
            } else {
                "__start".to_string()
            };
            return g.upsert_node(&id, Some("●".into()), Some(NodeShape::Dot));
        }
        g.upsert_node(t, None, Some(NodeShape::Rounded))
    };

    for raw in code.lines().skip(1) {
        let line = strip_mermaid_comment(raw).trim();
        if line.is_empty() || is_ignored_directive(line) || line == "}" || line.ends_with('{') {
            continue;
        }
        // `state "Description" as S1`
        if let Some(rest) = line.strip_prefix("state ") {
            if let Some((desc_part, id_part)) = rest.rsplit_once(" as ") {
                let id = id_part.trim();
                let desc = desc_part.trim().trim_matches('"').to_string();
                g.upsert_node(id, Some(desc), Some(NodeShape::Rounded));
                continue;
            }
        }
        // `A --> B : label`
        if let Some((left, right_all)) = line.split_once("-->") {
            let (right, lbl) = match right_all.split_once(':') {
                Some((r, l)) => (r.trim(), Some(l.trim().to_string()).filter(|s| !s.is_empty())),
                None => (right_all.trim(), None),
            };
            let u = map_state(&mut g, left, false);
            let v = map_state(&mut g, right, true);
            g.edges.push(FlowEdge {
                from: u,
                to: v,
                label: lbl,
                kind: EdgeKind::Solid,
            });
        } else if let Some((id, desc)) = line.split_once(':') {
            let id = id.trim();
            let desc = desc.trim();
            if !id.is_empty() && !desc.is_empty() && !id.contains(' ') {
                g.upsert_node(id, Some(format!("{id}\n{desc}")), Some(NodeShape::Rounded));
            }
        }
    }
    g
}

// ---------------------------------------------------------------------------
// Layered DAG layout & Unicode box/arrow renderer
// ---------------------------------------------------------------------------

fn wrap_text_lines(lines: &[String], max_inner: usize) -> Vec<String> {
    let cap = max_inner.max(8);
    let mut out = Vec::new();
    for line in lines {
        if str_width(line) <= cap {
            out.push(line.clone());
            continue;
        }
        let mut cur = String::new();
        let mut cur_w = 0usize;
        for word in line.split_whitespace() {
            let ww = str_width(word);
            if cur_w == 0 {
                if ww <= cap {
                    cur.push_str(word);
                    cur_w = ww;
                } else {
                    // Hard-wrap long token
                    let mut chunk = String::new();
                    let mut cw = 0;
                    for ch in word.chars() {
                        let w = UnicodeWidthChar::width(ch).unwrap_or(1).max(1);
                        if cw + w > cap && !chunk.is_empty() {
                            out.push(std::mem::take(&mut chunk));
                            cw = 0;
                        }
                        chunk.push(ch);
                        cw += w;
                    }
                    cur = chunk;
                    cur_w = cw;
                }
            } else if cur_w + 1 + ww <= cap {
                cur.push(' ');
                cur.push_str(word);
                cur_w += 1 + ww;
            } else {
                out.push(std::mem::take(&mut cur));
                cur.push_str(word);
                cur_w = ww;
            }
        }
        if !cur.is_empty() {
            out.push(cur);
        }
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

/// Assign topological layers via longest-path BFS/relaxation (cycle-safe!).
fn assign_layers(g: &FlowGraph) -> Vec<Vec<usize>> {
    let n = g.nodes.len();
    if n == 0 {
        return Vec::new();
    }
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut indeg = vec![0usize; n];
    for e in &g.edges {
        if e.from != e.to {
            adj[e.from].push(e.to);
            indeg[e.to] += 1;
        }
    }

    // Kahn's topological order with deterministic tie-breaking by node index
    let mut queue: Vec<usize> = (0..n).filter(|&i| indeg[i] == 0).collect();
    let mut topo = Vec::with_capacity(n);
    let mut visited = vec![false; n];
    let mut q_idx = 0;
    while topo.len() < n {
        if q_idx < queue.len() {
            let u = queue[q_idx];
            q_idx += 1;
            if visited[u] {
                continue;
            }
            visited[u] = true;
            topo.push(u);
            for &v in &adj[u] {
                indeg[v] = indeg[v].saturating_sub(1);
                if indeg[v] == 0 && !visited[v] {
                    queue.push(v);
                }
            }
        } else {
            // Break cycle by picking the first unvisited node in declaration order
            if let Some(u) = (0..n).find(|&i| !visited[i]) {
                visited[u] = true;
                topo.push(u);
                for &v in &adj[u] {
                    indeg[v] = indeg[v].saturating_sub(1);
                    if indeg[v] == 0 && !visited[v] {
                        queue.push(v);
                    }
                }
            } else {
                break;
            }
        }
    }

    let mut pos = vec![0usize; n];
    for (p, &u) in topo.iter().enumerate() {
        pos[u] = p;
    }

    let mut layer = vec![0usize; n];
    for &u in &topo {
        for &v in &adj[u] {
            // Only push forward along DAG edges (ignore cycle back-edges for layering)
            if pos[v] > pos[u] {
                layer[v] = layer[v].max(layer[u] + 1);
            }
        }
    }

    let max_l = layer.iter().copied().max().unwrap_or(0);
    let mut layers: Vec<Vec<usize>> = vec![Vec::new(); max_l + 1];
    for i in 0..n {
        layers[layer[i]].push(i);
    }
    if matches!(g.dir, FlowDir::BT | FlowDir::RL) {
        layers.reverse();
    }
    layers
}

#[derive(Clone)]
struct PlacedBox {
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    lines: Vec<String>,
    shape: NodeShape,
}

impl PlacedBox {
    fn cx(&self) -> usize {
        self.x + self.w / 2
    }
    fn cy(&self) -> usize {
        self.y + self.h / 2
    }
}

fn draw_box(canvas: &mut Canvas, b: &PlacedBox, is_first: bool, theme: &Theme) {
    if b.shape == NodeShape::Dot {
        let dot_st = Style::new().fg(theme.accent).bold();
        canvas.set(b.cx(), b.cy(), '●', dot_st);
        return;
    }

    let border_fg = if b.shape == NodeShape::Diamond {
        theme.unsaved_fg
    } else if is_first {
        theme.accent
    } else {
        theme.syn_type
    };
    let border_st = Style::new().fg(border_fg);
    let bg = theme.code_bg;
    let fill_st = Style::new().fg(theme.fg).bg(bg);
    let (tl, tr, bl, br, hz) = match b.shape {
        NodeShape::Rect => ('┌', '┐', '└', '┘', '─'),
        NodeShape::Rounded => ('╭', '╮', '╰', '╯', '─'),
        NodeShape::Diamond => ('╭', '╮', '╰', '╯', '─'),
        NodeShape::Cylinder => ('╭', '╮', '╰', '╯', '═'),
        NodeShape::Dot => ('╭', '╮', '╰', '╯', '─'),
    };

    // Top border
    canvas.set(b.x, b.y, tl, border_st);
    for dx in 1..b.w.saturating_sub(1) {
        canvas.set(b.x + dx, b.y, hz, border_st);
    }
    canvas.set(b.x + b.w - 1, b.y, tr, border_st);
    if b.shape == NodeShape::Diamond && b.w >= 5 {
        canvas.set(b.cx(), b.y, '◇', Style::new().fg(theme.unsaved_fg).bold());
    }

    // Interior rows
    let inner_w = b.w.saturating_sub(2);
    for (li, line) in b.lines.iter().enumerate() {
        let ry = b.y + 1 + li;
        canvas.set(b.x, ry, '│', border_st);
        for dx in 1..b.w.saturating_sub(1) {
            canvas.set(b.x + dx, ry, ' ', fill_st);
        }
        canvas.set(b.x + b.w - 1, ry, '│', border_st);

        let lw = str_width(line);
        let pad_l = inner_w.saturating_sub(lw) / 2;
        let text_st = if li == 0 {
            Style::new().fg(theme.heading_fg).bg(bg).bold()
        } else {
            Style::new().fg(theme.muted_fg).bg(bg)
        };
        canvas.put_str(b.x + 1 + pad_l, ry, line, text_st);
    }

    // Bottom border
    let by = b.y + b.h - 1;
    canvas.set(b.x, by, bl, border_st);
    for dx in 1..b.w.saturating_sub(1) {
        canvas.set(b.x + dx, by, hz, border_st);
    }
    canvas.set(b.x + b.w - 1, by, br, border_st);
}

fn render_flow_graph(
    g: &FlowGraph,
    indent: &str,
    avail_w: usize,
    theme: &Theme,
    badge: &str,
) -> Vec<RenderedLine> {
    let layers = assign_layers(g);
    let mut node_layer = vec![0usize; g.nodes.len()];
    for (li, layer) in layers.iter().enumerate() {
        for &ni in layer {
            node_layer[ni] = li;
        }
    }

    // Try compact horizontal layout for LR/RL if it fits cleanly within `avail_w`
    if matches!(g.dir, FlowDir::LR | FlowDir::RL) {
        if let Some(lines) = try_render_horizontal(g, &layers, &node_layer, indent, avail_w, theme, badge) {
            return lines;
        }
    }

    render_vertical(g, &layers, &node_layer, indent, avail_w, theme, badge)
}

fn make_header_line(indent: &str, label: &str, theme: &Theme) -> RenderedLine {
    let mut segs = Vec::new();
    if !indent.is_empty() {
        segs.push(StyledSeg {
            text: indent.to_string(),
            style: Style::new(),
            link: None,
        });
    }
    segs.push(StyledSeg {
        text: format!("◈ {label}"),
        style: Style::new().fg(theme.dim_fg).italic(),
        link: None,
    });
    RenderedLine { segs, bg: None }
}

fn try_render_horizontal(
    g: &FlowGraph,
    layers: &[Vec<usize>],
    node_layer: &[usize],
    indent: &str,
    avail_w: usize,
    theme: &Theme,
    badge: &str,
) -> Option<Vec<RenderedLine>> {
    // Only use horizontal layout when all edges go forward by 1 layer (clean pipelines/branches)
    let has_complex = g
        .edges
        .iter()
        .any(|e| node_layer[e.to] != node_layer[e.from] + 1);
    if has_complex || layers.is_empty() {
        return None;
    }

    let gap_x = 5usize; // ` ──▶ `
    let mut col_widths = Vec::with_capacity(layers.len());
    let mut wrapped: Vec<Vec<String>> = vec![Vec::new(); g.nodes.len()];
    let mut node_w = vec![0usize; g.nodes.len()];
    let mut node_h = vec![0usize; g.nodes.len()];

    for layer in layers {
        let mut cw = 0usize;
        for &ni in layer {
            let nd = &g.nodes[ni];
            if nd.shape == NodeShape::Dot {
                wrapped[ni] = vec!["●".into()];
                node_w[ni] = 3;
                node_h[ni] = 1;
            } else {
                let wl = wrap_text_lines(&nd.lines, 28);
                let max_l = wl.iter().map(|s| str_width(s)).max().unwrap_or(1);
                node_w[ni] = max_l + 4;
                node_h[ni] = wl.len() + 2;
                wrapped[ni] = wl;
            }
            cw = cw.max(node_w[ni]);
        }
        col_widths.push(cw);
    }

    // Compute per-gap width (expanding slightly for edge labels)
    let mut gap_widths = vec![gap_x; layers.len().saturating_sub(1)];
    for e in &g.edges {
        let l = node_layer[e.from];
        if l < gap_widths.len() {
            if let Some(ref lbl) = e.label {
                gap_widths[l] = gap_widths[l].max(str_width(lbl) + 4);
            }
        }
    }

    let total_w: usize = col_widths.iter().sum::<usize>() + gap_widths.iter().sum::<usize>();
    if total_w > avail_w {
        return None;
    }

    let mut total_h = 0usize;
    let mut col_heights = Vec::with_capacity(layers.len());
    for layer in layers {
        let h: usize = layer.iter().map(|&ni| node_h[ni]).sum::<usize>() + layer.len().saturating_sub(1);
        col_heights.push(h);
        total_h = total_h.max(h);
    }

    let mut placed: Vec<Option<PlacedBox>> = vec![None; g.nodes.len()];
    let mut cx = 0usize;
    for (li, layer) in layers.iter().enumerate() {
        let mut cy = total_h.saturating_sub(col_heights[li]) / 2;
        for &ni in layer {
            let w = node_w[ni];
            let h = node_h[ni];
            let x = cx + (col_widths[li] - w) / 2;
            placed[ni] = Some(PlacedBox {
                x,
                y: cy,
                w,
                h,
                lines: std::mem::take(&mut wrapped[ni]),
                shape: g.nodes[ni].shape,
            });
            cy += h + 1;
        }
        cx += col_widths[li] + gap_widths.get(li).copied().unwrap_or(0);
    }

    let mut canvas = Canvas::new(total_w, total_h);
    let edge_st = Style::new().fg(theme.gutter_fg);
    let arrow_st = Style::new().fg(theme.accent);
    let lbl_st = Style::new().fg(theme.dim_fg).italic();

    for e in &g.edges {
        let (Some(a), Some(b)) = (&placed[e.from], &placed[e.to]) else {
            continue;
        };
        let x0 = a.x + a.w;
        let x1 = b.x;
        let y0 = a.cy();
        let y1 = b.cy();
        if x1 <= x0 {
            continue;
        }
        let hz = match e.kind {
            EdgeKind::Dashed => '╌',
            EdgeKind::Thick => '═',
            _ => '─',
        };
        let mid_x = x0 + (x1 - x0) / 2;
        for x in x0..mid_x {
            canvas.merge_line(x, y0, hz, edge_st);
        }
        if y0 != y1 {
            let (ymin, ymax) = if y0 < y1 { (y0, y1) } else { (y1, y0) };
            for y in ymin..=ymax {
                let ch = if y == y0 {
                    if y0 < y1 { '┐' } else { '┘' }
                } else if y == y1 {
                    if y0 < y1 { '└' } else { '┌' }
                } else {
                    '│'
                };
                canvas.merge_line(mid_x, y, ch, edge_st);
            }
        } else {
            canvas.merge_line(mid_x, y0, hz, edge_st);
        }
        for x in (mid_x + 1)..x1.saturating_sub(1) {
            canvas.merge_line(x, y1, hz, edge_st);
        }
        if e.kind == EdgeKind::Undirected {
            canvas.merge_line(x1 - 1, y1, hz, edge_st);
        } else {
            canvas.set(x1 - 1, y1, '▶', arrow_st);
        }
        if e.kind == EdgeKind::Bidirectional {
            canvas.set(x0, y0, '◀', arrow_st);
        }
        if let Some(ref lbl) = e.label {
            if y0 > 0 {
                let lw = str_width(lbl);
                let lx = x0 + (x1 - x0).saturating_sub(lw) / 2;
                canvas.put_str(lx, y0 - 1, lbl, lbl_st);
            }
        }
    }

    for (ni, b) in placed.iter().enumerate() {
        if let Some(pb) = b {
            draw_box(&mut canvas, pb, ni == 0, theme);
        }
    }

    let mut out = vec![make_header_line(indent, badge, theme)];
    out.extend(canvas.to_rendered_lines(indent, theme));
    Some(out)
}

fn render_vertical(
    g: &FlowGraph,
    layers: &[Vec<usize>],
    node_layer: &[usize],
    indent: &str,
    avail_w: usize,
    theme: &Theme,
    badge: &str,
) -> Vec<RenderedLine> {
    let gap_x = 2usize;

    // Partition any layer that has too many boxes for `avail_w` into sub-rows or narrow boxes
    let mut wrapped: Vec<Vec<String>> = vec![Vec::new(); g.nodes.len()];
    let mut node_w = vec![0usize; g.nodes.len()];
    let mut node_h = vec![0usize; g.nodes.len()];

    for layer in layers {
        let count = layer.len().max(1);
        let max_per_box = avail_w
            .saturating_sub(gap_x * count.saturating_sub(1))
            .checked_div(count)
            .unwrap_or(avail_w)
            .max(12);
        let max_inner = max_per_box.saturating_sub(4).max(8);

        for &ni in layer {
            let nd = &g.nodes[ni];
            if nd.shape == NodeShape::Dot {
                wrapped[ni] = vec!["●".into()];
                node_w[ni] = 3;
                node_h[ni] = 1;
            } else {
                let wl = wrap_text_lines(&nd.lines, max_inner);
                let max_l = wl.iter().map(|s| str_width(s)).max().unwrap_or(1);
                // Keep linear pipeline boxes visually balanced (at least 10 cols wide)
                node_w[ni] = (max_l + 4).clamp(7, avail_w);
                node_h[ni] = wl.len() + 2;
                wrapped[ni] = wl;
            }
        }
    }

    // Determine connector height between layer `li` and `li + 1`
    let mut conn_h = vec![0usize; layers.len().saturating_sub(1)];
    for li in 0..conn_h.len() {
        let seg_edges: Vec<&FlowEdge> = g
            .edges
            .iter()
            .filter(|e| node_layer[e.from] == li && node_layer[e.to] == li + 1)
            .collect();
        let has_branch = layers[li].len() > 1 || layers[li + 1].len() > 1 || seg_edges.len() > 1;
        let has_label = seg_edges.iter().any(|e| e.label.is_some());
        conn_h[li] = if has_branch {
            if has_label { 4 } else { 3 }
        } else if has_label {
            3
        } else {
            2
        };
    }

    // Compute total width (centered within `avail_w`)
    let mut layer_widths = Vec::with_capacity(layers.len());
    let mut diagram_w = 0usize;
    for layer in layers {
        let lw: usize = layer.iter().map(|&ni| node_w[ni]).sum::<usize>()
            + gap_x * layer.len().saturating_sub(1);
        layer_widths.push(lw);
        diagram_w = diagram_w.max(lw);
    }
    let canvas_w = diagram_w.min(avail_w).max(12);

    // Place boxes
    let mut placed: Vec<Option<PlacedBox>> = vec![None; g.nodes.len()];
    let mut cur_y = 0usize;
    for (li, layer) in layers.iter().enumerate() {
        let lh = layer.iter().map(|&ni| node_h[ni]).max().unwrap_or(1);
        let lw = layer_widths[li];
        let mut cx = canvas_w.saturating_sub(lw) / 2;
        for &ni in layer {
            let w = node_w[ni];
            let h = node_h[ni];
            let y_off = (lh - h) / 2;
            placed[ni] = Some(PlacedBox {
                x: cx,
                y: cur_y + y_off,
                w,
                h,
                lines: std::mem::take(&mut wrapped[ni]),
                shape: g.nodes[ni].shape,
            });
            cx = (cx + w + gap_x).min(canvas_w);
        }
        cur_y += lh;
        if let Some(&ch) = conn_h.get(li) {
            cur_y += ch;
        }
    }

    // Collect non-adjacent / back-edges so we render them cleanly below as annotations
    let mut extra_notes: Vec<String> = Vec::new();
    let mut canvas = Canvas::new(canvas_w, cur_y.max(1));
    let edge_st = Style::new().fg(theme.gutter_fg);
    let arrow_st = Style::new().fg(theme.accent);
    let lbl_st = Style::new().fg(theme.dim_fg).italic();

    for e in &g.edges {
        let l_from = node_layer[e.from];
        let l_to = node_layer[e.to];
        if l_to != l_from + 1 {
            let a_name = g.nodes[e.from].lines.first().map(|s| s.as_str()).unwrap_or(&g.nodes[e.from].id);
            let b_name = g.nodes[e.to].lines.first().map(|s| s.as_str()).unwrap_or(&g.nodes[e.to].id);
            let arrow = if l_to <= l_from { "↺" } else { "↪" };
            let note = match &e.label {
                Some(l) => format!("  {arrow} {a_name} ── {l} ──▶ {b_name}"),
                None => format!("  {arrow} {a_name} ──▶ {b_name}"),
            };
            extra_notes.push(note);
            continue;
        }
        let (Some(a), Some(b)) = (&placed[e.from], &placed[e.to]) else {
            continue;
        };
        let x0 = a.cx();
        let x1 = b.cx();
        let y_top = a.y + a.h;
        let y_bot = b.y;
        if y_bot <= y_top {
            continue;
        }
        let vt = match e.kind {
            EdgeKind::Dashed => '┆',
            EdgeKind::Thick => '║',
            _ => '│',
        };
        let hz = match e.kind {
            EdgeKind::Dashed => '╌',
            EdgeKind::Thick => '═',
            _ => '─',
        };

        if x0 == x1 {
            for y in y_top..y_bot.saturating_sub(1) {
                canvas.merge_line(x0, y, vt, edge_st);
            }
            if e.kind == EdgeKind::Undirected {
                canvas.merge_line(x0, y_bot - 1, vt, edge_st);
            } else {
                canvas.set(x0, y_bot - 1, '▼', arrow_st);
            }
            if e.kind == EdgeKind::Bidirectional && y_bot - y_top >= 2 {
                canvas.set(x0, y_top, '▲', arrow_st);
            }
            if let Some(ref lbl) = e.label {
                let ly = y_top + (y_bot - y_top).saturating_sub(1) / 2;
                let lx = (x0 + 2).min(canvas_w.saturating_sub(str_width(lbl)));
                canvas.put_str(lx, ly, lbl, lbl_st);
            }
        } else {
            let mid_y = y_top + (y_bot - y_top) / 2;
            for y in y_top..mid_y {
                canvas.merge_line(x0, y, vt, edge_st);
            }
            let (xmin, xmax) = if x0 < x1 { (x0, x1) } else { (x1, x0) };
            for x in xmin..=xmax {
                let ch = if x == x0 {
                    if x0 < x1 { '└' } else { '┘' }
                } else if x == x1 {
                    if x0 < x1 { '┐' } else { '┌' }
                } else {
                    hz
                };
                canvas.merge_line(x, mid_y, ch, edge_st);
            }
            for y in (mid_y + 1)..y_bot.saturating_sub(1) {
                canvas.merge_line(x1, y, vt, edge_st);
            }
            if e.kind == EdgeKind::Undirected {
                canvas.merge_line(x1, y_bot - 1, vt, edge_st);
            } else {
                canvas.set(x1, y_bot - 1, '▼', arrow_st);
            }
            if let Some(ref lbl) = e.label {
                let ly = if mid_y > y_top { mid_y - 1 } else { mid_y };
                let lw = str_width(lbl);
                let lx = xmin + (xmax - xmin).saturating_sub(lw) / 2;
                canvas.put_str(lx.min(canvas_w.saturating_sub(lw)), ly, lbl, lbl_st);
            }
        }
    }

    for (ni, b) in placed.iter().enumerate() {
        if let Some(pb) = b {
            draw_box(&mut canvas, pb, ni == 0, theme);
        }
    }

    let mut out = vec![make_header_line(indent, badge, theme)];
    out.extend(canvas.to_rendered_lines(indent, theme));
    for note in extra_notes {
        let mut segs = Vec::new();
        if !indent.is_empty() {
            segs.push(StyledSeg {
                text: indent.to_string(),
                style: Style::new(),
                link: None,
            });
        }
        segs.push(StyledSeg {
            text: note,
            style: Style::new().fg(theme.dim_fg).italic(),
            link: None,
        });
        out.push(RenderedLine { segs, bg: None });
    }
    out
}

// ---------------------------------------------------------------------------
// Sequence Diagram parser & renderer
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum SeqEvent {
    Msg {
        from: usize,
        to: usize,
        text: String,
        dashed: bool,
    },
    Divider(String),
}

struct SeqDiagram {
    participants: Vec<(String, String)>, // (id, display_label)
    id_map: HashMap<String, usize>,
    events: Vec<SeqEvent>,
}

impl SeqDiagram {
    fn new() -> Self {
        Self {
            participants: Vec::new(),
            id_map: HashMap::new(),
            events: Vec::new(),
        }
    }

    fn upsert(&mut self, id: &str, alias: Option<&str>) -> usize {
        if let Some(&idx) = self.id_map.get(id) {
            if let Some(a) = alias {
                self.participants[idx].1 = a.to_string();
            }
            return idx;
        }
        let idx = self.participants.len();
        self.participants
            .push((id.to_string(), alias.unwrap_or(id).to_string()));
        self.id_map.insert(id.to_string(), idx);
        idx
    }
}

fn parse_sequence_diagram(code: &str) -> SeqDiagram {
    let mut seq = SeqDiagram::new();
    let arrows = ["-->>", "->>", "-->", "->", "--x", "-x", "--)", "-)"];

    for raw in code.lines().skip(1) {
        let line = strip_mermaid_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        let low = line.to_ascii_lowercase();
        if low.starts_with("participant ") || low.starts_with("actor ") {
            let rest = line.split_once(' ').map(|(_, r)| r.trim()).unwrap_or("");
            if let Some((id, alias)) = rest.split_once(" as ") {
                seq.upsert(id.trim(), Some(alias.trim().trim_matches('"')));
            } else if !rest.is_empty() {
                seq.upsert(rest, None);
            }
            continue;
        }
        if low.starts_with("loop ")
            || low.starts_with("alt ")
            || low.starts_with("else")
            || low.starts_with("opt ")
            || low.starts_with("par ")
            || low.starts_with("note ")
        {
            seq.events.push(SeqEvent::Divider(line.to_string()));
            continue;
        }
        if low == "end" || low.starts_with("activate ") || low.starts_with("deactivate ") {
            continue;
        }
        // Parse `A->>B: message`
        for &ar in &arrows {
            if let Some((left, right_all)) = line.split_once(ar) {
                let (right, msg) = match right_all.split_once(':') {
                    Some((r, m)) => (r.trim(), m.trim().to_string()),
                    None => (right_all.trim(), String::new()),
                };
                let from_id = left.trim().trim_end_matches(['+', '-']);
                let to_id = right.trim_start_matches(['+', '-']).trim();
                if !from_id.is_empty() && !to_id.is_empty() {
                    let from = seq.upsert(from_id, None);
                    let to = seq.upsert(to_id, None);
                    seq.events.push(SeqEvent::Msg {
                        from,
                        to,
                        text: msg,
                        dashed: ar.starts_with("--"),
                    });
                }
                break;
            }
        }
    }
    seq
}

fn render_sequence(
    seq: &SeqDiagram,
    indent: &str,
    avail_w: usize,
    theme: &Theme,
) -> Vec<RenderedLine> {
    let n = seq.participants.len();
    if n == 0 {
        return Vec::new();
    }
    let col_w = (avail_w / n).clamp(10, 26);
    let total_w = (col_w * n).min(avail_w).max(16);
    let step = if n > 1 {
        (total_w.saturating_sub(col_w)) / (n - 1)
    } else {
        0
    };
    let centers: Vec<usize> = (0..n)
        .map(|i| {
            let left = if n == 1 {
                total_w.saturating_sub(col_w) / 2
            } else {
                i * step
            };
            (left + col_w / 2).min(total_w.saturating_sub(1))
        })
        .collect();

    let rows_needed = 3 + seq.events.len() * 2 + 1;
    let mut canvas = Canvas::new(total_w, rows_needed);
    let lifeline_st = Style::new().fg(theme.border);
    let arrow_st = Style::new().fg(theme.accent);
    let edge_st = Style::new().fg(theme.gutter_fg);
    let msg_st = Style::new().fg(theme.fg);
    let div_st = Style::new().fg(theme.unsaved_fg).italic();

    // Draw participant header boxes (rows 0..3)
    for (i, (_, label)) in seq.participants.iter().enumerate() {
        let max_in = col_w.saturating_sub(4).max(4);
        let shown: String = if str_width(label) > max_in {
            let mut s = String::new();
            let mut w = 0;
            for ch in label.chars() {
                let cw = UnicodeWidthChar::width(ch).unwrap_or(1).max(1);
                if w + cw + 1 > max_in {
                    break;
                }
                s.push(ch);
                w += cw;
            }
            s.push('…');
            s
        } else {
            label.clone()
        };
        let bw = (str_width(&shown) + 4).min(col_w);
        let bx = centers[i].saturating_sub(bw / 2).min(total_w.saturating_sub(bw));
        let pb = PlacedBox {
            x: bx,
            y: 0,
            w: bw,
            h: 3,
            lines: vec![shown],
            shape: NodeShape::Rounded,
        };
        draw_box(&mut canvas, &pb, i == 0, theme);
    }

    // Draw vertical lifelines
    for y in 3..rows_needed {
        for &cx in &centers {
            canvas.set(cx, y, '│', lifeline_st);
        }
    }

    // Draw events
    let mut y = 3usize;
    for ev in &seq.events {
        match ev {
            SeqEvent::Divider(txt) => {
                let banner = format!("── {txt} ");
                canvas.put_str(0, y, &banner, div_st);
                y += 2;
            }
            SeqEvent::Msg {
                from,
                to,
                text,
                dashed,
            } => {
                let c0 = centers[*from];
                let c1 = centers[*to];
                let hz = if *dashed { '╌' } else { '─' };
                if c0 == c1 {
                    // Self-call
                    let lbl = format!("↺ {text}");
                    canvas.put_str((c0 + 2).min(total_w.saturating_sub(1)), y, &lbl, msg_st);
                    if c0 + 2 < total_w {
                        canvas.set(c0 + 1, y + 1, '─', edge_st);
                        canvas.set(c0 + 2, y + 1, '┘', edge_st);
                    }
                    canvas.set(c0, y + 1, '◀', arrow_st);
                } else {
                    let (lo, hi) = if c0 < c1 { (c0, c1) } else { (c1, c0) };
                    let span = hi.saturating_sub(lo);
                    if !text.is_empty() {
                        let max_t = total_w.saturating_sub(lo + 1);
                        let shown = truncate_cells(text, max_t);
                        let lx = lo + 1 + span.saturating_sub(str_width(&shown) + 2) / 2;
                        canvas.put_str(lx.min(total_w.saturating_sub(str_width(&shown))), y, &shown, msg_st);
                    }
                    for x in (lo + 1)..hi {
                        canvas.set(x, y + 1, hz, edge_st);
                    }
                    if c0 < c1 {
                        canvas.set(hi.saturating_sub(1), y + 1, '▶', arrow_st);
                    } else {
                        canvas.set(lo + 1, y + 1, '◀', arrow_st);
                    }
                }
                y += 2;
            }
        }
    }

    let mut out = vec![make_header_line(indent, "mermaid · sequence", theme)];
    out.extend(canvas.to_rendered_lines(indent, theme));
    out
}

fn truncate_cells(s: &str, max_cols: usize) -> String {
    if str_width(s) <= max_cols {
        return s.to_string();
    }
    let mut out = String::new();
    let mut w = 0;
    let lim = max_cols.saturating_sub(1);
    for ch in s.chars() {
        let cw = UnicodeWidthChar::width(ch).unwrap_or(1).max(1);
        if w + cw > lim {
            break;
        }
        out.push(ch);
        w += cw;
    }
    if max_cols >= 1 {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::Rgb;

    fn lines_to_plain(lines: &[RenderedLine]) -> String {
        lines
            .iter()
            .map(|l| l.segs.iter().map(|s| s.text.as_str()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn test_flowchart_td_pipeline_with_br_and_wrapped_lines() {
        let theme = Theme::from_terminal(Some(Rgb(27, 28, 31)), Some(Rgb(213, 216, 224)), None);
        let src = r#"
flowchart TD
    A["Input Sources<br/>(dataset A + dataset B)"] -->
  B["Preprocessing Worker<br/>(clean & normalize)"]
    B --> C["Stage 1: Training Pass<br/>(batch=32,
  fp16)"]
    C --> D["Validation & Export<br/>(checksum + bundle)"]
"#;
        let rendered = render_mermaid(src, "", 76, &theme).expect("should render flowchart");
        let plain = lines_to_plain(&rendered);
        assert!(plain.contains("Input Sources"), "got:\n{plain}");
        assert!(plain.contains("(dataset A + dataset B)"), "got:\n{plain}");
        assert!(plain.contains("Preprocessing Worker"), "got:\n{plain}");
        assert!(plain.contains("(batch=32, fp16)"), "got:\n{plain}");
        assert!(plain.contains("Validation & Export"), "got:\n{plain}");
        assert!(plain.contains('▼'), "expected downward arrows:\n{plain}");
        assert!(plain.contains('┌') && plain.contains('┘'), "expected boxes:\n{plain}");
        // Every rendered line must stay within requested width
        for line in plain.lines() {
            assert!(str_width(line) <= 76, "line overflowed width 76: {line:?}");
        }
    }

    #[test]
    fn test_flowchart_branching_and_lr_and_labels() {
        let theme = Theme::from_terminal(None, None, None);
        let src = r#"
flowchart TD
    Start([Start]) --> Check{Valid?}
    Check -->|yes| Run[Execute]
    Check -->|no| Err[Report Error]
    Run --> Done([Done])
    Err --> Done
"#;
        let rendered = render_mermaid(src, "  ", 72, &theme).expect("should render branching DAG");
        let plain = lines_to_plain(&rendered);
        assert!(plain.contains("Start"));
        assert!(plain.contains("Valid?"));
        assert!(plain.contains("Execute"));
        assert!(plain.contains("Report Error"));
        assert!(plain.contains("Done"));
        assert!(plain.contains('◇'), "diamond decision marker expected:\n{plain}");
        assert!(plain.contains("yes") && plain.contains("no"), "edge labels expected:\n{plain}");

        // Compact LR flowchart renders horizontally
        let lr = "flowchart LR\n  A[Fetch] -->|ok| B[Parse] --> C[Render]";
        let r_lr = render_mermaid(lr, "", 80, &theme).expect("should render LR");
        let p_lr = lines_to_plain(&r_lr);
        assert!(p_lr.contains('▶'), "expected horizontal arrow:\n{p_lr}");
        assert!(p_lr.contains("ok"));
    }

    #[test]
    fn test_sequence_and_state_and_unsupported_fallback() {
        let theme = Theme::from_terminal(None, None, None);
        let seq = r#"
sequenceDiagram
    participant C as Client
    participant S as Server
    C->>S: Request
    S-->>C: Response
"#;
        let r_seq = render_mermaid(seq, "", 60, &theme).expect("sequenceDiagram renders");
        let p_seq = lines_to_plain(&r_seq);
        assert!(p_seq.contains("Client") && p_seq.contains("Server"));
        assert!(p_seq.contains("Request") && p_seq.contains("Response"));
        assert!(p_seq.contains('▶') && p_seq.contains('◀'));

        let st = "stateDiagram-v2\n  [*] --> Idle\n  Idle --> Active : start\n  Active --> [*]";
        let r_st = render_mermaid(st, "", 60, &theme).expect("stateDiagram renders");
        let p_st = lines_to_plain(&r_st);
        assert!(p_st.contains('●') && p_st.contains("Idle") && p_st.contains("Active"));
        assert!(p_st.contains("start"));

        // Unsupported diagram types return None so Markdown falls back to raw code card
        assert!(render_mermaid("pie title Pets\n  \"Dogs\" : 60", "", 60, &theme).is_none());
    }
}
