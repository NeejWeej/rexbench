//! Unified floating modals (all sharing Rexbench's live light/dark theme and mouse-first UI):
//! - Quick Open & Command Palette (`_palette`)
//! - Project Text Search with clickable extension/case/word/regex pills + `in:`/`not:` (`_search`)
//! - Built-in Git staging, diffing & committing + optional `lazygit` launch (`_git`)
//! - File History diff & restore (`_history`)
//! - Visual Help cheat sheet (`_help`)

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use similar::ChangeTag;

use crate::fuzzy::{fuzzy_match, list_project_files, parse_query};
use crate::git::{
    GitKind, GitRefItem, GitStatus, diff_stat, diff_strings, file_diff, list_compare_refs,
    run_git_status_msg,
};
use crate::history::{list_snapshots, restore_snapshot};
use crate::ipc::{IpcMsg, pane_socket, send_msg};
use crate::syntax::{Lang, highlight_line};
use crate::term::{
    Event, Key, MouseBtn, MouseKind, RawTerminal, TermSize, drain_stdin, parse_events, take_resized,
};
use crate::theme::{LineInput, Rgb, RowBuf, ScreenDiff, Style, Theme, icon_for, str_width, truncate};

struct InputMouseState {
    dragging: bool,
    last_click: (usize, Instant, u8),
}

impl InputMouseState {
    fn new() -> Self {
        Self {
            dragging: false,
            last_click: (usize::MAX, Instant::now() - Duration::from_secs(10), 0),
        }
    }

    fn down(&mut self, inp: &mut LineInput, rel_col: usize, shift: bool) {
        let now = Instant::now();
        let clicks = if self.last_click.0 == rel_col
            && now.duration_since(self.last_click.1) < Duration::from_millis(450)
        {
            (self.last_click.2 % 3) + 1
        } else {
            1
        };
        self.last_click = (rel_col, now, clicks);
        match clicks {
            1 => {
                inp.click(rel_col, shift);
                self.dragging = true;
            }
            2 => {
                inp.select_word_at(rel_col);
                self.dragging = false;
            }
            _ => {
                inp.select_all();
                self.dragging = false;
            }
        }
    }

    fn drag(&mut self, inp: &mut LineInput, rel_col: usize) -> bool {
        if self.dragging {
            inp.drag(rel_col);
            true
        } else {
            false
        }
    }

    fn up(&mut self) {
        self.dragging = false;
    }
}

fn spawn_self(root: &Path, args: &[&str]) {
    let bin = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "rexbench".into());
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .env("REXBENCH_ROOT", root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Ok(origin) = std::env::var("REXBENCH_ORIGIN") {
        if !origin.is_empty() {
            cmd.env("REX_BLOCK", origin);
        }
    }
    let _ = cmd.spawn();
}

fn read_event_batch(buf: &mut Vec<u8>, timeout_ms: i32) -> Option<Vec<Event>> {
    let mut pfd = libc::pollfd {
        fd: libc::STDIN_FILENO,
        events: libc::POLLIN,
        revents: 0,
    };
    let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
    if rc <= 0 {
        return Some(Vec::new());
    }
    if (pfd.revents & (libc::POLLHUP | libc::POLLERR)) != 0 {
        return None;
    }
    match drain_stdin(buf) {
        Ok(true) => Some(parse_events(buf)),
        _ => None,
    }
}

fn git_kind_color(k: GitKind, t: &Theme) -> Rgb {
    match k {
        GitKind::Added => t.git_added,
        GitKind::Modified | GitKind::Renamed | GitKind::DirtyDir => t.git_modified,
        GitKind::Untracked => t.git_untracked,
        GitKind::Deleted => t.git_deleted,
        GitKind::Conflict => t.git_conflict,
        GitKind::Ignored => t.git_ignored,
    }
}

// ---------------------------------------------------------------------------
// 1. Quick Open & Command Palette
// ---------------------------------------------------------------------------

const PALETTE_CMDS: &[(&str, &str)] = &[
    ("> Search text in all files", "grep"),
    ("> Git changes & commit", "git"),
    ("> Compare against any branch or commit (GitLens)", "compare"),
    ("> File history (earlier versions)", "history"),
    ("> Side-by-side editor split", "split"),
    ("> New terminal pane", "term"),
    ("> Bring back closed panes", "fix"),
    ("> Help & shortcuts", "help"),
];

pub fn run_palette(root: PathBuf) -> std::io::Result<()> {
    let term = RawTerminal::enter(true, false)?;
    let mut theme = Theme::from_terminal(None, None, None);
    let (mut tbg, mut tfg) = (None, None);
    let mut sz = TermSize::query(libc::STDIN_FILENO);

    let files = list_project_files(&root);
    let git_status = GitStatus::load(&root, false);
    let mut query = LineInput::default();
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
        score: i32,
        positions: Vec<usize>,
    }

    let filter_items = |q: &str| -> Vec<Item> {
        let (ql, _, _) = parse_query(q);
        let raw_trimmed = q.trim();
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
                "Type a file name, ~/path, file:42, or > command…",
                Style::new().fg(theme.heading_fg).bg(theme.bar_bg).bold(),
                Style::new().fg(theme.dim_fg).bg(theme.bar_bg),
                Style::new().fg(theme.accent_fg).bg(theme.accent).bold(),
                Style::new().fg(theme.heading_fg).bg(theme.sel_bg).bold(),
                Style::new().fg(theme.accent).bg(theme.bar_bg),
            );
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
            let (_, target_line, _) = parse_query(query.as_str());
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

            let diff = screen.diff(cols, screen_rows);
            if !diff.is_empty() {
                let _ = term.write_all(&diff);
            }
            dirty = false;
        }

        let Some(evs) = read_event_batch(&mut input_buf, 100) else {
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
                            if row == 0 {
                                imouse.down(&mut query, col.saturating_sub(input_x0), mods.shift);
                            } else if row >= 2 && row + 1 < sz.rows {
                                let idx = top + (row - 2);
                                if let Some(it) = items.get(idx).cloned() {
                                    if it.is_dir {
                                        query = LineInput::new(it.label);
                                        items = filter_items(query.as_str());
                                        sel = 0;
                                        top = 0;
                                    } else {
                                        drop(term);
                                        if it.is_cmd {
                                            spawn_self(&root, &[it.cmd_arg]);
                                        } else {
                                            let (_, line, col) = parse_query(query.as_str());
                                            let target = it.full_path.unwrap_or_else(|| root.join(&it.label));
                                            let mut spec = target.display().to_string();
                                            if let Some(l) = line {
                                                spec.push_str(&format!(":{l}"));
                                                if let Some(c) = col {
                                                    spec.push_str(&format!(":{c}"));
                                                }
                                            }
                                            spawn_self(&root, &["open", &spec]);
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
                            if it.is_dir {
                                query = LineInput::new(it.label);
                                items = filter_items(query.as_str());
                                sel = 0;
                                top = 0;
                            } else {
                                drop(term);
                                if it.is_cmd {
                                    spawn_self(&root, &[it.cmd_arg]);
                                } else {
                                    let (_, line, col) = parse_query(query.as_str());
                                    let target = it.full_path.unwrap_or_else(|| root.join(&it.label));
                                    let mut spec = target.display().to_string();
                                    if let Some(l) = line {
                                        spec.push_str(&format!(":{l}"));
                                        if let Some(c) = col {
                                            spec.push_str(&format!(":{c}"));
                                        }
                                    }
                                    spawn_self(&root, &["open", &spec]);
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

// ---------------------------------------------------------------------------
// 2. Project Text Search (rg + clickable extension/case/word/regex pills + in:/not:)
// ---------------------------------------------------------------------------

fn expand_path_arg(root: &Path, raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/") {
        if let Ok(h) = std::env::var("HOME") {
            return PathBuf::from(h).join(rest);
        }
    } else if raw == "~" {
        if let Ok(h) = std::env::var("HOME") {
            return PathBuf::from(h);
        }
    }
    let p = PathBuf::from(raw);
    if p.is_absolute() { p } else { root.join(p) }
}

#[derive(Debug, Clone)]
struct SearchHit {
    file: String,
    abs_path: PathBuf,
    line: usize,
    col: usize,
    text: String,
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

fn run_rg_search(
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

            // Row 0: Search input
            let mut rb = RowBuf::new(1, cols, theme.fg, theme.bar_bg);
            rb.push(" \u{f00e} Search: ", Style::new().fg(theme.accent).bg(theme.bar_bg).bold());
            input_x0 = rb.used;
            let cnt = format!("{} matches ", results.len());
            let max_in_w = cols.saturating_sub(input_x0 + cnt.len() + 1).max(4);
            query.render(
                &mut rb,
                max_in_w,
                true,
                "Type text to search (add in:src/, not:tests/, or dir:~/other)…",
                Style::new().fg(theme.heading_fg).bg(theme.bar_bg).bold(),
                Style::new().fg(theme.dim_fg).bg(theme.bar_bg),
                Style::new().fg(theme.accent_fg).bg(theme.accent).bold(),
                Style::new().fg(theme.heading_fg).bg(theme.sel_bg).bold(),
                Style::new().fg(theme.accent).bg(theme.bar_bg),
            );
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

            let diff = screen.diff(cols, screen_rows);
            if !diff.is_empty() {
                let _ = term.write_all(&diff);
            }
            dirty = false;
        }

        let Some(evs) = read_event_batch(&mut input_buf, 50) else {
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
                                    let spec = format!("{}:{}:{}", h.abs_path.display(), h.line, h.col);
                                    drop(term);
                                    spawn_self(&root, &["open", &spec]);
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
                            let spec = format!("{}:{}:{}", h.abs_path.display(), h.line, h.col);
                            drop(term);
                            spawn_self(&root, &["open", &spec]);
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

// ---------------------------------------------------------------------------
// 3. Built-in Git Stage / Diff / Commit Modal (+ optional lazygit button)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct GitEntry {
    path: String,
    xy: String,
    kind: GitKind,
    staged: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GitBtn {
    StageToggle,
    StageAll,
    Discard,
    OpenFile,
    CommitBox,
    DoCommit,
    BranchMode,
    Lazygit,
}

fn has_lazygit() -> bool {
    Command::new("sh")
        .args(["-c", "command -v lazygit >/dev/null 2>&1"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn load_git_entries(st: &GitStatus) -> Vec<GitEntry> {
    let mut out = Vec::new();
    for (p, (k, xy)) in &st.files {
        if *k == GitKind::Ignored {
            continue;
        }
        let b = xy.as_bytes();
        let staged = b.first().is_some_and(|&c| c != b' ' && c != b'?');
        out.push(GitEntry {
            path: p.clone(),
            xy: xy.clone(),
            kind: *k,
            staged,
        });
    }
    out.sort_by(|a, b| b.staged.cmp(&a.staged).then_with(|| a.path.cmp(&b.path)));
    out
}

pub fn run_git_modal(root: PathBuf) -> std::io::Result<()> {
    let term = RawTerminal::enter(true, false)?;
    let mut theme = Theme::from_terminal(None, None, None);
    let (mut tbg, mut tfg) = (None, None);
    let mut sz = TermSize::query(libc::STDIN_FILENO);

    let lazygit_ok = has_lazygit();
    let mut compare_ref: Option<String> = None;
    let mut picking_ref = false;
    let mut ref_query = String::new();
    let mut all_refs: Vec<GitRefItem> = Vec::new();
    let mut ref_sel = 0usize;
    let mut status = GitStatus::load_against(&root, compare_ref.as_deref(), false);
    let mut entries = load_git_entries(&status);
    let mut sel = 0usize;
    let mut top = 0usize;
    let mut diff_scroll = 0usize;
    let mut commit_msg = LineInput::default();
    let mut cmouse = InputMouseState::new();
    let mut commit_x0 = 10usize;
    let mut typing_commit = false;
    let mut confirm_discard = false;
    let mut notice: Option<(String, Instant)> = None;
    let mut hover: Option<(usize, usize)> = None;
    let mut btns: Vec<(usize, usize, usize, GitBtn)> = Vec::new();
    let mut input_buf = Vec::new();

    let refresh_diff = |entries: &[GitEntry], sel: usize, status: &GitStatus, compare_ref: Option<&str>| -> Vec<String> {
        let Some(e) = entries.get(sel) else {
            return vec!["Working tree clean — nothing to diff.".into()];
        };
        let mb = compare_ref.or(status.merge_base.as_deref());
        let raw = file_diff(&root, &e.path, mb, e.staged && compare_ref.is_none());
        if raw.is_empty() {
            let raw2 = file_diff(&root, &e.path, mb, false);
            if raw2.is_empty() {
                vec!["(No diff available)".into()]
            } else {
                raw2.lines().map(String::from).collect()
            }
        } else {
            raw.lines().map(String::from).collect()
        }
    };

    let mut diff_lines = refresh_diff(&entries, sel, &status, compare_ref.as_deref());
    let mut dirty = true;

    loop {
        if take_resized() {
            sz = TermSize::query(libc::STDIN_FILENO);
            dirty = true;
        }
        if dirty {
            btns.clear();
            let cols = sz.cols;
            let rows = sz.rows;
            let mut frame = String::with_capacity(cols * rows * 6);
            let list_w = (cols * 34 / 100).clamp(24, 46).min(cols);
            let body_h = rows.saturating_sub(4);

            // Inline Branch / Commit Picker view (GitLens-style compare!)
            if picking_ref {
                let ql = ref_query.to_ascii_lowercase();
                let filtered: Vec<&GitRefItem> = all_refs
                    .iter()
                    .filter(|r| {
                        ql.is_empty()
                            || r.git_ref.to_ascii_lowercase().contains(&ql)
                            || r.label.to_ascii_lowercase().contains(&ql)
                            || r.subject.to_ascii_lowercase().contains(&ql)
                            || r.author.to_ascii_lowercase().contains(&ql)
                    })
                    .collect();
                if ref_sel >= filtered.len() {
                    ref_sel = filtered.len().saturating_sub(1);
                }

                let mut rb = RowBuf::new(1, cols, theme.fg, theme.bar_bg);
                rb.push(" \u{e725} Compare working tree vs: ", Style::new().fg(theme.accent).bg(theme.bar_bg).bold());
                if ref_query.is_empty() {
                    rb.push("▏", Style::new().fg(theme.accent).bg(theme.bar_bg));
                    rb.push("Type branch name, commit SHA, or message…", Style::new().fg(theme.dim_fg).bg(theme.bar_bg));
                } else {
                    rb.push(&ref_query, Style::new().fg(theme.heading_fg).bg(theme.bar_bg).bold());
                    rb.push("▏", Style::new().fg(theme.accent).bg(theme.bar_bg));
                }
                frame.push_str(&rb.finish(theme.bar_bg));

                let mut rb = RowBuf::new(2, cols, theme.border, theme.bg);
                rb.push(&"─".repeat(cols), Style::new().fg(theme.border).bg(theme.bg));
                frame.push_str(&rb.finish(theme.bg));

                let p_list_w = (cols * 58 / 100).clamp(32, 80).min(cols);
                let stat_lines = filtered
                    .get(ref_sel)
                    .map(|r| diff_stat(&root, &r.git_ref))
                    .unwrap_or_default();
                let p_body_h = rows.saturating_sub(3);
                let p_top = ref_sel.saturating_sub(p_body_h / 2);

                for i in 0..p_body_h {
                    let srow = i + 2;
                    let idx = p_top + i;
                    let is_sel = idx == ref_sel;
                    let lbg = if is_sel { theme.row_sel_bg } else { theme.bg };
                    let mut rb = RowBuf::new(srow + 1, cols, theme.fg, theme.bg);
                    if let Some(r) = filtered.get(idx) {
                        rb.push(if is_sel { "▎ " } else { "  " }, Style::new().fg(theme.accent).bg(lbg));
                        let (icon, ic) = match r.kind {
                            "head" => ("● ", theme.saved_fg),
                            "branch" => ("\u{e725} ", theme.accent),
                            _ => ("○ ", theme.unsaved_fg),
                        };
                        rb.push(icon, Style::new().fg(ic).bg(lbg));
                        rb.push(&truncate(&r.label, 18), Style::new().fg(ic).bg(lbg).bold());
                        rb.push("  ", Style::new().bg(lbg));
                        let rem = p_list_w.saturating_sub(rb.used + 1);
                        let desc = if r.when.is_empty() {
                            r.subject.clone()
                        } else {
                            format!("{} · {}", r.subject, r.when)
                        };
                        rb.push(&truncate(&desc, rem), Style::new().fg(if is_sel { theme.heading_fg } else { theme.muted_fg }).bg(lbg));
                    }
                    if rb.used < p_list_w {
                        rb.push(&" ".repeat(p_list_w - rb.used), Style::new().bg(lbg));
                    }
                    if cols > p_list_w + 1 {
                        rb.push("│", Style::new().fg(theme.border).bg(theme.bg));
                        if let Some(sl) = stat_lines.get(i) {
                            let rem = cols.saturating_sub(rb.used + 2);
                            rb.push(" ", Style::new().bg(theme.bg));
                            rb.push(
                                &truncate(sl, rem),
                                Style::new().fg(if i == 0 { theme.heading_fg } else { theme.fg }).bg(theme.bg),
                            );
                        }
                    }
                    frame.push_str(&rb.finish(theme.bg));
                }

                if rows >= 3 {
                    let mut rb = RowBuf::new(rows, cols, theme.dim_fg, theme.bar_bg);
                    rb.push(" Enter or click a branch/commit to compare · Esc back", Style::new().fg(theme.dim_fg).bg(theme.bar_bg));
                    frame.push_str(&rb.finish(theme.bar_bg));
                }
                let _ = term.write_all(&frame);
                dirty = false;
            } else {

            // Row 0: Header + action pills
            let mut rb = RowBuf::new(1, cols, theme.fg, theme.bar_bg);
            rb.push(
                &format!(" \u{e725} {} ", status.branch),
                Style::new().fg(theme.heading_fg).bg(theme.bar_bg).bold(),
            );

            let mut add_btn = |rb: &mut RowBuf, row_i: usize, lbl: &str, active: bool, warn: bool, b: GitBtn| {
                let x0 = rb.used;
                let txt = format!(" {lbl} ");
                let hov = hover.is_some_and(|(hr, hc)| hr == row_i && hc >= x0 && hc < x0 + str_width(&txt));
                let st = if active {
                    Style::new().fg(theme.accent_fg).bg(theme.pill_active_bg).bold()
                } else if warn {
                    Style::new().fg(theme.accent_fg).bg(theme.err_fg).bold()
                } else if hov {
                    Style::new().fg(theme.heading_fg).bg(theme.pill_hover_bg).bold()
                } else {
                    Style::new().fg(theme.fg).bg(theme.pill_bg)
                };
                rb.push(&txt, st);
                let x1 = rb.used;
                btns.push((row_i, x0, x1, b));
                rb.push(" ", Style::new().bg(theme.bar_bg));
            };

            if let Some(e) = entries.get(sel) {
                add_btn(&mut rb, 0, if e.staged { "Unstage" } else { "Stage" }, false, false, GitBtn::StageToggle);
                add_btn(&mut rb, 0, "Stage all", false, false, GitBtn::StageAll);
                add_btn(
                    &mut rb,
                    0,
                    if confirm_discard { "Confirm discard!" } else { "Discard" },
                    false,
                    confirm_discard,
                    GitBtn::Discard,
                );
                add_btn(&mut rb, 0, "Open", false, false, GitBtn::OpenFile);
            }
            let cmp_lbl = match &compare_ref {
                Some(r) => format!("vs {} ▾", truncate(r, 12)),
                None => "Compare… ▾".to_string(),
            };
            add_btn(&mut rb, 0, &cmp_lbl, compare_ref.is_some(), false, GitBtn::BranchMode);
            if lazygit_ok {
                add_btn(&mut rb, 0, "lazygit ↗", false, false, GitBtn::Lazygit);
            }
            frame.push_str(&rb.finish(theme.bar_bg));

            // Row 1: Separator
            let mut rb = RowBuf::new(2, cols, theme.border, theme.bg);
            rb.push(&"─".repeat(cols), Style::new().fg(theme.border).bg(theme.bg));
            frame.push_str(&rb.finish(theme.bg));

            if sel < top {
                top = sel;
            } else if body_h > 0 && sel >= top + body_h {
                top = sel + 1 - body_h;
            }

            for i in 0..body_h {
                let srow = i + 2;
                let idx = top + i;
                let is_sel = idx == sel;
                let is_hov = hover.is_some_and(|(r, c)| r == srow && c < list_w);
                let lbg = if is_sel {
                    theme.row_sel_bg
                } else if is_hov {
                    theme.hover_bg
                } else {
                    theme.bg
                };
                let mut rb = RowBuf::new(srow + 1, cols, theme.fg, theme.bg);

                if let Some(e) = entries.get(idx) {
                    rb.push(if is_sel { "▌" } else { " " }, Style::new().fg(theme.accent).bg(lbg));
                    let mark = if e.staged { "● " } else { "○ " };
                    rb.push(
                        mark,
                        Style::new()
                            .fg(if e.staged { theme.git_added } else { theme.dim_fg })
                            .bg(lbg),
                    );
                    let fg = git_kind_color(e.kind, &theme);
                    rb.push(&format!("{} ", e.xy.trim()), Style::new().fg(fg).bg(lbg).bold());
                    let avail = list_w.saturating_sub(rb.used + 1);
                    rb.push(&truncate(&e.path, avail), Style::new().fg(fg).bg(lbg));
                } else if i == 1 && entries.is_empty() {
                    rb.push("  ✓ Working tree clean", Style::new().fg(theme.saved_fg).bg(theme.bg));
                }
                if rb.used < list_w {
                    rb.push(&" ".repeat(list_w - rb.used), Style::new().bg(lbg));
                }

                // Diff pane on the right
                rb.push("│", Style::new().fg(theme.border).bg(theme.bg));
                if let Some(dl) = diff_lines.get(diff_scroll + i) {
                    let spans = highlight_line(dl, Lang::Diff, &theme);
                    let dbg = spans.first().and_then(|s| s.style.bg).unwrap_or(theme.bg);
                    rb.push(" ", Style::new().bg(dbg));
                    for sp in spans {
                        rb.push(&sp.text, sp.style);
                    }
                    frame.push_str(&rb.finish(dbg));
                } else {
                    frame.push_str(&rb.finish(theme.bg));
                }
            }

            // Bottom commit bar
            if rows >= 4 {
                let mut rb = RowBuf::new(rows - 1, cols, theme.border, theme.bg);
                rb.push(&"─".repeat(cols), Style::new().fg(theme.border).bg(theme.bg));
                frame.push_str(&rb.finish(theme.bg));

                let mut rb = RowBuf::new(rows, cols, theme.fg, theme.bar_bg);
                let box_x0 = 1usize;
                rb.push(" Commit: ", Style::new().fg(theme.accent).bg(theme.bar_bg).bold());
                let msg_bg = if typing_commit { theme.tab_active_bg } else { theme.pill_bg };
                let box_w = cols.saturating_sub(26).max(16);
                let cstart = rb.used;
                rb.push(" ", Style::new().bg(msg_bg));
                commit_x0 = rb.used;
                let inner_w = box_w.saturating_sub(2).max(4);
                commit_msg.render(
                    &mut rb,
                    inner_w,
                    typing_commit,
                    "Click here (or press c) to write a commit message…",
                    Style::new().fg(theme.heading_fg).bg(msg_bg),
                    Style::new().fg(theme.dim_fg).bg(msg_bg),
                    Style::new().fg(theme.accent_fg).bg(theme.accent).bold(),
                    Style::new().fg(theme.heading_fg).bg(theme.sel_bg),
                    Style::new().fg(theme.accent).bg(msg_bg),
                );
                let cend = cstart + box_w;
                if rb.used < cend {
                    rb.push(&" ".repeat(cend - rb.used), Style::new().bg(msg_bg));
                }
                let box_x1 = rb.used;
                rb.push(" ", Style::new().bg(theme.bar_bg));
                add_btn(&mut rb, rows - 1, "Commit", !commit_msg.as_str().trim().is_empty(), false, GitBtn::DoCommit);
                btns.push((rows - 1, box_x0, box_x1, GitBtn::CommitBox));

                if let Some((ref m, exp)) = notice {
                    if Instant::now() < exp && cols > rb.used + 4 {
                        rb.push(&truncate(m, cols - rb.used - 1), Style::new().fg(theme.saved_fg).bg(theme.bar_bg));
                    }
                }
                frame.push_str(&rb.finish(theme.bar_bg));
            }

            let _ = term.write_all(&frame);
            dirty = false;
            }
        }

        let Some(evs) = read_event_batch(&mut input_buf, 100) else {
            break;
        };
        let list_w = (sz.cols * 34 / 100).clamp(24, 46).min(sz.cols);

        for ev in evs {
            if let Event::Mouse { kind: MouseKind::Move, row, col, .. } = ev {
                let prev = hover;
                hover = Some((row, col));
                if prev.map(|(r, _)| r) != Some(row) || row == 0 {
                    dirty = true;
                }
                continue;
            }
            dirty = true;

            // Handle events when inline Branch/Commit Picker is open
            if picking_ref {
                let ql = ref_query.to_ascii_lowercase();
                let filtered: Vec<GitRefItem> = all_refs
                    .iter()
                    .filter(|r| {
                        ql.is_empty()
                            || r.git_ref.to_ascii_lowercase().contains(&ql)
                            || r.label.to_ascii_lowercase().contains(&ql)
                            || r.subject.to_ascii_lowercase().contains(&ql)
                            || r.author.to_ascii_lowercase().contains(&ql)
                    })
                    .cloned()
                    .collect();
                let p_body_h = sz.rows.saturating_sub(3);
                let p_top = ref_sel.saturating_sub(p_body_h / 2);
                match ev {
                    Event::Key(Key::Esc, _) => picking_ref = false,
                    Event::Key(Key::Down, _) => {
                        if !filtered.is_empty() {
                            ref_sel = (ref_sel + 1).min(filtered.len() - 1);
                        }
                    }
                    Event::Key(Key::Up, _) => ref_sel = ref_sel.saturating_sub(1),
                    Event::Key(Key::Backspace, _) => {
                        ref_query.pop();
                        ref_sel = 0;
                    }
                    Event::Key(Key::Enter, _) => {
                        if let Some(chosen) = filtered.get(ref_sel) {
                            compare_ref = if chosen.git_ref == "HEAD" { None } else { Some(chosen.git_ref.clone()) };
                            picking_ref = false;
                            status = GitStatus::load_against(&root, compare_ref.as_deref(), false);
                            entries = load_git_entries(&status);
                            sel = 0;
                            diff_scroll = 0;
                            diff_lines = refresh_diff(&entries, sel, &status, compare_ref.as_deref());
                        }
                    }
                    Event::Key(Key::Char(ch), mods) if !mods.ctrl && !mods.cmd && !mods.alt => {
                        ref_query.push(ch);
                        ref_sel = 0;
                    }
                    Event::Mouse { kind: MouseKind::ScrollUp, .. } => ref_sel = ref_sel.saturating_sub(2),
                    Event::Mouse { kind: MouseKind::ScrollDown, .. } => {
                        if !filtered.is_empty() {
                            ref_sel = (ref_sel + 2).min(filtered.len() - 1);
                        }
                    }
                    Event::Mouse { kind: MouseKind::Down(MouseBtn::Left), row, .. } => {
                        if row >= 2 && row + 1 < sz.rows {
                            let idx = p_top + (row - 2);
                            if let Some(chosen) = filtered.get(idx) {
                                compare_ref = if chosen.git_ref == "HEAD" { None } else { Some(chosen.git_ref.clone()) };
                                picking_ref = false;
                                status = GitStatus::load_against(&root, compare_ref.as_deref(), false);
                                entries = load_git_entries(&status);
                                sel = 0;
                                diff_scroll = 0;
                                diff_lines = refresh_diff(&entries, sel, &status, compare_ref.as_deref());
                            }
                        }
                    }
                    _ => {}
                }
                continue;
            }

            match ev {
                Event::ThemeColor { is_bg, rgb } => {
                    let prev = (tbg, tfg);
                    if is_bg { tbg = Some(rgb); } else { tfg = Some(rgb); }
                    if (tbg, tfg) == prev {
                        dirty = false;
                    } else {
                        theme = Theme::from_terminal(tbg, tfg, None);
                    }
                }
                Event::ColorScheme { light } => {
                    tbg = None;
                    tfg = None;
                    theme = Theme::from_terminal(None, None, Some(light));
                    term.query_theme();
                }
                Event::Mouse { kind, col, row, mods } => {
                    hover = Some((row, col));
                    match kind {
                        MouseKind::Up(_) => {
                            cmouse.up();
                            dirty = false;
                        }
                        MouseKind::Drag(MouseBtn::Left) if typing_commit => {
                            if !cmouse.drag(&mut commit_msg, col.saturating_sub(commit_x0)) {
                                dirty = false;
                            }
                        }
                        MouseKind::ScrollUp => {
                            if col >= list_w {
                                diff_scroll = diff_scroll.saturating_sub(3);
                            } else {
                                sel = sel.saturating_sub(1);
                                diff_scroll = 0;
                                diff_lines = refresh_diff(&entries, sel, &status, compare_ref.as_deref());
                            }
                        }
                        MouseKind::ScrollDown => {
                            if col >= list_w {
                                diff_scroll = (diff_scroll + 3).min(diff_lines.len().saturating_sub(1));
                            } else if !entries.is_empty() {
                                sel = (sel + 1).min(entries.len() - 1);
                                diff_scroll = 0;
                                diff_lines = refresh_diff(&entries, sel, &status, compare_ref.as_deref());
                            }
                        }
                        MouseKind::Down(MouseBtn::Left) => {
                            if let Some((_, _, _, b)) = btns
                                .iter()
                                .find(|(r, x0, x1, _)| *r == row && col >= *x0 && col < *x1)
                                .cloned()
                            {
                                match b {
                                    GitBtn::CommitBox => {
                                        typing_commit = true;
                                        cmouse.down(&mut commit_msg, col.saturating_sub(commit_x0), mods.shift);
                                    }
                                    GitBtn::Lazygit => {
                                        drop(term);
                                        let _ = Command::new("lazygit").current_dir(&root).status();
                                        return Ok(());
                                    }
                                    GitBtn::BranchMode => {
                                        all_refs = list_compare_refs(&root);
                                        ref_query.clear();
                                        ref_sel = 0;
                                        picking_ref = true;
                                    }
                                    GitBtn::OpenFile => {
                                        if let Some(e) = entries.get(sel) {
                                            let p = root.join(&e.path).display().to_string();
                                            drop(term);
                                            spawn_self(&root, &["open", &p]);
                                            return Ok(());
                                        }
                                    }
                                    GitBtn::StageToggle => {
                                        confirm_discard = false;
                                        if let Some(e) = entries.get(sel) {
                                            let res = if e.staged {
                                                run_git_status_msg(&root, &["reset", "HEAD", "--", &e.path])
                                            } else {
                                                run_git_status_msg(&root, &["add", "--", &e.path])
                                            };
                                            notice = Some((
                                                res.err().unwrap_or_else(|| if e.staged { "Unstaged".into() } else { "Staged".into() }),
                                                Instant::now() + Duration::from_secs(3),
                                            ));
                                            status = GitStatus::load_against(&root, compare_ref.as_deref(), false);
                                            entries = load_git_entries(&status);
                                            sel = sel.min(entries.len().saturating_sub(1));
                                            diff_lines = refresh_diff(&entries, sel, &status, compare_ref.as_deref());
                                        }
                                    }
                                    GitBtn::StageAll => {
                                        let res = run_git_status_msg(&root, &["add", "-A"]);
                                        notice = Some((
                                            res.err().unwrap_or_else(|| "Staged all changes".into()),
                                            Instant::now() + Duration::from_secs(3),
                                        ));
                                        status = GitStatus::load_against(&root, compare_ref.as_deref(), false);
                                        entries = load_git_entries(&status);
                                        diff_lines = refresh_diff(&entries, sel, &status, compare_ref.as_deref());
                                    }
                                    GitBtn::Discard => {
                                        if let Some(e) = entries.get(sel) {
                                            if !confirm_discard {
                                                confirm_discard = true;
                                            } else {
                                                confirm_discard = false;
                                                let res = if e.kind == GitKind::Untracked {
                                                    fs::remove_file(root.join(&e.path))
                                                        .map(|_| "Deleted untracked file".into())
                                                        .map_err(|err| err.to_string())
                                                } else {
                                                    run_git_status_msg(&root, &["checkout", "--", &e.path])
                                                        .map(|_| "Discarded changes".into())
                                                };
                                                notice = Some((
                                                    res.unwrap_or_else(|e| e),
                                                    Instant::now() + Duration::from_secs(3),
                                                ));
                                                status = GitStatus::load_against(&root, compare_ref.as_deref(), false);
                                                entries = load_git_entries(&status);
                                                sel = sel.min(entries.len().saturating_sub(1));
                                                diff_lines = refresh_diff(&entries, sel, &status, compare_ref.as_deref());
                                            }
                                        }
                                    }
                                    GitBtn::DoCommit => {
                                        let msg = commit_msg.as_str().trim().to_string();
                                        if msg.is_empty() {
                                            typing_commit = true;
                                            notice = Some(("Write a commit message first".into(), Instant::now() + Duration::from_secs(3)));
                                        } else {
                                            let any_staged = entries.iter().any(|e| e.staged);
                                            if !any_staged {
                                                let _ = run_git_status_msg(&root, &["add", "-A"]);
                                            }
                                            match run_git_status_msg(&root, &["commit", "-m", &msg]) {
                                                Ok(_) => {
                                                    commit_msg.clear();
                                                    typing_commit = false;
                                                    notice = Some(("✓ Committed!".into(), Instant::now() + Duration::from_secs(4)));
                                                    status = GitStatus::load_against(&root, compare_ref.as_deref(), false);
                                                    entries = load_git_entries(&status);
                                                    sel = 0;
                                                    diff_lines = refresh_diff(&entries, sel, &status, compare_ref.as_deref());
                                                }
                                                Err(err) => {
                                                    notice = Some((err, Instant::now() + Duration::from_secs(5)));
                                                }
                                            }
                                        }
                                    }
                                }
                                continue;
                            }
                            typing_commit = false;
                            confirm_discard = false;
                            if col < list_w && row >= 2 && row + 2 < sz.rows {
                                let idx = top + (row - 2);
                                if idx < entries.len() {
                                    sel = idx;
                                    diff_scroll = 0;
                                    diff_lines = refresh_diff(&entries, sel, &status, compare_ref.as_deref());
                                }
                            }
                        }
                        _ => {}
                    }
                }
                Event::Key(k, mods) => {
                    if typing_commit {
                        match k {
                            Key::Esc => typing_commit = false,
                            Key::Enter => {
                                let msg = commit_msg.as_str().trim().to_string();
                                if !msg.is_empty() {
                                    if !entries.iter().any(|e| e.staged) {
                                        let _ = run_git_status_msg(&root, &["add", "-A"]);
                                    }
                                    match run_git_status_msg(&root, &["commit", "-m", &msg]) {
                                        Ok(_) => {
                                            commit_msg.clear();
                                            typing_commit = false;
                                            notice = Some(("✓ Committed!".into(), Instant::now() + Duration::from_secs(4)));
                                            status = GitStatus::load_against(&root, compare_ref.as_deref(), false);
                                            entries = load_git_entries(&status);
                                            sel = 0;
                                            diff_lines = refresh_diff(&entries, sel, &status, compare_ref.as_deref());
                                        }
                                        Err(err) => notice = Some((err, Instant::now() + Duration::from_secs(5))),
                                    }
                                }
                            }
                            _ => {
                                let _ = commit_msg.handle_key(k, mods);
                            }
                        }
                        continue;
                    }
                    match k {
                        Key::Esc | Key::Char('q') => return Ok(()),
                        Key::Char('c') if mods.ctrl => return Ok(()),
                        Key::Char('c') => typing_commit = true,
                        Key::Char('b') | Key::Char('B') => {
                            all_refs = list_compare_refs(&root);
                            ref_query.clear();
                            ref_sel = 0;
                            picking_ref = true;
                        }
                        Key::Down | Key::Char('j') => {
                            if !entries.is_empty() {
                                sel = (sel + 1).min(entries.len() - 1);
                                diff_scroll = 0;
                                confirm_discard = false;
                                diff_lines = refresh_diff(&entries, sel, &status, compare_ref.as_deref());
                            }
                        }
                        Key::Up | Key::Char('k') => {
                            sel = sel.saturating_sub(1);
                            diff_scroll = 0;
                            confirm_discard = false;
                            diff_lines = refresh_diff(&entries, sel, &status, compare_ref.as_deref());
                        }
                        Key::Char(' ') => {
                            if let Some(e) = entries.get(sel) {
                                let _ = if e.staged {
                                    run_git_status_msg(&root, &["reset", "HEAD", "--", &e.path])
                                } else {
                                    run_git_status_msg(&root, &["add", "--", &e.path])
                                };
                                status = GitStatus::load_against(&root, compare_ref.as_deref(), false);
                                entries = load_git_entries(&status);
                                diff_lines = refresh_diff(&entries, sel, &status, compare_ref.as_deref());
                            }
                        }
                        Key::Char('e') | Key::Enter => {
                            if let Some(e) = entries.get(sel) {
                                let p = root.join(&e.path).display().to_string();
                                drop(term);
                                spawn_self(&root, &["open", &p]);
                                return Ok(());
                            }
                        }
                        _ => {}
                    }
                }
                Event::Paste(p) if typing_commit => {
                    commit_msg.insert_str(&p);
                }
                _ => {}
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 3b. Standalone Compare Branch / Commit Picker Modal (sets Sidebar comparison ref!)
// ---------------------------------------------------------------------------

pub fn run_compare_modal(root: PathBuf, sidebar_block: Option<String>) -> std::io::Result<()> {
    let term = RawTerminal::enter(true, false)?;
    let mut theme = Theme::from_terminal(None, None, None);
    let (mut tbg, mut tfg) = (None, None);
    let mut sz = TermSize::query(libc::STDIN_FILENO);

    let all_refs = list_compare_refs(&root);
    let mut query = LineInput::default();
    let mut imouse = InputMouseState::new();
    let mut input_x0 = 28usize;
    let mut sel = 0usize;
    let mut input_buf = Vec::new();
    let mut dirty = true;
    let mut screen = ScreenDiff::default();
    let mut stat_cache: HashMap<String, Vec<String>> = HashMap::new();

    loop {
        if take_resized() {
            sz = TermSize::query(libc::STDIN_FILENO);
            screen.invalidate();
            dirty = true;
        }
        let filter_refs = |q: &str| -> Vec<&GitRefItem> {
            let ql = q.to_ascii_lowercase();
            all_refs
                .iter()
                .filter(|r| {
                    ql.is_empty()
                        || r.git_ref.to_ascii_lowercase().contains(&ql)
                        || r.label.to_ascii_lowercase().contains(&ql)
                        || r.subject.to_ascii_lowercase().contains(&ql)
                        || r.author.to_ascii_lowercase().contains(&ql)
                })
                .collect()
        };
        let mut filtered = filter_refs(query.as_str());
        if sel >= filtered.len() {
            sel = filtered.len().saturating_sub(1);
        }

        if dirty {
            let cols = sz.cols;
            let rows = sz.rows;
            let mut screen_rows: Vec<String> = Vec::with_capacity(rows);

            let mut rb = RowBuf::new(1, cols, theme.fg, theme.bar_bg);
            rb.push(" \u{e725} Compare working tree vs: ", Style::new().fg(theme.accent).bg(theme.bar_bg).bold());
            input_x0 = rb.used;
            let max_in_w = cols.saturating_sub(input_x0 + 1).max(4);
            query.render(
                &mut rb,
                max_in_w,
                true,
                "Type branch name, commit SHA, or commit message…",
                Style::new().fg(theme.heading_fg).bg(theme.bar_bg).bold(),
                Style::new().fg(theme.dim_fg).bg(theme.bar_bg),
                Style::new().fg(theme.accent_fg).bg(theme.accent).bold(),
                Style::new().fg(theme.heading_fg).bg(theme.sel_bg).bold(),
                Style::new().fg(theme.accent).bg(theme.bar_bg),
            );
            screen_rows.push(rb.finish(theme.bar_bg));

            let mut rb = RowBuf::new(2, cols, theme.border, theme.bg);
            rb.push(&"─".repeat(cols), Style::new().fg(theme.border).bg(theme.bg));
            screen_rows.push(rb.finish(theme.bg));

            let list_w = (cols * 56 / 100).clamp(32, 78).min(cols);
            let body_h = rows.saturating_sub(3);
            let top = sel.saturating_sub(body_h / 2);
            let stat_lines: Vec<String> = filtered
                .get(sel)
                .map(|r| {
                    stat_cache
                        .entry(r.git_ref.clone())
                        .or_insert_with(|| diff_stat(&root, &r.git_ref))
                        .clone()
                })
                .unwrap_or_default();

            for i in 0..body_h {
                let srow = i + 2;
                let idx = top + i;
                let is_sel = idx == sel;
                let lbg = if is_sel { theme.row_sel_bg } else { theme.bg };
                let mut rb = RowBuf::new(srow + 1, cols, theme.fg, theme.bg);
                if let Some(r) = filtered.get(idx) {
                    rb.push(if is_sel { "▎ " } else { "  " }, Style::new().fg(theme.accent).bg(lbg));
                    let (icon, ic) = match r.kind {
                        "head" => ("● ", theme.saved_fg),
                        "branch" => ("\u{e725} ", theme.accent),
                        _ => ("○ ", theme.unsaved_fg),
                    };
                    rb.push(icon, Style::new().fg(ic).bg(lbg));
                    rb.push(&truncate(&r.label, 18), Style::new().fg(ic).bg(lbg).bold());
                    rb.push("  ", Style::new().bg(lbg));
                    let rem = list_w.saturating_sub(rb.used + 1);
                    let desc = if r.when.is_empty() {
                        r.subject.clone()
                    } else {
                        format!("{} · {}", r.subject, r.when)
                    };
                    rb.push(&truncate(&desc, rem), Style::new().fg(if is_sel { theme.heading_fg } else { theme.muted_fg }).bg(lbg));
                }
                if rb.used < list_w {
                    rb.push(&" ".repeat(list_w - rb.used), Style::new().bg(lbg));
                }
                if cols > list_w + 1 {
                    rb.push("│", Style::new().fg(theme.border).bg(theme.bg));
                    if let Some(sl) = stat_lines.get(i) {
                        let rem = cols.saturating_sub(rb.used + 2);
                        rb.push(" ", Style::new().bg(theme.bg));
                        rb.push(
                            &truncate(sl, rem),
                            Style::new().fg(if i == 0 { theme.heading_fg } else { theme.fg }).bg(theme.bg),
                        );
                    }
                }
                screen_rows.push(rb.finish(theme.bg));
            }

            if rows >= 3 {
                let mut rb = RowBuf::new(rows, cols, theme.dim_fg, theme.bar_bg);
                rb.push(" Enter or click to compare Sidebar & Editor against this ref · Esc closes", Style::new().fg(theme.dim_fg).bg(theme.bar_bg));
                screen_rows.push(rb.finish(theme.bar_bg));
            }
            let diff = screen.diff(cols, screen_rows);
            if !diff.is_empty() {
                let _ = term.write_all(&diff);
            }
            dirty = false;
        }

        let Some(evs) = read_event_batch(&mut input_buf, 100) else {
            break;
        };
        let body_h = sz.rows.saturating_sub(3);
        let top = sel.saturating_sub(body_h / 2);
        let apply_choice = |chosen: &GitRefItem| {
            let msg = IpcMsg::SetCompareRef {
                git_ref: if chosen.git_ref == "HEAD" { None } else { Some(chosen.git_ref.clone()) },
                label: Some(chosen.label.clone()),
            };
            if let Some(ref sb) = sidebar_block {
                let _ = send_msg(&pane_socket(sb), &msg);
            }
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
                    tbg = None; tfg = None;
                    theme = Theme::from_terminal(None, None, Some(light));
                    screen.invalidate();
                    term.query_theme();
                }
                Event::Key(Key::Esc, _) => return Ok(()),
                Event::Key(Key::Char('c'), mods) if mods.ctrl => return Ok(()),
                Event::Key(Key::Down, _) => {
                    if !filtered.is_empty() { sel = (sel + 1).min(filtered.len() - 1); }
                }
                Event::Key(Key::Up, _) => sel = sel.saturating_sub(1),
                Event::Key(Key::Enter, _) => {
                    if let Some(chosen) = filtered.get(sel) {
                        apply_choice(chosen);
                        return Ok(());
                    }
                }
                Event::Key(k, mods) => {
                    let (handled, changed) = query.handle_key(k, mods);
                    if !handled {
                        dirty = false;
                    } else if changed {
                        sel = 0;
                        filtered = filter_refs(query.as_str());
                    }
                }
                Event::Paste(p) => {
                    if query.insert_str(&p) {
                        sel = 0;
                        filtered = filter_refs(query.as_str());
                    }
                }
                Event::Mouse { kind: MouseKind::Up(_), .. } => {
                    imouse.up();
                    dirty = false;
                }
                Event::Mouse { kind: MouseKind::Drag(MouseBtn::Left), col, .. } => {
                    if !imouse.drag(&mut query, col.saturating_sub(input_x0)) {
                        dirty = false;
                    }
                }
                Event::Mouse { kind: MouseKind::ScrollUp, .. } => sel = sel.saturating_sub(2),
                Event::Mouse { kind: MouseKind::ScrollDown, .. } => {
                    if !filtered.is_empty() { sel = (sel + 2).min(filtered.len() - 1); }
                }
                Event::Mouse { kind: MouseKind::Down(MouseBtn::Left), row, col, mods } => {
                    if row == 0 {
                        imouse.down(&mut query, col.saturating_sub(input_x0), mods.shift);
                    } else if row >= 2 && row + 1 < sz.rows {
                        let idx = top + (row - 2);
                        if let Some(chosen) = filtered.get(idx) {
                            apply_choice(chosen);
                            return Ok(());
                        }
                    }
                }
                _ => {}
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 4. Local File History Modal
// ---------------------------------------------------------------------------

pub fn run_history_modal(root: PathBuf, file: PathBuf, origin_editor: Option<String>) -> std::io::Result<()> {
    let term = RawTerminal::enter(true, false)?;
    let mut theme = Theme::from_terminal(None, None, None);
    let (mut tbg, mut tfg) = (None, None);
    let mut sz = TermSize::query(libc::STDIN_FILENO);

    let snaps = list_snapshots(&file);
    let current_text = fs::read_to_string(&file).unwrap_or_default();
    let mut sel = 0usize;
    let mut diff_scroll = 0usize;
    let mut hover: Option<(usize, usize)> = None;
    let mut restore_btn: Option<(usize, usize)> = None;
    let mut input_buf = Vec::new();
    let mut dirty = true;

    let build_diff = |idx: usize| -> Vec<(ChangeTag, String)> {
        let Some(s) = snaps.get(idx) else {
            return Vec::new();
        };
        let old = fs::read_to_string(&s.path).unwrap_or_default();
        diff_strings(&old, &current_text)
    };
    let mut diff = build_diff(0);

    loop {
        if take_resized() {
            sz = TermSize::query(libc::STDIN_FILENO);
            dirty = true;
        }
        if dirty {
            restore_btn = None;
            let cols = sz.cols;
            let rows = sz.rows;
            let mut frame = String::with_capacity(cols * rows * 6);
            let name = file.strip_prefix(&root).unwrap_or(&file).display().to_string();

            // Header
            let mut rb = RowBuf::new(1, cols, theme.fg, theme.bar_bg);
            rb.push(
                &format!(" File history: {} ", truncate(&name, cols.saturating_sub(28))),
                Style::new().fg(theme.heading_fg).bg(theme.bar_bg).bold(),
            );
            if !snaps.is_empty() {
                let lbl = " Restore this version ";
                let x0 = rb.used;
                let hov = hover.is_some_and(|(r, c)| r == 0 && c >= x0 && c < x0 + str_width(lbl));
                rb.push(
                    lbl,
                    Style::new()
                        .fg(theme.accent_fg)
                        .bg(if hov { theme.saved_fg } else { theme.pill_active_bg })
                        .bold(),
                );
                restore_btn = Some((x0, rb.used));
            }
            frame.push_str(&rb.finish(theme.bar_bg));

            let mut rb = RowBuf::new(2, cols, theme.border, theme.bg);
            rb.push(&"─".repeat(cols), Style::new().fg(theme.border).bg(theme.bg));
            frame.push_str(&rb.finish(theme.bg));

            let body_h = rows.saturating_sub(3);
            let list_w = (cols * 38 / 100).clamp(26, 46).min(cols);

            for i in 0..body_h {
                let srow = i + 2;
                let mut rb = RowBuf::new(srow + 1, cols, theme.fg, theme.bg);
                if snaps.is_empty() {
                    if i == 2 {
                        rb.push("  No earlier versions of this file yet.", Style::new().fg(theme.heading_fg).bg(theme.bg));
                    } else if i == 4 {
                        rb.push("  Before you edit a file, Rexbench automatically keeps a copy here.", Style::new().fg(theme.dim_fg).bg(theme.bg));
                    }
                    frame.push_str(&rb.finish(theme.bg));
                    continue;
                }
                let is_sel = i == sel;
                let lbg = if is_sel { theme.row_sel_bg } else { theme.bg };
                if let Some(s) = snaps.get(i) {
                    rb.push(if is_sel { "▌ " } else { "  " }, Style::new().fg(theme.accent).bg(lbg));
                    let info = if s.diff_lines == 0 {
                        format!("{} (same)", s.label)
                    } else {
                        format!("{} ({} lines)", s.label, s.diff_lines)
                    };
                    rb.push(
                        &truncate(&info, list_w.saturating_sub(3)),
                        Style::new().fg(if is_sel { theme.heading_fg } else { theme.fg }).bg(lbg),
                    );
                }
                if rb.used < list_w {
                    rb.push(&" ".repeat(list_w - rb.used), Style::new().bg(lbg));
                }
                rb.push("│", Style::new().fg(theme.border).bg(theme.bg));
                if let Some((tag, line)) = diff.get(diff_scroll + i) {
                    let (prefix, fg, bg) = match tag {
                        ChangeTag::Delete => ("- ", theme.git_untracked, theme.del_bg),
                        ChangeTag::Insert => ("+ ", theme.git_added, theme.add_bg),
                        ChangeTag::Equal => ("  ", theme.fg, theme.bg),
                    };
                    rb.push(prefix, Style::new().fg(fg).bg(bg));
                    rb.push(line, Style::new().fg(fg).bg(bg));
                    frame.push_str(&rb.finish(bg));
                } else {
                    frame.push_str(&rb.finish(theme.bg));
                }
            }

            if rows >= 3 {
                let mut rb = RowBuf::new(rows, cols, theme.dim_fg, theme.bar_bg);
                rb.push(
                    " Enter or click Restore to put this version back (current file is saved too) · Esc closes",
                    Style::new().fg(theme.dim_fg).bg(theme.bar_bg),
                );
                frame.push_str(&rb.finish(theme.bar_bg));
            }
            let _ = term.write_all(&frame);
            dirty = false;
        }

        let Some(evs) = read_event_batch(&mut input_buf, 100) else {
            break;
        };
        let list_w = (sz.cols * 38 / 100).clamp(26, 46).min(sz.cols);
        for ev in evs {
            if let Event::Mouse { kind: MouseKind::Move, row, col, .. } = ev {
                let prev = hover;
                hover = Some((row, col));
                if prev.map(|(r, _)| r) != Some(row) || row == 0 {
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
                    }
                }
                Event::ColorScheme { light } => {
                    tbg = None;
                    tfg = None;
                    theme = Theme::from_terminal(None, None, Some(light));
                    term.query_theme();
                }
                Event::Mouse { kind, col, row, .. } => {
                    hover = Some((row, col));
                    match kind {
                        MouseKind::ScrollUp => diff_scroll = diff_scroll.saturating_sub(3),
                        MouseKind::ScrollDown => diff_scroll = (diff_scroll + 3).min(diff.len().saturating_sub(1)),
                        MouseKind::Down(MouseBtn::Left) => {
                            if row == 0 && restore_btn.is_some_and(|(x0, x1)| col >= x0 && col < x1) {
                                if let Some(s) = snaps.get(sel) {
                                    let _ = restore_snapshot(&file, s);
                                    if let Some(ref ed) = origin_editor {
                                        let _ = send_msg(
                                            &pane_socket(ed),
                                            &IpcMsg::Reload {
                                                path: Some(file.display().to_string()),
                                            },
                                        );
                                    }
                                    return Ok(());
                                }
                            }
                            if col < list_w && row >= 2 && row + 1 < sz.rows {
                                let idx = row - 2;
                                if idx < snaps.len() {
                                    sel = idx;
                                    diff_scroll = 0;
                                    diff = build_diff(sel);
                                }
                            }
                        }
                        _ => {}
                    }
                }
                Event::Key(k, _) => match k {
                    Key::Esc | Key::Char('q') => return Ok(()),
                    Key::Down | Key::Char('j') => {
                        if !snaps.is_empty() {
                            sel = (sel + 1).min(snaps.len() - 1);
                            diff_scroll = 0;
                            diff = build_diff(sel);
                        }
                    }
                    Key::Up | Key::Char('k') => {
                        sel = sel.saturating_sub(1);
                        diff_scroll = 0;
                        diff = build_diff(sel);
                    }
                    Key::Enter => {
                        if let Some(s) = snaps.get(sel) {
                            let _ = restore_snapshot(&file, s);
                            if let Some(ref ed) = origin_editor {
                                let _ = send_msg(
                                    &pane_socket(ed),
                                    &IpcMsg::Reload {
                                        path: Some(file.display().to_string()),
                                    },
                                );
                            }
                            return Ok(());
                        }
                    }
                    _ => {}
                },
                _ => {}
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 5. Visual Help Overlay
// ---------------------------------------------------------------------------

pub fn run_help_modal() -> std::io::Result<()> {
    let term = RawTerminal::enter(true, false)?;
    let mut theme = Theme::from_terminal(None, None, None);
    let (mut tbg, mut tfg) = (None, None);
    let mut sz = TermSize::query(libc::STDIN_FILENO);
    let mut scroll = 0usize;
    let mut input_buf = Vec::new();
    let mut dirty = true;

    let lines: &[(&str, &str)] = &[
        ("WORKBENCH & SIDEBAR", ""),
        ("Cmd+Shift+E", "Show, focus, or hide the file tree in ANY Rex tab"),
        ("Cmd+Shift+B / `rexbench`", "Wrap THIS tab as a workbench (keeps your chat terminal at bottom!)"),
        ("Click a file / folder", "Open file in editor / expand or collapse folder"),
        ("Right-click / + in sidebar", "Context bar: +File (a), +Dir (A), Rename (R/F2), Delete (D), or Diff"),
        ("CHANGED / FILES / COMMITS", "Click section headers to expand/collapse; click any commit to compare against it"),
        ("Workspace Trust", "Untrusted repos pause LSP/linters until you click Trust; external files open read-only"),
        ("Find / Search / Git / Split", "Quick Open accepts ~/path; Project Search accepts dir:~/path to search outside"),
        ("+ New / History / + Shell / Help", "Plain-English footer: create/rename/delete, file history, new shell, help"),
        ("Sidebar scrolling", "Vertical + horizontal scroll (wheel, Shift+wheel, right & bottom scrollbars)"),
        ("", ""),
        ("EDITOR & VIEWER", ""),
        ("Autosave", "Files save automatically 1 second after you stop typing"),
        ("Cmd+S / Ctrl+S", "Save immediately"),
        ("Cmd+Z / Shift+Cmd+Z", "Undo / Redo (also Ctrl+Z / Ctrl+Y)"),
        ("Ctrl+F / Option+Cmd+F / Ctrl+H", "Inline Find & Replace with match counter, Aa, Replace & Replace All"),
        ("Wrap pill / Alt+Z", "Toggle soft word wrap in the editor"),
        ("Click git gutter mark (▎/▁)", "Inline Git Hunk Peek with one-click ↺ Revert hunk & Copy old"),
        ("Ctrl+W / × / Middle-click", "Close current file tab (Cmd+W stays native Rex close)"),
        ("Ctrl+Shift+T / ↺ Reopen", "Reopen closed file tab (Cmd+Shift+T stays native Rex)"),
        ("Cmd+/ / Ctrl+/", "Comment or uncomment line(s)"),
        ("Ctrl+D", "Duplicate current line or selection (Cmd+D stays native Rex split)"),
        ("F12 / Right-click / Cmd+Click", "Go to definition (click ◀ Back or Ctrl+B to return)"),
        ("Preview / Edit / Diff / ◫", "Top-right pills: Markdown preview, git diff, pop tab to split"),
        ("Horizontal scroll", "Drag bottom scrollbar (◂━▸), Shift+wheel, or swipe (Rex sidebar swipe auto-pauses in editor)"),
        ("", ""),
        ("POP-UPS (WORK ANYWHERE IN REXBENCH)", ""),
        ("Cmd+Shift+O / Ctrl+P", "Quick Open files (supports file.rs:42) & > commands"),
        ("Cmd+Shift+F", "Search text across project with clickable filters & in:/not:"),
        ("Cmd+Shift+G / Ctrl+G", "Built-in Git stage, unstage, diff & commit (+ lazygit)"),
        ("F1 / ?", "Open or close this help window"),
    ];

    loop {
        if take_resized() {
            sz = TermSize::query(libc::STDIN_FILENO);
            dirty = true;
        }
        if dirty {
            let cols = sz.cols;
            let rows = sz.rows;
            let mut frame = String::with_capacity(cols * rows * 5);

            let mut rb = RowBuf::new(1, cols, theme.fg, theme.bar_bg);
            rb.push(" Rexbench Help ", Style::new().fg(theme.heading_fg).bg(theme.bar_bg).bold());
            let close_lbl = " Esc or q to close ";
            if cols > rb.used + close_lbl.len() {
                rb.push(&" ".repeat(cols - rb.used - close_lbl.len()), Style::new().bg(theme.bar_bg));
                rb.push(close_lbl, Style::new().fg(theme.dim_fg).bg(theme.bar_bg));
            }
            frame.push_str(&rb.finish(theme.bar_bg));

            let body_h = rows.saturating_sub(2);
            for i in 0..body_h {
                let mut rb = RowBuf::new(i + 2, cols, theme.fg, theme.bg);
                if let Some(&(k, desc)) = lines.get(scroll + i) {
                    if desc.is_empty() && !k.is_empty() {
                        rb.push("  ", Style::new().bg(theme.bg));
                        rb.push(k, Style::new().fg(theme.accent).bg(theme.bg).bold());
                    } else if !k.is_empty() {
                        rb.push("  ", Style::new().bg(theme.bg));
                        rb.push(&format!("{:<30}", k), Style::new().fg(theme.heading_fg).bg(theme.bg).bold());
                        rb.push(" ", Style::new().bg(theme.bg));
                        rb.push(desc, Style::new().fg(theme.fg).bg(theme.bg));
                    }
                }
                frame.push_str(&rb.finish(theme.bg));
            }

            if rows >= 2 {
                let mut rb = RowBuf::new(rows, cols, theme.dim_fg, theme.bar_bg);
                rb.push("  Mouse wheel or ↑/↓ to scroll · Esc / q / click anywhere to close", Style::new().fg(theme.dim_fg).bg(theme.bar_bg));
                frame.push_str(&rb.finish(theme.bar_bg));
            }
            let _ = term.write_all(&frame);
            dirty = false;
        }

        let Some(evs) = read_event_batch(&mut input_buf, 100) else {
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
                    }
                }
                Event::ColorScheme { light } => {
                    tbg = None;
                    tfg = None;
                    theme = Theme::from_terminal(None, None, Some(light));
                    term.query_theme();
                }
                Event::Mouse { kind, .. } => match kind {
                    MouseKind::ScrollUp => scroll = scroll.saturating_sub(2),
                    MouseKind::ScrollDown => scroll = (scroll + 2).min(lines.len().saturating_sub(1)),
                    MouseKind::Down(MouseBtn::Left) => return Ok(()),
                    _ => {}
                },
                Event::Key(k, _) => match k {
                    Key::Esc | Key::Char('q') | Key::F(1) => return Ok(()),
                    Key::Down | Key::Char('j') => scroll = (scroll + 1).min(lines.len().saturating_sub(1)),
                    Key::Up | Key::Char('k') => scroll = scroll.saturating_sub(1),
                    _ => {}
                },
                _ => {}
            }
        }
    }
    Ok(())
}
