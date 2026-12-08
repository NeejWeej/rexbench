use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::git::{
    GitKind, GitRefItem, GitStatus, diff_stat, file_diff, list_compare_refs, run_git_status_msg,
};
use crate::ipc::{IpcMsg, pane_socket, send_msg};
use crate::syntax::{Lang, highlight_line};
use crate::term::{Event, Key, MouseBtn, MouseKind, RawTerminal, TermSize, take_resized};
use crate::theme::{CursorState, LineInput, RowBuf, ScreenDiff, Style, Theme, str_width, truncate};

use super::{
    InputMouseState, git_kind_color, open_diff_in_browser_from_modal, open_file_from_modal,
    read_event_batch,
};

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
    OpenBrowser,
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
    let mut screen = ScreenDiff::default();
    let mut dirty = true;

    loop {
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
                screen_rows.push(rb.finish(theme.bar_bg));

                let mut rb = RowBuf::new(2, cols, theme.border, theme.bg);
                rb.push_repeat('─', cols, Style::new().fg(theme.border).bg(theme.bg));
                screen_rows.push(rb.finish(theme.bg));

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
                        rb.push_spaces(p_list_w - rb.used, lbg);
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
                    screen_rows.push(rb.finish(theme.bg));
                }

                if rows >= 3 {
                    let mut rb = RowBuf::new(rows, cols, theme.dim_fg, theme.bar_bg);
                    rb.push(" Enter or click a branch/commit to compare · Esc back", Style::new().fg(theme.dim_fg).bg(theme.bar_bg));
                    screen_rows.push(rb.finish(theme.bar_bg));
                }
                let frame = screen.compose_frame(cols, "", screen_rows, "", CursorState::Hidden);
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
            add_btn(&mut rb, 0, "Browser ↗", false, false, GitBtn::OpenBrowser);
            let cmp_lbl = match &compare_ref {
                Some(r) => format!("vs {} ▾", truncate(r, 12)),
                None => "Compare… ▾".to_string(),
            };
            add_btn(&mut rb, 0, &cmp_lbl, compare_ref.is_some(), false, GitBtn::BranchMode);
            if lazygit_ok {
                add_btn(&mut rb, 0, "lazygit ↗", false, false, GitBtn::Lazygit);
            }
            screen_rows.push(rb.finish(theme.bar_bg));

            // Row 1: Separator
            let mut rb = RowBuf::new(2, cols, theme.border, theme.bg);
            rb.push_repeat('─', cols, Style::new().fg(theme.border).bg(theme.bg));
            screen_rows.push(rb.finish(theme.bg));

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
                    rb.push_spaces(list_w - rb.used, lbg);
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
                    screen_rows.push(rb.finish(dbg));
                } else {
                    screen_rows.push(rb.finish(theme.bg));
                }
            }

            // Bottom commit bar
            if rows >= 4 {
                let mut rb = RowBuf::new(rows - 1, cols, theme.border, theme.bg);
                rb.push_repeat('─', cols, Style::new().fg(theme.border).bg(theme.bg));
                screen_rows.push(rb.finish(theme.bg));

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
                    rb.push_spaces(cend - rb.used, msg_bg);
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
                screen_rows.push(rb.finish(theme.bar_bg));
            }

            let frame = screen.compose_frame(cols, "", screen_rows, "", CursorState::Hidden);
            let _ = term.write_all(&frame);
            dirty = false;
            }
        }

        let poll_ms = if let Some((_, exp)) = notice {
            exp.saturating_duration_since(Instant::now())
                .as_millis()
                .clamp(50, 1000) as i32
        } else {
            1000
        };
        let Some(evs) = read_event_batch(&mut input_buf, poll_ms) else {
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
                                            let p = root.join(&e.path);
                                            drop(term);
                                            open_file_from_modal(&root, &p, None, None, Some("edit"));
                                            return Ok(());
                                        }
                                    }
                                    GitBtn::OpenBrowser => {
                                        let sel_path = entries.get(sel).map(|e| e.path.as_str());
                                        let base = compare_ref.as_deref();
                                        open_diff_in_browser_from_modal(sel_path, base);
                                        notice = Some((
                                            "Opening Git diff in browser…".into(),
                                            Instant::now() + Duration::from_secs(3),
                                        ));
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
                        Key::Char('e') => {
                            if let Some(e) = entries.get(sel) {
                                let p = root.join(&e.path);
                                drop(term);
                                open_file_from_modal(&root, &p, None, None, Some("edit"));
                                return Ok(());
                            }
                        }
                        Key::Enter => {
                            if let Some(e) = entries.get(sel) {
                                let p = root.join(&e.path);
                                drop(term);
                                open_file_from_modal(&root, &p, None, None, Some("diff"));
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

        let Some(evs) = read_event_batch(&mut input_buf, 1000) else {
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

