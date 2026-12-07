//! Self-contained, strictly HTML-escaped browser viewers served over Rexbench's
//! hardened localhost `LiveServer`:
//! 1. Animated GIF / image / media viewer (`/__rexbench_view?path=...`)
//! 2. GitHub-style Side-by-Side & Unified Git Diff viewer (`/__rexbench_diff`)
//!
//! Zero external JS/CSS/CDN dependencies, read-only, works seamlessly on iPad & macOS via Rex.

use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use similar::{ChangeTag, TextDiff};

use crate::git::{GitKind, GitStatus};
use crate::image::png_dimensions_from_bytes;

const MAX_DIFF_FILES: usize = 60;
const MAX_DIFF_LINES_PER_FILE: usize = 1500;
const MAX_DIFF_BYTES: u64 = 2 * 1024 * 1024;
const MAX_UNTRACKED_DIFF_BYTES: u64 = 512 * 1024;
const MAX_WORD_DIFF_CHARS: usize = 2000;

/// Strict HTML escaping for every untrusted string (filenames, branch names, code lines, hunk headers).
pub fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 16);
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Strictly validate a git ref passed via `?base=...` to prevent flag injection or traversal.
pub fn is_valid_git_ref(r: &str) -> bool {
    if r.is_empty() || r.len() > 128 || r.starts_with('-') || r.contains("..") || r.contains("@{") {
        return false;
    }
    r.bytes().all(|b| {
        b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'~' | b'^' | b'@' | b'-')
    })
}

/// Check if a relative path segment represents a secret/credential file that must never be served
/// even inside `/__rexbench_diff`. Unlike static serving, normal tracked dotfiles like `.github`
/// or `.gitignore` remain viewable in diffs.
pub fn is_secret_diff_segment(seg: &str) -> bool {
    let lower = seg.to_ascii_lowercase();
    if lower == ".env"
        || lower.starts_with(".env.")
        || lower.ends_with(".env")
        || matches!(
            lower.as_str(),
            ".git"
                | ".ssh"
                | ".gnupg"
                | ".aws"
                | ".kube"
                | ".docker"
                | ".npmrc"
                | ".netrc"
                | ".pypirc"
                | ".envrc"
                | ".htpasswd"
                | ".pgpass"
                | ".my.cnf"
                | ".vault-token"
                | ".secrets"
                | ".credentials"
                | "id_rsa"
                | "id_ed25519"
                | "id_ecdsa"
                | "id_dsa"
                | "authorized_keys"
                | "known_hosts"
                | "credentials"
                | "credentials.json"
                | "secrets.json"
                | "secrets.yaml"
                | "secrets.yml"
                | "secrets.toml"
                | "terraform.tfstate"
                | "terraform.tfstate.backup"
        )
    {
        return true;
    }
    lower.ends_with(".pem")
        || lower.ends_with(".key")
        || lower.ends_with(".p12")
        || lower.ends_with(".pfx")
        || lower.ends_with(".p8")
        || lower.ends_with(".jks")
        || lower.ends_with(".keystore")
        || lower.ends_with(".kdbx")
        || lower.ends_with(".ppk")
        || lower.ends_with(".ovpn")
        || lower.ends_with(".tfvars")
        || lower.ends_with(".secret")
}

/// Strictly validate a relative file path for `/__rexbench_diff?file=...`.
pub fn is_safe_diff_rel_path(rel: &str) -> bool {
    if rel.is_empty()
        || rel.len() > 1024
        || rel.starts_with('/')
        || rel.starts_with('-')
        || rel.bytes().any(|b| b < 0x20 || b == 0x7f || b == b'\\')
    {
        return false;
    }
    for seg in rel.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." || is_secret_diff_segment(seg) {
            return false;
        }
    }
    true
}

/// Read dimensions directly from the first 24 bytes of an already-opened PNG or GIF file handle
/// (zero extra open, zero full-file read).
pub fn media_dimensions_from_file(file: &mut File) -> Option<(u32, u32)> {
    let mut hdr = [0u8; 24];
    let mut read_n = 0usize;
    while read_n < hdr.len() {
        match file.read(&mut hdr[read_n..]) {
            Ok(0) => break,
            Ok(n) => read_n += n,
            Err(_) => break,
        }
    }
    media_dimensions_from_bytes(&hdr[..read_n])
}

pub fn media_dimensions_from_bytes(data: &[u8]) -> Option<(u32, u32)> {
    if let Some(d) = png_dimensions_from_bytes(data) {
        return Some(d);
    }
    if data.len() >= 10 && (&data[..6] == b"GIF89a" || &data[..6] == b"GIF87a") {
        let w = u16::from_le_bytes([data[6], data[7]]) as u32;
        let h = u16::from_le_bytes([data[8], data[9]]) as u32;
        if w > 0 && h > 0 {
            return Some((w, h));
        }
    }
    None
}

fn format_bytes(n: u64) -> String {
    if n < 1024 {
        format!("{n} B")
    } else if n < 1024 * 1024 {
        format!("{:.1} KB", n as f64 / 1024.0)
    } else {
        format!("{:.2} MB", n as f64 / (1024.0 * 1024.0))
    }
}

/// Render a clean, responsive dark/light browser viewer for animated GIFs, images, SVGs, and videos.
pub fn render_media_viewer_html(
    rel_display: &str,
    raw_url: &str,
    mime: &str,
    file_bytes: u64,
    dims: Option<(u32, u32)>,
    reload_script: &str,
) -> String {
    let fname = rel_display.rsplit('/').next().unwrap_or(rel_display);
    let esc_name = escape_html(fname);
    let esc_rel = escape_html(rel_display);
    let esc_url = escape_html(raw_url);
    let esc_mime = escape_html(mime);
    let size_str = format_bytes(file_bytes);
    let dims_str = dims
        .map(|(w, h)| format!("{w} × {h} · "))
        .unwrap_or_default();
    let is_video = mime.starts_with("video/");
    let is_gif = mime == "image/gif";
    let kind_badge = if is_gif {
        "GIF"
    } else if is_video {
        "VIDEO"
    } else if mime == "image/svg+xml" {
        "SVG"
    } else {
        "IMAGE"
    };

    let media_el = if is_video {
        format!(
            r#"<video id="media" src="{esc_url}" controls autoplay loop muted playsinline></video>"#
        )
    } else {
        format!(r#"<img id="media" src="{esc_url}" alt="{esc_name}">"#)
    };

    format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>{esc_name} — Rexbench</title>
<style>
:root {{
  color-scheme: light dark;
  --bg: #f6f8fa; --surface: #ffffff; --border: #d0d7de; --fg: #1f2328; --muted: #656d76;
  --accent: #0969da; --pill: #eaeef2; --pill-active: #0969da; --pill-active-fg: #ffffff;
  --stage: #eef1f4;
}}
@media (prefers-color-scheme: dark) {{
  :root {{
    --bg: #0d1117; --surface: #161b22; --border: #30363d; --fg: #e6edf3; --muted: #8b949e;
    --accent: #58a6ff; --pill: #21262d; --pill-active: #1f6feb; --pill-active-fg: #ffffff;
    --stage: #090c10;
  }}
}}
* {{ box-sizing: border-box; }}
body {{
  margin: 0; font-family: -apple-system, BlinkMacSystemFont, "SF Pro Text", "Segoe UI", sans-serif;
  background: var(--bg); color: var(--fg); min-height: 100vh; display: flex; flex-direction: column;
}}
header {{
  position: sticky; top: 0; z-index: 10; background: var(--surface); border-bottom: 1px solid var(--border);
  padding: 10px 16px; display: flex; flex-wrap: wrap; align-items: center; gap: 10px;
}}
.title {{ display: flex; align-items: center; gap: 8px; min-width: 0; flex: 1 1 200px; }}
.badge {{
  font-size: 11px; font-weight: 700; letter-spacing: .04em; padding: 2px 7px; border-radius: 999px;
  background: var(--pill-active); color: var(--pill-active-fg); flex: none;
}}
.path {{ font-family: ui-monospace, SFMono-Regular, Menlo, monospace; font-size: 13px; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }}
.meta {{ font-size: 12px; color: var(--muted); white-space: nowrap; }}
.controls {{ display: flex; flex-wrap: wrap; gap: 6px; align-items: center; }}
button, a.btn {{
  appearance: none; border: 1px solid var(--border); background: var(--pill); color: var(--fg);
  padding: 6px 11px; border-radius: 7px; font-size: 12px; font-weight: 600; cursor: pointer;
  text-decoration: none; line-height: 1.2;
}}
button.active {{ background: var(--pill-active); color: var(--pill-active-fg); border-color: transparent; }}
main {{
  flex: 1; display: flex; align-items: center; justify-content: center; padding: 20px; overflow: auto;
  background: var(--stage);
}}
main.bg-dark {{ background: #090c10; }}
main.bg-light {{ background: #ffffff; }}
main.bg-check {{
  background-color: #d0d7de;
  background-image:
    linear-gradient(45deg, #9aa4b2 25%, transparent 25%),
    linear-gradient(-45deg, #9aa4b2 25%, transparent 25%),
    linear-gradient(45deg, transparent 75%, #9aa4b2 75%),
    linear-gradient(-45deg, transparent 75%, #9aa4b2 75%);
  background-size: 20px 20px;
  background-position: 0 0, 0 10px, 10px -10px, -10px 0;
}}
#media {{
  display: block; border-radius: 8px; box-shadow: 0 8px 32px rgba(0,0,0,.28);
  max-width: 100%; max-height: calc(100vh - 108px); width: auto; height: auto;
}}
main.zoom-100 #media {{ max-width: none; max-height: none; }}
main.zoom-200 #media {{ max-width: none; max-height: none; transform: scale(2); transform-origin: center top; }}
</style>
</head>
<body>
<header>
  <div class="title">
    <span class="badge">{kind_badge}</span>
    <span class="path" title="{esc_rel}">{esc_rel}</span>
    <span class="meta">{dims_str}{size_str} · {esc_mime}</span>
  </div>
  <div class="controls">
    <button type="button" data-zoom="fit" class="active">Fit</button>
    <button type="button" data-zoom="100">100%</button>
    <button type="button" data-zoom="200">200%</button>
    <button type="button" data-bg="auto" class="active">Auto</button>
    <button type="button" data-bg="dark">Dark</button>
    <button type="button" data-bg="light">Light</button>
    <button type="button" data-bg="check">Grid</button>
    <a class="btn" href="{esc_url}" target="_blank" rel="noopener">Raw ↗</a>
  </div>
</header>
<main id="stage">
  {media_el}
</main>
<script>
(function(){{
  var stage = document.getElementById('stage');
  function setZoom(z){{
    stage.classList.remove('zoom-100','zoom-200');
    if(z==='100') stage.classList.add('zoom-100');
    if(z==='200') stage.classList.add('zoom-200');
    document.querySelectorAll('[data-zoom]').forEach(function(b){{
      b.classList.toggle('active', b.getAttribute('data-zoom')===z);
    }});
  }}
  function setBg(bg){{
    stage.classList.remove('bg-dark','bg-light','bg-check');
    if(bg==='dark') stage.classList.add('bg-dark');
    if(bg==='light') stage.classList.add('bg-light');
    if(bg==='check') stage.classList.add('bg-check');
    document.querySelectorAll('[data-bg]').forEach(function(b){{
      b.classList.toggle('active', b.getAttribute('data-bg')===bg);
    }});
  }}
  document.querySelectorAll('[data-zoom]').forEach(function(b){{
    b.addEventListener('click', function(){{ setZoom(b.getAttribute('data-zoom')); }});
  }});
  document.querySelectorAll('[data-bg]').forEach(function(b){{
    b.addEventListener('click', function(){{ setBg(b.getAttribute('data-bg')); }});
  }});
}})();
</script>
{reload_script}
</body>
</html>"#
    )
}

#[derive(Debug)]
struct ParsedLine {
    old_ln: Option<usize>,
    new_ln: Option<usize>,
    sign: char,
    code: String,
}

#[derive(Debug)]
struct ParsedHunk {
    header: String,
    lines: Vec<ParsedLine>,
}

#[derive(Debug)]
struct ParsedFileDiff {
    rel: String,
    badge: &'static str,
    badge_cls: &'static str,
    adds: usize,
    dels: usize,
    hunks: Vec<ParsedHunk>,
    binary: bool,
    truncated: bool,
    note: Option<String>,
}

fn parse_hunk_start(header: &str) -> Option<(usize, usize)> {
    let rest = header.strip_prefix("@@ ")?;
    let end = rest.find(" @@")?;
    let range = &rest[..end];
    let mut parts = range.split_whitespace();
    let old_part = parts.next()?.strip_prefix('-')?;
    let new_part = parts.next()?.strip_prefix('+')?;
    let old_ln = old_part.split(',').next()?.parse::<usize>().ok()?.max(1);
    let new_ln = new_part.split(',').next()?.parse::<usize>().ok()?.max(1);
    Some((old_ln, new_ln))
}

fn parse_unified_diff(
    rel: String,
    badge: &'static str,
    badge_cls: &'static str,
    raw: &str,
) -> ParsedFileDiff {
    let mut hunks: Vec<ParsedHunk> = Vec::new();
    let mut adds = 0usize;
    let mut dels = 0usize;
    let mut old_ln = 1usize;
    let mut new_ln = 1usize;
    let mut total_lines = 0usize;
    let mut truncated = false;
    let mut binary = false;

    for line in raw.lines() {
        if line.starts_with("Binary files ") || line == "GIT binary patch" {
            binary = true;
            continue;
        }
        if let Some((o, n)) = parse_hunk_start(line) {
            old_ln = o;
            new_ln = n;
            hunks.push(ParsedHunk {
                header: line.to_string(),
                lines: Vec::new(),
            });
            continue;
        }
        let Some(cur_hunk) = hunks.last_mut() else {
            continue;
        };
        if total_lines >= MAX_DIFF_LINES_PER_FILE {
            truncated = true;
            break;
        }
        if let Some(code) = line.strip_prefix('+') {
            adds += 1;
            total_lines += 1;
            cur_hunk.lines.push(ParsedLine {
                old_ln: None,
                new_ln: Some(new_ln),
                sign: '+',
                code: code.to_string(),
            });
            new_ln += 1;
        } else if let Some(code) = line.strip_prefix('-') {
            dels += 1;
            total_lines += 1;
            cur_hunk.lines.push(ParsedLine {
                old_ln: Some(old_ln),
                new_ln: None,
                sign: '-',
                code: code.to_string(),
            });
            old_ln += 1;
        } else if let Some(code) = line.strip_prefix(' ') {
            total_lines += 1;
            cur_hunk.lines.push(ParsedLine {
                old_ln: Some(old_ln),
                new_ln: Some(new_ln),
                sign: ' ',
                code: code.to_string(),
            });
            old_ln += 1;
            new_ln += 1;
        }
    }

    ParsedFileDiff {
        rel,
        badge,
        badge_cls,
        adds,
        dels,
        hunks,
        binary,
        truncated,
        note: None,
    }
}

fn tokenize_for_diff(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let start = i;
        let ch = s[i..].chars().next().unwrap();
        if ch.is_alphanumeric() || ch == '_' {
            i += ch.len_utf8();
            while i < bytes.len() {
                let c2 = s[i..].chars().next().unwrap();
                if c2.is_alphanumeric() || c2 == '_' {
                    i += c2.len_utf8();
                } else {
                    break;
                }
            }
        } else if ch.is_whitespace() {
            i += ch.len_utf8();
            while i < bytes.len() {
                let c2 = s[i..].chars().next().unwrap();
                if c2.is_whitespace() {
                    i += c2.len_utf8();
                } else {
                    break;
                }
            }
        } else {
            i += ch.len_utf8();
        }
        out.push(&s[start..i]);
    }
    out
}

fn word_diff_html(old_line: &str, new_line: &str) -> (String, String) {
    if old_line.len() + new_line.len() > MAX_WORD_DIFF_CHARS {
        return (escape_html(old_line), escape_html(new_line));
    }
    let old_toks = tokenize_for_diff(old_line);
    let new_toks = tokenize_for_diff(new_line);
    let diff = TextDiff::from_slices(&old_toks, &new_toks);
    let mut old_html = String::with_capacity(old_line.len() + 32);
    let mut new_html = String::with_capacity(new_line.len() + 32);
    let mut in_del = false;
    let mut in_add = false;
    for change in diff.iter_all_changes() {
        let esc = escape_html(change.value());
        match change.tag() {
            ChangeTag::Equal => {
                if in_del {
                    old_html.push_str("</mark>");
                    in_del = false;
                }
                if in_add {
                    new_html.push_str("</mark>");
                    in_add = false;
                }
                old_html.push_str(&esc);
                new_html.push_str(&esc);
            }
            ChangeTag::Delete => {
                if !in_del {
                    old_html.push_str("<mark class=\"dw\">");
                    in_del = true;
                }
                old_html.push_str(&esc);
            }
            ChangeTag::Insert => {
                if !in_add {
                    new_html.push_str("<mark class=\"aw\">");
                    in_add = true;
                }
                new_html.push_str(&esc);
            }
        }
    }
    if in_del {
        old_html.push_str("</mark>");
    }
    if in_add {
        new_html.push_str("</mark>");
    }
    (old_html, new_html)
}

fn render_hunk_tables(hunks: &[ParsedHunk]) -> (String, String) {
    let mut uni = String::new();
    let mut split = String::new();

    for h in hunks {
        let esc_hdr = escape_html(&h.header);
        uni.push_str(&format!(
            "<tr class=\"hunk\"><td class=\"ln\">…</td><td class=\"ln\">…</td><td class=\"sg\"></td><td class=\"cd\">{esc_hdr}</td></tr>\n"
        ));
        split.push_str(&format!(
            "<tr class=\"hunk\"><td class=\"ln\">…</td><td class=\"cd\" colspan=\"3\">{esc_hdr}</td></tr>\n"
        ));

        let mut i = 0;
        while i < h.lines.len() {
            if h.lines[i].sign == ' ' {
                let l = &h.lines[i];
                let o = l.old_ln.map(|n| n.to_string()).unwrap_or_default();
                let n = l.new_ln.map(|n| n.to_string()).unwrap_or_default();
                let c = escape_html(&l.code);
                uni.push_str(&format!(
                    "<tr class=\"ctx\"><td class=\"ln\">{o}</td><td class=\"ln\">{n}</td><td class=\"sg\"> </td><td class=\"cd\">{c}</td></tr>\n"
                ));
                split.push_str(&format!(
                    "<tr class=\"ctx\"><td class=\"ln\">{o}</td><td class=\"cd\">{c}</td><td class=\"ln\">{n}</td><td class=\"cd\">{c}</td></tr>\n"
                ));
                i += 1;
                continue;
            }

            // Collect contiguous `-` then `+` block for side-by-side alignment + word diff highlights.
            let mut dels = Vec::new();
            while i < h.lines.len() && h.lines[i].sign == '-' {
                dels.push(&h.lines[i]);
                i += 1;
            }
            let mut adds = Vec::new();
            while i < h.lines.len() && h.lines[i].sign == '+' {
                adds.push(&h.lines[i]);
                i += 1;
            }

            let pair_n = dels.len().min(adds.len());
            let mut del_htmls: Vec<String> = Vec::with_capacity(dels.len());
            let mut add_htmls: Vec<String> = Vec::with_capacity(adds.len());
            for k in 0..pair_n {
                let (dh, ah) = word_diff_html(&dels[k].code, &adds[k].code);
                del_htmls.push(dh);
                add_htmls.push(ah);
            }
            for d in dels.iter().skip(pair_n) {
                del_htmls.push(escape_html(&d.code));
            }
            for a in adds.iter().skip(pair_n) {
                add_htmls.push(escape_html(&a.code));
            }

            // Unified rows: all deletes, then all adds
            for (d, dh) in dels.iter().zip(&del_htmls) {
                let o = d.old_ln.map(|n| n.to_string()).unwrap_or_default();
                uni.push_str(&format!(
                    "<tr class=\"del\"><td class=\"ln\">{o}</td><td class=\"ln\"></td><td class=\"sg\">-</td><td class=\"cd\">{dh}</td></tr>\n"
                ));
            }
            for (a, ah) in adds.iter().zip(&add_htmls) {
                let n = a.new_ln.map(|n| n.to_string()).unwrap_or_default();
                uni.push_str(&format!(
                    "<tr class=\"add\"><td class=\"ln\"></td><td class=\"ln\">{n}</td><td class=\"sg\">+</td><td class=\"cd\">{ah}</td></tr>\n"
                ));
            }

            // Split rows: paired side-by-side
            let rows_n = dels.len().max(adds.len());
            for k in 0..rows_n {
                let left = match dels.get(k) {
                    Some(d) => {
                        let o = d.old_ln.map(|n| n.to_string()).unwrap_or_default();
                        format!("<td class=\"ln del\">{o}</td><td class=\"cd del\">{}</td>", del_htmls[k])
                    }
                    None => "<td class=\"ln empty\"></td><td class=\"cd empty\"></td>".to_string(),
                };
                let right = match adds.get(k) {
                    Some(a) => {
                        let n = a.new_ln.map(|n| n.to_string()).unwrap_or_default();
                        format!("<td class=\"ln add\">{n}</td><td class=\"cd add\">{}</td>", add_htmls[k])
                    }
                    None => "<td class=\"ln empty\"></td><td class=\"cd empty\"></td>".to_string(),
                };
                split.push_str(&format!("<tr>{left}{right}</tr>\n"));
            }
        }
    }

    (uni, split)
}

fn kind_badge(kind: GitKind) -> (&'static str, &'static str) {
    match kind {
        GitKind::Added => ("A", "b-add"),
        GitKind::Untracked => ("NEW", "b-add"),
        GitKind::Deleted => ("D", "b-del"),
        GitKind::Renamed => ("R", "b-mod"),
        GitKind::Conflict => ("!", "b-del"),
        _ => ("M", "b-mod"),
    }
}

/// Strictly validate that `rel` stays inside `canon_root` (no symlinks, FIFOs, devices, or secret
/// canonical components). Returns `Some(Some(canon))` for an existing verified regular file,
/// `Some(None)` for a deleted tracked file in `status.files`, or `None` if rejected.
pub fn validate_diff_candidate(
    canon_root: &Path,
    rel: &str,
    status: &GitStatus,
) -> Option<Option<PathBuf>> {
    if !is_safe_diff_rel_path(rel) {
        return None;
    }
    let abs = canon_root.join(rel);
    match fs::symlink_metadata(&abs) {
        Ok(lmeta) => {
            // Reject symlinks, FIFOs, sockets, devices, directories (prevents root-jail escape & FIFO hangs).
            if !lmeta.file_type().is_file() {
                return None;
            }
            let canon = fs::canonicalize(&abs).ok()?;
            if !canon.starts_with(canon_root) {
                return None;
            }
            let canon_rel = canon.strip_prefix(canon_root).ok()?;
            for comp in canon_rel.components() {
                match comp {
                    Component::Normal(os) => {
                        let s = os.to_str()?;
                        if is_secret_diff_segment(s) {
                            return None;
                        }
                    }
                    _ => return None,
                }
            }
            Some(Some(canon))
        }
        Err(_) => {
            // Only allow non-existent paths if git explicitly tracks them as deleted/changed.
            if status.files.contains_key(rel) {
                Some(None)
            } else {
                None
            }
        }
    }
}

/// Run `git` with stdout strictly capped at `MAX_DIFF_BYTES` so huge files can never OOM `rb-editor`.
fn run_git_bounded(root: &Path, args: &[&str], accept_exit_1: bool) -> Option<String> {
    let mut child = Command::new("git")
        .args(args)
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let mut buf = Vec::with_capacity(8192);
    let _ = stdout
        .by_ref()
        .take(MAX_DIFF_BYTES + 1)
        .read_to_end(&mut buf);
    if (buf.len() as u64) > MAX_DIFF_BYTES {
        buf.truncate(MAX_DIFF_BYTES as usize);
        let _ = child.kill();
    }
    let status = child.wait().ok()?;
    let ok = status.success() || (accept_exit_1 && status.code() == Some(1));
    if !ok && buf.is_empty() {
        return None;
    }
    Some(String::from_utf8_lossy(&buf).into_owned())
}

fn load_file_diff_text(
    root: &Path,
    rel: &str,
    base_ref: Option<&str>,
    staged: bool,
    verified_file: Option<&Path>,
) -> String {
    if let Some(mb) = base_ref {
        if let Some(d) = run_git_bounded(
            root,
            &["diff", "--no-ext-diff", "--no-textconv", "-M", mb, "--", rel],
            false,
        ) {
            if !d.is_empty() {
                return d;
            }
        }
    } else {
        let primary: Vec<&str> = if staged {
            vec!["diff", "--cached", "--no-ext-diff", "--no-textconv", "--", rel]
        } else {
            vec!["diff", "--no-ext-diff", "--no-textconv", "--", rel]
        };
        if let Some(d) = run_git_bounded(root, &primary, false) {
            if !d.is_empty() {
                return d;
            }
        }
        let alt: Vec<&str> = if staged {
            vec!["diff", "--no-ext-diff", "--no-textconv", "--", rel]
        } else {
            vec!["diff", "--cached", "--no-ext-diff", "--no-textconv", "--", rel]
        };
        if let Some(d) = run_git_bounded(root, &alt, false) {
            if !d.is_empty() {
                return d;
            }
        }
    }

    // Untracked/new file: open safely with O_NOFOLLOW | O_NONBLOCK + fstat to avoid TOCTOU/FIFO hangs.
    let Some(canon) = verified_file else {
        return String::new();
    };
    let Ok(mut file) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(canon)
    else {
        return String::new();
    };
    let Ok(meta) = file.metadata() else {
        return String::new();
    };
    if !meta.is_file() || meta.len() > MAX_UNTRACKED_DIFF_BYTES {
        return String::new();
    }
    let mut bytes = Vec::with_capacity((meta.len() as usize).min(64 * 1024));
    if file
        .by_ref()
        .take(MAX_UNTRACKED_DIFF_BYTES + 1)
        .read_to_end(&mut bytes)
        .is_err()
        || (bytes.len() as u64) > MAX_UNTRACKED_DIFF_BYTES
    {
        return String::new();
    }
    if bytes.iter().take(4096).any(|&b| b == 0) {
        return "Binary files /dev/null and new differ\n".to_string();
    }
    let txt = String::from_utf8_lossy(&bytes);
    let count = txt.lines().count().max(1);
    let mut synth = format!("@@ -0,0 +1,{count} @@\n");
    for l in txt.lines().take(MAX_DIFF_LINES_PER_FILE) {
        synth.push('+');
        synth.push_str(l);
        synth.push('\n');
    }
    synth
}

/// Render a full GitHub-style Git Diff HTML document for the workspace (or a single file),
/// returning `(html, watched_paths)` so `LiveServer` can auto-reload on edits or git operations.
pub fn render_git_diff_html(
    root: &Path,
    filter_file: Option<&str>,
    base_ref: Option<&str>,
    reload_script: &str,
) -> (String, Vec<PathBuf>) {
    let valid_base = base_ref.filter(|r| is_valid_git_ref(r));
    let canon_root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let status = GitStatus::load_against(&canon_root, valid_base, false);
    let mut watched: Vec<PathBuf> = Vec::new();

    if !status.is_repo {
        let html = render_empty_diff_page(
            "Not a Git repository",
            "Initialize git or open a Git repository to view diffs in the browser.",
            reload_script,
        );
        return (html, watched);
    }

    // Build ordered file list (filtered to `filter_file` if requested, always symlink/secret jailed).
    let mut candidates: Vec<(String, GitKind, bool, Option<PathBuf>)> = Vec::new();
    if let Some(target) = filter_file {
        if let Some(verified) = validate_diff_candidate(&canon_root, target, &status) {
            let (kind, staged) = status
                .files
                .get(target)
                .map(|(k, xy)| {
                    let b = xy.as_bytes();
                    (*k, b.first().is_some_and(|&c| c != b' ' && c != b'?'))
                })
                .unwrap_or((GitKind::Modified, false));
            candidates.push((target.to_string(), kind, staged, verified));
        }
    } else {
        for (rel, (kind, xy)) in &status.files {
            if *kind == GitKind::Ignored {
                continue;
            }
            let Some(verified) = validate_diff_candidate(&canon_root, rel, &status) else {
                continue;
            };
            let b = xy.as_bytes();
            let staged = b.first().is_some_and(|&c| c != b' ' && c != b'?');
            candidates.push((rel.clone(), *kind, staged, verified));
        }
        candidates.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
    }

    let omitted_files = candidates.len().saturating_sub(MAX_DIFF_FILES);
    candidates.truncate(MAX_DIFF_FILES);

    let mut files: Vec<ParsedFileDiff> = Vec::with_capacity(candidates.len());
    let mut total_adds = 0usize;
    let mut total_dels = 0usize;

    for (rel, kind, staged, verified) in candidates {
        if let Some(ref canon) = verified {
            watched.push(canon.clone());
        }
        let (badge, badge_cls) = kind_badge(kind);
        let raw = load_file_diff_text(&canon_root, &rel, valid_base, staged, verified.as_deref());
        let mut parsed = parse_unified_diff(rel, badge, badge_cls, &raw);
        if parsed.hunks.is_empty() && !parsed.binary {
            parsed.note = Some("No textual changes against this base.".into());
        }
        total_adds += parsed.adds;
        total_dels += parsed.dels;
        files.push(parsed);
    }

    let branch = if status.branch.is_empty() {
        "HEAD".to_string()
    } else {
        status.branch.clone()
    };
    let base_lbl = valid_base.unwrap_or("HEAD");
    let title = match filter_file {
        Some(f) => format!("{} — Diff · Rexbench", f.rsplit('/').next().unwrap_or(f)),
        None => format!("Git Diff ({branch}) — Rexbench"),
    };

    let all_link = if filter_file.is_some() {
        let href = match valid_base {
            Some(b) => format!("/__rexbench_diff?base={}", encode_query_val(b)),
            None => "/__rexbench_diff".to_string(),
        };
        format!(r#"<a class="btn" href="{href}">← All files</a>"#)
    } else {
        String::new()
    };

    // File jump strip
    let mut nav_chips = String::new();
    if files.len() > 1 {
        nav_chips.push_str("<nav class=\"file-nav\" aria-label=\"Changed files\">");
        for (idx, f) in files.iter().enumerate() {
            let short = f.rel.rsplit('/').next().unwrap_or(&f.rel);
            let esc_short = escape_html(short);
            let esc_rel = escape_html(&f.rel);
            nav_chips.push_str(&format!(
                "<a class=\"chip\" href=\"#f{idx}\" title=\"{esc_rel}\"><span class=\"badge {cls}\">{b}</span>{esc_short} <span class=\"st-a\">+{a}</span> <span class=\"st-d\">-{d}</span></a>",
                cls = f.badge_cls,
                b = f.badge,
                a = f.adds,
                d = f.dels
            ));
        }
        nav_chips.push_str("</nav>");
    }

    // File cards
    let mut cards = String::new();
    if files.is_empty() {
        cards.push_str(
            "<div class=\"empty-state\"><h2>✓ Working tree clean</h2><p>No modified or untracked files to diff. Edit a file and save — this page refreshes automatically.</p></div>",
        );
    } else {
        for (idx, f) in files.iter().enumerate() {
            let esc_rel = escape_html(&f.rel);
            let focus_href = {
                let mut u = format!("/__rexbench_diff?file={}", encode_query_val(&f.rel));
                if let Some(b) = valid_base {
                    u.push_str("&amp;base=");
                    u.push_str(&encode_query_val(b));
                }
                u
            };
            let focus_btn = if filter_file.is_none() {
                format!(r#"<a class="mini-btn" href="{focus_href}">Focus</a>"#)
            } else {
                String::new()
            };
            let preview_btn = if crate::liveserver::LiveServer::is_media(Path::new(&f.rel))
                && !f.rel.split('/').any(|s| s.starts_with('.'))
            {
                let vhref = format!("/__rexbench_view?path={}", encode_query_val(&f.rel));
                format!(r#"<a class="mini-btn" href="{vhref}">Preview ↗</a>"#)
            } else {
                String::new()
            };

            let body_html = if f.binary {
                "<div class=\"note\">Binary file changed.</div>".to_string()
            } else if let Some(ref note) = f.note {
                format!("<div class=\"note\">{}</div>", escape_html(note))
            } else {
                let (uni_rows, split_rows) = render_hunk_tables(&f.hunks);
                let trunc = if f.truncated {
                    format!(
                        "<div class=\"note\">Showing first {MAX_DIFF_LINES_PER_FILE} diff lines for responsiveness.</div>"
                    )
                } else {
                    String::new()
                };
                format!(
                    "<div class=\"tbl-wrap\">\
                     <table class=\"diff diff-unified\"><tbody>{uni_rows}</tbody></table>\
                     <table class=\"diff diff-split\"><tbody>{split_rows}</tbody></table>\
                     </div>{trunc}"
                )
            };

            cards.push_str(&format!(
                "<details class=\"card\" id=\"f{idx}\" open>\
                 <summary class=\"card-hdr\">\
                   <span class=\"chev\">▾</span>\
                   <span class=\"badge {cls}\">{b}</span>\
                   <span class=\"fname\">{esc_rel}</span>\
                   <span class=\"stats\"><span class=\"st-a\">+{a}</span> <span class=\"st-d\">-{d}</span></span>\
                   {preview_btn}{focus_btn}\
                 </summary>\
                 {body_html}\
                 </details>\n",
                cls = f.badge_cls,
                b = f.badge,
                a = f.adds,
                d = f.dels
            ));
        }
        if omitted_files > 0 {
            cards.push_str(&format!(
                "<div class=\"note\">… and {omitted_files} more changed file(s) omitted (showing first {MAX_DIFF_FILES}).</div>"
            ));
        }
    }

    let esc_title = escape_html(&title);
    let esc_branch = escape_html(&branch);
    let esc_base = escape_html(base_lbl);
    let fcount = files.len();
    let fword = if fcount == 1 { "file" } else { "files" };

    let html = format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>{esc_title}</title>
<style>
:root {{
  color-scheme: light dark;
  --bg: #f6f8fa; --surface: #ffffff; --hdr: #f6f8fa; --border: #d0d7de; --fg: #1f2328; --muted: #656d76;
  --accent: #0969da; --pill: #eaeef2; --pill-active: #0969da; --pill-active-fg: #ffffff;
  --add-bg: #dafbe1; --add-ln: #ccffd8; --add-w: #abf2bc; --add-fg: #1a7f37;
  --del-bg: #ffebe9; --del-ln: #ffd7d5; --del-w: #ffc1c0; --del-fg: #cf222e;
  --hunk-bg: #ddf4ff; --hunk-fg: #0969da; --empty-bg: #f6f8fa;
  --mod-fg: #9a6700; --mod-bg: #fff8c5;
}}
@media (prefers-color-scheme: dark) {{
  :root:not([data-theme="light"]) {{
    --bg: #0d1117; --surface: #0d1117; --hdr: #161b22; --border: #30363d; --fg: #e6edf3; --muted: #8b949e;
    --accent: #58a6ff; --pill: #21262d; --pill-active: #1f6feb; --pill-active-fg: #ffffff;
    --add-bg: rgba(46,160,67,.16); --add-ln: rgba(46,160,67,.28); --add-w: rgba(46,160,67,.46); --add-fg: #3fb950;
    --del-bg: rgba(248,81,73,.16); --del-ln: rgba(248,81,73,.28); --del-w: rgba(248,81,73,.46); --del-fg: #f85149;
    --hunk-bg: rgba(56,139,253,.14); --hunk-fg: #79c0ff; --empty-bg: #161b22;
    --mod-fg: #d29922; --mod-bg: rgba(210,153,34,.18);
  }}
}}
:root[data-theme="dark"] {{
  color-scheme: dark;
  --bg: #0d1117; --surface: #0d1117; --hdr: #161b22; --border: #30363d; --fg: #e6edf3; --muted: #8b949e;
  --accent: #58a6ff; --pill: #21262d; --pill-active: #1f6feb; --pill-active-fg: #ffffff;
  --add-bg: rgba(46,160,67,.16); --add-ln: rgba(46,160,67,.28); --add-w: rgba(46,160,67,.46); --add-fg: #3fb950;
  --del-bg: rgba(248,81,73,.16); --del-ln: rgba(248,81,73,.28); --del-w: rgba(248,81,73,.46); --del-fg: #f85149;
  --hunk-bg: rgba(56,139,253,.14); --hunk-fg: #79c0ff; --empty-bg: #161b22;
  --mod-fg: #d29922; --mod-bg: rgba(210,153,34,.18);
}}
* {{ box-sizing: border-box; }}
body {{
  margin: 0; font-family: -apple-system, BlinkMacSystemFont, "SF Pro Text", "Segoe UI", sans-serif;
  background: var(--bg); color: var(--fg); line-height: 1.45;
}}
header.topbar {{
  position: sticky; top: 0; z-index: 20; background: var(--hdr); border-bottom: 1px solid var(--border);
  padding: 10px 14px; display: flex; flex-wrap: wrap; align-items: center; gap: 8px 12px;
}}
.summary {{ display: flex; flex-wrap: wrap; align-items: center; gap: 8px; flex: 1 1 220px; min-width: 0; }}
.branch {{ font-family: ui-monospace, SFMono-Regular, Menlo, monospace; font-weight: 700; font-size: 13px; }}
.base {{ font-size: 12px; color: var(--muted); }}
.st-a {{ color: var(--add-fg); font-weight: 700; font-family: ui-monospace, SFMono-Regular, Menlo, monospace; font-size: 12px; }}
.st-d {{ color: var(--del-fg); font-weight: 700; font-family: ui-monospace, SFMono-Regular, Menlo, monospace; font-size: 12px; }}
.controls {{ display: flex; flex-wrap: wrap; gap: 6px; align-items: center; }}
button, a.btn, a.mini-btn {{
  appearance: none; border: 1px solid var(--border); background: var(--pill); color: var(--fg);
  padding: 5px 10px; border-radius: 7px; font-size: 12px; font-weight: 600; cursor: pointer;
  text-decoration: none; line-height: 1.2;
}}
a.mini-btn {{ padding: 3px 8px; font-size: 11px; }}
button.active {{ background: var(--pill-active); color: var(--pill-active-fg); border-color: transparent; }}
main {{ max-width: 1520px; margin: 0 auto; padding: 12px 14px 48px; }}
.file-nav {{
  display: flex; flex-wrap: wrap; gap: 6px; margin-bottom: 14px;
}}
.chip {{
  display: inline-flex; align-items: center; gap: 6px; padding: 4px 9px; border-radius: 8px;
  background: var(--hdr); border: 1px solid var(--border); color: var(--fg); text-decoration: none;
  font-size: 12px; font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
}}
.chip:hover {{ border-color: var(--accent); }}
.badge {{
  display: inline-block; font-size: 10px; font-weight: 700; padding: 1px 5px; border-radius: 5px;
  font-family: ui-monospace, SFMono-Regular, Menlo, monospace; flex: none;
}}
.b-add {{ background: var(--add-bg); color: var(--add-fg); }}
.b-del {{ background: var(--del-bg); color: var(--del-fg); }}
.b-mod {{ background: var(--mod-bg); color: var(--mod-fg); }}
.card {{
  background: var(--surface); border: 1px solid var(--border); border-radius: 10px;
  margin-bottom: 16px; overflow: hidden;
}}
summary.card-hdr {{
  list-style: none; cursor: pointer; background: var(--hdr); padding: 9px 12px;
  border-bottom: 1px solid var(--border); display: flex; align-items: center; gap: 8px; flex-wrap: wrap;
}}
summary.card-hdr::-webkit-details-marker {{ display: none; }}
.card:not([open]) summary.card-hdr {{ border-bottom: 0; }}
.card:not([open]) .chev {{ transform: rotate(-90deg); }}
.chev {{ color: var(--muted); transition: transform .12s; display: inline-block; width: 12px; }}
.fname {{
  font-family: ui-monospace, SFMono-Regular, Menlo, monospace; font-size: 13px; font-weight: 600;
  flex: 1 1 160px; word-break: break-all;
}}
.stats {{ display: inline-flex; gap: 6px; align-items: center; }}
.tbl-wrap {{ overflow-x: auto; -webkit-overflow-scrolling: touch; }}
table.diff {{
  width: 100%; border-collapse: collapse; font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
  font-size: 12.5px; line-height: 1.5; tab-size: 4;
}}
body.mode-unified .diff-split {{ display: none; }}
body.mode-split .diff-unified {{ display: none; }}
table.diff-split {{ table-layout: fixed; }}
table.diff td {{ padding: 0 8px; vertical-align: top; }}
table.diff td.ln {{
  width: 48px; min-width: 44px; text-align: right; color: var(--muted); user-select: none;
  border-right: 1px solid var(--border); padding: 0 7px; font-size: 11.5px;
}}
table.diff td.sg {{ width: 20px; text-align: center; user-select: none; padding: 0 3px; font-weight: 700; }}
table.diff td.cd {{ white-space: pre; }}
body.wrap-on table.diff td.cd {{ white-space: pre-wrap; word-break: break-word; }}
table.diff-split td.cd {{ width: calc(50% - 48px); overflow-x: auto; }}
table.diff tr.hunk td {{ background: var(--hunk-bg); color: var(--hunk-fg); padding: 4px 8px; font-size: 12px; }}
table.diff tr.add td {{ background: var(--add-bg); }}
table.diff tr.add td.ln {{ background: var(--add-ln); color: var(--add-fg); }}
table.diff tr.add td.sg {{ color: var(--add-fg); }}
table.diff tr.del td {{ background: var(--del-bg); }}
table.diff tr.del td.ln {{ background: var(--del-ln); color: var(--del-fg); }}
table.diff tr.del td.sg {{ color: var(--del-fg); }}
table.diff td.add {{ background: var(--add-bg); }}
table.diff td.ln.add {{ background: var(--add-ln); color: var(--add-fg); }}
table.diff td.del {{ background: var(--del-bg); }}
table.diff td.ln.del {{ background: var(--del-ln); color: var(--del-fg); }}
table.diff td.empty {{ background: var(--empty-bg); }}
mark.aw {{ background: var(--add-w); color: inherit; border-radius: 3px; padding: 0 1px; }}
mark.dw {{ background: var(--del-w); color: inherit; border-radius: 3px; padding: 0 1px; }}
.note, .empty-state {{ padding: 18px 16px; color: var(--muted); font-size: 13px; }}
.empty-state {{ text-align: center; padding: 48px 16px; }}
.empty-state h2 {{ color: var(--add-fg); margin: 0 0 6px; font-size: 18px; }}
</style>
</head>
<body class="mode-unified">
<header class="topbar">
  <div class="summary">
    {all_link}
    <span class="branch">⎇ {esc_branch}</span>
    <span class="base">vs {esc_base} · {fcount} {fword}</span>
    <span class="st-a">+{total_adds}</span>
    <span class="st-d">-{total_dels}</span>
  </div>
  <div class="controls">
    <button type="button" id="btn-split">Split</button>
    <button type="button" id="btn-uni">Unified</button>
    <button type="button" id="btn-wrap">Wrap</button>
    <button type="button" id="btn-theme">Theme</button>
  </div>
</header>
<main>
{nav_chips}
{cards}
</main>
<script>
(function(){{
  var body = document.body;
  var root = document.documentElement;
  var savedMode = localStorage.getItem('rb_diff_mode');
  var mode = savedMode || (window.innerWidth >= 860 ? 'split' : 'unified');
  var wrap = localStorage.getItem('rb_diff_wrap') === '1';
  var theme = localStorage.getItem('rb_diff_theme') || 'auto';

  function apply(){{
    body.classList.toggle('mode-split', mode === 'split');
    body.classList.toggle('mode-unified', mode !== 'split');
    body.classList.toggle('wrap-on', wrap);
    if(theme === 'auto') root.removeAttribute('data-theme');
    else root.setAttribute('data-theme', theme);
    document.getElementById('btn-split').classList.toggle('active', mode === 'split');
    document.getElementById('btn-uni').classList.toggle('active', mode !== 'split');
    document.getElementById('btn-wrap').classList.toggle('active', wrap);
    document.getElementById('btn-theme').textContent = theme === 'auto' ? 'Theme: Auto' : (theme === 'dark' ? 'Theme: Dark' : 'Theme: Light');
  }}
  document.getElementById('btn-split').onclick = function(){{ mode = 'split'; localStorage.setItem('rb_diff_mode', mode); apply(); }};
  document.getElementById('btn-uni').onclick = function(){{ mode = 'unified'; localStorage.setItem('rb_diff_mode', mode); apply(); }};
  document.getElementById('btn-wrap').onclick = function(){{ wrap = !wrap; localStorage.setItem('rb_diff_wrap', wrap ? '1' : '0'); apply(); }};
  document.getElementById('btn-theme').onclick = function(){{
    theme = theme === 'auto' ? 'dark' : (theme === 'dark' ? 'light' : 'auto');
    localStorage.setItem('rb_diff_theme', theme);
    apply();
  }};
  apply();

  // Preserve scroll across live reloads
  var skey = 'rb_diff_scroll:' + location.pathname + location.search;
  var prevY = sessionStorage.getItem(skey);
  if(prevY !== null){{ window.scrollTo(0, parseInt(prevY, 10) || 0); }}
  window.addEventListener('scroll', function(){{ sessionStorage.setItem(skey, String(window.scrollY)); }}, {{passive:true}});
}})();
</script>
{reload_script}
</body>
</html>"#
    );

    (html, watched)
}

fn render_empty_diff_page(heading: &str, msg: &str, reload_script: &str) -> String {
    let h = escape_html(heading);
    let m = escape_html(msg);
    format!(
        r#"<!doctype html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>{h} — Rexbench</title><style>body{{margin:0;min-height:100vh;display:grid;place-items:center;font-family:-apple-system,BlinkMacSystemFont,sans-serif;background:#0d1117;color:#e6edf3;padding:24px;text-align:center}}p{{color:#8b949e}}</style></head><body><div><h2>{h}</h2><p>{m}</p></div>{reload_script}</body></html>"#
    )
}

pub fn encode_query_val(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'/') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_escape_html_neutralizes_xss() {
        let s = r#"<script>alert("x&'y'")</script>"#;
        assert_eq!(
            escape_html(s),
            "&lt;script&gt;alert(&quot;x&amp;&#39;y&#39;&quot;)&lt;/script&gt;"
        );
    }

    #[test]
    fn test_git_ref_and_diff_path_validation() {
        assert!(is_valid_git_ref("HEAD"));
        assert!(is_valid_git_ref("main"));
        assert!(is_valid_git_ref("feat/live-server"));
        assert!(is_valid_git_ref("HEAD~2"));
        assert!(!is_valid_git_ref("--exec=evil"));
        assert!(!is_valid_git_ref("main..HEAD"));
        assert!(!is_valid_git_ref("HEAD@{0}"));
        assert!(!is_valid_git_ref("a b"));

        assert!(is_safe_diff_rel_path("src/editor.rs"));
        assert!(is_safe_diff_rel_path(".github/workflows/ci.yml"));
        assert!(is_safe_diff_rel_path(".gitignore"));
        assert!(!is_safe_diff_rel_path("../secret.txt"));
        assert!(!is_safe_diff_rel_path("/etc/passwd"));
        assert!(!is_safe_diff_rel_path(".env"));
        assert!(!is_safe_diff_rel_path("config/.env.local"));
        assert!(!is_safe_diff_rel_path("certs/server.pem"));
        assert!(!is_safe_diff_rel_path("id_rsa"));
        assert!(!is_safe_diff_rel_path(".git/config"));
    }

    #[test]
    fn test_word_diff_highlights_and_escapes() {
        let (old_h, new_h) = word_diff_html("let x = <old>;", "let x = <new>;");
        assert!(old_h.contains("<mark class=\"dw\">old</mark>"));
        assert!(new_h.contains("<mark class=\"aw\">new</mark>"));
        assert!(old_h.contains("&lt;"));
        assert!(!old_h.contains("<old>"));
    }

    #[test]
    fn test_gif_dimensions_parser() {
        let mut hdr = b"GIF89a".to_vec();
        hdr.extend_from_slice(&320u16.to_le_bytes());
        hdr.extend_from_slice(&240u16.to_le_bytes());
        assert_eq!(media_dimensions_from_bytes(&hdr), Some((320, 240)));
    }
}
