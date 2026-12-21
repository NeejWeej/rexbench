//! Rexbench v2 — single-binary Rust workbench for Rex.

mod doctor;
mod editor;
mod fuzzy;
mod git;
mod guard;
mod history;
mod image;
mod inspect;
mod ipc;
mod keymap;
mod liveserver;
mod lsp;
mod markdown;
mod math;
mod mermaid;
mod modals;
mod rex;
mod sidebar;
mod syntax;
mod term;
mod theme;
mod vterm;
mod webdiff;

use std::fs;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio, exit};
use std::time::Duration;

use crate::fuzzy::parse_query;
use crate::ipc::{
    IpcMsg, is_inplace_editor, is_sidebar_collapsed, load_current_file, load_focused_editor,
    load_sidebar_ratio, load_tab_root, open_target_candidates, pane_socket, save_block_orig_label,
    save_focused_editor, save_sidebar_ratio, save_tab_root, send_msg, send_msg_wait,
    set_inplace_editor, set_sidebar_collapsed, state_dir, take_block_orig_label, window_key,
};
use crate::rex::{
    LABEL_COMPARE, LABEL_EDITOR, LABEL_GIT, LABEL_HELP, LABEL_HISTORY, LABEL_PALETTE, LABEL_SEARCH,
    LABEL_SIDEBAR, LABEL_TERM, close_block, editor_area_anchor, float_block, focus_block,
    is_rexbench_label, layout_root_anchor, move_block_api, new_float, new_split, new_window,
    query_external_terms, rename_block, resize_pane, session_view, set_layer_state,
    sidebar_after_block, sidebar_ratio, terminal_cwd, toggle_float, whoami, window_blocks,
};

pub const VERSION: &str = env!("REXBENCH_VERSION");

fn usage() {
    eprintln!(
        "\
rexbench — fast, mouse-first VS Code/IntelliJ-style workbench for Rex

Usage:
  rexbench                     Open workbench IN-PLACE in this shell (or repair existing workbench)
  rexbench .                   Open workbench IN-PLACE in the current directory
  rexbench --inspect-json ...  Print read-only JSON for changes, diff, list or read
  rexbench here [DIR]          Open workbench IN-PLACE at DIR (pass --wrap for non-destructive wrap)
  rexbench wrap [DIR]          Wrap THIS tab side-by-side around your running terminal/agent
  rexbench unwrap              Unwrap workbench back to your shell/agent (restores pane label)
  rexbench toggle [DIR]        Toggle non-destructive workbench wrap/unwrap in THIS tab (Cmd+Shift+B)
  rexbench agent [toggle|float|minimize|dock-right|dock-below]
                               Float, minimize, or dock your wrapped terminal/agent (Cmd+Shift+J)
  rexbench sidebar [hide|show] Collapse or expand the left sidebar (Cmd+Shift+E)
  rexbench reload              Restart sidebar & editor with the latest binary (keeps terminal!)
  rexbench update [--nightly] [--reload]
                               Download and install the latest release (or rolling nightly build)
  rexbench doctor              Check Rex CLI, Lua plugin, keymap conflicts, and LSPs
  rexbench new [DIR]           Open a brand-new workbench tab
  rexbench DIR                 Open a workbench tab for DIR
  rexbench FILE[:L[:C]]        Open a file directly in this tab's editor (alias for `open`)
  rexbench open FILE[:L[:C]]   Open a file in this tab's editor
  rexbench palette             Quick Open files & commands (Cmd+Shift+O / Ctrl+P)
  rexbench grep [QUERY]        Search text across project (Cmd+Shift+F)
  rexbench git                 Built-in Git changes, diffs & commit (Cmd+Shift+G)
  rexbench split [FILE[:L:C]]  Open another editor pane side by side
  rexbench history             Earlier saved versions of current file
  rexbench live [FILE|stop]    Start/open (or stop) built-in localhost Live Server
  rexbench term                Split a new terminal pane side by side
  rexbench term-tab new        Open a new integrated terminal tab
  rexbench fix                 Bring back any closed panes in this tab
  rexbench def / back          Go to definition under cursor / go back
  rexbench help                Show the visual cheat sheet
  rexbench whereami            Say whether this terminal is inside a Rexbench tab
  rexbench --version           Print installed version"
    );
}

fn self_bin() -> String {
    std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "rexbench".into())
}

fn resolve_root(window_id: &str) -> Option<PathBuf> {
    if let Ok(r) = std::env::var("REXBENCH_ROOT") {
        let p = PathBuf::from(r);
        if p.is_dir() {
            return Some(p);
        }
    }
    if let Some(saved) = load_tab_root(window_id) {
        return Some(saved);
    }
    if let Ok(blk) = std::env::var("REX_BLOCK") {
        if let Some(cwd) = terminal_cwd(&blk) {
            let p = PathBuf::from(cwd);
            if p.is_dir() {
                return Some(git::toplevel(&p).unwrap_or(p));
            }
        }
    }
    std::env::current_dir().ok().filter(|p| p.is_dir())
}

fn pane_env(root: &Path, origin: Option<&str>) -> Vec<(&'static str, String)> {
    let path_env = std::env::var("PATH").unwrap_or_default();
    let mut env = vec![
        ("PATH", path_env),
        ("REXBENCH_ROOT", root.display().to_string()),
    ];
    if let Ok(rb) = std::env::var("REXBENCH_REX_BIN") {
        if !rb.is_empty() {
            env.push(("REXBENCH_REX_BIN", rb));
        }
    }
    if let Ok(st) = std::env::var("REXBENCH_STATE") {
        if !st.is_empty() {
            env.push(("REXBENCH_STATE", st));
        }
    }
    if let Some(orig) = origin {
        env.push(("REXBENCH_ORIGIN", orig.to_string()));
    }
    env
}

fn target_editor(session_id: &str, window_id: &str, caller: &str) -> Option<String> {
    let view = session_view(session_id)?;
    let blocks = window_blocks(&view, window_id);
    let editors: Vec<String> = blocks
        .into_iter()
        .filter(|b| b.label == LABEL_EDITOR && b.placement == "placed")
        .map(|b| b.block_id)
        .collect();
    if editors.is_empty() {
        return None;
    }
    let origin = std::env::var("REXBENCH_ORIGIN")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| caller.to_string());
    if editors.contains(&origin) {
        return Some(origin);
    }
    if let Some(last) = load_focused_editor(window_id) {
        if editors.contains(&last) {
            return Some(last);
        }
    }
    editors.into_iter().next()
}

fn stop_guard(window_id: &str) {
    let pidfile = state_dir().join("guard").join(format!("{}.pid", window_key(window_id)));
    if let Ok(raw) = fs::read_to_string(&pidfile) {
        if let Ok(pid) = raw.trim().parse::<i32>() {
            if pid > 1 {
                unsafe {
                    libc::kill(pid, libc::SIGTERM);
                }
            }
        }
    }
    let _ = fs::remove_file(&pidfile);
}

fn start_guard(session_id: &str, window_id: &str, root: &Path) {
    let dir = state_dir().join("guard");
    let _ = fs::create_dir_all(&dir);
    let pidfile = dir.join(format!("{}.pid", window_key(window_id)));
    if let Ok(raw) = fs::read_to_string(&pidfile) {
        if let Ok(pid) = raw.trim().parse::<i32>() {
            if unsafe { libc::kill(pid, 0) } == 0 {
                return;
            }
        }
    }
    if let Ok(child) = Command::new(self_bin())
        .args(["_guard", session_id, window_id, &root.display().to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        let _ = fs::write(&pidfile, format!("{}\n", child.id()));
    }
}

fn ensure_layout(
    session_id: &str,
    window_id: &str,
    caller: &str,
    root: &Path,
    no_term: bool,
) -> Option<String> {
    save_tab_root(window_id, root);
    let view = session_view(session_id)?;
    let blocks = window_blocks(&view, window_id);
    let placed = |lbl: &str| -> Option<String> {
        blocks
            .iter()
            .find(|b| b.label == lbl && b.placement == "placed")
            .map(|b| b.block_id.clone())
    };

    let mut editor = target_editor(session_id, window_id, caller).or_else(|| placed(LABEL_EDITOR));
    let mut sidebar = placed(LABEL_SIDEBAR);
    let tiled_term = blocks
        .iter()
        .find(|b| b.label == LABEL_TERM && b.placement == "placed" && b.layer_kind == "tiled")
        .map(|b| b.block_id.clone());
    let any_term = blocks.iter().any(|b| b.label == LABEL_TERM);
    let env = pane_env(root, None);
    let bin = self_bin();

    if editor.is_none() {
        let cmd = vec![bin.clone(), "_editor".into(), root.display().to_string()];
        // Prefer anchoring beside a tiled `rb-term` (side-by-side: editor 58% | agent 42%) even if
        // `rb-files` was already open, so we never split inside the sidebar!
        let (anchor, dir, side, ratio) = if let Some(ref tm) = tiled_term {
            (tm.as_str(), "horizontal", "before", 0.58)
        } else if let Some(ref sb) = sidebar {
            (sb.as_str(), "horizontal", "after", 0.27)
        } else {
            (caller, "horizontal", "after", 0.27)
        };
        editor = new_split(
            session_id,
            anchor,
            dir,
            side,
            ratio,
            LABEL_EDITOR,
            root,
            &env,
            Some(&cmd),
            true,
        );
    }

    if sidebar.is_none() && !is_sidebar_collapsed(window_id) {
        let cmd = vec![bin.clone(), "_sidebar".into(), root.display().to_string()];
        let fresh_view = session_view(session_id);
        let root_anchor = fresh_view
            .as_ref()
            .and_then(|v| layout_root_anchor(v, window_id))
            .or_else(|| editor.clone())
            .unwrap_or_else(|| caller.to_string());
        // Restore user's custom sidebar width if previously adjusted, else 22% (3-col) / 27% (2-col)
        let default_ratio = if tiled_term.is_some() { 0.22 } else { 0.27 };
        let sb_ratio = load_sidebar_ratio(window_id).unwrap_or(default_ratio);
        sidebar = new_split(
            session_id,
            &root_anchor,
            "horizontal",
            "before",
            sb_ratio,
            LABEL_SIDEBAR,
            root,
            &env,
            Some(&cmd),
            false,
        );
        if let Some(ref sb_id) = sidebar {
            spawn_apply_sidebar_ratio(session_id, window_id, sb_id, sb_ratio);
        }
    }

    if !any_term && !no_term {
        let fresh_view = session_view(session_id);
        let anchor = fresh_view
            .as_ref()
            .and_then(|v| editor_area_anchor(v, window_id))
            .or_else(|| editor.clone())
            .unwrap_or_else(|| caller.to_string());
        let _ = new_split(
            session_id,
            &anchor,
            "horizontal",
            "after",
            0.58,
            LABEL_TERM,
            root,
            &env,
            None,
            false,
        );
    }

    let _ = sidebar;
    editor
}

/// Broadcast current wrapped external terminal (`rb-term`) state & live OSC 7501 status
/// to all `rb-editor` panes in `window_id`.
fn broadcast_external_terms(session_id: &str, window_id: &str) {
    let Some(view) = session_view(session_id) else {
        return;
    };
    let terms = query_external_terms(session_id, window_id);
    let msg = IpcMsg::SyncExternalTerms { terms };
    for b in window_blocks(&view, window_id) {
        if b.label == LABEL_EDITOR && b.placement == "placed" {
            let _ = send_msg(&pane_socket(&b.block_id), &msg);
        }
    }
}

/// Open Rexbench IN-PLACE in the current interactive Rex shell pane!
/// Runs `rb-editor` directly in the foreground of this pane (inheriting your shell's exact
/// environment/.venv in OS memory without passing env vars over Rex metadata), spawns `rb-files`
/// on the left, and returns cleanly to your waiting shell prompt on unwrap (`Cmd+Shift+B`) or exit.
fn cmd_inplace(dir_arg: Option<&str>) {
    // Non-interactive invocations (e.g. Lua / scripts without a TTY) fall back to non-destructive wrap.
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        cmd_wrap(dir_arg);
        return;
    }
    let Some(who) = whoami() else {
        eprintln!("rexbench: run this inside a Rex terminal");
        exit(1);
    };
    let raw_root = match dir_arg {
        Some(d) => fs::canonicalize(d).unwrap_or_else(|_| PathBuf::from(d)),
        None => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
    };
    if !raw_root.is_dir() {
        eprintln!("rexbench: not a directory: {}", raw_root.display());
        exit(1);
    }
    let root = git::toplevel(&raw_root).unwrap_or(raw_root);

    // Never nest an in-place editor inside an existing Rexbench tab: repair and focus instead.
    let mut orig_label = String::new();
    if let Some(view) = session_view(&who.session_id) {
        let blocks = window_blocks(&view, &who.window_id);
        let has_wb = blocks
            .iter()
            .any(|b| b.placement == "placed" && (b.label == LABEL_SIDEBAR || b.label == LABEL_EDITOR));
        if has_wb {
            let tab_root = resolve_root(&who.window_id).unwrap_or(root);
            if let Some(ed) = ensure_layout(&who.session_id, &who.window_id, &who.block_id, &tab_root, true) {
                start_guard(&who.session_id, &who.window_id, &tab_root);
                focus_block(&ed);
            }
            return;
        }
        if let Some(me) = blocks.iter().find(|b| b.block_id == who.block_id) {
            orig_label = me.label.clone();
        }
    }

    if !orig_label.is_empty() && !is_rexbench_label(&orig_label) {
        save_block_orig_label(&who.block_id, &orig_label);
    }
    set_inplace_editor(&who.block_id, true);
    rename_block(&who.block_id, LABEL_EDITOR);
    save_tab_root(&who.window_id, &root);
    save_focused_editor(&who.window_id, &who.block_id);
    set_sidebar_collapsed(&who.window_id, false);
    let _ = ensure_layout(&who.session_id, &who.window_id, &who.block_id, &root, true);
    start_guard(&who.session_id, &who.window_id, &root);
    focus_block(&who.block_id);

    let _ = editor::run_editor_with_opts(
        root,
        Vec::new(),
        editor::EditorLaunchOpts {
            init_term: true,
            inplace: true,
        },
    );

    // Cleanly restore the user's original shell pane and tear down workbench chrome if this was
    // the last editor in the tab.
    set_inplace_editor(&who.block_id, false);
    let restored_label = take_block_orig_label(&who.block_id)
        .or_else(|| (!orig_label.is_empty() && !is_rexbench_label(&orig_label)).then_some(orig_label))
        .unwrap_or_else(|| "shell".to_string());
    rename_block(&who.block_id, &restored_label);

    if let Some(view) = session_view(&who.session_id) {
        let blocks = window_blocks(&view, &who.window_id);
        let other_editors = blocks.iter().any(|b| {
            b.block_id != who.block_id && b.label == LABEL_EDITOR && b.placement == "placed"
        });
        if !other_editors {
            stop_guard(&who.window_id);
            set_sidebar_collapsed(&who.window_id, false);
            for b in &blocks {
                if b.block_id == who.block_id {
                    continue;
                }
                if is_rexbench_label(&b.label) && b.label != LABEL_TERM {
                    close_block(&b.block_id);
                }
            }
        }
    }
    focus_block(&who.block_id);
}

/// Non-destructively wrap the CURRENT Rex tab side-by-side around the caller's live terminal/agent!
/// Your running process stays 100% alive in `rb-term` on the right, with `rb-editor` beside it
/// and `rb-files` on the left, plus a live floating/minimizable drawer pill in `rb-editor`.
fn cmd_wrap(dir_arg: Option<&str>) {
    let Some(who) = whoami() else {
        eprintln!("rexbench: run this inside a Rex terminal");
        exit(1);
    };
    let raw_root = match dir_arg {
        Some(d) => fs::canonicalize(d).unwrap_or_else(|_| PathBuf::from(d)),
        None => terminal_cwd(&who.block_id)
            .map(PathBuf::from)
            .filter(|p| p.is_dir())
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))),
    };
    if !raw_root.is_dir() {
        eprintln!("rexbench: not a directory: {}", raw_root.display());
        exit(1);
    }
    let root = git::toplevel(&raw_root).unwrap_or(raw_root);

    // If the caller pane isn't already a workbench pane, save its original label and claim it as
    // `rb-term` so the live coding agent / shell stays 100% intact right beside the editor!
    if let Some(view) = session_view(&who.session_id) {
        let blocks = window_blocks(&view, &who.window_id);
        let caller_label = blocks
            .iter()
            .find(|b| b.block_id == who.block_id)
            .map(|b| b.label.as_str())
            .unwrap_or("");
        if !is_rexbench_label(caller_label) {
            if !caller_label.is_empty() {
                save_block_orig_label(&who.block_id, caller_label);
            }
            rename_block(&who.block_id, LABEL_TERM);
        }
    }

    set_sidebar_collapsed(&who.window_id, false);
    if let Some(ed_id) = ensure_layout(&who.session_id, &who.window_id, &who.block_id, &root, false) {
        save_focused_editor(&who.window_id, &ed_id);
        start_guard(&who.session_id, &who.window_id, &root);
        focus_block(&who.block_id);
        broadcast_external_terms(&who.session_id, &who.window_id);
    }
}

/// Unwrap the current Rexbench tab back into a plain terminal tab!
/// Stops the guard, cleanly exits any in-place `rb-editor` back to its shell (never killing it!),
/// docks any floating/minimized `rb-term` back into the tiled layout, restores original pane labels,
/// and closes workbench chrome without touching or restarting your live terminal or coding agent.
fn cmd_unwrap() {
    let Some(who) = whoami() else {
        eprintln!("rexbench: run this inside a Rex terminal");
        exit(1);
    };
    stop_guard(&who.window_id);
    set_sidebar_collapsed(&who.window_id, false);
    let Some(view) = session_view(&who.session_id) else {
        return;
    };
    let blocks = window_blocks(&view, &who.window_id);

    // 1. Check for an in-place `rb-editor` (which runs inside the user's shell pane).
    let mut inplace_block: Option<String> = None;
    for b in &blocks {
        if b.label == LABEL_EDITOR && b.placement == "placed" && is_inplace_editor(&b.block_id) {
            inplace_block = Some(b.block_id.clone());
            break;
        }
    }

    // 2. Find surviving terminal pane(s), including floating/minimized `rb-term` blocks!
    let mut keep_term: Option<String> = inplace_block.clone();
    let mut floating_terms: Vec<(String, String, String)> = Vec::new();
    for b in &blocks {
        if b.label == LABEL_TERM {
            let orig = take_block_orig_label(&b.block_id).unwrap_or_else(|| "shell".to_string());
            rename_block(&b.block_id, &orig);
            if b.layer_kind == "floating" {
                floating_terms.push((b.block_id.clone(), b.layer_id.clone(), b.layer_state.clone()));
            }
            if keep_term.is_none() {
                keep_term = Some(b.block_id.clone());
            }
        } else if !is_rexbench_label(&b.label)
            && b.placement == "placed"
            && b.layer_kind == "tiled"
            && keep_term.is_none()
        {
            keep_term = Some(b.block_id.clone());
        }
    }

    // If any wrapped `rb-term` was floating or minimized, dock it back into the tiled layout
    // BEFORE closing `rb-editor`/`rb-files` so the tab never becomes an empty tiled canvas!
    if !floating_terms.is_empty() {
        let tiled_anchor = blocks
            .iter()
            .find(|b| b.layer_kind == "tiled" && b.placement == "placed")
            .map(|b| b.block_id.clone());
        for (bid, lid, lstate) in floating_terms {
            if lstate == "minimized" && !lid.is_empty() {
                set_layer_state(&who.session_id, &lid, "normal");
            }
            if let Some(ref anchor) = tiled_anchor {
                let _ = move_block_api(&who.session_id, &bid, anchor, "horizontal", "after", 0.50);
            }
        }
    }

    // If user previously closed the terminal (and there is no in-place shell), open a plain shell
    // before closing workbench panes so we never close the last pane in the tab.
    if keep_term.is_none() {
        let root = resolve_root(&who.window_id).unwrap_or_else(|| PathBuf::from("."));
        let env = pane_env(&root, None);
        if let Some(anchor) = blocks
            .iter()
            .find(|b| b.layer_kind == "tiled")
            .or_else(|| blocks.first())
            .map(|b| b.block_id.as_str())
        {
            keep_term = new_split(
                &who.session_id,
                anchor,
                "vertical",
                "after",
                0.5,
                "shell",
                &root,
                &env,
                None,
                true,
            );
        }
    }

    for b in &blocks {
        if Some(&b.block_id) == keep_term.as_ref() {
            continue;
        }
        if is_inplace_editor(&b.block_id) {
            let _ = send_msg(&pane_socket(&b.block_id), &IpcMsg::ClosePane);
            continue;
        }
        if is_rexbench_label(&b.label) && b.label != LABEL_TERM {
            close_block(&b.block_id);
        }
    }

    // If the surviving pane is an in-place editor, ask it to exit cleanly back to its shell prompt.
    if let Some(ref inp) = inplace_block {
        let _ = send_msg(&pane_socket(inp), &IpcMsg::ClosePane);
    }

    if let Some(ref t) = keep_term {
        focus_block(t);
    }
}

const AGENT_DRAWER_BOUNDS: [f64; 4] = [0.06, 0.12, 0.88, 0.80];

/// Toggle, float, minimize, or dock a wrapped external terminal / coding agent (`rb-term`).
fn cmd_agent(args: &[String]) {
    let Some(who) = whoami() else {
        eprintln!("rexbench: run this inside a Rex terminal");
        exit(1);
    };
    let mut action = "toggle";
    let mut target_block: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--block" => {
                if let Some(v) = args.get(i + 1) {
                    target_block = Some(v.clone());
                    i += 1;
                }
            }
            other => action = other,
        }
        i += 1;
    }

    let Some(view) = session_view(&who.session_id) else {
        return;
    };
    let blocks = window_blocks(&view, &who.window_id);
    let term = target_block
        .as_deref()
        .and_then(|id| blocks.iter().find(|b| b.block_id == id))
        .or_else(|| blocks.iter().find(|b| b.block_id == who.block_id && b.label == LABEL_TERM))
        .or_else(|| blocks.iter().find(|b| b.label == LABEL_TERM));
    let Some(term) = term.cloned() else {
        return;
    };

    let editor_anchor = target_editor(&who.session_id, &who.window_id, &who.block_id).or_else(|| {
        blocks
            .iter()
            .find(|b| {
                b.block_id != term.block_id
                    && b.layer_kind == "tiled"
                    && b.placement == "placed"
                    && b.label != LABEL_SIDEBAR
            })
            .map(|b| b.block_id.clone())
    });
    let has_other_visible = blocks.iter().any(|b| {
        b.block_id != term.block_id
            && b.placement == "placed"
            && (b.layer_kind == "tiled" || b.layer_state != "minimized")
    });

    let is_floating = term.layer_kind == "floating";
    let is_minimized = is_floating && term.layer_state == "minimized";

    match action {
        "toggle" => {
            if is_minimized {
                set_layer_state(&who.session_id, &term.layer_id, "normal");
                focus_block(&term.block_id);
            } else if is_floating {
                if has_other_visible {
                    set_layer_state(&who.session_id, &term.layer_id, "minimized");
                    if let Some(ref ed) = editor_anchor {
                        focus_block(ed);
                    }
                }
            } else if has_other_visible {
                if let Some(lid) = float_block(&who.session_id, &term.block_id, AGENT_DRAWER_BOUNDS) {
                    set_layer_state(&who.session_id, &lid, "minimized");
                    if let Some(ref ed) = editor_anchor {
                        focus_block(ed);
                    }
                }
            }
        }
        "float" | "show" => {
            if is_minimized {
                set_layer_state(&who.session_id, &term.layer_id, "normal");
                focus_block(&term.block_id);
            } else if !is_floating {
                if float_block(&who.session_id, &term.block_id, AGENT_DRAWER_BOUNDS).is_some() {
                    focus_block(&term.block_id);
                }
            } else {
                focus_block(&term.block_id);
            }
        }
        "minimize" | "hide" => {
            if !has_other_visible {
                return;
            }
            if is_floating {
                if !is_minimized {
                    set_layer_state(&who.session_id, &term.layer_id, "minimized");
                }
            } else if let Some(lid) = float_block(&who.session_id, &term.block_id, AGENT_DRAWER_BOUNDS) {
                set_layer_state(&who.session_id, &lid, "minimized");
            }
            if let Some(ref ed) = editor_anchor {
                focus_block(ed);
            }
        }
        "dock-right" | "right" => {
            if let Some(ref anchor) = editor_anchor {
                if is_minimized {
                    set_layer_state(&who.session_id, &term.layer_id, "normal");
                }
                let _ = move_block_api(&who.session_id, &term.block_id, anchor, "horizontal", "after", 0.58);
                focus_block(&term.block_id);
            }
        }
        "dock-below" | "below" => {
            if let Some(ref anchor) = editor_anchor {
                if is_minimized {
                    set_layer_state(&who.session_id, &term.layer_id, "normal");
                }
                let _ = move_block_api(&who.session_id, &term.block_id, anchor, "vertical", "after", 0.62);
                focus_block(&term.block_id);
            }
        }
        _ => {
            eprintln!("usage: rexbench agent [toggle|float|minimize|dock-right|dock-below] [--block ID]");
            exit(1);
        }
    }

    broadcast_external_terms(&who.session_id, &who.window_id);
}

/// Collapse or expand the left file-tree sidebar in the current tab (`rexbench sidebar [toggle|hide|show]`).
fn cmd_sidebar(args: &[String]) {
    let Some(who) = whoami() else {
        eprintln!("rexbench: run this inside a Rex terminal");
        exit(1);
    };
    let mode = args.first().map(|s| s.as_str()).unwrap_or("toggle");
    let Some(view) = session_view(&who.session_id) else {
        return;
    };
    let blocks = window_blocks(&view, &who.window_id);
    let sidebar_id = blocks
        .iter()
        .find(|b| b.label == LABEL_SIDEBAR && b.placement == "placed")
        .map(|b| b.block_id.clone());
    let editors: Vec<String> = blocks
        .iter()
        .filter(|b| b.label == LABEL_EDITOR && b.placement == "placed")
        .map(|b| b.block_id.clone())
        .collect();

    let notify_editors = |collapsed: bool| {
        for ed in &editors {
            let _ = send_msg(&pane_socket(ed), &IpcMsg::SetSidebarCollapsed { collapsed });
        }
    };

    let want_hide = match mode {
        "hide" | "close" | "collapse" => true,
        "show" | "open" | "expand" => false,
        _ => sidebar_id.is_some(),
    };

    if want_hide {
        set_sidebar_collapsed(&who.window_id, true);
        notify_editors(true);
        if let Some(sb_id) = sidebar_id {
            if let Some(r) = sidebar_ratio(&view, &who.window_id, &sb_id) {
                save_sidebar_ratio(&who.window_id, r);
            }
            if who.block_id == sb_id {
                if let Some(target) = load_focused_editor(&who.window_id)
                    .filter(|id| editors.contains(id))
                    .or_else(|| editors.first().cloned())
                    .or_else(|| {
                        blocks
                            .iter()
                            .find(|b| b.placement == "placed" && b.block_id != sb_id)
                            .map(|b| b.block_id.clone())
                    })
                {
                    focus_block(&target);
                }
            }
            close_block(&sb_id);
        }
        return;
    }

    // Show / expand sidebar
    set_sidebar_collapsed(&who.window_id, false);
    if let Some(sb_id) = sidebar_id {
        notify_editors(false);
        focus_block(&sb_id);
        return;
    }

    let root = resolve_root(&who.window_id)
        .or_else(|| {
            terminal_cwd(&who.block_id)
                .map(PathBuf::from)
                .filter(|p| p.is_dir())
        })
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let root = git::toplevel(&root).unwrap_or(root);
    let bin = self_bin();
    let mut cmd = vec![bin, "_sidebar".into()];
    // Outside a workbench tab (no editor pane), follow the terminal's live working directory
    if editors.is_empty() {
        let term_anchor = blocks
            .iter()
            .find(|b| b.placement == "placed" && !is_rexbench_label(&b.label))
            .map(|b| b.block_id.clone())
            .unwrap_or_else(|| who.block_id.clone());
        cmd.push("--follow".into());
        cmd.push(term_anchor);
    }
    cmd.push(root.display().to_string());
    let env = pane_env(&root, None);
    let root_anchor = layout_root_anchor(&view, &who.window_id)
        .or_else(|| editors.first().cloned())
        .unwrap_or_else(|| who.block_id.clone());
    let has_tiled_term = blocks
        .iter()
        .any(|b| b.label == LABEL_TERM && b.placement == "placed" && b.layer_kind == "tiled");
    let default_ratio = if has_tiled_term { 0.22 } else { 0.27 };
    let sb_ratio = load_sidebar_ratio(&who.window_id).unwrap_or(default_ratio);
    if let Some(sb_id) = new_split(
        &who.session_id,
        &root_anchor,
        "horizontal",
        "before",
        sb_ratio,
        LABEL_SIDEBAR,
        &root,
        &env,
        Some(&cmd),
        true,
    ) {
        spawn_apply_sidebar_ratio(&who.session_id, &who.window_id, &sb_id, sb_ratio);
    }
    notify_editors(false);
}

/// Detached follow-up that reinforces the requested sidebar ratio via `session.resize_pane`
/// right after `session.new_split` mounts on Rex Mac App (which can snap a newly created split
/// back to 0.50 during initial layout).
fn spawn_apply_sidebar_ratio(session_id: &str, window_id: &str, sb_id: &str, ratio: f64) {
    let _ = Command::new(self_bin())
        .args([
            "_apply_sb_ratio",
            session_id,
            window_id,
            sb_id,
            &format!("{ratio:.4}"),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

fn cmd_apply_sb_ratio(session_id: &str, window_id: &str, sb_id: &str, want: f64) {
    let want = want.clamp(0.10, 0.60);
    // First pass after initial client mount (~150 ms): always send `session.resize_pane`
    // because Rex explicitly emits a fresh `session_view_changed` to update the client split.
    std::thread::sleep(Duration::from_millis(150));
    if let Some(view) = session_view(session_id) {
        if let Some(after) = sidebar_after_block(&view, window_id, sb_id) {
            let _ = resize_pane(session_id, "horizontal", sb_id, &after, want);
        } else {
            return;
        }
    } else {
        return;
    }
    // Second safety check (~280 ms later): if a remote client snapped it back to 0.50 during
    // layout settle (and the user didn't actually ask for ~0.50), re-apply once more.
    if (want - 0.50).abs() > 0.02 {
        std::thread::sleep(Duration::from_millis(280));
        if let Some(view) = session_view(session_id) {
            if sidebar_ratio(&view, window_id, sb_id).is_some_and(|r| (r - 0.50).abs() < 0.005) {
                if let Some(after) = sidebar_after_block(&view, window_id, sb_id) {
                    let _ = resize_pane(session_id, "horizontal", sb_id, &after, want);
                }
            }
        }
    }
}

/// Toggle workbench mode in the current tab: unwrap if already wrapped, else non-destructively wrap.
fn cmd_toggle(dir_arg: Option<&str>) {
    let Some(who) = whoami() else {
        eprintln!("rexbench: run this inside a Rex terminal");
        exit(1);
    };
    if let Some(view) = session_view(&who.session_id) {
        let blocks = window_blocks(&view, &who.window_id);
        let has_wb = blocks
            .iter()
            .any(|b| b.placement == "placed" && (b.label == LABEL_SIDEBAR || b.label == LABEL_EDITOR));
        if has_wb {
            cmd_unwrap();
            return;
        }
    }
    cmd_wrap(dir_arg);
}

/// Restart sidebar, editor, and guard with the latest binary while keeping your live terminal
/// (and any in-place shell editor!) untouched.
fn cmd_reload() {
    let Some(who) = whoami() else {
        eprintln!("rexbench: run this inside a Rex terminal");
        exit(1);
    };
    let root = resolve_root(&who.window_id).unwrap_or_else(|| PathBuf::from("."));
    stop_guard(&who.window_id);
    let mut skipped_inplace = false;
    if let Some(view) = session_view(&who.session_id) {
        let blocks = window_blocks(&view, &who.window_id);
        for b in &blocks {
            if b.placement == "placed" && (b.label == LABEL_SIDEBAR || b.label == LABEL_EDITOR) {
                if b.label == LABEL_EDITOR && is_inplace_editor(&b.block_id) {
                    skipped_inplace = true;
                    continue;
                }
                close_block(&b.block_id);
            }
        }
    }
    if skipped_inplace {
        eprintln!(
            "rexbench: kept in-place editor alive (unwrap with Cmd+Shift+B and re-run `rexbench` to upgrade it)."
        );
    }
    std::thread::sleep(Duration::from_millis(200));
    if let Some(_ed) = ensure_layout(&who.session_id, &who.window_id, &who.block_id, &root, true) {
        start_guard(&who.session_id, &who.window_id, &root);
        focus_block(&who.block_id);
        broadcast_external_terms(&who.session_id, &who.window_id);
    }
}

fn cmd_new(dir_arg: Option<&str>) {
    let Some(who) = whoami() else {
        eprintln!("rexbench: run this inside a Rex terminal");
        exit(1);
    };
    let root = match dir_arg {
        Some(d) => fs::canonicalize(d).unwrap_or_else(|_| PathBuf::from(d)),
        None => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
    };
    if !root.is_dir() {
        eprintln!("rexbench: not a directory: {}", root.display());
        exit(1);
    }

    // If already inside a workbench tab and invoked without `new`, repair it.
    if let Some(view) = session_view(&who.session_id) {
        let blocks = window_blocks(&view, &who.window_id);
        if blocks.iter().any(|b| is_rexbench_label(&b.label)) {
            let tab_root = resolve_root(&who.window_id).unwrap_or(root);
            if let Some(ed) = ensure_layout(&who.session_id, &who.window_id, &who.block_id, &tab_root, false) {
                start_guard(&who.session_id, &who.window_id, &tab_root);
                focus_block(&ed);
            }
            return;
        }
    }

    let title = root
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("rexbench");
    let mut env = pane_env(&root, None);
    env.push(("REXBENCH_INIT_TERM", "1".to_string()));
    let cmd = vec![self_bin(), "_editor".into(), root.display().to_string()];
    let Some((win_id, ed_id)) = new_window(title, &root, &env, &cmd) else {
        eprintln!("rexbench: failed to create Rex tab");
        exit(1);
    };
    rename_block(&ed_id, LABEL_EDITOR);
    save_focused_editor(&win_id, &ed_id);
    // Clean 2-pane VS Code layout: `rb-files` (left) | `rb-editor` (right, with embedded terminal tabs!)
    let _ = ensure_layout(&who.session_id, &win_id, &ed_id, &root, true);
    start_guard(&who.session_id, &win_id, &root);
    focus_block(&ed_id);
}

fn expand_tilde(spec: &str) -> String {
    if spec == "~" || spec.starts_with("~/") {
        if let Ok(home) = std::env::var("HOME") {
            if !home.is_empty() {
                return format!("{home}{}", &spec[1..]);
            }
        }
    }
    spec.to_string()
}

fn is_dir_target(spec: &str) -> bool {
    Path::new(&expand_tilde(spec)).is_dir()
}

fn cmd_update(extra_args: &[String]) {
    let mut want_reload = false;
    let mut pass_args: Vec<&str> = Vec::new();
    for a in extra_args {
        if a == "--reload" {
            want_reload = true;
        } else {
            pass_args.push(a.as_str());
        }
    }

    let repo = std::env::var("REXBENCH_REPO")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "NeejWeej/rexbench".to_string());
    let url = format!("https://raw.githubusercontent.com/{repo}/main/install.sh");
    eprintln!("rexbench: updating from v{VERSION} ({repo})...");

    let script = Command::new("curl")
        .args(["-fsSL", &url])
        .stdin(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .or_else(|| {
            Command::new("wget")
                .args(["-qO-", &url])
                .stdin(Stdio::null())
                .output()
                .ok()
                .filter(|o| o.status.success())
        });

    let Some(out) = script else {
        eprintln!("rexbench: failed to download installer from {url} (requires curl or wget)");
        exit(1);
    };

    let mut sh_cmd = Command::new("sh");
    sh_cmd
        .arg("-s")
        .arg("--")
        .args(&pass_args)
        .stdin(Stdio::piped())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    let Ok(mut child) = sh_cmd.spawn() else {
        eprintln!("rexbench: failed to launch sh");
        exit(1);
    };
    if let Some(mut stdin) = child.stdin.take() {
        use std::io::Write;
        let _ = stdin.write_all(&out.stdout);
    }
    let status = match child.wait() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("rexbench: installer error: {e}");
            exit(1);
        }
    };
    if !status.success() {
        exit(status.code().unwrap_or(1));
    }

    if let Some(who) = whoami() {
        if let Some(view) = session_view(&who.session_id) {
            let blocks = window_blocks(&view, &who.window_id);
            if blocks.iter().any(|b| is_rexbench_label(&b.label)) {
                if want_reload {
                    eprintln!("rexbench: reloading workbench panes with the new binary...");
                    let _ = Command::new(self_bin()).arg("reload").status();
                } else {
                    eprintln!(
                        "rexbench: tip — run 'rexbench reload' to refresh open panes (or pass --reload)."
                    );
                }
            }
        }
    }
}

fn cmd_open(spec: &str) {
    let Some(who) = whoami() else {
        eprintln!("rexbench: run this inside a Rex terminal");
        exit(1);
    };
    let spec = expand_tilde(spec);
    let spec = spec.as_str();
    let root = resolve_root(&who.window_id).unwrap_or_else(|| PathBuf::from("."));
    let (file_part, line, col) = if Path::new(spec).exists() {
        (spec.to_string(), None, None)
    } else {
        let (f, l, c) = parse_query(spec);
        // Preserve original case from spec before :line
        let orig = spec
            .rsplit_once(':')
            .filter(|(_, r)| !r.is_empty() && r.chars().all(|ch| ch.is_ascii_digit()))
            .map(|(left, _)| {
                left.rsplit_once(':')
                    .filter(|(_, m)| !m.is_empty() && m.chars().all(|ch| ch.is_ascii_digit()))
                    .map(|(b, _)| b)
                    .unwrap_or(left)
            })
            .unwrap_or(spec);
        let _ = f;
        (orig.to_string(), l, c)
    };
    let p = PathBuf::from(&file_part);
    let abs = if p.is_absolute() { p } else { root.join(p) };
    let abs = fs::canonicalize(&abs).unwrap_or(abs);
    if abs.is_dir() {
        return;
    }

    let msg = IpcMsg::Open {
        path: abs.display().to_string(),
        line,
        col,
        mode: None,
        diff_base: None,
        anchor: None,
        back_spot: None,
        focus: true,
    };

    // Fast path: reuse an existing live pane that already has this file open (0 subprocesses).
    for cand in open_target_candidates(&who.window_id, &abs, None, None) {
        if send_msg(&pane_socket(&cand), &msg) {
            save_focused_editor(&who.window_id, &cand);
            focus_block(&cand);
            return;
        }
    }

    let editor = target_editor(&who.session_id, &who.window_id, &who.block_id).or_else(|| {
        // Spawn an editor pane above the terminal (or right of caller)
        let env = pane_env(&root, None);
        let cmd = vec![self_bin(), "_editor".into(), root.display().to_string()];
        new_split(
            &who.session_id,
            &who.block_id,
            "vertical",
            "before",
            0.65,
            LABEL_EDITOR,
            &root,
            &env,
            Some(&cmd),
            true,
        )
    });

    if let Some(ed) = editor {
        let _ = send_msg_wait(&pane_socket(&ed), &msg, Duration::from_secs(4));
        save_focused_editor(&who.window_id, &ed);
        focus_block(&ed);
    }
}

fn cmd_split(spec: Option<&str>) {
    if matches!(spec, Some("--copy" | "--copy-right" | "--copy-below")) {
        let direction = if spec == Some("--copy-below") {
            "vertical"
        } else {
            "horizontal"
        };
        cmd_editor_ipc(IpcMsg::DuplicateSplit {
            direction: direction.to_string(),
        });
        return;
    }
    let Some(who) = whoami() else {
        exit(1);
    };
    let root = resolve_root(&who.window_id).unwrap_or_else(|| PathBuf::from("."));
    let ed = target_editor(&who.session_id, &who.window_id, &who.block_id)
        .or_else(|| ensure_layout(&who.session_id, &who.window_id, &who.block_id, &root, true));
    let Some(anchor) = ed else {
        return;
    };
    let env = pane_env(&root, None);
    let mut cmd = vec![self_bin(), "_editor".into(), root.display().to_string()];
    if let Some(s) = spec {
        cmd.push(s.to_string());
    }
    if let Some(new_ed) = new_split(
        &who.session_id,
        &anchor,
        "horizontal",
        "after",
        0.50,
        LABEL_EDITOR,
        &root,
        &env,
        Some(&cmd),
        true,
    ) {
        save_focused_editor(&who.window_id, &new_ed);
        focus_block(&new_ed);
    }
}

fn cmd_adopt(shell_block: &str) {
    let Some(who) = whoami() else {
        return;
    };
    let root = resolve_root(&who.window_id).unwrap_or_else(|| PathBuf::from("."));
    let env = pane_env(&root, None);
    let cmd = vec![self_bin(), "_editor".into(), root.display().to_string()];
    if let Some(new_ed) = new_split(
        &who.session_id,
        shell_block,
        "horizontal",
        "after",
        0.50,
        LABEL_EDITOR,
        &root,
        &env,
        Some(&cmd),
        true,
    ) {
        close_block(shell_block);
        save_focused_editor(&who.window_id, &new_ed);
        focus_block(&new_ed);
    }
}

fn cmd_term() {
    let Some(who) = whoami() else {
        exit(1);
    };
    // Prefer opening an instant 0ms embedded terminal tab inside the active `rb-editor`!
    if let Some(ed) = target_editor(&who.session_id, &who.window_id, &who.block_id) {
        if send_msg_wait(&pane_socket(&ed), &IpcMsg::NewTerminal, Duration::from_secs(2)) {
            focus_block(&ed);
            return;
        }
    }
    cmd_term_external();
}

fn cmd_term_external() {
    let Some(who) = whoami() else {
        exit(1);
    };
    let root = resolve_root(&who.window_id).unwrap_or_else(|| PathBuf::from("."));
    let env = pane_env(&root, None);
    let view = session_view(&who.session_id);
    let existing_term = view.as_ref().and_then(|v| {
        window_blocks(v, &who.window_id)
            .into_iter()
            .rev()
            .find(|b| b.label == LABEL_TERM && b.placement == "placed")
            .map(|b| b.block_id)
    });
    let spawned = if let Some(t) = existing_term {
        new_split(
            &who.session_id,
            &t,
            "horizontal",
            "after",
            0.50,
            LABEL_TERM,
            &root,
            &env,
            None,
            true,
        )
    } else {
        let anchor = view
            .as_ref()
            .and_then(|v| editor_area_anchor(v, &who.window_id))
            .unwrap_or_else(|| who.block_id.clone());
        new_split(
            &who.session_id,
            &anchor,
            "vertical",
            "after",
            0.70,
            LABEL_TERM,
            &root,
            &env,
            None,
            true,
        )
    };
    if let Some(b) = spawned {
        focus_block(&b);
    }
}

fn cmd_term_tab(sub: &[String]) {
    let action = sub.first().map(|s| s.as_str()).unwrap_or("new");
    match action {
        "new" => cmd_term(),
        "split" => cmd_term_external(),
        "toggle-split" => {
            if let Some(who) = whoami() {
                if let Some(ed) = target_editor(&who.session_id, &who.window_id, &who.block_id) {
                    let _ = send_msg_wait(
                        &pane_socket(&ed),
                        &IpcMsg::ToggleSplitTerm,
                        Duration::from_millis(800),
                    );
                    focus_block(&ed);
                }
            }
        }
        _ => {
            eprintln!("usage: rexbench term-tab [new|split|toggle-split]");
            exit(1);
        }
    }
}

fn cmd_live(args: &[String]) {
    let Some(who) = whoami() else {
        eprintln!("rexbench: run this inside a Rex terminal");
        exit(1);
    };
    let arg = args.first().map(|s| s.as_str());
    let stop_only = arg == Some("stop");
    let root = resolve_root(&who.window_id).unwrap_or_else(|| PathBuf::from("."));
    let path = if stop_only {
        None
    } else {
        arg.map(|s| {
            let p = PathBuf::from(expand_tilde(s));
            let full = if p.is_absolute() { p } else { root.join(p) };
            full.display().to_string()
        })
    };
    let ed = target_editor(&who.session_id, &who.window_id, &who.block_id).or_else(|| {
        if stop_only {
            None
        } else {
            ensure_layout(&who.session_id, &who.window_id, &who.block_id, &root, false)
        }
    });
    if let Some(ed) = ed {
        let _ = send_msg_wait(
            &pane_socket(&ed),
            &IpcMsg::ToggleLiveServer { path, stop_only },
            Duration::from_secs(2),
        );
    }
}

fn cmd_whereami() -> i32 {
    let has_rex_env = !std::env::var("REX_BLOCK").unwrap_or_default().is_empty()
        || (!std::env::var("REX_SESSION").unwrap_or_default().is_empty()
            && !std::env::var("REXBENCH_WINDOW").unwrap_or_default().is_empty());
    if !has_rex_env {
        println!("Not inside Rexbench: this terminal is not a Rex pane.");
        return 1;
    }
    let Some(who) = whoami() else {
        println!("Not inside Rexbench: cannot reach Rex server.");
        return 1;
    };
    let Some(view) = session_view(&who.session_id) else {
        println!("Not inside Rexbench: cannot inspect session.");
        return 1;
    };
    let blocks = window_blocks(&view, &who.window_id);
    let my_label = blocks
        .iter()
        .find(|b| b.block_id == who.block_id)
        .map(|b| b.label.as_str())
        .unwrap_or("");
    let has_rb = blocks.iter().any(|b| is_rexbench_label(&b.label));
    if !is_rexbench_label(my_label) && !has_rb {
        println!("Not inside Rexbench: this Rex tab ({}) has no workbench panes.", who.window_id);
        return 1;
    }
    let root = resolve_root(&who.window_id)
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "unknown".into());
    println!("Inside a Rexbench tab.");
    println!("  tab:     {} (the user's workbench; don't close or restart its panes)", who.window_id);
    println!("  project: {root}");
    println!("  pane:    {} ({})", who.block_id, if my_label.is_empty() { "unlabeled" } else { my_label });
    0
}

fn cmd_modal(label: &str, bounds: [f64; 4], toggle: bool, subcmd: &str, extra: &[String]) {
    let Some(who) = whoami() else {
        eprintln!("rexbench: run this inside a Rex terminal");
        exit(1);
    };
    let root = resolve_root(&who.window_id).unwrap_or_else(|| PathBuf::from("."));
    let env = pane_env(&root, Some(&who.block_id));
    let mut cmd = vec![self_bin(), subcmd.to_string(), root.display().to_string()];
    cmd.extend_from_slice(extra);
    if toggle {
        toggle_float(&who.session_id, &who.window_id, label, bounds, &root, &env, &cmd);
    } else {
        new_float(&who.session_id, &who.window_id, label, bounds, &root, &env, &cmd);
    }
}

fn cmd_compare() {
    let Some(who) = whoami() else {
        exit(1);
    };
    let sb = session_view(&who.session_id).and_then(|v| {
        window_blocks(&v, &who.window_id)
            .into_iter()
            .find(|b| b.label == LABEL_SIDEBAR && b.placement == "placed")
            .map(|b| b.block_id)
    });
    let mut extra = Vec::new();
    if let Some(s) = sb {
        extra.push(s);
    }
    cmd_modal(LABEL_COMPARE, [0.08, 0.08, 0.84, 0.78], false, "_compare", &extra);
}

fn cmd_palette(initial_query: &str) {
    let Some(who) = whoami() else {
        eprintln!("rexbench: run this inside a Rex terminal");
        exit(1);
    };
    let editor = target_editor(&who.session_id, &who.window_id, &who.block_id);
    let file = editor
        .as_deref()
        .and_then(load_current_file)
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    let extra = vec![file, initial_query.to_string()];
    cmd_modal(LABEL_PALETTE, [0.10, 0.08, 0.80, 0.72], false, "_palette", &extra);
}

fn cmd_history() {
    let Some(who) = whoami() else {
        exit(1);
    };
    let editor = target_editor(&who.session_id, &who.window_id, &who.block_id);
    let file = editor
        .as_deref()
        .and_then(load_current_file)
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    let mut extra = vec![file];
    if let Some(ed) = editor {
        extra.push(ed);
    }
    cmd_modal(LABEL_HISTORY, [0.06, 0.06, 0.88, 0.85], false, "_history", &extra);
}

fn cmd_editor_ipc(msg: IpcMsg) {
    let Some(who) = whoami() else {
        return;
    };
    let refocus_sender = !matches!(
        msg,
        IpcMsg::GoToDef | IpcMsg::GoBack | IpcMsg::PopOut | IpcMsg::DuplicateSplit { .. }
    );
    if let Some(ed) = target_editor(&who.session_id, &who.window_id, &who.block_id) {
        let _ = send_msg_wait(&pane_socket(&ed), &msg, Duration::from_secs(2));
        if refocus_sender {
            focus_block(&ed);
        }
    }
}

fn cmd_settings() {
    let Some(who) = whoami() else {
        return;
    };
    let ed = target_editor(&who.session_id, &who.window_id, &who.block_id).or_else(|| {
        let root = resolve_root(&who.window_id).unwrap_or_else(|| PathBuf::from("."));
        ensure_layout(&who.session_id, &who.window_id, &who.block_id, &root, false)
    });
    if let Some(ed) = ed {
        let _ = send_msg_wait(&pane_socket(&ed), &IpcMsg::OpenSettings, Duration::from_secs(2));
        focus_block(&ed);
    }
}

fn parse_file_spec(spec: &str, root: &Path) -> (PathBuf, Option<usize>, Option<usize>) {
    if Path::new(spec).exists() {
        return (PathBuf::from(spec), None, None);
    }
    let (_, line, col) = parse_query(spec);
    let mut base = spec;
    if col.is_some() {
        if let Some((l, _)) = base.rsplit_once(':') {
            base = l;
        }
    }
    if line.is_some() {
        if let Some((l, _)) = base.rsplit_once(':') {
            base = l;
        }
    }
    let p = PathBuf::from(base);
    let full = if p.is_absolute() { p } else { root.join(p) };
    (full, line, col)
}

fn main() {
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--inspect-json")) {
        exit(inspect::run());
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cmd = args.first().map(|s| s.as_str()).unwrap_or("");

    match cmd {
        "-h" | "--help" => usage(),
        "-V" | "--version" | "version" => {
            println!("rexbench {VERSION}");
        }
        "whereami" => exit(cmd_whereami()),
        "doctor" => exit(doctor::run_doctor()),
        "update" | "upgrade" => cmd_update(&args[1..]),
        "open" => {
            if let Some(spec) = args.get(1) {
                cmd_open(spec);
            } else {
                eprintln!("usage: rexbench open FILE[:LINE[:COL]]");
                exit(1);
            }
        }
        "palette" => cmd_palette(&args[1..].join(" ")),
        "symbols" => cmd_palette("@"),
        "grep" | "search" => {
            let q = args[1..].join(" ");
            cmd_modal(LABEL_SEARCH, [0.05, 0.05, 0.90, 0.88], false, "_search", &[q]);
        }
        "git" => cmd_modal(LABEL_GIT, [0.04, 0.04, 0.92, 0.90], true, "_git", &[]),
        "compare" => cmd_compare(),
        "history" => cmd_history(),
        "settings" => cmd_settings(),
        "help" => cmd_modal(LABEL_HELP, [0.14, 0.08, 0.72, 0.82], true, "_help", &[]),
        "split" => cmd_split(args.get(1).map(|s| s.as_str())),
        "sidebar" => cmd_sidebar(&args[1..]),
        "live" => cmd_live(&args[1..]),
        "term" => cmd_term(),
        "term-tab" => cmd_term_tab(&args[1..]),
        "fix" => {
            if let Some(who) = whoami() {
                set_sidebar_collapsed(&who.window_id, false);
                let root = resolve_root(&who.window_id).unwrap_or_else(|| PathBuf::from("."));
                if let Some(ed) = ensure_layout(&who.session_id, &who.window_id, &who.block_id, &root, false) {
                    start_guard(&who.session_id, &who.window_id, &root);
                    focus_block(&ed);
                }
            }
        }
        "def" => cmd_editor_ipc(IpcMsg::GoToDef),
        "back" => cmd_editor_ipc(IpcMsg::GoBack),
        "popout" => cmd_editor_ipc(IpcMsg::PopOut),
        "_heal" => {
            if let Some(who) = whoami() {
                let root = resolve_root(&who.window_id).unwrap_or_else(|| PathBuf::from("."));
                let _ = ensure_layout(&who.session_id, &who.window_id, &who.block_id, &root, true);
            }
        }
        "_adopt" => {
            if let Some(blk) = args.get(1) {
                cmd_adopt(blk);
            }
        }
        "_guard" => {
            if args.len() >= 4 {
                guard::run_guard(args[1].clone(), args[2].clone(), PathBuf::from(&args[3]));
            }
        }
        "_apply_sb_ratio" => {
            if args.len() >= 5 {
                if let Ok(r) = args[4].parse::<f64>() {
                    cmd_apply_sb_ratio(&args[1], &args[2], &args[3], r);
                }
            }
        }
        "_sidebar" => {
            let mut root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            let mut follow = None;
            let mut find = false;
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--follow" => {
                        if let Some(v) = args.get(i + 1) {
                            follow = Some(v.clone());
                            i += 1;
                        }
                    }
                    "--find" => find = true,
                    other => root = PathBuf::from(other),
                }
                i += 1;
            }
            let _ = sidebar::run_sidebar(root, follow, find);
        }
        "_editor" => {
            let root = args
                .get(1)
                .map(PathBuf::from)
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
            let files: Vec<(PathBuf, Option<usize>, Option<usize>)> = args
                .iter()
                .skip(2)
                .map(|s| parse_file_spec(s, &root))
                .collect();
            let _ = editor::run_editor(root, files);
        }
        "_palette" => {
            let root = args
                .get(1)
                .map(PathBuf::from)
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
            let active_file = args
                .get(2)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from);
            let initial_query = args.get(3).cloned().unwrap_or_default();
            let _ = modals::run_palette(root, active_file, initial_query);
        }
        "_search" => {
            let root = args
                .get(1)
                .map(PathBuf::from)
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
            let q = args.get(2).cloned().unwrap_or_default();
            let _ = modals::run_search(root, q);
        }
        "_git" => {
            let root = args
                .get(1)
                .map(PathBuf::from)
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
            let _ = modals::run_git_modal(root);
        }
        "_compare" => {
            let root = args
                .get(1)
                .map(PathBuf::from)
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
            let sb = args.get(2).cloned();
            let _ = modals::run_compare_modal(root, sb);
        }
        "_history" => {
            let root = args
                .get(1)
                .map(PathBuf::from)
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
            let file = args.get(2).map(PathBuf::from).unwrap_or_default();
            let origin = args.get(3).cloned();
            let _ = modals::run_history_modal(root, file, origin);
        }
        "_help" => {
            let _ = modals::run_help_modal();
        }
        "here" => {
            let wrap_flag = args.iter().skip(1).any(|a| a == "--wrap");
            let dir = args
                .iter()
                .skip(1)
                .find(|a| !a.starts_with('-'))
                .map(|s| s.as_str());
            if wrap_flag {
                cmd_wrap(dir);
            } else {
                cmd_inplace(dir);
            }
        }
        "attach" | "wrap" => cmd_wrap(args.get(1).map(|s| s.as_str())),
        "unwrap" | "detach" => cmd_unwrap(),
        "toggle" => cmd_toggle(args.get(1).map(|s| s.as_str())),
        "agent" | "drawer" => cmd_agent(&args[1..]),
        "reload" => cmd_reload(),
        "new" => cmd_new(args.get(1).map(|s| s.as_str())),
        "" => cmd_inplace(None),
        "." | "./" => cmd_inplace(Some(".")),
        other if other.starts_with('-') => {
            eprintln!("rexbench: unknown option: {other}");
            usage();
            exit(1);
        }
        other => {
            if is_dir_target(other) {
                let expanded = expand_tilde(other);
                cmd_new(Some(&expanded));
            } else {
                cmd_open(other);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_expand_tilde_and_target_routing() {
        let dir = std::env::temp_dir().join(format!("rexbench-cli-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("config");
        fs::write(&file, "Host example\n").unwrap();

        assert!(is_dir_target(&dir.display().to_string()));
        assert!(!is_dir_target(&file.display().to_string()));
        assert!(!is_dir_target(&format!("{}:12", file.display())));

        if let Ok(home) = std::env::var("HOME") {
            if !home.is_empty() {
                assert_eq!(expand_tilde("~/.ssh/config"), format!("{home}/.ssh/config"));
                assert_eq!(expand_tilde("~"), home);
            }
        }
        assert_eq!(expand_tilde("/etc/hosts"), "/etc/hosts");

        let _ = fs::remove_dir_all(&dir);
    }
}
