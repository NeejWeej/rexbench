//! Rex CLI & JSON API wrapper.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

use serde_json::{Value, json};

pub const LABEL_SIDEBAR: &str = "rb-files";
pub const LABEL_EDITOR: &str = "rb-editor";
pub const LABEL_TERM: &str = "rb-term";
pub const LABEL_PALETTE: &str = "rb-palette";
pub const LABEL_SEARCH: &str = "rb-search";
pub const LABEL_GIT: &str = "rb-git";
pub const LABEL_COMPARE: &str = "rb-compare";
pub const LABEL_HISTORY: &str = "rb-history";
pub const LABEL_HELP: &str = "rb-help";

pub fn is_rexbench_label(label: &str) -> bool {
    label.starts_with("rb-") || label.starts_with("ide-")
}

#[derive(Debug, Clone)]
pub struct WhoAmI {
    pub session_id: String,
    pub window_id: String,
    pub block_id: String,
}

#[derive(Debug, Clone)]
pub struct BlockInfo {
    pub block_id: String,
    pub label: String,
    pub placement: String,
    pub layer_kind: String,
    pub layer_id: String,
    pub layer_state: String,
}

#[derive(Debug, Clone)]
pub struct SessionBlock {
    pub block_id: String,
    pub placement: String,
    pub window_id: Option<String>,
    pub owner: Option<String>,
}

/// Resolve the `rex` CLI executable across `REXBENCH_REX_BIN`, `PATH`,
/// macOS `Rex Server.app` / `Rex.app` bundles, and common Homebrew/user dirs.
fn resolve_rex_bin() -> PathBuf {
    if let Ok(explicit) = std::env::var("REXBENCH_REX_BIN") {
        if !explicit.is_empty() {
            let p = PathBuf::from(&explicit);
            if p.is_file() {
                return p;
            }
        }
    }
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let cand = dir.join("rex");
            if cand.is_file() {
                return cand;
            }
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() {
            let h = Path::new(&home);
            for rel in [
                "Library/Application Support/com.superlogical.rex/RexServer/Versions/Current/Rex Server.app/Contents/MacOS/rex",
                ".local/bin/rex",
            ] {
                let cand = h.join(rel);
                if cand.is_file() {
                    return cand;
                }
            }
        }
    }
    for sys in [
        "/Applications/Rex.app/Contents/MacOS/rex",
        "/Applications/Rex.app/Contents/Resources/bin/rex",
        "/opt/homebrew/bin/rex",
        "/usr/local/bin/rex",
        "/usr/bin/rex",
    ] {
        let cand = Path::new(sys);
        if cand.is_file() {
            return cand.to_path_buf();
        }
    }
    PathBuf::from("rex")
}

pub fn rex_bin() -> &'static Path {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(resolve_rex_bin).as_path()
}

pub fn rex_cmd() -> Command {
    Command::new(rex_bin())
}

fn run_rex_json(args: &[&str], stdin_data: Option<&str>) -> Option<Value> {
    let mut cmd = rex_cmd();
    cmd.args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if stdin_data.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    let mut child = cmd.spawn().ok()?;
    if let Some(data) = stdin_data {
        use std::io::Write;
        if let Some(mut s) = child.stdin.take() {
            let _ = s.write_all(data.as_bytes());
        }
    }
    let out = child.wait_with_output().ok()?;
    if !out.status.success() {
        return None;
    }
    serde_json::from_slice(&out.stdout).ok()
}

pub fn whoami() -> Option<WhoAmI> {
    if let Some(v) = run_rex_json(&["whoami", "--json"], None) {
        let session_id = v
            .get("session_id")
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .to_string();
        let window_id = v
            .get("window_id")
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .to_string();
        let block_id = v
            .get("block_id")
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .to_string();
        if !session_id.is_empty() && !window_id.is_empty() {
            return Some(WhoAmI {
                session_id,
                window_id,
                block_id,
            });
        }
    }
    // Fallback for migrated embedded shells whose original `$REX_BLOCK` was closed after a
    // cross-pane merge: recover the live Rex tab from `REX_SESSION` + `REXBENCH_WINDOW`.
    let session_id = std::env::var("REX_SESSION").ok().filter(|s| !s.is_empty())?;
    let window_id = std::env::var("REXBENCH_WINDOW").ok().filter(|s| !s.is_empty())?;
    let view = session_view(&session_id)?;
    if !window_exists(&view, &window_id) {
        return None;
    }
    let blocks = window_blocks(&view, &window_id);
    let block_id = blocks
        .iter()
        .find(|b| b.label == LABEL_EDITOR && b.placement == "placed")
        .or_else(|| blocks.iter().find(|b| b.placement == "placed"))
        .map(|b| b.block_id.clone())?;
    Some(WhoAmI {
        session_id,
        window_id,
        block_id,
    })
}

pub fn session_view(session_id: &str) -> Option<Value> {
    let payload = json!({ "session_id": session_id }).to_string();
    run_rex_json(&["api", "call", "session.view", &payload], None)
}

pub fn list_sessions() -> Option<Vec<String>> {
    let v = run_rex_json(&["ls", "--json"], None)?;
    let arr = v.get("sessions")?.as_array()?;
    Some(
        arr.iter()
            .filter_map(|s| s.get("session_id").and_then(|x| x.as_str()).map(String::from))
            .collect(),
    )
}

pub fn window_blocks(view: &Value, window_id: &str) -> Vec<BlockInfo> {
    let mut out = Vec::new();
    let Some(wins) = view.get("windows").and_then(|w| w.as_array()) else {
        return out;
    };
    for win in wins {
        if win.get("window_id").and_then(|s| s.as_str()) != Some(window_id) {
            continue;
        }
        let Some(layers) = win.get("layers").and_then(|l| l.as_array()) else {
            continue;
        };
        for layer in layers {
            let layer_kind = layer
                .get("kind")
                .and_then(|s| s.as_str())
                .unwrap_or("")
                .to_string();
            let layer_id = layer
                .get("layer_id")
                .and_then(|s| s.as_str())
                .unwrap_or("")
                .to_string();
            let layer_state = layer
                .get("state")
                .and_then(|s| s.as_str())
                .unwrap_or("normal")
                .to_string();
            let Some(blocks) = layer.get("blocks").and_then(|b| b.as_array()) else {
                continue;
            };
            for b in blocks {
                if let Some(bid) = b.get("block_id").and_then(|s| s.as_str()) {
                    out.push(BlockInfo {
                        block_id: bid.to_string(),
                        label: b
                            .get("label")
                            .and_then(|s| s.as_str())
                            .unwrap_or("")
                            .to_string(),
                        placement: b
                            .get("placement")
                            .and_then(|s| s.as_str())
                            .unwrap_or("placed")
                            .to_string(),
                        layer_kind: layer_kind.clone(),
                        layer_id: layer_id.clone(),
                        layer_state: layer_state.clone(),
                    });
                }
            }
        }
    }
    out
}

pub fn focused_block_in_window(view: &Value, window_id: &str) -> Option<String> {
    view.get("windows")?
        .as_array()?
        .iter()
        .find(|w| w.get("window_id").and_then(|s| s.as_str()) == Some(window_id))?
        .get("focused_block_id")?
        .as_str()
        .map(String::from)
}

pub fn window_exists(view: &Value, window_id: &str) -> bool {
    view.get("windows")
        .and_then(|w| w.as_array())
        .map(|wins| {
            wins.iter()
                .any(|w| w.get("window_id").and_then(|s| s.as_str()) == Some(window_id))
        })
        .unwrap_or(false)
}

pub fn focus_block(block_id: &str) {
    let _ = rex_cmd()
        .args(["focus", block_id])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

pub fn close_block(block_id: &str) {
    let _ = rex_cmd()
        .args(["block", "close", block_id])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

pub fn rename_block(block_id: &str, label: &str) {
    let _ = rex_cmd()
        .args(["block", "rename", block_id, label])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Move a visible Rex block next to `anchor_id` (`direction`: "left" | "right" | "above" | "below").
pub fn move_block(
    session_id: &str,
    block_id: &str,
    direction: &str,
    anchor_id: &str,
    ratio_pct: Option<u32>,
) -> bool {
    let mut cmd = rex_cmd();
    cmd.args(["move", block_id, direction, anchor_id, "-s", session_id]);
    if let Some(pct) = ratio_pct {
        cmd.args(["--ratio", &pct.clamp(10, 90).to_string()]);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Move a block (tiled, floating, or detached) into a split beside `anchor_block_id`
/// via `session.move_block`.
pub fn move_block_api(
    session_id: &str,
    block_id: &str,
    anchor_block_id: &str,
    direction: &str, // "horizontal" | "vertical"
    side: &str,      // "before" | "after"
    ratio: f64,
) -> bool {
    let payload = json!({
        "session_id": session_id,
        "block_id": block_id,
        "anchor_block_id": anchor_block_id,
        "direction": direction,
        "side": side,
        "ratio": ratio.clamp(0.10, 0.90),
    })
    .to_string();
    run_rex_json(&["api", "call", "session.move_block", "-"], Some(&payload)).is_some()
}

/// Move the border between two blocks via `session.resize_pane`.
pub fn resize_pane(
    session_id: &str,
    direction: &str, // "horizontal" | "vertical"
    before_block_id: &str,
    after_block_id: &str,
    ratio: f64,
) -> bool {
    let payload = json!({
        "session_id": session_id,
        "direction": direction,
        "before_block_id": before_block_id,
        "after_block_id": after_block_id,
        "ratio": ratio.clamp(0.10, 0.90),
    })
    .to_string();
    run_rex_json(&["api", "call", "session.resize_pane", "-"], Some(&payload)).is_some()
}

/// Move a tiled block out of its window's tiled layout into a new floating layer.
/// Returns the newly created `layer_id`.
pub fn float_block(session_id: &str, block_id: &str, bounds: [f64; 4]) -> Option<String> {
    let payload = json!({
        "session_id": session_id,
        "block_id": block_id,
        "bounds": bounds,
    })
    .to_string();
    let v = run_rex_json(&["api", "call", "session.float_block", "-"], Some(&payload))?;
    v.get("layer_id")
        .and_then(|s| s.as_str())
        .map(String::from)
}

/// Swap the layout positions of two visible Rex blocks in the same session.
pub fn swap_blocks(session_id: &str, block_a: &str, block_b: &str) -> bool {
    rex_cmd()
        .args(["swap", block_a, block_b, "-s", session_id])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// List every OTHER placed `rb-editor` block ID in `window_id`.
pub fn sibling_editors(session_id: &str, window_id: &str, self_block: &str) -> Vec<String> {
    let Some(view) = session_view(session_id) else {
        return Vec::new();
    };
    window_blocks(&view, window_id)
        .into_iter()
        .filter(|b| {
            b.label == LABEL_EDITOR
                && b.placement == "placed"
                && b.block_id != self_block
        })
        .map(|b| b.block_id)
        .collect()
}

/// Returns `true` if `block_a` and `block_b` are direct sibling leaves of the same tiled split.
pub fn are_direct_siblings(view: &Value, window_id: &str, block_a: &str, block_b: &str) -> bool {
    let Some(win) = view
        .get("windows")
        .and_then(|w| w.as_array())
        .and_then(|arr| {
            arr.iter()
                .find(|w| w.get("window_id").and_then(|s| s.as_str()) == Some(window_id))
        })
    else {
        return false;
    };
    let Some(layout) = win
        .get("layers")
        .and_then(|l| l.as_array())
        .and_then(|arr| arr.iter().find(|l| l.get("kind").and_then(|s| s.as_str()) == Some("tiled")))
        .and_then(|l| l.get("layout"))
    else {
        return false;
    };

    fn walk(n: &Value, a: &str, b: &str) -> bool {
        let Some(s) = n.get("split") else {
            return false;
        };
        let before_id = s
            .get("before")
            .and_then(|x| x.get("block_id"))
            .and_then(|x| x.as_str());
        let after_id = s
            .get("after")
            .and_then(|x| x.get("block_id"))
            .and_then(|x| x.as_str());
        if (before_id == Some(a) && after_id == Some(b))
            || (before_id == Some(b) && after_id == Some(a))
        {
            return true;
        }
        s.get("before").is_some_and(|x| walk(x, a, b))
            || s.get("after").is_some_and(|x| walk(x, a, b))
    }

    walk(layout, block_a, block_b)
}

/// Create a new Rex tab running `cmd` with `label`. Returns `(window_id, block_id)`.
pub fn new_window(title: &str, cwd: &Path, env: &[(&str, String)], cmd: &[String]) -> Option<(String, String)> {
    let mut args = vec![
        "window".to_string(),
        "new".to_string(),
        title.to_string(),
        "-c".to_string(),
        cwd.display().to_string(),
        "--json".to_string(),
    ];
    for (k, v) in env {
        args.push("--env".to_string());
        args.push(format!("{k}={v}"));
    }
    if !cmd.is_empty() {
        args.push("--".to_string());
        args.extend(cmd.iter().cloned());
    }
    let refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    let v = run_rex_json(&refs, None)?;
    let win = v.get("window_id")?.as_str()?.to_string();
    let blk = v.get("block_ids")?.as_array()?.first()?.as_str()?.to_string();
    Some((win, blk))
}

/// Split an anchor block or split ID using `session.new_split`.
#[allow(clippy::too_many_arguments)]
pub fn new_split(
    session_id: &str,
    anchor_id: &str,
    direction: &str, // "horizontal" | "vertical"
    side: &str,      // "before" | "after"
    ratio: f64,
    label: &str,
    cwd: &Path,
    env: &[(&str, String)],
    cmd: Option<&[String]>,
    focus: bool,
) -> Option<String> {
    let mut env_obj = serde_json::Map::new();
    for (k, v) in env {
        env_obj.insert((*k).to_string(), Value::String(v.clone()));
    }
    let mut opts = serde_json::Map::new();
    opts.insert("cwd".into(), Value::String(cwd.display().to_string()));
    opts.insert("env".into(), Value::Object(env_obj));
    if let Some(c) = cmd {
        opts.insert(
            "command".into(),
            Value::Array(c.iter().map(|s| Value::String(s.clone())).collect()),
        );
        opts.insert("shell".into(), Value::String("none".into()));
        opts.insert(
            "exit".into(),
            json!({ "on_completion": true, "quick_exit_threshold_ms": 0 }),
        );
    }
    let payload = json!({
        "session_id": session_id,
        "anchor_id": anchor_id,
        "direction": direction,
        "side": side,
        "ratio": ratio,
        "focus": focus,
        "layout": {
            "block": {
                "flavor": "com.superlogical.terminal.shell",
                "label": label,
                "options": Value::Object(opts),
            }
        }
    })
    .to_string();

    let v = run_rex_json(&["api", "call", "session.new_split", "-"], Some(&payload))?;
    v.get("block_ids")?
        .as_array()?
        .first()?
        .as_str()
        .map(String::from)
}

/// Open a floating layer (`session.new_layer`) in the current tab.
pub fn new_float(
    session_id: &str,
    window_id: &str,
    label: &str,
    bounds: [f64; 4],
    cwd: &Path,
    env: &[(&str, String)],
    cmd: &[String],
) -> bool {
    let mut env_obj = serde_json::Map::new();
    for (k, v) in env {
        env_obj.insert((*k).to_string(), Value::String(v.clone()));
    }
    let payload = json!({
        "session_id": session_id,
        "window_id": window_id,
        "bounds": bounds,
        "focus": true,
        "layout": {
            "block": {
                "flavor": "com.superlogical.terminal.shell",
                "label": label,
                "options": {
                    "command": cmd,
                    "cwd": cwd.display().to_string(),
                    "shell": "none",
                    "env": Value::Object(env_obj),
                    "exit": { "on_completion": true, "quick_exit_threshold_ms": 0 }
                }
            }
        }
    })
    .to_string();
    let v = run_rex_json(&["api", "call", "session.new_layer", "-"], Some(&payload));
    if let Some(ref val) = v {
        if let Some(bid) = val
            .get("block_ids")
            .and_then(|a| a.as_array())
            .and_then(|a| a.first())
            .and_then(|s| s.as_str())
        {
            focus_block(bid);
        }
        true
    } else {
        false
    }
}

pub fn set_layer_state(session_id: &str, layer_id: &str, state: &str) {
    let focus = state == "normal";
    let payload = json!({
        "session_id": session_id,
        "layer_id": layer_id,
        "state": state,
        "focus": focus,
    })
    .to_string();
    let _ = run_rex_json(&["api", "call", "session.set_layer_state", &payload], None);
}

pub fn toggle_float(
    session_id: &str,
    window_id: &str,
    label: &str,
    bounds: [f64; 4],
    cwd: &Path,
    env: &[(&str, String)],
    cmd: &[String],
) {
    if let Some(view) = session_view(session_id) {
        let blocks = window_blocks(&view, window_id);
        if let Some(b) = blocks
            .iter()
            .find(|b| b.layer_kind == "floating" && b.label == label)
        {
            if b.layer_state == "minimized" {
                set_layer_state(session_id, &b.layer_id, "normal");
                focus_block(&b.block_id);
            } else {
                set_layer_state(session_id, &b.layer_id, "minimized");
            }
            return;
        }
    }
    new_float(session_id, window_id, label, bounds, cwd, env, cmd);
}

/// Find the smallest split (or block) in the tab's tiled layout holding every editor block,
/// so a terminal can be placed spanning beneath all side-by-side editors.
pub fn editor_area_anchor(view: &Value, window_id: &str) -> Option<String> {
    let blocks = window_blocks(view, window_id);
    let editors: std::collections::HashSet<&str> = blocks
        .iter()
        .filter(|b| b.label == LABEL_EDITOR)
        .map(|b| b.block_id.as_str())
        .collect();
    if editors.is_empty() {
        return None;
    }
    let win = view
        .get("windows")?
        .as_array()?
        .iter()
        .find(|w| w.get("window_id").and_then(|s| s.as_str()) == Some(window_id))?;
    let tiled = win
        .get("layers")?
        .as_array()?
        .iter()
        .find(|l| l.get("kind").and_then(|s| s.as_str()) == Some("tiled"))?;
    let layout = tiled.get("layout")?;

    fn leaves<'a>(n: &'a Value, out: &mut std::collections::HashSet<&'a str>) {
        if let Some(id) = n.get("block_id").and_then(|s| s.as_str()) {
            out.insert(id);
        } else if let Some(s) = n.get("split") {
            if let Some(b) = s.get("before") {
                leaves(b, out);
            }
            if let Some(a) = s.get("after") {
                leaves(a, out);
            }
        }
    }

    fn find(n: &Value, want: &std::collections::HashSet<&str>) -> Option<String> {
        if let Some(s) = n.get("split") {
            for part_key in ["before", "after"] {
                if let Some(part) = s.get(part_key) {
                    let mut ls = std::collections::HashSet::new();
                    leaves(part, &mut ls);
                    if want.is_subset(&ls) {
                        return find(part, want);
                    }
                }
            }
            return s.get("split_id").and_then(|x| x.as_str()).map(String::from);
        }
        n.get("block_id").and_then(|x| x.as_str()).map(String::from)
    }

    find(layout, &editors)
}

/// Find the root anchor (split_id or block_id) of a window's tiled layout.
pub fn layout_root_anchor(view: &Value, window_id: &str) -> Option<String> {
    let win = view
        .get("windows")?
        .as_array()?
        .iter()
        .find(|w| w.get("window_id").and_then(|s| s.as_str()) == Some(window_id))?;
    let tiled = win
        .get("layers")?
        .as_array()?
        .iter()
        .find(|l| l.get("kind").and_then(|s| s.as_str()) == Some("tiled"))?;
    let l = tiled.get("layout")?;
    l.get("split")
        .and_then(|s| s.get("split_id"))
        .and_then(|x| x.as_str())
        .or_else(|| l.get("block_id").and_then(|x| x.as_str()))
        .map(String::from)
}

/// Read the current horizontal split ratio of the left sidebar (`rb-files`) block in `window_id`.
pub fn sidebar_ratio(view: &Value, window_id: &str, sidebar_block_id: &str) -> Option<f64> {
    let win = view
        .get("windows")?
        .as_array()?
        .iter()
        .find(|w| w.get("window_id").and_then(|s| s.as_str()) == Some(window_id))?;
    let tiled = win
        .get("layers")?
        .as_array()?
        .iter()
        .find(|l| l.get("kind").and_then(|s| s.as_str()) == Some("tiled"))?;
    let layout = tiled.get("layout")?;

    fn walk(n: &Value, sb: &str) -> Option<f64> {
        let s = n.get("split")?;
        if s.get("direction").and_then(|d| d.as_str()) == Some("horizontal")
            && s.get("before")
                .and_then(|b| b.get("block_id"))
                .and_then(|id| id.as_str())
                == Some(sb)
        {
            return s
                .get("ratio")
                .and_then(|r| r.as_f64())
                .filter(|r| r.is_finite())
                .map(|r| r.clamp(0.10, 0.60));
        }
        s.get("before")
            .and_then(|b| walk(b, sb))
            .or_else(|| s.get("after").and_then(|a| walk(a, sb)))
    }

    walk(layout, sidebar_block_id)
}

/// Return a leaf `block_id` immediately to the right of `sidebar_block_id` in its horizontal split,
/// suitable as `after_block_id` for `session.resize_pane`.
pub fn sidebar_after_block(view: &Value, window_id: &str, sidebar_block_id: &str) -> Option<String> {
    let win = view
        .get("windows")?
        .as_array()?
        .iter()
        .find(|w| w.get("window_id").and_then(|s| s.as_str()) == Some(window_id))?;
    let tiled = win
        .get("layers")?
        .as_array()?
        .iter()
        .find(|l| l.get("kind").and_then(|s| s.as_str()) == Some("tiled"))?;
    let layout = tiled.get("layout")?;

    fn first_leaf(n: &Value) -> Option<String> {
        if let Some(id) = n.get("block_id").and_then(|s| s.as_str()) {
            return Some(id.to_string());
        }
        let s = n.get("split")?;
        s.get("before")
            .and_then(first_leaf)
            .or_else(|| s.get("after").and_then(first_leaf))
    }

    fn walk(n: &Value, sb: &str) -> Option<String> {
        let s = n.get("split")?;
        if s.get("direction").and_then(|d| d.as_str()) == Some("horizontal")
            && s.get("before")
                .and_then(|b| b.get("block_id"))
                .and_then(|id| id.as_str())
                == Some(sb)
        {
            return s.get("after").and_then(first_leaf);
        }
        s.get("before")
            .and_then(|b| walk(b, sb))
            .or_else(|| s.get("after").and_then(|a| walk(a, sb)))
    }

    walk(layout, sidebar_block_id)
}

/// Query a terminal block's current working directory via Rex's Lua API.
pub fn terminal_cwd(block_id: &str) -> Option<String> {
    let code = r#"local r = rex.block.call("com.superlogical.terminal", "process", {block_id = rex.args.b}) if r and r.foreground and r.foreground.cwd then return r.foreground.cwd end if r and r.ancestors and r.ancestors[1] then return r.ancestors[1].cwd end return nil"#;
    let arg = format!("b={block_id}");
    let v = run_rex_json(&["do", "-e", code, &arg, "--json"], None)?;
    v.as_str().map(String::from).filter(|s| !s.is_empty())
}

fn clean_proc_label(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    // Strip path prefix, then strip leading login-shell '-'
    let base = trimmed
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(trimmed)
        .trim_start_matches('-');
    // Take first whitespace-delimited token and sanitize control chars
    let tok = base.split_whitespace().next().unwrap_or("");
    tok.chars()
        .filter(|c| !c.is_control())
        .take(20)
        .collect()
}

pub fn extract_process_label(proc_val: &Value) -> String {
    let pick = |obj: &Value| -> Option<String> {
        for key in ["script", "argv0", "name"] {
            if let Some(s) = obj.get(key).and_then(|v| v.as_str()) {
                let c = clean_proc_label(s);
                if !c.is_empty() {
                    return Some(c);
                }
            }
        }
        None
    };
    if let Some(fg) = proc_val.get("foreground") {
        if let Some(lbl) = pick(fg) {
            return lbl;
        }
    }
    if let Some(ch) = proc_val.get("child") {
        if let Some(lbl) = pick(ch) {
            return lbl;
        }
    }
    if let Some(anc) = proc_val.get("ancestors").and_then(|a| a.as_array()) {
        if let Some(first) = anc.first() {
            if let Some(lbl) = pick(first) {
                return lbl;
            }
        }
    }
    "shell".to_string()
}

pub fn extract_program_status(status_val: &Value) -> String {
    let Some(records) = status_val.get("records").and_then(|r| r.as_array()) else {
        return "idle".to_string();
    };
    let rank = |s: &str| -> u8 {
        match s {
            "blocked" => 4,
            "error" => 3,
            "working" => 2,
            "done" => 1,
            _ => 0,
        }
    };
    let mut best = "idle";
    let mut best_rank = 0u8;
    for rec in records {
        let st = rec.get("state").and_then(|s| s.as_str()).unwrap_or("idle");
        let r = rank(st);
        if r > best_rank {
            best_rank = r;
            best = st;
        }
    }
    best.to_string()
}

/// Query foreground program name and OSC 7501 status for a Rex terminal block in one Lua call.
pub fn terminal_program_info(block_id: &str) -> (String, String) {
    let code = r#"local p = rex.block.call("com.superlogical.terminal", "process", {block_id = rex.args.b}); local s = rex.block.call("com.superlogical.terminal", "program_status", {block_id = rex.args.b}); return {process = p, status = s}"#;
    let arg = format!("b={block_id}");
    let Some(v) = run_rex_json(&["do", "-e", code, &arg, "--json"], None) else {
        return ("shell".to_string(), "idle".to_string());
    };
    let name = v
        .get("process")
        .map(extract_process_label)
        .unwrap_or_else(|| "shell".to_string());
    let status = v
        .get("status")
        .map(extract_program_status)
        .unwrap_or_else(|| "idle".to_string());
    (name, status)
}

/// Collect all wrapped external terminal (`rb-term`) blocks in `window_id` from a `session.view`
/// snapshot, including tiled, floating, and minimized blocks, with live process & OSC 7501 status.
pub fn query_external_terms_from_view(
    view: &Value,
    window_id: &str,
) -> Vec<crate::ipc::ExternalTermInfo> {
    let blocks = window_blocks(view, window_id);
    let mut out = Vec::new();
    for b in blocks {
        if b.label != LABEL_TERM {
            continue;
        }
        let placement = if b.layer_kind == "floating" {
            if b.layer_state == "minimized" {
                "minimized"
            } else {
                "floating"
            }
        } else {
            "docked"
        };
        let (name, status) = terminal_program_info(&b.block_id);
        out.push(crate::ipc::ExternalTermInfo {
            block_id: b.block_id,
            name,
            placement: placement.to_string(),
            status,
            layer_id: if b.layer_kind == "floating" {
                b.layer_id
            } else {
                String::new()
            },
        });
    }
    out
}

pub fn query_external_terms(
    session_id: &str,
    window_id: &str,
) -> Vec<crate::ipc::ExternalTermInfo> {
    let Some(view) = session_view(session_id) else {
        return Vec::new();
    };
    query_external_terms_from_view(&view, window_id)
}

pub fn active_window_id(view: &Value) -> Option<String> {
    view.get("active_window_id")
        .and_then(|s| s.as_str())
        .map(String::from)
}

/// Set Rex Mac App's `client.setting.interface.window.sidebar_swipe` (`"swipe"`, `"option_swipe"`,
/// or `"off"`) for connected macOS Rex app clients viewing `session_id`.
/// Requires Remote Control enabled in Rex Settings → General; returns `false` silently otherwise.
pub fn set_mac_sidebar_swipe(session_id: &str, value: &str) -> bool {
    let Some(list) = run_rex_json(&["api", "call", "client.list", "{}"], None) else {
        return false;
    };
    let Some(clients) = list.get("clients").and_then(|c| c.as_array()) else {
        return false;
    };
    let mut updated = false;
    for c in clients {
        if c.get("connection_state").and_then(|s| s.as_str()) != Some("connected") {
            continue;
        }
        let info = c.get("info");
        let is_mac_app = info.and_then(|i| i.get("kind")).and_then(|s| s.as_str()) == Some("app")
            && info.and_then(|i| i.get("platform")).and_then(|s| s.as_str()) == Some("macos");
        if !is_mac_app {
            continue;
        }
        let attached = c
            .get("session_ids")
            .and_then(|a| a.as_array())
            .is_some_and(|arr| arr.iter().any(|s| s.as_str() == Some(session_id)));
        if !attached {
            continue;
        }
        let Some(cid) = c.get("client_id").and_then(|s| s.as_str()) else {
            continue;
        };
        let payload = json!({
            "client_id": cid,
            "action": "client.setting.interface.window.sidebar_swipe",
            "args": { "value": value },
            "timeout_ms": 800,
        })
        .to_string();
        if run_rex_json(&["api", "call", "client.perform", "-"], Some(&payload)).is_some() {
            updated = true;
        }
    }
    updated
}

/// List every block in `session_id`, including detached blocks.
pub fn list_session_blocks(session_id: &str) -> Option<Vec<SessionBlock>> {
    let payload = json!({ "session_id": session_id }).to_string();
    let v = run_rex_json(&["api", "call", "session.list_blocks", &payload], None)?;
    let arr = v.get("blocks")?.as_array()?;
    let mut out = Vec::with_capacity(arr.len());
    for b in arr {
        let Some(block_id) = b.get("block_id").and_then(|s| s.as_str()) else {
            continue;
        };
        out.push(SessionBlock {
            block_id: block_id.to_string(),
            placement: b
                .get("placement")
                .and_then(|s| s.as_str())
                .unwrap_or("detached")
                .to_string(),
            window_id: b
                .get("window_id")
                .and_then(|s| s.as_str())
                .map(String::from),
            owner: b
                .get("owner")
                .and_then(|s| s.as_str())
                .filter(|s| !s.is_empty())
                .map(String::from),
        });
    }
    Some(out)
}

/// Pick the best connected Rex app client for `rex open` so multi-device setups
/// (e.g. macOS + iPad both attached to the same session) never fail as ambiguous,
/// always preferring whichever device currently owns/is viewing this tab.
pub fn resolve_open_client(
    session_id: Option<&str>,
    window_id: Option<&str>,
    block_id: Option<&str>,
) -> Option<String> {
    if let Ok(explicit) = std::env::var("REX_CLIENT") {
        if !explicit.is_empty() {
            return Some(explicit);
        }
    }
    let list = run_rex_json(&["api", "call", "client.list", "{}"], None)?;
    let clients = list.get("clients")?.as_array()?;

    let mut apps: Vec<(String, String, bool)> = Vec::new();
    for c in clients {
        if c.get("connection_state").and_then(|s| s.as_str()) != Some("connected") {
            continue;
        }
        let info = c.get("info");
        if info.and_then(|i| i.get("kind")).and_then(|s| s.as_str()) != Some("app") {
            continue;
        }
        let Some(cid) = c.get("client_id").and_then(|s| s.as_str()) else {
            continue;
        };
        let connected_at = c
            .get("connected_at")
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .to_string();
        let attached = session_id.is_some_and(|sid| {
            c.get("session_ids")
                .and_then(|a| a.as_array())
                .is_some_and(|arr| arr.iter().any(|s| s.as_str() == Some(sid)))
        });
        apps.push((cid.to_string(), connected_at, attached));
    }

    if apps.is_empty() {
        return None;
    }

    // 1. Prefer the app client that currently owns this block, or another placed block in this tab.
    if let Some(sid) = session_id.filter(|s| !s.is_empty()) {
        if let Some(blocks) = list_session_blocks(sid) {
            if let Some(bid) = block_id.filter(|s| !s.is_empty()) {
                if let Some(owner) = blocks
                    .iter()
                    .find(|b| b.block_id == bid)
                    .and_then(|b| b.owner.as_deref())
                {
                    if apps.iter().any(|(cid, _, _)| cid == owner) {
                        return Some(owner.to_string());
                    }
                }
            }
            if let Some(wid) = window_id.filter(|s| !s.is_empty()) {
                if let Some(owner) = blocks
                    .iter()
                    .find(|b| b.placement == "placed" && b.window_id.as_deref() == Some(wid))
                    .and_then(|b| b.owner.as_deref())
                {
                    if apps.iter().any(|(cid, _, _)| cid == owner) {
                        return Some(owner.to_string());
                    }
                }
            }
        }
    }

    // 2. Otherwise prefer the most recently connected app client attached to this session
    //    (e.g. if you switched from MacBook to iPad), falling back to most recent app client.
    apps.sort_by(|a, b| b.1.cmp(&a.1));
    apps.iter()
        .find(|(_, _, att)| *att)
        .or_else(|| apps.first())
        .map(|(cid, _, _)| cid.clone())
}

/// Open an HTTP(S) URL on the user's Rex client machine via `rex open`.
/// Resolves an unambiguous `-C <client>` when multiple Rex apps (e.g. Mac + iPad) are connected.
/// For localhost URLs, Rex automatically forwards the port to remote clients (e.g. macOS/iPad).
pub fn open_url(
    url: &str,
    session_id: Option<&str>,
    window_id: Option<&str>,
    block_id: Option<&str>,
) -> Result<(), String> {
    if !(url.starts_with("http://") || url.starts_with("https://") || url.starts_with("mailto:"))
        || url.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err("invalid URL".into());
    }
    let client_id = resolve_open_client(session_id, window_id, block_id);
    let mut cmd = rex_cmd();
    cmd.arg("open");
    if let Some(ref cid) = client_id {
        cmd.args(["-C", cid]);
    }
    cmd.args(["--", url])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(b) = block_id {
        if !b.is_empty() {
            cmd.env("REX_BLOCK", b);
        }
    }
    let out = cmd
        .output()
        .map_err(|e| format!("failed to run rex open: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if err.is_empty() {
            Err(format!("rex open exited with {}", out.status))
        } else {
            let first = err.lines().next().unwrap_or(&err);
            Err(first.to_string())
        }
    }
}

/// Close any active Rex port forwards targeting `127.0.0.1:<port>` or `localhost:<port>`.
#[cfg_attr(test, allow(dead_code))]
pub fn close_forwards_for_port(port: u16) {
    let Some(v) = run_rex_json(&["forward", "ls", "--json"], None) else {
        return;
    };
    let Some(arr) = v.get("forwards").and_then(|f| f.as_array()) else {
        return;
    };
    let targets = [format!("127.0.0.1:{port}"), format!("localhost:{port}")];
    for f in arr {
        let connect = f.get("connect").and_then(|s| s.as_str()).unwrap_or("");
        if targets.iter().any(|t| t == connect) {
            if let Some(bid) = f.get("block_id").and_then(|s| s.as_str()) {
                let _ = rex_cmd()
                    .args(["forward", "close", bid])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_process_label() {
        assert_eq!(
            extract_process_label(&json!({
                "foreground": {"script": "/usr/local/bin/claude", "argv0": "node", "name": "node"}
            })),
            "claude"
        );
        assert_eq!(
            extract_process_label(&json!({
                "foreground": {"argv0": "-zsh", "name": "zsh"}
            })),
            "zsh"
        );
        assert_eq!(
            extract_process_label(&json!({
                "foreground": {"argv0": "agy", "name": "agy"}
            })),
            "agy"
        );
        assert_eq!(
            extract_process_label(&json!({
                "child": {"argv0": "/bin/bash", "name": "bash"}
            })),
            "bash"
        );
        assert_eq!(extract_process_label(&json!({})), "shell");
    }

    #[test]
    fn test_extract_program_status_priority() {
        assert_eq!(extract_program_status(&json!({"records": []})), "idle");
        assert_eq!(
            extract_program_status(&json!({
                "records": [
                    {"state": "working"},
                    {"state": "done"}
                ]
            })),
            "working"
        );
        assert_eq!(
            extract_program_status(&json!({
                "records": [
                    {"state": "working"},
                    {"state": "blocked", "kind": "permission"},
                    {"state": "error"}
                ]
            })),
            "blocked"
        );
        assert_eq!(
            extract_program_status(&json!({
                "records": [{"state": "unknown_future_state"}]
            })),
            "idle"
        );
    }

    #[test]
    fn test_sidebar_ratio_extraction() {
        let view = json!({
            "windows": [{
                "window_id": "w1",
                "layers": [{
                    "kind": "tiled",
                    "layout": {
                        "split": {
                            "direction": "horizontal",
                            "ratio": 0.185,
                            "before": { "block_id": "sb1" },
                            "after": {
                                "split": {
                                    "direction": "horizontal",
                                    "ratio": 0.58,
                                    "before": { "block_id": "ed1" },
                                    "after": { "block_id": "tm1" }
                                }
                            }
                        }
                    }
                }]
            }]
        });
        let r = sidebar_ratio(&view, "w1", "sb1").unwrap();
        assert!((r - 0.185).abs() < 1e-6);
        assert_eq!(sidebar_after_block(&view, "w1", "sb1").as_deref(), Some("ed1"));
        assert_eq!(sidebar_ratio(&view, "w1", "tm1"), None);
        assert_eq!(sidebar_ratio(&view, "w1", "missing"), None);
    }
}
