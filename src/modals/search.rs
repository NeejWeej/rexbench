use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::fuzzy::list_project_files;
use crate::syntax::{Lang, highlight_line};
use crate::term::{Event, Key, MouseBtn, MouseKind, RawTerminal, TermSize, take_resized};
use crate::theme::{CursorState, LineInput, RowBuf, ScreenDiff, Style, Theme, str_width, truncate};

use super::{InputMouseState, expand_path_arg, open_file_from_modal, read_event_batch};

// ---------------------------------------------------------------------------
// 2. Project Text Search (rg + clickable extension/case/word/regex pills + in:/not:)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub(crate) struct SearchHit {
    pub file: String,
    pub abs_path: PathBuf,
    pub line: usize,
    pub col: usize,
    pub text: String,
}

#[derive(Debug, Clone)]
enum SearchBtn {
    AllExts,
    Ext(String),
    MatchCase,
    WholeWord,
    Regex,
}

fn search_glob(g: &str) -> String {
    if g.ends_with('/') {
        format!("{g}**")
    } else if g.contains('*') || g.contains('?') || g.contains('[') {
        g.to_string()
    } else {
        format!("{{{g},**/{g},{g}/**,**/{g}/**}}")
    }
}

pub(crate) fn run_rg_search(
    root: &Path,
    query: &str,
    exts: &HashSet<String>,
    match_case: bool,
    whole_word: bool,
    use_regex: bool,
) -> Vec<SearchHit> {
    let mut pattern_words = Vec::new();
    let mut globs: Vec<String> = vec!["!.git".into()];
    let mut search_root = root.to_path_buf();

    for w in query.split_whitespace() {
        if let Some(inc) = w.strip_prefix("in:") {
            for g in inc.split(',').filter(|s| !s.is_empty()) {
                globs.push(search_glob(g));
            }
        } else if let Some(exc) = w.strip_prefix("not:") {
            for g in exc.split(',').filter(|s| !s.is_empty()) {
                globs.push(format!("!{}", search_glob(g)));
            }
        } else if let Some(dir_arg) = w.strip_prefix("dir:") {
            let cand = expand_path_arg(root, dir_arg);
            if cand.is_dir() {
                search_root = cand;
            }
        } else {
            pattern_words.push(w);
        }
    }
    let pattern = pattern_words.join(" ");
    if pattern.is_empty() {
        return Vec::new();
    }

    let mut args = vec![
        "--column".to_string(),
        "--line-number".to_string(),
        "--no-heading".to_string(),
        "--color=never".to_string(),
        "--hidden".to_string(),
        "--max-count=50".to_string(),
    ];
    for g in &globs {
        args.push("--glob".into());
        args.push(g.clone());
    }
    for e in exts {
        args.push("--glob".into());
        args.push(format!("*.{e}"));
    }
    if match_case {
        args.push("--case-sensitive".into());
    } else {
        args.push("--ignore-case".into());
    }
    if whole_word {
        args.push("--word-regexp".into());
    }
    if !use_regex {
        args.push("--fixed-strings".into());
    }
    args.push("--".into());
    args.push(pattern.clone());

    if let Ok(out) = Command::new("rg")
        .args(&args)
        .current_dir(&search_root)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        let stdout = String::from_utf8_lossy(&out.stdout);
        let mut hits = Vec::new();
        for line in stdout.lines().take(500) {
            let mut parts = line.splitn(4, ':');
            if let (Some(f), Some(ln), Some(c), Some(txt)) =
                (parts.next(), parts.next(), parts.next(), parts.next())
            {
                if let (Ok(lnum), Ok(cnum)) = (ln.parse::<usize>(), c.parse::<usize>()) {
                    hits.push(SearchHit {
                        file: f.to_string(),
                        abs_path: search_root.join(f),
                        line: lnum,
                        col: cnum,
                        text: txt.trim().to_string(),
                    });
                }
            }
        }
        return hits;
    }

    // Pure-Rust fallback if `rg` is not installed
    let needle = if match_case {
        pattern.clone()
    } else {
        pattern.to_ascii_lowercase()
    };
    let mut hits = Vec::new();
    for rel in list_project_files(&search_root) {
        if !exts.is_empty() {
            let ext = Path::new(&rel)
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or("");
            if !exts.contains(ext) {
                continue;
            }
        }
        let abs_p = search_root.join(&rel);
        if let Ok(content) = fs::read_to_string(&abs_p) {
            for (idx, line) in content.lines().enumerate() {
                let hay = if match_case {
                    line.to_string()
                } else {
                    line.to_ascii_lowercase()
                };
                if let Some(pos) = hay.find(&needle) {
                    hits.push(SearchHit {
                        file: rel.clone(),
                        abs_path: abs_p.clone(),
                        line: idx + 1,
                        col: pos + 1,
                        text: line.trim().to_string(),
                    });
                    if hits.len() >= 300 {
                        return hits;
                    }
                }
            }
        }
    }
    hits
}

pub fn run_search(root: PathBuf, initial_query: String) -> std::io::Result<()> {
    let term = RawTerminal::enter(true, false)?;
    let mut theme = Theme::from_terminal(None, None, None);
    let (mut tbg, mut tfg) = (None, None);
    let mut sz = TermSize::query(libc::STDIN_FILENO);

    // Top 6 file extensions in the project for one-click filters
    let mut ext_counts: HashMap<String, usize> = HashMap::new();
    for f in list_project_files(&root) {
        if let Some(e) = Path::new(&f).extension().and_then(|s| s.to_str()) {
            if e.len() <= 8 && e.chars().all(|c| c.is_ascii_alphanumeric()) {
                *ext_counts.entry(e.to_string()).or_insert(0) += 1;
            }
        }
    }
    let mut top_exts: Vec<(String, usize)> = ext_counts.into_iter().collect();
    top_exts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let top_exts: Vec<String> = top_exts.into_iter().take(6).map(|(e, _)| e).collect();

    let mut active_exts: HashSet<String> = HashSet::new();
    let mut match_case = false;
    let mut whole_word = false;
    let mut use_regex = false;
    let mut query = LineInput::new(initial_query);
    let mut imouse = InputMouseState::new();
    let mut input_x0 = 11usize;
    let mut results = run_rg_search(&root, query.as_str(), &active_exts, match_case, whole_word, use_regex);
    let mut sel = 0usize;
    let mut top = 0usize;
    let mut hover: Option<(usize, usize)> = None;
    let mut btns: Vec<(usize, usize, usize, SearchBtn)> = Vec::new();
    let mut input_buf = Vec::new();
    let mut dirty = true;
    let mut pending_search: Option<Instant> = None;
    let mut screen = ScreenDiff::default();
    let mut prev_cache: Option<(PathBuf, usize, usize, Vec<(usize, String, Lang)>)> = None;

    loop {
        if let Some(when) = pending_search {
            if Instant::now() >= when {
                results = run_rg_search(&root, query.as_str(), &active_exts, match_case, whole_word, use_regex);
                sel = 0;
                top = 0;
                pending_search = None;
                dirty = true;
            }
        }
        if take_resized() {
            sz = TermSize::query(libc::STDIN_FILENO);
            screen.invalidate();
            dirty = true;
        }
        if dirty {
            btns.clear();
            let cols = sz.cols;
            let rows = sz.rows;
            let mut screen_rows: Vec<String> = Vec::with_capacity(rows);

            // Row 0: Search input (with real blinking/glowing hardware cursor!)
            let mut rb = RowBuf::new(1, cols, theme.fg, theme.bar_bg);
            rb.push(" \u{f00e} Search: ", Style::new().fg(theme.accent).bg(theme.bar_bg).bold());
            input_x0 = rb.used;
            let cnt = format!(" {} matches ", results.len());
            let max_in_w = cols.saturating_sub(input_x0 + cnt.len() + 2).max(4);
            let box_bg = theme.tab_active_bg;
            rb.push(" ", Style::new().bg(box_bg));
            input_x0 = rb.used;
            let inner_w = max_in_w.saturating_sub(2).max(4);
            query.render(
                &mut rb,
                inner_w,
                true,
                "Type text to search (in:src/, not:tests/, dir:~/other)…",
                Style::new().fg(theme.heading_fg).bg(box_bg).bold(),
                Style::new().fg(theme.dim_fg).bg(box_bg),
                Style::new().fg(theme.accent_fg).bg(theme.accent).bold(),
                Style::new().fg(theme.heading_fg).bg(theme.sel_bg).bold(),
                Style::new().fg(theme.accent).bg(box_bg),
            );
            let box_end = input_x0 + inner_w + 1;
            if rb.used < box_end {
                rb.push(&" ".repeat(box_end - rb.used), Style::new().bg(box_bg));
            }
            let cur_x = (input_x0 + query.cursor_screen_offset(inner_w)).min(cols.saturating_sub(1));
            if cols > rb.used + cnt.len() {
                rb.push(&" ".repeat(cols - rb.used - cnt.len()), Style::new().bg(theme.bar_bg));
                rb.push(&cnt, Style::new().fg(theme.dim_fg).bg(theme.bar_bg));
            }
            screen_rows.push(rb.finish(theme.bar_bg));

            // Row 1: Clickable extension pills
            let mut rb = RowBuf::new(2, cols, theme.fg, theme.bar_bg);
            rb.push(" Files: ", Style::new().fg(theme.dim_fg).bg(theme.bar_bg));
            let mut add_pill = |rb: &mut RowBuf, row_i: usize, lbl: &str, active: bool, btn: SearchBtn| {
                let x0 = rb.used;
                let text = format!(" {lbl} ");
                let hov = hover.is_some_and(|(hr, hc)| hr == row_i && hc >= x0 && hc < x0 + str_width(&text));
                let st = if active {
                    Style::new().fg(theme.accent_fg).bg(theme.pill_active_bg).bold()
                } else if hov {
                    Style::new().fg(theme.heading_fg).bg(theme.pill_hover_bg).bold()
                } else {
                    Style::new().fg(theme.fg).bg(theme.pill_bg)
                };
                rb.push(&text, st);
                let x1 = rb.used;
                btns.push((row_i, x0, x1, btn));
                rb.push(" ", Style::new().bg(theme.bar_bg));
            };
            add_pill(&mut rb, 1, "All", active_exts.is_empty(), SearchBtn::AllExts);
            for ext in &top_exts {
                add_pill(&mut rb, 1, &format!(".{ext}"), active_exts.contains(ext), SearchBtn::Ext(ext.clone()));
            }
            screen_rows.push(rb.finish(theme.bar_bg));

            // Row 2: Clickable option pills (Case, Whole word, Regex)
            let mut rb = RowBuf::new(3, cols, theme.fg, theme.bar_bg);
            rb.push(" Options: ", Style::new().fg(theme.dim_fg).bg(theme.bar_bg));
            add_pill(&mut rb, 2, "Aa Match case", match_case, SearchBtn::MatchCase);
            add_pill(&mut rb, 2, "ab Whole word", whole_word, SearchBtn::WholeWord);
            add_pill(&mut rb, 2, ".* Regex", use_regex, SearchBtn::Regex);
            screen_rows.push(rb.finish(theme.bar_bg));

            // Row 3: Separator
            let mut rb = RowBuf::new(4, cols, theme.border, theme.bg);
            rb.push(&"─".repeat(cols), Style::new().fg(theme.border).bg(theme.bg));
            screen_rows.push(rb.finish(theme.bg));

            // Split body: top preview (42%), bottom results list (58%)
            let body_h = rows.saturating_sub(5);
            let prev_h = if body_h >= 12 { body_h * 42 / 100 } else { 0 };
            let list_h = body_h.saturating_sub(if prev_h > 0 { prev_h + 1 } else { 0 });

            if sel < top {
                top = sel;
            } else if list_h > 0 && sel >= top + list_h {
                top = sel + 1 - list_h;
            }

            // Preview area (cached so moving cursor / hovering does zero disk I/O)
            if prev_h > 0 {
                let hit = results.get(sel);
                let prev_lines: Vec<(usize, String, Lang)> = if let Some(h) = hit {
                    let p = &h.abs_path;
                    let start = h.line.saturating_sub(prev_h / 2 + 1);
                    let cache_hit = prev_cache
                        .as_ref()
                        .is_some_and(|(cp, cs, ch, _)| cp == p && *cs == start && *ch == prev_h);
                    if !cache_hit {
                        let lang = Lang::from_path(p);
                        let lines: Vec<(usize, String, Lang)> = fs::read_to_string(p)
                            .unwrap_or_default()
                            .lines()
                            .enumerate()
                            .skip(start)
                            .take(prev_h)
                            .map(|(i, l)| (i + 1, l.to_string(), lang))
                            .collect();
                        prev_cache = Some((p.clone(), start, prev_h, lines));
                    }
                    prev_cache.as_ref().map(|c| c.3.clone()).unwrap_or_default()
                } else {
                    Vec::new()
                };
                for i in 0..prev_h {
                    let mut rb = RowBuf::new(5 + i, cols, theme.fg, theme.bg);
                    if let Some((ln, line, lang)) = prev_lines.get(i) {
                        let is_hl = hit.is_some_and(|h| h.line == *ln);
                        let bg = if is_hl { theme.find_bg } else { theme.bg };
                        rb.push(
                            &format!(" {:>4} │ ", ln),
                            Style::new().fg(if is_hl { theme.heading_fg } else { theme.gutter_fg }).bg(bg),
                        );
                        for sp in highlight_line(line, *lang, &theme) {
                            rb.push(&sp.text, sp.style.bg(bg));
                        }
                        screen_rows.push(rb.finish(bg));
                    } else {
                        screen_rows.push(rb.finish(theme.bg));
                    }
                }
                let mut rb = RowBuf::new(5 + prev_h, cols, theme.border, theme.bg);
                rb.push(&"─".repeat(cols), Style::new().fg(theme.border).bg(theme.bg));
                screen_rows.push(rb.finish(theme.bg));
            }

            // Results list
            let list_start_row = 4 + if prev_h > 0 { prev_h + 1 } else { 0 };
            for i in 0..list_h {
                let srow = list_start_row + i;
                let idx = top + i;
                let is_sel = idx == sel;
                let is_hov = hover.is_some_and(|(r, _)| r == srow);
                let bg = if is_sel {
                    theme.row_sel_bg
                } else if is_hov {
                    theme.hover_bg
                } else {
                    theme.bg
                };
                let mut rb = RowBuf::new(srow + 1, cols, theme.fg, bg);
                if let Some(h) = results.get(idx) {
                    rb.push(if is_sel { "▌ " } else { "  " }, Style::new().fg(theme.accent).bg(bg));
                    let loc = format!("{}:{}", h.file, h.line);
                    rb.push(&truncate(&loc, cols / 2), Style::new().fg(theme.accent).bg(bg).bold());
                    rb.push("  ", Style::new().bg(bg));
                    let rem = cols.saturating_sub(rb.used + 1);
                    rb.push(&truncate(&h.text, rem), Style::new().fg(theme.fg).bg(bg));
                }
                screen_rows.push(rb.finish(bg));
            }

            if rows >= 5 {
                let mut rb = RowBuf::new(rows, cols, theme.dim_fg, theme.bar_bg);
                rb.push(
                    " Click or ←/→ to edit query · click pills to filter · Enter/click match to jump · Esc",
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

        let poll_ms = if let Some(when) = pending_search {
            when.saturating_duration_since(Instant::now())
                .as_millis()
                .clamp(10, 100) as i32
        } else {
            1000
        };
        let Some(evs) = read_event_batch(&mut input_buf, poll_ms) else {
            break;
        };
        let list_start_row = {
            let body_h = sz.rows.saturating_sub(5);
            let prev_h = if body_h >= 12 { body_h * 42 / 100 } else { 0 };
            4 + if prev_h > 0 { prev_h + 1 } else { 0 }
        };
        for ev in evs {
            if let Event::Mouse { kind: MouseKind::Move, row, col, .. } = ev {
                let prev = hover;
                hover = Some((row, col));
                if prev.map(|(r, _)| r) != Some(row) || row == 1 || row == 2 {
                    dirty = true;
                }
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
                Event::Mouse { kind, col, row, mods } => {
                    hover = Some((row, col));
                    match kind {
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
                            if !results.is_empty() {
                                sel = (sel + 3).min(results.len() - 1);
                            }
                        }
                        MouseKind::Down(MouseBtn::Left) => {
                            if row == 0 {
                                imouse.down(&mut query, col.saturating_sub(input_x0), mods.shift);
                                continue;
                            }
                            if let Some((_, _, _, b)) = btns
                                .iter()
                                .find(|(r, x0, x1, _)| *r == row && col >= *x0 && col < *x1)
                                .cloned()
                            {
                                match b {
                                    SearchBtn::AllExts => active_exts.clear(),
                                    SearchBtn::Ext(e) => {
                                        if !active_exts.remove(&e) {
                                            active_exts.insert(e);
                                        }
                                    }
                                    SearchBtn::MatchCase => match_case = !match_case,
                                    SearchBtn::WholeWord => whole_word = !whole_word,
                                    SearchBtn::Regex => use_regex = !use_regex,
                                }
                                results = run_rg_search(&root, query.as_str(), &active_exts, match_case, whole_word, use_regex);
                                sel = 0;
                                top = 0;
                                continue;
                            }
                            if row >= list_start_row && row + 1 < sz.rows {
                                let idx = top + (row - list_start_row);
                                if let Some(h) = results.get(idx).cloned() {
                                    drop(term);
                                    open_file_from_modal(&root, &h.abs_path, Some(h.line), Some(h.col), None);
                                    return Ok(());
                                }
                            }
                        }
                        _ => {}
                    }
                }
                Event::Key(k, mods) => match k {
                    Key::Esc => return Ok(()),
                    Key::Char('c') if mods.ctrl => return Ok(()),
                    Key::Down => {
                        if !results.is_empty() {
                            sel = (sel + 1).min(results.len() - 1);
                        }
                    }
                    Key::Up => sel = sel.saturating_sub(1),
                    Key::Enter => {
                        if let Some(h) = results.get(sel).cloned() {
                            drop(term);
                            open_file_from_modal(&root, &h.abs_path, Some(h.line), Some(h.col), None);
                            return Ok(());
                        }
                    }
                    _ => {
                        let (handled, changed) = query.handle_key(k, mods);
                        if !handled {
                            dirty = false;
                        } else if changed {
                            pending_search = Some(Instant::now() + Duration::from_millis(70));
                        }
                    }
                },
                Event::Paste(p) => {
                    if query.insert_str(&p) {
                        pending_search = Some(Instant::now() + Duration::from_millis(40));
                    }
                }
            }
        }
    }
    Ok(())
}

