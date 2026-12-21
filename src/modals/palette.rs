use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;

use crate::fuzzy::{fuzzy_match, list_project_files, parse_query};
use crate::git::GitStatus;
use crate::lsp::{FileSymbol, extract_file_symbols};
use crate::syntax::{Lang, highlight_line};
use crate::term::{Event, Key, MouseBtn, MouseKind, RawTerminal, TermSize, take_resized};
use crate::theme::{CursorState, LineInput, RowBuf, ScreenDiff, Style, Theme, icon_for, truncate};

use super::{
    InputMouseState, expand_path_arg, git_kind_color, open_file_from_modal, read_event_batch,
    spawn_self,
};

// ---------------------------------------------------------------------------
// 1. Quick Open & Command Palette
// ---------------------------------------------------------------------------

const PALETTE_CMDS: &[(&str, &str)] = &[
    ("> Go to symbol in current file (@)", "@"),
    ("> Live Server: Start / Open in Browser", "live"),
    ("> Live Server: Stop", "live stop"),
    ("> Search text in all files", "grep"),
    ("> Git changes & commit", "git"),
    ("> Compare against any branch or commit (GitLens)", "compare"),
    ("> File history (earlier versions)", "history"),
    ("> Split View: Duplicate current file right", "split --copy"),
    ("> Split View: Duplicate current file below", "split --copy-below"),
    ("> Split: Move current tab to new pane", "popout"),
    ("> Side-by-side editor split (empty)", "split"),
    ("> Sidebar: Collapse / Expand (Cmd+Shift+E)", "sidebar"),
    ("> Terminal: New tab (Ctrl+T)", "term-tab new"),
    ("> Terminal: Toggle Bottom Split Drawer", "term-tab toggle-split"),
    ("> Terminal: Split external shell side by side", "term-tab split"),
    ("> Bring back closed panes", "fix"),
    ("> Settings (editor & workspace preferences)", "settings"),
    ("> Help & shortcuts", "help"),
];

pub fn run_palette(
    root: PathBuf,
    active_file: Option<PathBuf>,
    initial_query: String,
) -> std::io::Result<()> {
    let term = RawTerminal::enter(true, false)?;
    let mut theme = Theme::from_terminal(None, None, None);
    let (mut tbg, mut tfg) = (None, None);
    let mut sz = TermSize::query(libc::STDIN_FILENO);

    let files = list_project_files(&root);
    let git_status = GitStatus::load(&root, false);
    let active_symbols: Vec<FileSymbol> = active_file
        .as_ref()
        .and_then(|p| {
            let text = fs::read_to_string(p).ok()?;
            let ext = p.extension().and_then(|s| s.to_str()).unwrap_or("");
            Some(extract_file_symbols(&text, ext))
        })
        .unwrap_or_default();
    let mut query = LineInput::new(initial_query);
    let mut imouse = InputMouseState::new();
    let mut input_x0 = 3usize;
    let mut sel = 0usize;
    let mut top = 0usize;
    let mut hover_row: Option<usize> = None;
    let mut input_buf = Vec::new();
    let mut screen = ScreenDiff::default();
    let mut prev_cache: Option<(PathBuf, usize, usize, Vec<(usize, String, Lang)>)> = None;

    #[derive(Clone)]
    struct Item {
        label: String,
        full_path: Option<PathBuf>,
        is_dir: bool,
        is_cmd: bool,
        cmd_arg: &'static str,
        sym_kind: Option<&'static str>,
        jump_line: Option<usize>,
        jump_col: Option<usize>,
        score: i32,
        positions: Vec<usize>,
    }

    let filter_items = |q: &str| -> Vec<Item> {
        let raw_trimmed = q.trim();
        // `@` Go to Symbol in the currently focused editor file
        if let Some(sym_rest) = raw_trimmed.strip_prefix('@') {
            let sq = sym_rest.trim();
            let mut out = Vec::new();
            if let Some(ref af) = active_file {
                for (order, sym) in active_symbols.iter().enumerate() {
                    if let Some(m) = fuzzy_match(sq, &sym.name) {
                        // Preserve file order when query is empty, fuzzy rank otherwise
                        let score = if sq.is_empty() {
                            100_000 - order as i32
                        } else {
                            m.score
                        };
                        out.push(Item {
                            label: sym.name.clone(),
                            full_path: Some(af.clone()),
                            is_dir: false,
                            is_cmd: false,
                            cmd_arg: "",
                            sym_kind: Some(sym.kind),
                            jump_line: Some(sym.line),
                            jump_col: Some(sym.col),
                            score,
                            positions: m.positions,
                        });
                    }
                }
            }
            out.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.jump_line.cmp(&b.jump_line)));
            out.truncate(200);
            return out;
        }
        let (ql, _, _) = parse_query(q);
        let raw_path_part = raw_trimmed
            .rsplit_once(':')
            .filter(|(_, r)| !r.is_empty() && r.chars().all(|c| c.is_ascii_digit()))
            .map(|(l, _)| l)
            .unwrap_or(raw_trimmed);
        // Intentional external path browsing when user explicitly types ~/..., /..., or ../...
        if raw_path_part.starts_with("~/")
            || raw_path_part.starts_with('/')
            || raw_path_part.starts_with("../")
        {
            let expanded = expand_path_arg(&root, raw_path_part);
            let (dir, prefix) = if raw_path_part.ends_with('/') && expanded.is_dir() {
                (expanded, String::new())
            } else {
                let d = expanded.parent().unwrap_or(&expanded).to_path_buf();
                let p = expanded
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_string();
                (d, p)
            };
            let mut out = Vec::new();
            if let Ok(rd) = fs::read_dir(&dir) {
                for e in rd.flatten() {
                    let name = e.file_name().to_string_lossy().into_owned();
                    if name == ".git" || name == ".DS_Store" {
                        continue;
                    }
                    let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
                    if let Some(m) = fuzzy_match(&prefix, &name) {
                        let p = e.path();
                        let display = if is_dir {
                            format!("{}/", p.display())
                        } else {
                            p.display().to_string()
                        };
                        out.push(Item {
                            label: display,
                            full_path: Some(p),
                            is_dir,
                            is_cmd: false,
                            cmd_arg: "",
                            sym_kind: None,
                            jump_line: None,
                            jump_col: None,
                            score: m.score + if is_dir { 10 } else { 0 },
                            positions: Vec::new(),
                        });
                    }
                }
            }
            out.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.label.cmp(&b.label)));
            out.truncate(200);
            return out;
        }
        let mut out = Vec::new();
        if ql.is_empty() || ql.starts_with('>') {
            let cq = ql.trim_start_matches('>').trim();
            for &(lbl, arg) in PALETTE_CMDS {
                if let Some(m) = fuzzy_match(cq, lbl) {
                    out.push(Item {
                        label: lbl.to_string(),
                        full_path: None,
                        is_dir: false,
                        is_cmd: true,
                        cmd_arg: arg,
                        sym_kind: None,
                        jump_line: None,
                        jump_col: None,
                        score: m.score + if ql.starts_with('>') { 500 } else { -100 },
                        positions: m.positions,
                    });
                }
            }
        }
        if !ql.starts_with('>') {
            for f in &files {
                if let Some(m) = fuzzy_match(&ql, f) {
                    let changed_bonus = if ql.is_empty() && git_status.files.contains_key(f) {
                        200
                    } else {
                        0
                    };
                    out.push(Item {
                        label: f.clone(),
                        full_path: Some(root.join(f)),
                        is_dir: false,
                        is_cmd: false,
                        cmd_arg: "",
                        sym_kind: None,
                        jump_line: None,
                        jump_col: None,
                        score: m.score + changed_bonus,
                        positions: m.positions,
                    });
                }
            }
        }
        out.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.label.cmp(&b.label)));
        out.truncate(200);
        out
    };

    let mut items = filter_items(query.as_str());
    let mut dirty = true;

    loop {
        if take_resized() {
            sz = TermSize::query(libc::STDIN_FILENO);
            screen.invalidate();
            dirty = true;
        }
        if dirty {
            let cols = sz.cols;
            let rows = sz.rows;
            let mut screen_rows: Vec<String> = Vec::with_capacity(rows);
            let list_w = (cols * 45 / 100).clamp(24, 60).min(cols);
            let prev_w = cols.saturating_sub(list_w + 1);
            let body_h = rows.saturating_sub(3);

            if sel < top {
                top = sel;
            } else if body_h > 0 && sel >= top + body_h {
                top = sel + 1 - body_h;
            }

            // Row 0: Search input bar
            let mut rb = RowBuf::new(1, cols, theme.fg, theme.bar_bg);
            rb.push(" \u{f002} ", Style::new().fg(theme.accent).bg(theme.bar_bg).bold());
            input_x0 = rb.used;
            let count = format!("{} items ", items.len());
            let max_in_w = cols.saturating_sub(input_x0 + count.len() + 1).max(4);
            query.render(
                &mut rb,
                max_in_w,
                true,
                "Type a file name, @symbol, ~/path, file:42, or > command…",
                Style::new().fg(theme.heading_fg).bg(theme.bar_bg).bold(),
                Style::new().fg(theme.dim_fg).bg(theme.bar_bg),
                Style::new().fg(theme.accent_fg).bg(theme.accent).bold(),
                Style::new().fg(theme.heading_fg).bg(theme.sel_bg).bold(),
                Style::new().fg(theme.accent).bg(theme.bar_bg),
            );
            let cur_x = (input_x0 + query.cursor_screen_offset(max_in_w)).min(cols.saturating_sub(1));
            if cols > rb.used + count.len() {
                rb.push(&" ".repeat(cols - rb.used - count.len()), Style::new().bg(theme.bar_bg));
                rb.push(&count, Style::new().fg(theme.dim_fg).bg(theme.bar_bg));
            }
            screen_rows.push(rb.finish(theme.bar_bg));

            // Row 1: Separator
            let mut rb = RowBuf::new(2, cols, theme.border, theme.bg);
            rb.push(&"─".repeat(cols), Style::new().fg(theme.border).bg(theme.bg));
            screen_rows.push(rb.finish(theme.bg));

            // Load preview lines for selected item (cached to avoid disk I/O while moving cursor)
            let (_, parsed_line, _) = parse_query(query.as_str());
            let target_line = items
                .get(sel)
                .and_then(|it| it.jump_line)
                .or(parsed_line);
            let preview_lines: Vec<(usize, String, Lang)> = if prev_w >= 16 {
                if let Some(it) = items.get(sel) {
                    if it.is_cmd {
                        vec![(0, format!("Command: {}", it.label), Lang::Plain)]
                    } else if it.is_dir {
                        vec![(0, format!("Folder: {} (Enter to browse)", it.label), Lang::Plain)]
                    } else {
                        let p = it.full_path.clone().unwrap_or_else(|| root.join(&it.label));
                        let start_l = target_line.unwrap_or(1).saturating_sub(6);
                        let cache_hit = prev_cache
                            .as_ref()
                            .is_some_and(|(cp, cs, ch, _)| *cp == p && *cs == start_l && *ch == body_h);
                        if !cache_hit {
                            let lang = Lang::from_path(&p);
                            let lines: Vec<(usize, String, Lang)> = fs::read_to_string(&p)
                                .unwrap_or_default()
                                .lines()
                                .enumerate()
                                .skip(start_l)
                                .take(body_h)
                                .map(|(i, l)| (i + 1, l.to_string(), lang))
                                .collect();
                            prev_cache = Some((p, start_l, body_h, lines));
                        }
                        prev_cache.as_ref().map(|c| c.3.clone()).unwrap_or_default()
                    }
                } else if query.as_str().trim_start().starts_with('@') && active_file.is_none() {
                    vec![(0, "Open a file in the editor first to browse @symbols.".to_string(), Lang::Plain)]
                } else {
                    Vec::new()
                }
            } else {
                Vec::new()
            };

            for i in 0..body_h {
                let srow = i + 2;
                let mut rb = RowBuf::new(srow + 1, cols, theme.fg, theme.bg);
                let idx = top + i;
                let is_sel = idx == sel;
                let is_hov = hover_row == Some(srow);
                let lbg = if is_sel {
                    theme.row_sel_bg
                } else if is_hov {
                    theme.hover_bg
                } else {
                    theme.bg
                };

                if let Some(it) = items.get(idx) {
                    rb.push(
                        if is_sel { "▌ " } else { "  " },
                        Style::new().fg(theme.accent).bg(lbg),
                    );
                    if it.is_cmd {
                        rb.push(
                            &truncate(&it.label, list_w.saturating_sub(3)),
                            Style::new().fg(theme.accent).bg(lbg).bold(),
                        );
                    } else if let Some(kind) = it.sym_kind {
                        let badge = format!("{kind:<6} ");
                        let kcol = match kind {
                            "fn" | "def" | "func" => theme.syn_func,
                            "struct" | "enum" | "trait" | "class" | "iface" | "type" => theme.syn_type,
                            "H1" | "H2" | "H3" | "H4" | "H5" | "H6" => theme.accent,
                            _ => theme.syn_keyword,
                        };
                        rb.push(&badge, Style::new().fg(kcol).bg(lbg).bold());
                        let line_tag = it
                            .jump_line
                            .map(|l| format!(" :{l}"))
                            .unwrap_or_default();
                        let pos_set: HashSet<usize> = it.positions.iter().copied().collect();
                        let max_lbl = list_w.saturating_sub(badge.len() + line_tag.len() + 3);
                        let mut printed = 0usize;
                        for (bi, ch) in it.label.char_indices() {
                            if printed + 1 >= max_lbl {
                                rb.push("…", Style::new().fg(theme.dim_fg).bg(lbg));
                                break;
                            }
                            let mut st = Style::new()
                                .fg(if is_sel { theme.heading_fg } else { theme.fg })
                                .bg(lbg);
                            if pos_set.contains(&bi) {
                                st = st.fg(theme.accent).bold().underline();
                            }
                            let mut tmp = [0u8; 4];
                            rb.push(ch.encode_utf8(&mut tmp), st);
                            printed += 1;
                        }
                        if !line_tag.is_empty() {
                            rb.push(&line_tag, Style::new().fg(theme.dim_fg).bg(lbg));
                        }
                    } else {
                        let fname = it.label.rsplit('/').next().unwrap_or(&it.label);
                        let (glyph, irgb) = icon_for(fname, false, false, theme.light);
                        rb.push(glyph, Style::new().fg(irgb).bg(lbg));
                        rb.push(" ", Style::new().bg(lbg));
                        let base_fg = git_status
                            .files
                            .get(&it.label)
                            .map(|(k, _)| git_kind_color(*k, &theme))
                            .unwrap_or(if is_sel { theme.heading_fg } else { theme.fg });
                        let pos_set: HashSet<usize> = it.positions.iter().copied().collect();
                        let max_lbl = list_w.saturating_sub(5);
                        let mut printed = 0usize;
                        for (bi, ch) in it.label.char_indices() {
                            if printed + 1 >= max_lbl {
                                rb.push("…", Style::new().fg(theme.dim_fg).bg(lbg));
                                break;
                            }
                            let mut st = Style::new().fg(base_fg).bg(lbg);
                            if pos_set.contains(&bi) {
                                st = st.fg(theme.accent).bold().underline();
                            }
                            let mut tmp = [0u8; 4];
                            rb.push(ch.encode_utf8(&mut tmp), st);
                            printed += 1;
                        }
                    }
                }
                if rb.used < list_w {
                    rb.push(&" ".repeat(list_w - rb.used), Style::new().bg(lbg));
                }

                // Vertical divider + Preview pane
                if prev_w > 0 {
                    rb.push("│", Style::new().fg(theme.border).bg(theme.bg));
                    if let Some((ln, line, lang)) = preview_lines.get(i) {
                        let is_hl = target_line == Some(*ln) && *ln > 0;
                        let pbg = if is_hl { theme.find_bg } else { theme.bg };
                        if *ln > 0 {
                            rb.push(
                                &format!(" {:>4} ", ln),
                                Style::new().fg(theme.gutter_fg).bg(pbg),
                            );
                        } else {
                            rb.push("  ", Style::new().bg(pbg));
                        }
                        for sp in highlight_line(line, *lang, &theme) {
                            rb.push(&sp.text, sp.style.bg(pbg));
                        }
                    }
                }
                screen_rows.push(rb.finish(theme.bg));
            }

            // Bottom hint row
            if rows >= 3 {
                let mut rb = RowBuf::new(rows, cols, theme.dim_fg, theme.bar_bg);
                rb.push(
                    " Click or Enter to open · ←/→ edit · ↑/↓ move · Esc closes",
                    Style::new().fg(theme.dim_fg).bg(theme.bar_bg),
                );
                screen_rows.push(rb.finish(theme.bar_bg));
            }

            let frame = screen.compose_frame(
                cols,
                "",
                screen_rows,
                "",
                CursorState::Visible { row: 0, col: cur_x, shape: 5 },
            );
            let _ = term.write_all(&frame);
            dirty = false;
        }

        let Some(evs) = read_event_batch(&mut input_buf, 1000) else {
            break;
        };
        for ev in evs {
            if matches!(ev, Event::Mouse { kind: MouseKind::Move, .. }) {
                continue;
            }
            dirty = true;
            match ev {
                Event::ThemeColor { is_bg, rgb } => {
                    let prev = (tbg, tfg);
                    if is_bg { tbg = Some(rgb); } else { tfg = Some(rgb); }
                    if (tbg, tfg) == prev {
                        dirty = false;
                    } else {
                        theme = Theme::from_terminal(tbg, tfg, None);
                        screen.invalidate();
                    }
                }
                Event::ColorScheme { light } => {
                    tbg = None;
                    tfg = None;
                    theme = Theme::from_terminal(None, None, Some(light));
                    screen.invalidate();
                    term.query_theme();
                }
                Event::ModifierKey { .. } | Event::Focus(_) => {
                    dirty = false;
                }
                Event::Mouse { kind, row, col, mods } => {
                    hover_row = Some(row);
                    match kind {
                        MouseKind::Move => { dirty = false; }
                        MouseKind::Up(_) => {
                            imouse.up();
                            dirty = false;
                        }
                        MouseKind::Drag(MouseBtn::Left) => {
                            if !imouse.drag(&mut query, col.saturating_sub(input_x0)) {
                                dirty = false;
                            }
                        }
                        MouseKind::ScrollUp => sel = sel.saturating_sub(3),
                        MouseKind::ScrollDown => {
                            if !items.is_empty() {
                                sel = (sel + 3).min(items.len() - 1);
                            }
                        }
                        MouseKind::Down(MouseBtn::Left) => {
                            let list_w = if sz.cols >= 56 { sz.cols * 52 / 100 } else { sz.cols };
                            if row == 0 {
                                imouse.down(&mut query, col.saturating_sub(input_x0), mods.shift);
                            } else if row >= 2 && row + 1 < sz.rows && col < list_w {
                                let idx = top + (row - 2);
                                if let Some(it) = items.get(idx).cloned() {
                                    if it.is_cmd && it.cmd_arg == "@" {
                                        query = LineInput::new("@".to_string());
                                        items = filter_items(query.as_str());
                                        sel = 0;
                                        top = 0;
                                    } else if it.is_dir {
                                        query = LineInput::new(it.label);
                                        items = filter_items(query.as_str());
                                        sel = 0;
                                        top = 0;
                                    } else {
                                        drop(term);
                                        if it.is_cmd {
                                            let parts: Vec<&str> =
                                                it.cmd_arg.split_whitespace().collect();
                                            spawn_self(&root, &parts);
                                        } else {
                                            let (_, q_line, q_col) = parse_query(query.as_str());
                                            let line = it.jump_line.or(q_line);
                                            let col = it.jump_col.or(q_col);
                                            let target = it.full_path.unwrap_or_else(|| root.join(&it.label));
                                            open_file_from_modal(&root, &target, line, col, None);
                                        }
                                        return Ok(());
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
                Event::Key(k, mods) => match k {
                    Key::Esc => return Ok(()),
                    Key::Char('c') if mods.ctrl => return Ok(()),
                    Key::Down | Key::Char('n') if k == Key::Down || mods.ctrl => {
                        if !items.is_empty() {
                            sel = (sel + 1).min(items.len() - 1);
                        }
                    }
                    Key::Up | Key::Char('p') if k == Key::Up || mods.ctrl => {
                        sel = sel.saturating_sub(1);
                    }
                    Key::Enter => {
                        if let Some(it) = items.get(sel).cloned() {
                            if it.is_cmd && it.cmd_arg == "@" {
                                query = LineInput::new("@".to_string());
                                items = filter_items(query.as_str());
                                sel = 0;
                                top = 0;
                            } else if it.is_dir {
                                query = LineInput::new(it.label);
                                items = filter_items(query.as_str());
                                sel = 0;
                                top = 0;
                            } else {
                                drop(term);
                                if it.is_cmd {
                                    let parts: Vec<&str> = it.cmd_arg.split_whitespace().collect();
                                    spawn_self(&root, &parts);
                                } else {
                                    let (_, q_line, q_col) = parse_query(query.as_str());
                                    let line = it.jump_line.or(q_line);
                                    let col = it.jump_col.or(q_col);
                                    let target = it.full_path.unwrap_or_else(|| root.join(&it.label));
                                    open_file_from_modal(&root, &target, line, col, None);
                                }
                                return Ok(());
                            }
                        }
                    }
                    _ => {
                        let (handled, changed) = query.handle_key(k, mods);
                        if !handled {
                            dirty = false;
                        } else if changed {
                            items = filter_items(query.as_str());
                            sel = 0;
                            top = 0;
                        }
                    }
                },
                Event::Paste(p) => {
                    if query.insert_str(&p.replace('\n', "")) {
                        items = filter_items(query.as_str());
                        sel = 0;
                        top = 0;
                    }
                }
            }
        }
    }
    Ok(())
}

