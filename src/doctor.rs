//! `rexbench doctor` — single-command environment, Rex plugin, keymap, and LSP health check.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::Value;

use crate::ipc::{load_settings, state_dir};
use crate::lsp::find_bin;
use crate::rex::{rex_bin, rex_cmd, whoami};

/// Native Rex shortcuts that Rexbench must never shadow via `client.key.forward`.
const PROTECTED_NATIVE_KEYS: &[&str] = &[
    "cmd+w",
    "cmd+d",
    "cmd+f",
    "shift+cmd+t",
    "cmd+h",
    "alt+z",
];

#[derive(Debug, Default, PartialEq, Eq)]
pub struct KeymapAudit {
    pub rexbench_bindings: usize,
    pub diagnostics: Vec<String>,
    pub shadowed_native: Vec<String>,
}

/// Inspect the JSON output of `rex api call client.keymap '{}'`.
pub fn audit_keymap_json(v: &Value) -> KeymapAudit {
    let mut out = KeymapAudit::default();
    if let Some(diags) = v.get("diagnostics").and_then(|d| d.as_array()) {
        for d in diags {
            let sev = d.get("severity").and_then(|s| s.as_str()).unwrap_or("error");
            let msg = d.get("message").and_then(|s| s.as_str()).unwrap_or("unknown");
            let src = d.get("source").and_then(|s| s.as_str()).unwrap_or("");
            if src.is_empty() {
                out.diagnostics.push(format!("[{sev}] {msg}"));
            } else {
                out.diagnostics.push(format!("[{sev}] {src}: {msg}"));
            }
        }
    }
    if let Some(bindings) = v.get("bindings").and_then(|b| b.as_array()) {
        for b in bindings {
            let src = b.get("source").and_then(|s| s.as_str()).unwrap_or("");
            let is_rb = src.contains("rexbench");
            if is_rb {
                out.rexbench_bindings += 1;
            }
            let action = b.get("action").and_then(|s| s.as_str()).unwrap_or("");
            if is_rb && action == "client.key.forward" {
                if let Some(keys) = b.get("keys").and_then(|k| k.as_array()) {
                    if keys.len() == 1 {
                        if let Some(k) = keys[0].as_str() {
                            let norm = k.to_ascii_lowercase();
                            if PROTECTED_NATIVE_KEYS.contains(&norm.as_str()) {
                                out.shadowed_native.push(norm);
                            }
                        }
                    }
                }
            }
        }
    }
    out
}

fn rex_config_dir() -> PathBuf {
    if let Ok(xdg) = env::var("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg).join("rex");
        }
    }
    if let Ok(home) = env::var("HOME") {
        if !home.is_empty() {
            return PathBuf::from(home).join(".config").join("rex");
        }
    }
    PathBuf::from(".config/rex")
}

fn cmd_first_line(bin: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().next().map(|s| s.trim().to_string());
    if line.as_deref().unwrap_or("").is_empty() {
        let err = String::from_utf8_lossy(&out.stderr);
        err.lines().next().map(|s| s.trim().to_string())
    } else {
        line
    }
}

fn rex_api_json(method: &str, payload: &str) -> Option<Value> {
    let out = rex_cmd()
        .args(["api", "call", method, payload])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    serde_json::from_slice(&out.stdout).ok()
}

pub fn run_doctor() -> i32 {
    let mut errors = 0usize;
    let mut warnings = 0usize;

    let ok = |label: &str, detail: &str| println!("  ✓ {label:<18} {detail}");
    let warn = |label: &str, detail: &str, w: &mut usize| {
        *w += 1;
        println!("  ! {label:<18} {detail}");
    };
    let fail = |label: &str, detail: &str, e: &mut usize| {
        *e += 1;
        println!("  ✗ {label:<18} {detail}");
    };

    println!("Rexbench Doctor (v{})\n", env!("CARGO_PKG_VERSION"));

    // 1. Binary & State
    let exe = env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "unknown".into());
    ok("binary", &exe);
    let st_dir = state_dir();
    let settings = load_settings();
    ok(
        "state",
        &format!(
            "{} ({} trusted workspace{}, {} custom LSP override{})",
            st_dir.display(),
            settings.trusted_workspaces.len(),
            if settings.trusted_workspaces.len() == 1 { "" } else { "s" },
            settings.lsp_servers.len(),
            if settings.lsp_servers.len() == 1 { "" } else { "s" },
        ),
    );

    // 2. Rex CLI & Server
    let rbin = rex_bin();
    let rex_ver =
        cmd_first_line(rbin, &["version"]).or_else(|| cmd_first_line(rbin, &["--version"]));
    if let Some(ver) = rex_ver {
        ok("rex cli", &format!("{} ({ver})", rbin.display()));
    } else {
        fail(
            "rex cli",
            &format!(
                "not executable at {} — ensure Rex is installed or set REXBENCH_REX_BIN",
                rbin.display()
            ),
            &mut errors,
        );
    }

    let server_up = if let Some(st) = rex_api_json("server.status", "{}") {
        let sessions = st.get("session_count").and_then(|v| v.as_u64()).unwrap_or(0);
        let cfg_gen = st
            .get("config")
            .and_then(|c| c.get("generation"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        ok(
            "rex server",
            &format!(
                "reachable ({sessions} session{}, config gen {cfg_gen})",
                if sessions == 1 { "" } else { "s" }
            ),
        );
        true
    } else {
        warn(
            "rex server",
            "not reachable from this shell (start Rex or run inside a Rex terminal)",
            &mut warnings,
        );
        false
    };

    if let Some(who) = whoami() {
        ok(
            "rex context",
            &format!("inside Rex pane {} (tab {})", who.block_id, who.window_id),
        );
    } else {
        println!("  · {:<18} outside a Rex terminal pane", "rex context");
    }

    // 3. Lua plugin & Keymap
    let cfg = rex_config_dir();
    let init_lua = cfg.join("init.lua");
    let loader_lua = cfg.join("rexbench.lua");
    let plugin_lua = cfg.join("rexbench-plugin.lua");

    let init_loads = fs::read_to_string(&init_lua)
        .map(|s| s.contains("require(\"rexbench\")") || s.contains("require('rexbench')"))
        .unwrap_or(false);
    if init_loads && loader_lua.is_file() && plugin_lua.is_file() {
        ok(
            "lua plugin",
            &format!("wired in {} (+ rexbench-plugin.lua)", init_lua.display()),
        );
    } else {
        let mut missing = Vec::new();
        if !init_loads {
            missing.push("init.lua missing require(\"rexbench\")");
        }
        if !loader_lua.is_file() {
            missing.push("missing rexbench.lua");
        }
        if !plugin_lua.is_file() {
            missing.push("missing rexbench-plugin.lua");
        }
        fail(
            "lua plugin",
            &format!("{} — run install.sh or 'rexbench update'", missing.join(", ")),
            &mut errors,
        );
    }

    if server_up {
        if let Some(km) = rex_api_json("client.keymap", "{}") {
            let audit = audit_keymap_json(&km);
            if !audit.diagnostics.is_empty() {
                fail(
                    "rex keymap",
                    &format!("{} diagnostic(s): {}", audit.diagnostics.len(), audit.diagnostics.join("; ")),
                    &mut errors,
                );
            } else if !audit.shadowed_native.is_empty() {
                fail(
                    "rex keymap",
                    &format!(
                        "stale plugin shadows native Rex keys ({}) — run 'rexbench update' and restart Rex (Cmd+Q)",
                        audit.shadowed_native.join(", ")
                    ),
                    &mut errors,
                );
            } else if audit.rexbench_bindings == 0 {
                warn(
                    "rex keymap",
                    "0 Rexbench bindings loaded — run 'rex config reload'",
                    &mut warnings,
                );
            } else {
                ok(
                    "rex keymap",
                    &format!(
                        "{} Rexbench bindings active, 0 diagnostics, 0 native conflicts",
                        audit.rexbench_bindings
                    ),
                );
            }
        }
    }

    // 4. Core & optional tools
    println!();
    if let Some(git_path) = find_bin("git") {
        let v = cmd_first_line(&git_path, &["--version"]).unwrap_or_else(|| "installed".into());
        ok("git", &format!("{v} ({})", git_path.display()));
    } else {
        warn("git", "not found on PATH (sidebar git features disabled)", &mut warnings);
    }

    if let Some(rg_path) = find_bin("rg") {
        let v = cmd_first_line(&rg_path, &["--version"]).unwrap_or_else(|| "installed".into());
        ok("ripgrep (rg)", &format!("{v} ({})", rg_path.display()));
    } else {
        println!("  · {:<18} not installed (pure-Rust search fallback active)", "ripgrep (rg)");
    }

    if let Some(lg_path) = find_bin("lazygit") {
        ok("lazygit", &lg_path.display().to_string());
    } else {
        println!("  · {:<18} not installed (built-in Git modal still works)", "lazygit");
    }

    // 5. Language servers & linters
    let lsp_candidates = [
        ("Python", &["ty", "basedpyright-langserver", "pyright-langserver", "pylsp", "ruff"][..]),
        ("Rust", &["rust-analyzer"][..]),
        ("Go", &["gopls"][..]),
        ("JS/TS", &["typescript-language-server"][..]),
        ("C/C++", &["clangd"][..]),
        ("Lua", &["lua-language-server"][..]),
        ("Zig", &["zls"][..]),
    ];
    let mut found_lsps = Vec::new();
    for (lang, bins) in lsp_candidates {
        let hits: Vec<&str> = bins.iter().copied().filter(|b| find_bin(b).is_some()).collect();
        if !hits.is_empty() {
            found_lsps.push(format!("{lang}: {}", hits.join(", ")));
        }
    }
    if found_lsps.is_empty() {
        println!(
            "  · {:<18} none detected (built-in symbol fallback active)",
            "LSPs / linters"
        );
    } else {
        ok("LSPs / linters", &found_lsps.join(" · "));
    }

    println!();
    if errors > 0 {
        println!("Doctor found {errors} error(s) and {warnings} warning(s).");
        1
    } else if warnings > 0 {
        println!("Healthy with {warnings} warning(s).");
        0
    } else {
        println!("All checks passed!");
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_audit_keymap_json_clean_vs_conflicting() {
        let clean = json!({
            "bindings": [
                {"keys": ["shift+cmd+e"], "action": "client.key.forward", "source": "rexbench-plugin.lua:365"},
                {"keys": ["alt+cmd+f"], "action": "client.key.forward", "source": "rexbench-plugin.lua:347"},
                {"keys": ["cmd+w"], "action": "client.close", "source": "default"}
            ],
            "diagnostics": []
        });
        let a = audit_keymap_json(&clean);
        assert_eq!(a.rexbench_bindings, 2);
        assert!(a.diagnostics.is_empty());
        assert!(a.shadowed_native.is_empty());

        let bad = json!({
            "bindings": [
                {"keys": ["cmd+w"], "action": "client.key.forward", "source": "rexbench-plugin.lua:340"},
                {"keys": ["cmd+f"], "action": "client.key.forward", "source": "rexbench-plugin.lua:341"}
            ],
            "diagnostics": [
                {"severity": "error", "source": "init.lua:4", "message": "syntax error"}
            ]
        });
        let b = audit_keymap_json(&bad);
        assert_eq!(b.rexbench_bindings, 2);
        assert_eq!(b.shadowed_native, vec!["cmd+w", "cmd+f"]);
        assert_eq!(b.diagnostics.len(), 1);
    }
}
