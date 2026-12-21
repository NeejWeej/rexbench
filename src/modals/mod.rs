//! Unified floating modals (all sharing Rexbench's live light/dark theme and mouse-first UI):
//! - Quick Open, `@` Go to Symbol & Command Palette (`palette`)
//! - Project Text Search with clickable extension/case/word/regex pills + `in:`/`not:` (`search`)
//! - Built-in Git staging, diffing, committing & branch/commit compare (`git`)
//! - File History diff & restore (`history`)
//! - Visual Help cheat sheet (`help`)

pub mod git;
pub mod help;
pub mod history;
pub mod palette;
pub mod search;

pub use git::{run_compare_modal, run_git_modal};
pub use help::run_help_modal;
pub use history::run_history_modal;
pub use palette::run_palette;
pub use search::run_search;

use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::git::GitKind;
use crate::ipc::{
    IpcMsg, load_focused_editor, open_target_candidates, pane_socket, save_focused_editor,
    send_msg,
};
use crate::rex::{focus_block, whoami};
use crate::term::{Event, drain_stdin, parse_events};
use crate::theme::{LineInput, Rgb, Theme};

pub(super) struct InputMouseState {
    dragging: bool,
    last_click: (usize, Instant, u8),
}

impl InputMouseState {
    pub(super) fn new() -> Self {
        Self {
            dragging: false,
            last_click: (usize::MAX, Instant::now() - Duration::from_secs(10), 0),
        }
    }

    pub(super) fn down(&mut self, inp: &mut LineInput, rel_col: usize, shift: bool) {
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

    pub(super) fn drag(&mut self, inp: &mut LineInput, rel_col: usize) -> bool {
        if self.dragging {
            inp.drag(rel_col);
            true
        } else {
            false
        }
    }

    pub(super) fn up(&mut self) {
        self.dragging = false;
    }
}

pub(super) fn spawn_self(root: &Path, args: &[&str]) {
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
    // Detach into a new session so Rex's SIGHUP on modal exit NEVER kills the spawned command!
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let _ = cmd.spawn();
}

/// Fast, SIGHUP-proof file open from any modal: tries direct Unix socket IPC to the active
/// `rb-editor` first (<1ms, zero subprocess race), falling back to detached `spawn_self open`.
pub(super) fn open_file_from_modal(
    root: &Path,
    abs_path: &Path,
    line: Option<usize>,
    col: Option<usize>,
    mode: Option<&str>,
) {
    let canon = std::fs::canonicalize(abs_path).unwrap_or_else(|_| abs_path.to_path_buf());
    if let Some(who) = whoami() {
        let msg = IpcMsg::Open {
            path: canon.display().to_string(),
            line,
            col,
            mode: mode.map(String::from),
            diff_base: None,
            anchor: None,
            back_spot: None,
            focus: true,
        };
        for ed_blk in open_target_candidates(&who.window_id, &canon, mode, None) {
            if send_msg(&pane_socket(&ed_blk), &msg) {
                save_focused_editor(&who.window_id, &ed_blk);
                focus_block(&ed_blk);
                return;
            }
        }
    }
    let mut spec = canon.display().to_string();
    if let Some(l) = line {
        spec.push_str(&format!(":{l}"));
        if let Some(c) = col {
            spec.push_str(&format!(":{c}"));
        }
    }
    spawn_self(root, &["open", &spec]);
}

/// Ask the active `rb-editor` to open the Git Diff viewer in the browser via Live Server.
pub(super) fn open_diff_in_browser_from_modal(file: Option<&str>, base: Option<&str>) {
    if let Some(who) = whoami() {
        if let Some(ed_blk) = load_focused_editor(&who.window_id) {
            let msg = IpcMsg::OpenBrowserDiff {
                file: file.map(String::from),
                base: base.map(String::from),
            };
            let _ = send_msg(&pane_socket(&ed_blk), &msg);
        }
    }
}

pub(super) fn read_event_batch(buf: &mut Vec<u8>, timeout_ms: i32) -> Option<Vec<Event>> {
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

pub(super) fn git_kind_color(k: GitKind, t: &Theme) -> Rgb {
    match k {
        GitKind::Added => t.git_added,
        GitKind::Modified | GitKind::Renamed | GitKind::DirtyDir => t.git_modified,
        GitKind::Untracked => t.git_untracked,
        GitKind::Deleted => t.git_deleted,
        GitKind::Conflict => t.git_conflict,
        GitKind::Ignored => t.git_ignored,
    }
}

pub(super) fn expand_path_arg(root: &Path, raw: &str) -> PathBuf {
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
