//! Cross-platform per-tab background guard for full Rexbench workbench tabs.
//! Zero `/proc` dependencies — works identically on Linux and macOS Rex servers.
//!
//! Responsibilities:
//! - Remembers last-focused `rb-editor` pane for the tab.
//! - Replaces a plain `shell` pane split off an `rb-editor` with a new `rb-editor`.
//! - Closes duplicate `rb-files` panes brought back by Undo Close.
//! - Heals accidentally closed `rb-files` or `rb-editor` panes after a brief grace window.
//! - Notifies the sidebar when the terminal is closed so `[ + Term ]` lights up.
//! - Exits cleanly when the tab or session is gone.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::ipc::{
    ExternalTermInfo, IpcMsg, clear_sidebar_ratio, clear_window_editors, is_sidebar_collapsed,
    load_current_file, pane_socket, save_focused_editor, save_sidebar_ratio, save_window_editors,
    send_msg, set_sidebar_collapsed,
};
use crate::rex::{
    LABEL_COMPARE, LABEL_EDITOR, LABEL_GIT, LABEL_HISTORY, LABEL_SEARCH, LABEL_SIDEBAR,
    active_window_id, close_block, focused_block_in_window, is_rexbench_label, list_sessions,
    query_external_terms_from_view, session_view, set_mac_sidebar_swipe, sidebar_ratio,
    window_blocks, window_exists,
};

struct Guard {
    session: String,
    window: String,
    root: PathBuf,
    seen: Option<HashSet<String>>,
    heal_after: Option<Instant>,
    last_heal: Instant,
    last_focused_editor: Option<String>,
    last_has_sidebar: Option<bool>,
    last_sidebar_ratio: Option<f64>,
    sidebar_appeared_at: Option<Instant>,
    last_ext_terms: Option<Vec<ExternalTermInfo>>,
    last_editor_ids: Vec<String>,
    anchor: Option<String>,
    swipe_disabled: bool,
    swipe_backoff_until: Option<Instant>,
}

impl Guard {
    fn new(session: String, window: String, root: PathBuf) -> Self {
        Self {
            session,
            window,
            root,
            seen: None,
            heal_after: None,
            last_heal: Instant::now() - Duration::from_secs(10),
            last_focused_editor: None,
            last_has_sidebar: None,
            last_sidebar_ratio: None,
            sidebar_appeared_at: None,
            last_ext_terms: None,
            last_editor_ids: Vec::new(),
            anchor: None,
            swipe_disabled: false,
            swipe_backoff_until: None,
        }
    }

    fn sync_sidebar_swipe(&mut self, want_off: bool) {
        if want_off == self.swipe_disabled {
            return;
        }
        if want_off {
            if self
                .swipe_backoff_until
                .is_some_and(|until| Instant::now() < until)
            {
                return;
            }
            if set_mac_sidebar_swipe(&self.session, "off") {
                self.swipe_disabled = true;
            } else {
                // Remote Control is off (or no Mac app client); back off silently for 60s.
                self.swipe_backoff_until = Some(Instant::now() + Duration::from_secs(60));
            }
        } else {
            let _ = set_mac_sidebar_swipe(&self.session, "swipe");
            self.swipe_disabled = false;
        }
    }

    fn restore_swipe_on_exit(&mut self) {
        if self.swipe_disabled {
            let _ = set_mac_sidebar_swipe(&self.session, "swipe");
            self.swipe_disabled = false;
        }
    }

    fn spawn_self(&self, args: &[&str], block_id: &str) {
        let bin = std::env::current_exe()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| "rexbench".into());
        let _ = Command::new(bin)
            .args(args)
            .env("REX_BLOCK", block_id)
            .env("REXBENCH_ROOT", &self.root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }

    /// Inspect the tab once. Returns `false` when the guard should exit.
    fn check(&mut self) -> bool {
        let Some(view) = session_view(&self.session) else {
            if let Some(sessions) = list_sessions() {
                if !sessions.contains(&self.session) {
                    return false;
                }
            }
            return true;
        };
        if !window_exists(&view, &self.window) {
            set_sidebar_collapsed(&self.window, false);
            clear_sidebar_ratio(&self.window);
            clear_window_editors(&self.window);
            self.restore_swipe_on_exit();
            return false;
        }
        let blocks = window_blocks(&view, &self.window);
        if !blocks.iter().any(|b| is_rexbench_label(&b.label)) {
            set_sidebar_collapsed(&self.window, false);
            clear_window_editors(&self.window);
            self.restore_swipe_on_exit();
            return false;
        }

        let labels: HashMap<String, String> = blocks
            .iter()
            .map(|b| (b.block_id.clone(), b.label.clone()))
            .collect();

        let mut in_scrollable_editor = false;
        let is_active_tab = active_window_id(&view).as_deref() == Some(self.window.as_str());
        let mut newly_focused_editor: Option<String> = None;
        if let Some(focused) = focused_block_in_window(&view, &self.window) {
            let flabel = labels.get(&focused).map(|s| s.as_str());
            if flabel == Some(LABEL_EDITOR) {
                save_focused_editor(&self.window, &focused);
                if self.last_focused_editor.as_deref() != Some(focused.as_str()) {
                    self.last_focused_editor = Some(focused.clone());
                    newly_focused_editor = Some(focused.clone());
                }
            }
            if is_active_tab
                && matches!(
                    flabel,
                    Some(LABEL_EDITOR | LABEL_GIT | LABEL_HISTORY | LABEL_COMPARE | LABEL_SEARCH)
                )
            {
                in_scrollable_editor = true;
            }
        }
        self.sync_sidebar_swipe(in_scrollable_editor);

        // Adopt any plain `shell` pane newly split off an editor pane
        let pairs = tiled_leaves_with_siblings(&view, &self.window);
        if self.seen.is_none() {
            self.seen = Some(pairs.iter().map(|(b, _)| b.clone()).collect());
        }
        let mut to_adopt = Vec::new();
        if let Some(ref mut seen) = self.seen {
            for (blk, sibling) in pairs {
                if seen.insert(blk.clone()) {
                    let is_shell = labels.get(&blk).map(|s| s.as_str()) == Some("shell");
                    let sib_editor = sibling
                        .as_deref()
                        .and_then(|s| labels.get(s))
                        .map(|s| s.as_str())
                        == Some(LABEL_EDITOR);
                    if is_shell && sib_editor {
                        to_adopt.push(blk);
                    }
                }
            }
        }
        for blk in to_adopt {
            self.spawn_self(&["_adopt", &blk], &blk);
        }

        // Close duplicate sidebars from Undo Close
        let mut sidebars: Vec<String> = blocks
            .iter()
            .filter(|b| b.label == LABEL_SIDEBAR && b.placement == "placed")
            .map(|b| b.block_id.clone())
            .collect();
        sidebars.sort();
        for extra in sidebars.iter().skip(1) {
            close_block(extra);
        }

        let has_sidebar = !sidebars.is_empty();
        if has_sidebar && self.last_has_sidebar != Some(true) {
            self.sidebar_appeared_at = Some(Instant::now());
            self.last_sidebar_ratio = None;
        } else if !has_sidebar {
            self.sidebar_appeared_at = None;
            self.last_sidebar_ratio = None;
        }
        // Continuously remember custom sidebar width whenever the user resizes the divider,
        // skipping the first 700 ms after mount so a client's transient 0.50 snap never overwrites
        // the saved width before `_apply_sb_ratio` settles.
        let past_mount_grace = self
            .sidebar_appeared_at
            .is_none_or(|t| t.elapsed() >= Duration::from_millis(700));
        if past_mount_grace {
            if let Some(sb_id) = sidebars.first() {
                if let Some(r) = sidebar_ratio(&view, &self.window, sb_id) {
                    if self
                        .last_sidebar_ratio
                        .is_none_or(|prev| (prev - r).abs() >= 0.002)
                    {
                        self.last_sidebar_ratio = Some(r);
                        save_sidebar_ratio(&self.window, r);
                    }
                }
            }
        }
        let mut editor_ids: Vec<String> = blocks
            .iter()
            .filter(|b| b.label == LABEL_EDITOR && b.placement == "placed")
            .map(|b| b.block_id.clone())
            .collect();
        editor_ids.sort();
        let has_editor = !editor_ids.is_empty();

        // Keep editor's `◧` sidebar toggle pill in sync whenever sidebar visibility changes
        if self.last_has_sidebar != Some(has_sidebar) {
            self.last_has_sidebar = Some(has_sidebar);
            if has_sidebar && is_sidebar_collapsed(&self.window) {
                set_sidebar_collapsed(&self.window, false);
            }
            for ed_id in &editor_ids {
                let _ = send_msg(
                    &pane_socket(ed_id),
                    &IpcMsg::SetSidebarCollapsed {
                        collapsed: !has_sidebar,
                    },
                );
            }
        }

        // Sync wrapped external terminal (`rb-term`) state & live OSC 7501 status to editors
        // whenever external terms change OR a new editor pane appears (0 extra subprocesses when
        // no `rb-term` exists in the tab).
        let ext_terms = query_external_terms_from_view(&view, &self.window);
        let editors_changed = editor_ids != self.last_editor_ids;
        if editors_changed {
            save_window_editors(&self.window, &editor_ids);
            let ed_msg = IpcMsg::SyncEditors {
                editor_ids: editor_ids.clone(),
            };
            for ed_id in &editor_ids {
                let _ = send_msg(&pane_socket(ed_id), &ed_msg);
            }
        }
        if self.last_ext_terms.as_ref() != Some(&ext_terms) || editors_changed {
            self.last_ext_terms = Some(ext_terms.clone());
            self.last_editor_ids = editor_ids.clone();
            let msg = IpcMsg::SyncExternalTerms { terms: ext_terms };
            for ed_id in &editor_ids {
                let _ = send_msg(&pane_socket(ed_id), &msg);
            }
        }

        // Sync sidebar active-file highlight when switching focus between split editor panes
        if let Some(ed_blk) = newly_focused_editor {
            if let Some(path) = load_current_file(&ed_blk) {
                if let Some(sb) = sidebars.first() {
                    let _ = send_msg(
                        &pane_socket(sb),
                        &IpcMsg::Reveal {
                            path: path.display().to_string(),
                        },
                    );
                }
            }
        }

        let want_sidebar = !is_sidebar_collapsed(&self.window);
        if (want_sidebar && !has_sidebar) || !has_editor {
            if self.heal_after.is_none() {
                self.heal_after = Some(Instant::now() + Duration::from_secs(1));
            }
        } else {
            self.heal_after = None;
        }

        self.anchor = blocks.first().map(|b| b.block_id.clone());
        true
    }

    fn maybe_heal(&mut self) {
        let Some(due) = self.heal_after else {
            return;
        };
        if Instant::now() < due || self.last_heal.elapsed() < Duration::from_secs(3) {
            return;
        }
        self.heal_after = None;
        if !self.check() || self.heal_after.is_none() {
            return;
        }
        self.heal_after = None;
        self.last_heal = Instant::now();
        if let Some(ref anchor) = self.anchor {
            self.spawn_self(&["_heal"], anchor);
        }
    }
}

fn tiled_leaves_with_siblings(view: &Value, window_id: &str) -> Vec<(String, Option<String>)> {
    let mut out = Vec::new();
    let Some(win) = view
        .get("windows")
        .and_then(|w| w.as_array())
        .and_then(|arr| arr.iter().find(|w| w.get("window_id").and_then(|s| s.as_str()) == Some(window_id)))
    else {
        return out;
    };
    let Some(layout) = win
        .get("layers")
        .and_then(|l| l.as_array())
        .and_then(|arr| arr.iter().find(|l| l.get("kind").and_then(|s| s.as_str()) == Some("tiled")))
        .and_then(|l| l.get("layout"))
    else {
        return out;
    };

    fn walk(n: &Value, sibling: Option<&str>, out: &mut Vec<(String, Option<String>)>) {
        if let Some(id) = n.get("block_id").and_then(|s| s.as_str()) {
            out.push((id.to_string(), sibling.map(String::from)));
            return;
        }
        if let Some(s) = n.get("split") {
            let before = s.get("before");
            let after = s.get("after");
            let after_leaf = after.and_then(|a| a.get("block_id")).and_then(|x| x.as_str());
            let before_leaf = before.and_then(|b| b.get("block_id")).and_then(|x| x.as_str());
            if let Some(b) = before {
                walk(b, after_leaf, out);
            }
            if let Some(a) = after {
                walk(a, before_leaf, out);
            }
        }
    }

    walk(layout, None, &mut out);
    out
}

pub fn run_guard(session: String, window: String, root: PathBuf) {
    let mut guard = Guard::new(session.clone(), window, root);
    if !guard.check() {
        return;
    }

    loop {
        let Ok(mut child) = crate::rex::rex_cmd()
            .args(["events", "-s", &session, "--json"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        else {
            thread::sleep(Duration::from_secs(2));
            if !guard.check() {
                return;
            }
            continue;
        };

        let Some(stdout) = child.stdout.take() else {
            let _ = child.kill();
            return;
        };

        let (tx, rx) = std::sync::mpsc::channel::<bool>();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if (line.contains("session_view_changed")
                    || line.contains("program_status_changed")
                    || line.contains("process_changed"))
                    && tx.send(true).is_err()
                {
                    break;
                }
            }
        });

        loop {
            let has_ext_terms = guard
                .last_ext_terms
                .as_ref()
                .is_some_and(|v| !v.is_empty());
            let ev = if let Some(due) = guard.heal_after {
                let wait = due
                    .saturating_duration_since(Instant::now())
                    .max(Duration::from_millis(50));
                match rx.recv_timeout(wait) {
                    Ok(_) => Some(true),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        guard.maybe_heal();
                        continue;
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => None,
                }
            } else if has_ext_terms {
                // Lightweight 2.5s refresh while a wrapped `rb-term` / agent exists in the tab so
                // foreground program name & OSC 7501 status stay fresh even without process events.
                match rx.recv_timeout(Duration::from_millis(2500)) {
                    Ok(_) => Some(true),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Some(true),
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => None,
                }
            } else {
                // Zero idle CPU wakeups when no external wrapped terminal exists!
                rx.recv().ok()
            };
            let Some(_) = ev else {
                break;
            };
            // Drain bursts
            while rx.try_recv().is_ok() {}
            if !guard.check() {
                let _ = child.kill();
                return;
            }
        }
        let _ = child.kill();
        thread::sleep(Duration::from_secs(2));
        if !guard.check() {
            return;
        }
    }
}
