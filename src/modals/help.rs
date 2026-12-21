use crate::term::{Event, Key, MouseBtn, MouseKind, RawTerminal, TermSize, take_resized};
use crate::theme::{CursorState, RowBuf, ScreenDiff, Style, Theme};

use super::read_event_batch;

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
    let mut screen = ScreenDiff::default();
    let mut last_scroll: Option<(usize, usize)> = None;
    let mut dirty = true;

    let lines: &[(&str, &str)] = &[
        ("WORKBENCH & SIDEBAR", ""),
        ("Cmd+Shift+E / « / ◧", "Collapse or expand the left file tree sidebar in ANY Rex tab"),
        ("Cmd+Shift+B / `rexbench wrap`", "Wrap/unwrap THIS tab side-by-side around your running terminal/agent"),
        ("Cmd+Shift+J / [● agent ▾]", "Float/minimize wrapped agent drawer to 0px (▾ or right-click to dock)"),
        ("`rexbench` / `rexbench .`", "Open workbench IN-PLACE in your current shell (Ctrl+Q / Cmd+Shift+B exits)"),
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
        ("Option+← / →  (Ctrl+←/→)", "Jump word left / right (+ Shift to select); works in Find/Replace too"),
        ("Option+Backspace / Del", "Delete word left / right (Cmd+Backspace deletes to line start)"),
        ("Option+↑ / ↓", "Move line(s) up / down (+ Shift to duplicate line(s))"),
        ("Option+Click (or Shift+Click)", "Extend selection from cursor to clicked line/col (works past Rex Shift-bypass!)"),
        ("Option+A / Cmd+A", "Select all text (Ctrl+A / Ctrl+E jump line start/end for Rex Cmd+←/→)"),
        ("Cmd+← / →  (Ctrl+A / Ctrl+E)", "Smart line start / line end (+ Shift to select); Cmd+Backspace (Ctrl+U) kills to line start"),
        ("Cmd+↑ / ↓  (Ctrl+Home / End)", "Jump to top / bottom of file (+ Shift to select)"),
        ("Cmd+Enter / Shift+Cmd+Enter", "Insert blank line below / above; Cmd+Shift+K deletes line(s)"),
        ("Ctrl+F / Option+Cmd+F / Ctrl+H", "Inline Find & Replace with match counter, Aa, Replace & Replace All"),
        ("⚙ Settings tab", "Click ⚙ in editor/sidebar or `> Settings` for auto-close, comments, wrap & more"),
        ("Wrap pill / Alt+Z", "Toggle soft word wrap in the editor"),
        ("Click git gutter mark (▎/▁)", "Inline Git Hunk Peek with ▲/▼ hunk jump, ↺ Revert hunk & Copy old"),
        ("Alt+] / Alt+[ / F7 / ▲ ▼ pills", "Jump to next / previous git change in editor or Diff view"),
        ("Alt+K / Click diag badge", "Inspect LSP hover docs & diagnostics (F8 / Shift+F8 jumps diagnostics)"),
        ("Tab / Shift+Tab (selection)", "Indent or unindent selected lines while keeping selection"),
        ("Ctrl+W / × / Middle-click", "Close current file tab (Cmd+W stays native Rex close)"),
        ("Ctrl+Shift+T / ↺ Reopen", "Reopen closed file tab (Cmd+Shift+T stays native Rex)"),
        ("Cmd+/ / Ctrl+/", "Comment or uncomment line(s) — auto-inserts comment on blank lines too"),
        ("Ctrl+D", "Duplicate current line or selection (Cmd+D stays native Rex split)"),
        ("F12 / Right-click / Cmd+Click", "Go to definition (Option+F12 or Option+Cmd+Click opens to side; ◀ Back returns)"),
        ("Cmd / Option / Right-Click link", "Open Markdown link to the side (reuses sibling pane or splits right)"),
        ("Preview / Edit / Diff / ◫ ▾", "Pills: Markdown preview, git diff, unified Split menu (Duplicate →/↓, Move →, New Split)"),
        ("Live ↗ / ● :PORT ↗ / ■ Stop", "Built-in localhost Live Server (auto-reloads on save, auto-stops on close)"),
        ("Unified File + Terminal Tabs", "Row 0 & bottom split hold files & ❯ terminals (+/Ctrl+T new, ×/Ctrl+W close, ⬓ split)"),
        ("Drag Tabs / ⇄ Move & Merge", "Drag tabs to reorder/dock/split; click ⇄ or right-click a tab to merge across panes"),
        ("Horizontal scroll", "Drag bottom scrollbar (◂━▸), Shift+wheel, or swipe (Rex sidebar swipe auto-pauses in editor)"),
        ("", ""),
        ("POP-UPS (WORK ANYWHERE IN REXBENCH)", ""),
        ("Cmd+Shift+O / Ctrl+P", "Quick Open files (file.rs:42), @symbols in current file, ~/path & > commands"),
        ("Cmd+Shift+F", "Search text across project with clickable filters & in:/not:"),
        ("Cmd+Shift+G / Ctrl+G", "Built-in Git stage, unstage, diff & commit (+ lazygit)"),
        ("F1 / ?", "Open or close this help window"),
    ];

    loop {
        if take_resized() {
            sz = TermSize::query(libc::STDIN_FILENO);
            screen.invalidate();
            last_scroll = None;
            dirty = true;
        }
        if dirty {
            let cols = sz.cols;
            let rows = sz.rows;
            let mut screen_rows: Vec<String> = Vec::with_capacity(rows);

            let mut rb = RowBuf::new(1, cols, theme.fg, theme.bar_bg);
            rb.push(" Rexbench Help ", Style::new().fg(theme.heading_fg).bg(theme.bar_bg).bold());
            let close_lbl = " Esc or q to close ";
            if cols > rb.used + close_lbl.len() {
                rb.push_spaces(cols - rb.used - close_lbl.len(), theme.bar_bg);
                rb.push(close_lbl, Style::new().fg(theme.dim_fg).bg(theme.bar_bg));
            }
            screen_rows.push(rb.finish(theme.bar_bg));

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
                screen_rows.push(rb.finish(theme.bg));
            }

            if rows >= 2 {
                let mut rb = RowBuf::new(rows, cols, theme.dim_fg, theme.bar_bg);
                rb.push("  Mouse wheel or ↑/↓ to scroll · Esc / q / click anywhere to close", Style::new().fg(theme.dim_fg).bg(theme.bar_bg));
                screen_rows.push(rb.finish(theme.bar_bg));
            }
            let prefix = if let Some((h0, s0)) = last_scroll {
                if h0 == body_h && s0 != scroll && body_h >= 4 {
                    screen.scroll_region(cols, rows, 1, 1 + body_h, (scroll as isize) - (s0 as isize))
                } else {
                    String::new()
                }
            } else {
                String::new()
            };
            last_scroll = Some((body_h, scroll));
            let frame = screen.compose_frame(cols, &prefix, screen_rows, "", CursorState::Hidden);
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
