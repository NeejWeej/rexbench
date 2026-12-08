use std::fs;
use std::path::PathBuf;

use similar::ChangeTag;

use crate::git::diff_strings;
use crate::history::{list_snapshots, restore_snapshot};
use crate::ipc::{IpcMsg, pane_socket, send_msg};
use crate::term::{Event, Key, MouseBtn, MouseKind, RawTerminal, TermSize, take_resized};
use crate::theme::{CursorState, RowBuf, ScreenDiff, Style, Theme, str_width, truncate};

use super::read_event_batch;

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
    let mut screen = ScreenDiff::default();

    loop {
        if take_resized() {
            sz = TermSize::query(libc::STDIN_FILENO);
            screen.invalidate();
            dirty = true;
        }
        if dirty {
            restore_btn = None;
            let cols = sz.cols;
            let rows = sz.rows;
            let mut screen_rows: Vec<String> = Vec::with_capacity(rows);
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
            screen_rows.push(rb.finish(theme.bar_bg));

            let mut rb = RowBuf::new(2, cols, theme.border, theme.bg);
            rb.push_repeat('─', cols, Style::new().fg(theme.border).bg(theme.bg));
            screen_rows.push(rb.finish(theme.bg));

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
                    screen_rows.push(rb.finish(theme.bg));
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
                    rb.push_spaces(list_w - rb.used, lbg);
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
                    screen_rows.push(rb.finish(bg));
                } else {
                    screen_rows.push(rb.finish(theme.bg));
                }
            }

            if rows >= 3 {
                let mut rb = RowBuf::new(rows, cols, theme.dim_fg, theme.bar_bg);
                rb.push(
                    " Enter or click Restore to put this version back (current file is saved too) · Esc closes",
                    Style::new().fg(theme.dim_fg).bg(theme.bar_bg),
                );
                screen_rows.push(rb.finish(theme.bar_bg));
            }
            let frame = screen.compose_frame(cols, "", screen_rows, "", CursorState::Hidden);
            let _ = term.write_all(&frame);
            dirty = false;
        }

        let Some(evs) = read_event_batch(&mut input_buf, 1000) else {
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
                        screen.invalidate();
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

