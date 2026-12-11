//! Git status, dirty-folder propagation, `vs main` merge-base PR diff mode,
//! in-memory line diff marks (`similar`), and interactive stage/unstage/discard/commit.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::UNIX_EPOCH;

use similar::{ChangeTag, TextDiff};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitKind {
    Added,
    Modified,
    Renamed,
    Untracked,
    Ignored,
    Conflict,
    Deleted,
    DirtyDir,
}

#[derive(Debug, Clone, Default)]
pub struct GitStatus {
    pub is_repo: bool,
    pub branch: String,
    pub base_branch: Option<String>,
    pub merge_base: Option<String>,
    #[allow(dead_code)]
    pub base_error: Option<String>,
    /// Relative path (from `view_root`) -> `(kind, xy_code)`
    pub files: HashMap<String, (GitKind, String)>,
    /// Directory paths reported directly by git (untracked/ignored dirs)
    pub dirs: HashMap<String, (GitKind, String)>,
    /// Parent directories containing at least one non-ignored change
    pub dirty_dirs: HashSet<String>,
}

impl GitStatus {
    pub fn load(root: &Path, branch_mode: bool) -> Self {
        Self::load_against(root, None, branch_mode)
    }

    /// Load git status comparing the working tree against:
    /// - `compare_ref = Some(ref)` (any branch, tag, or commit SHA — GitLens style!)
    /// - `compare_ref = None, branch_mode = true` (PR view vs merge-base with main/master)
    /// - `compare_ref = None, branch_mode = false` (uncommitted changes vs HEAD)
    pub fn load_against(root: &Path, compare_ref: Option<&str>, branch_mode: bool) -> Self {
        // `-b` gives us the current branch in the SAME `git status` invocation (no extra `git branch` fork!).
        let Some(out) = run_git(
            root,
            &[
                "--no-optional-locks",
                "status",
                "--porcelain=v1",
                "-b",
                "-z",
                "--ignored=matching",
                "--untracked-files=all",
            ],
        ) else {
            return Self::default();
        };

        let prefix = cached_show_prefix(root);

        let mut entries: HashMap<String, String> = HashMap::new();
        let mut parsed_branch: Option<String> = None;
        let mut detached_head = false;
        let fields: Vec<&str> = out.split('\0').collect();
        let mut i = 0;
        if let Some(first) = fields.first().and_then(|f| f.strip_prefix("## ")) {
            i = 1;
            let b = parse_porcelain_branch(first);
            if b.is_empty() {
                detached_head = true;
            } else {
                parsed_branch = Some(b);
            }
        }
        while i < fields.len() {
            let entry = fields[i];
            i += 1;
            if entry.len() < 4 {
                continue;
            }
            let xy = &entry[..2];
            let path = &entry[3..];
            if xy.starts_with('R') || xy.starts_with('C') {
                i += 1; // skip rename source
            }
            entries.insert(path.to_string(), xy.to_string());
        }

        let mut base_branch = None;
        let mut merge_base = None;
        let mut base_error = None;

        if let Some(target_ref) = compare_ref.filter(|r| !r.is_empty() && *r != "HEAD") {
            match ref_changes(root, target_ref) {
                Ok(changed) => {
                    let mut merged = changed;
                    for (p, xy) in entries {
                        if xy == "??" || xy == "!!" || is_conflict(&xy) {
                            merged.insert(p, xy);
                        }
                    }
                    entries = merged;
                    base_branch = Some(target_ref.to_string());
                    merge_base = Some(target_ref.to_string());
                }
                Err(e) => base_error = Some(e),
            }
        } else if branch_mode {
            match find_base_ref(root) {
                Ok(base) => match branch_changes(root, &base) {
                    Ok((changed, mb)) => {
                        let mut merged = changed;
                        for (p, xy) in entries {
                            if xy == "??" || xy == "!!" || is_conflict(&xy) {
                                merged.insert(p, xy);
                            }
                        }
                        entries = merged;
                        base_branch = Some(base);
                        merge_base = Some(mb);
                    }
                    Err(e) => base_error = Some(e),
                },
                Err(e) => base_error = Some(e),
            }
        }

        let mut files = HashMap::new();
        let mut dirs = HashMap::new();
        let mut dirty_dirs = HashSet::new();

        for (raw_path, xy) in entries {
            let Some(rel) = raw_path.strip_prefix(&prefix) else {
                continue;
            };
            if rel.is_empty() {
                continue;
            }
            let kind = classify(&xy);
            if let Some(d) = rel.strip_suffix('/') {
                dirs.insert(d.to_string(), (kind, xy));
                if kind != GitKind::Ignored {
                    mark_ancestors(d, &mut dirty_dirs);
                }
            } else {
                files.insert(rel.to_string(), (kind, xy));
                if kind != GitKind::Ignored {
                    mark_ancestors(rel, &mut dirty_dirs);
                }
            }
        }

        let branch = if let Some(b) = parsed_branch {
            b
        } else if detached_head {
            let sha = run_git(root, &["--no-optional-locks", "rev-parse", "--short", "HEAD"])
                .map(|s| s.trim().to_string())
                .unwrap_or_else(|| "no commits".into());
            format!("({sha})")
        } else {
            let mut b = run_git(root, &["--no-optional-locks", "branch", "--show-current"])
                .map(|s| s.trim().to_string())
                .unwrap_or_default();
            if b.is_empty() {
                let sha = run_git(root, &["--no-optional-locks", "rev-parse", "--short", "HEAD"])
                    .map(|s| s.trim().to_string())
                    .unwrap_or_else(|| "no commits".into());
                b = format!("({sha})");
            }
            b
        };

        Self {
            is_repo: true,
            branch,
            base_branch,
            merge_base,
            base_error,
            files,
            dirs,
            dirty_dirs,
        }
    }

    pub fn of(&self, rel: &str, is_dir: bool) -> Option<(GitKind, &str)> {
        if let Some((k, xy)) = self.files.get(rel) {
            return Some((*k, xy.as_str()));
        }
        let mut probe = rel;
        loop {
            if let Some((k, xy)) = self.dirs.get(probe) {
                return Some((*k, if probe == rel { xy.as_str() } else { "" }));
            }
            match probe.rsplit_once('/') {
                Some((parent, _)) => probe = parent,
                None => break,
            }
        }
        if is_dir && self.dirty_dirs.contains(rel) {
            return Some((GitKind::DirtyDir, ""));
        }
        None
    }

    #[allow(dead_code)]
    pub fn summary_counts(&self) -> (usize, usize) {
        let mut modified = 0;
        let mut untracked = 0;
        for (k, _) in self.files.values().chain(self.dirs.values()) {
            match k {
                GitKind::Untracked => untracked += 1,
                GitKind::Ignored => {}
                _ => modified += 1,
            }
        }
        (modified, untracked)
    }
}

fn mark_ancestors(rel: &str, dirty: &mut HashSet<String>) {
    let mut cur = rel;
    while let Some((parent, _)) = cur.rsplit_once('/') {
        if !dirty.insert(parent.to_string()) {
            break;
        }
        cur = parent;
    }
}

fn is_conflict(xy: &str) -> bool {
    matches!(xy, "DD" | "AU" | "UD" | "UA" | "DU" | "AA" | "UU")
}

fn classify(xy: &str) -> GitKind {
    if xy == "??" {
        return GitKind::Untracked;
    }
    if xy == "!!" {
        return GitKind::Ignored;
    }
    if is_conflict(xy) {
        return GitKind::Conflict;
    }
    let bytes = xy.as_bytes();
    if bytes.contains(&b'A') {
        return GitKind::Added;
    }
    if bytes.contains(&b'D') {
        return GitKind::Deleted;
    }
    if bytes.first().is_some_and(|&c| c == b'R' || c == b'C') {
        return GitKind::Renamed;
    }
    GitKind::Modified
}

pub fn run_git(root: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(root)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub fn run_git_status_msg(root: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(root)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("failed to run git: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(if err.is_empty() {
            "git command failed".to_string()
        } else {
            err
        })
    }
}

fn parse_porcelain_branch(header: &str) -> String {
    let h = header.trim();
    if let Some(rest) = h
        .strip_prefix("No commits yet on ")
        .or_else(|| h.strip_prefix("Initial commit on "))
    {
        return rest.trim().to_string();
    }
    if h.starts_with("HEAD (no branch)") || h == "HEAD" {
        return String::new();
    }
    let local = h.split("...").next().unwrap_or(h).trim();
    local.to_string()
}

fn cached_show_prefix(root: &Path) -> String {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, String>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(g) = cache.lock() {
        if let Some(v) = g.get(root) {
            return v.clone();
        }
    }
    let val = run_git(root, &["--no-optional-locks", "rev-parse", "--show-prefix"])
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if let Ok(mut g) = cache.lock() {
        if g.len() > 64 {
            g.clear();
        }
        g.insert(root.to_path_buf(), val.clone());
    }
    val
}

pub fn toplevel(path: &Path) -> Option<PathBuf> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, Option<PathBuf>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(g) = cache.lock() {
        if let Some(v) = g.get(path) {
            if v.as_ref().is_none_or(|p| p.is_dir()) {
                return v.clone();
            }
        }
    }
    let res = run_git(path, &["--no-optional-locks", "rev-parse", "--show-toplevel"])
        .map(|s| PathBuf::from(s.trim()))
        .filter(|p| p.is_dir());
    if let Ok(mut g) = cache.lock() {
        if g.len() > 64 {
            g.clear();
        }
        g.insert(path.to_path_buf(), res.clone());
    }
    res
}

/// Zero-subprocess fingerprint of the repository's current HEAD ref/SHA so background
/// workers only re-run `git log` when HEAD actually moved or a new commit was made.
pub fn git_head_fingerprint(root: &Path) -> Option<String> {
    let top = toplevel(root)?;
    let dot_git = top.join(".git");
    let git_dir = if dot_git.is_dir() {
        dot_git
    } else if dot_git.is_file() {
        let content = fs::read_to_string(&dot_git).ok()?;
        let rel = content.trim().strip_prefix("gitdir:")?.trim();
        let p = PathBuf::from(rel);
        if p.is_absolute() { p } else { top.join(p) }
    } else {
        return None;
    };
    let head = fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let head_trim = head.trim();
    if let Some(ref_rel) = head_trim.strip_prefix("ref:") {
        let ref_rel = ref_rel.trim();
        if let Ok(sha) = fs::read_to_string(git_dir.join(ref_rel)) {
            return Some(format!("{ref_rel}:{}", sha.trim()));
        }
        // Ref might live in packed-refs (e.g. after git gc)
        let packed_mt = fs::metadata(git_dir.join("packed-refs"))
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        return Some(format!("{ref_rel}:packed:{packed_mt}"));
    }
    Some(head_trim.to_string())
}

fn ref_exists(root: &Path, r: &str) -> bool {
    !r.is_empty() && run_git(root, &["rev-parse", "--verify", "-q", &format!("{r}^{{commit}}")]).is_some()
}

pub fn find_base_ref(root: &Path) -> Result<String, String> {
    if let Some(cfg) = run_git(root, &["config", "--get", "rexbench.base"]) {
        let chosen = cfg.trim();
        if !chosen.is_empty() {
            return if ref_exists(root, chosen) {
                Ok(chosen.to_string())
            } else {
                Err(format!("rexbench.base: no branch '{chosen}'"))
            };
        }
    }
    let origin_head = run_git(root, &["symbolic-ref", "-q", "--short", "refs/remotes/origin/HEAD"])
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    for candidate in [
        origin_head.as_str(),
        "main",
        "master",
        "origin/main",
        "origin/master",
    ] {
        if ref_exists(root, candidate) {
            return Ok(candidate.to_string());
        }
    }
    Err("no main/master branch (set with git config rexbench.base)".into())
}

fn ref_changes(root: &Path, git_ref: &str) -> Result<HashMap<String, String>, String> {
    if !ref_exists(root, git_ref) {
        return Err(format!("unknown git ref '{git_ref}'"));
    }
    let out = run_git(
        root,
        &["diff", "--name-status", "-z", "-M", "--no-ext-diff", git_ref, "--"],
    )
    .ok_or_else(|| format!("can't diff against {git_ref}"))?;

    let mut files = HashMap::new();
    let fields: Vec<&str> = out.split('\0').collect();
    let mut i = 0;
    while i + 1 < fields.len() {
        let code = fields[i].chars().next().unwrap_or('M');
        i += 1;
        if code == 'R' || code == 'C' {
            i += 1;
        }
        if i < fields.len() {
            let path = fields[i];
            i += 1;
            let xy = match code {
                'A' | 'C' => "A ",
                'D' => "D ",
                'R' => "R ",
                _ => "M ",
            };
            files.insert(path.to_string(), xy.to_string());
        }
    }
    Ok(files)
}

#[derive(Debug, Clone)]
pub struct GitRefItem {
    pub git_ref: String,
    pub label: String,
    pub kind: &'static str, // "head" | "branch" | "commit"
    pub subject: String,
    pub when: String,
    pub author: String,
}

/// List HEAD, local/remote branches, and recent commits for GitLens-style comparison.
pub fn list_compare_refs(root: &Path) -> Vec<GitRefItem> {
    let mut out = vec![GitRefItem {
        git_ref: "HEAD".into(),
        label: "HEAD".into(),
        kind: "head",
        subject: "Uncommitted working tree changes (default)".into(),
        when: "now".into(),
        author: String::new(),
    }];

    // Branches (most recently updated first)
    if let Some(raw) = run_git(
        root,
        &[
            "for-each-ref",
            "--sort=-committerdate",
            "--format=%(refname:short)\t%(committerdate:relative)\t%(authorname)\t%(subject)",
            "refs/heads",
            "refs/remotes",
        ],
    ) {
        let mut seen = HashSet::new();
        for line in raw.lines().take(50) {
            let mut parts = line.splitn(4, '\t');
            if let (Some(name), Some(when), Some(author), Some(subj)) =
                (parts.next(), parts.next(), parts.next(), parts.next())
            {
                if name.ends_with("/HEAD") || !seen.insert(name.to_string()) {
                    continue;
                }
                out.push(GitRefItem {
                    git_ref: name.to_string(),
                    label: name.to_string(),
                    kind: "branch",
                    subject: subj.to_string(),
                    when: when.to_string(),
                    author: author.to_string(),
                });
            }
        }
    }

    // Recent 80 commits
    if let Some(raw) = run_git(root, &["log", "-n", "80", "--format=%h\t%cr\t%an\t%s"]) {
        for line in raw.lines() {
            let mut parts = line.splitn(4, '\t');
            if let (Some(sha), Some(when), Some(author), Some(subj)) =
                (parts.next(), parts.next(), parts.next(), parts.next())
            {
                out.push(GitRefItem {
                    git_ref: sha.to_string(),
                    label: sha.to_string(),
                    kind: "commit",
                    subject: subj.to_string(),
                    when: when.to_string(),
                    author: author.to_string(),
                });
            }
        }
    }

    out
}

/// Preview stat summary (`git diff --stat <ref> --`) for the Compare picker.
pub fn diff_stat(root: &Path, git_ref: &str) -> Vec<String> {
    let args: Vec<&str> = if git_ref == "HEAD" {
        vec!["diff", "--stat", "HEAD", "--"]
    } else {
        vec!["diff", "--stat", git_ref, "--"]
    };
    let mut lines = Vec::new();
    if git_ref != "HEAD" {
        if let Some(hdr) = run_git(root, &["show", "-s", "--format=%h · %an · %cr%n%s", git_ref]) {
            for l in hdr.lines() {
                lines.push(l.to_string());
            }
            lines.push(String::new());
        }
    }
    if let Some(stat) = run_git(root, &args) {
        if stat.trim().is_empty() {
            lines.push("(Working tree matches this ref — no file differences)".into());
        } else {
            for l in stat.lines() {
                lines.push(l.to_string());
            }
        }
    }
    lines
}

fn branch_changes(root: &Path, base: &str) -> Result<(HashMap<String, String>, String), String> {
    let mb = run_git(root, &["merge-base", "HEAD", base])
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("no common history with {base}"))?;

    let out = run_git(
        root,
        &["diff", "--name-status", "-z", "-M", "--no-ext-diff", &mb, "--"],
    )
    .ok_or_else(|| format!("can't diff against {base}"))?;

    let mut files = HashMap::new();
    let fields: Vec<&str> = out.split('\0').collect();
    let mut i = 0;
    while i + 1 < fields.len() {
        let code = fields[i].chars().next().unwrap_or('M');
        i += 1;
        if code == 'R' || code == 'C' {
            i += 1;
        }
        if i < fields.len() {
            let path = fields[i];
            i += 1;
            let xy = match code {
                'A' | 'C' => "A ",
                'D' => "D ",
                'R' => "R ",
                _ => "M ",
            };
            files.insert(path.to_string(), xy.to_string());
        }
    }
    Ok((files, mb))
}

/// Fast list of recent commits for the sidebar's collapsible Commits section.
pub fn recent_commits(dir: &Path, limit: usize) -> Vec<GitRefItem> {
    let Some(root) = toplevel(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let lim = format!("-n{limit}");
    if let Some(log) = run_git(&root, &["--no-optional-locks", "log", &lim, "--format=%h\t%s\t%an\t%ar"]) {
        for line in log.lines() {
            let mut parts = line.splitn(4, '\t');
            let Some(sha) = parts.next().filter(|s| !s.is_empty()) else {
                continue;
            };
            let subj = parts.next().unwrap_or("");
            let author = parts.next().unwrap_or("");
            let age = parts.next().unwrap_or("");
            out.push(GitRefItem {
                kind: "commit",
                git_ref: sha.to_string(),
                label: sha.to_string(),
                subject: subj.to_string(),
                author: author.to_string(),
                when: age.to_string(),
            });
        }
    }
    out
}

/// Fetch file content at `git_ref` (default `"HEAD"`), or `None` if new/untracked.
pub fn file_at_ref(repo_root: &Path, file_path: &Path, git_ref: &str) -> Option<String> {
    let rel = file_path.strip_prefix(repo_root).ok()?;
    let rel_str = rel.to_string_lossy().replace('\\', "/");
    run_git(repo_root, &["show", &format!("{git_ref}:{rel_str}")])
}

/// Compute unified diff text for a file against HEAD, staged, or merge-base.
pub fn file_diff(root: &Path, rel_path: &str, base_ref: Option<&str>, staged: bool) -> String {
    if let Some(mb) = base_ref {
        if let Some(d) = run_git(root, &["diff", "--no-ext-diff", "-M", mb, "--", rel_path]) {
            if !d.is_empty() {
                return d;
            }
        }
    }
    let args: Vec<&str> = if staged {
        vec!["diff", "--cached", "--no-ext-diff", "--", rel_path]
    } else {
        vec!["diff", "--no-ext-diff", "--", rel_path]
    };
    if let Some(d) = run_git(root, &args) {
        if !d.is_empty() {
            return d;
        }
    }
    // Untracked file: diff against /dev/null
    if let Ok(out) = Command::new("git")
        .args(["diff", "--no-index", "--no-ext-diff", "--", "/dev/null", rel_path])
        .current_dir(root)
        .stdin(Stdio::null())
        .output()
    {
        let s = String::from_utf8_lossy(&out.stdout).into_owned();
        if !s.is_empty() {
            return s;
        }
    }
    String::new()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GutterMark {
    Added,
    Modified,
    DeletedBelow,
}

/// Compute live editor gutter marks (0-based line -> mark) by diffing `base_text` vs `current_text`.
pub fn compute_gutter_marks(base_text: &str, current_text: &str) -> HashMap<usize, GutterMark> {
    let mut marks = HashMap::new();
    let diff = TextDiff::from_lines(base_text, current_text);
    for op in diff.ops() {
        let old = op.old_range();
        let new = op.new_range();
        match op.tag() {
            similar::DiffTag::Equal => {}
            similar::DiffTag::Insert => {
                for l in new {
                    marks.insert(l, GutterMark::Added);
                }
            }
            similar::DiffTag::Replace => {
                for l in new {
                    marks.insert(l, GutterMark::Modified);
                }
            }
            similar::DiffTag::Delete => {
                if !old.is_empty() {
                    let target = new.start.saturating_sub(1);
                    marks.entry(target).or_insert(GutterMark::DeletedBelow);
                }
            }
        }
    }
    marks
}

/// Contiguous changed hunk between base ref text and current buffer text, for inline gutter peek/revert.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffHunk {
    pub new_start: usize,
    pub new_end: usize,
    pub old_lines: Vec<String>,
    pub new_lines: Vec<String>,
}

/// List all contiguous diff hunks between `head_text` and `cur_text`, ordered by line.
pub fn list_hunks(head_text: &str, cur_text: &str) -> Vec<DiffHunk> {
    let diff = TextDiff::from_lines(head_text, cur_text);
    let mut out = Vec::new();
    for group in diff.grouped_ops(0) {
        let mut new_start = usize::MAX;
        let mut new_end = 0usize;
        let mut old_lines = Vec::new();
        let mut new_lines = Vec::new();
        for op in &group {
            let (tag, _old_r, new_r) = op.as_tag_tuple();
            if tag == similar::DiffTag::Equal {
                continue;
            }
            new_start = new_start.min(new_r.start);
            new_end = new_end.max(new_r.end);
            for ch in diff.iter_changes(op) {
                let s = ch.value().trim_end_matches(['\r', '\n']).to_string();
                match ch.tag() {
                    ChangeTag::Delete => old_lines.push(s),
                    ChangeTag::Insert => new_lines.push(s),
                    ChangeTag::Equal => {}
                }
            }
        }
        if new_start != usize::MAX {
            out.push(DiffHunk {
                new_start,
                new_end,
                old_lines,
                new_lines,
            });
        }
    }
    out
}

/// Find the contiguous diff hunk touching `line_0based` (or immediately deleted below it).
pub fn hunk_at_line(head_text: &str, cur_text: &str, line_0based: usize) -> Option<DiffHunk> {
    for h in list_hunks(head_text, cur_text) {
        let has_delete = !h.old_lines.is_empty();
        let touches = (line_0based >= h.new_start && line_0based < h.new_end)
            || (has_delete && h.new_start == h.new_end && line_0based == h.new_start.saturating_sub(1));
        if touches {
            return Some(h);
        }
    }
    None
}

/// Format a clean unified diff between two in-memory strings (used for File History).
pub fn diff_strings(old_text: &str, new_text: &str) -> Vec<(ChangeTag, String)> {
    let diff = TextDiff::from_lines(old_text, new_text);
    let mut out = Vec::new();
    for group in diff.grouped_ops(3) {
        for op in group {
            for change in diff.iter_changes(&op) {
                out.push((
                    change.tag(),
                    change.value().trim_end_matches(['\r', '\n']).to_string(),
                ));
            }
        }
        out.push((ChangeTag::Equal, "───".to_string()));
    }
    if out.last().is_some_and(|(t, s)| *t == ChangeTag::Equal && s == "───") {
        out.pop();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_gutter_marks() {
        let base = "a\nb\nc\nd\n";
        let cur = "a\nB\nc\nd\ne\n";
        let m = compute_gutter_marks(base, cur);
        assert_eq!(m.get(&1), Some(&GutterMark::Modified));
        assert_eq!(m.get(&4), Some(&GutterMark::Added));
        assert_eq!(m.get(&0), None);

        let h = hunk_at_line(base, cur, 1).expect("expected modified hunk at line 1");
        assert_eq!(h.new_start, 1);
        assert_eq!(h.new_end, 2);
        assert_eq!(h.old_lines, vec!["b"]);
        assert_eq!(h.new_lines, vec!["B"]);

        let all = list_hunks(base, cur);
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].new_start, 1);
        assert_eq!(all[1].new_start, 4);

        let base_del = "a\nb\nc\n";
        let cur_del = "a\nc\n";
        let hd = hunk_at_line(base_del, cur_del, 0).expect("expected deleted hunk below line 0");
        assert_eq!(hd.new_start, 1);
        assert_eq!(hd.new_end, 1);
        assert_eq!(hd.old_lines, vec!["b"]);
        assert!(hd.new_lines.is_empty());
    }

    #[test]
    fn status_lists_files_in_new_directories() {
        let dir = std::env::temp_dir().join(format!("rexbench-nested-status-{}", std::process::id()));
        fs::create_dir_all(dir.join("new/deep")).unwrap();
        fs::create_dir_all(dir.join("new/cache")).unwrap();
        run_git(&dir, &["init", "-q"]).unwrap();
        fs::write(dir.join(".gitignore"), "cache/\n").unwrap();
        run_git(&dir, &["add", ".gitignore"]).unwrap();
        for path in ["new/first.txt", "new/deep/second.txt", "new/cache/output"] {
            fs::write(dir.join(path), "").unwrap();
        }

        let status = GitStatus::load(&dir, false);
        fs::remove_dir_all(dir).unwrap();
        for path in ["new/first.txt", "new/deep/second.txt"] {
            assert_eq!(
                status.files.get(path).map(|(kind, xy)| (*kind, xy.as_str())),
                Some((GitKind::Untracked, "??")),
                "{path}"
            );
        }
        assert_eq!(status.of("new/deep", true), Some((GitKind::DirtyDir, "")));
        assert_eq!(status.of("new/cache", true), Some((GitKind::Ignored, "!!")));
        assert!(!status.files.contains_key("new/cache/output"));
    }

    #[test]
    fn test_branch_pr_view() {
        let dir = std::env::temp_dir().join(format!("rexbench-git-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let g = |args: &[&str]| {
            let st = Command::new("git")
                .args(["-c", "user.email=t@t", "-c", "user.name=t"])
                .args(args)
                .current_dir(&dir)
                .status()
                .unwrap();
            assert!(st.success());
        };
        g(&["init", "-q", "-b", "main"]);
        std::fs::write(dir.join("src/a.py"), "x\n").unwrap();
        g(&["add", "."]);
        g(&["commit", "-qm", "init"]);
        g(&["checkout", "-q", "-b", "feat"]);
        std::fs::write(dir.join("src/new.py"), "y\n").unwrap();
        g(&["add", "."]);
        g(&["commit", "-qm", "feat"]);
        std::fs::write(dir.join("src/a.py"), "x\nwip\n").unwrap();

        let st = GitStatus::load(&dir, true);
        assert_eq!(st.base_branch.as_deref(), Some("main"));
        assert!(st.files.contains_key("src/a.py"));
        assert!(st.files.contains_key("src/new.py"));
        assert!(st.dirty_dirs.contains("src"));

        // Verify GitLens-style arbitrary commit/branch comparison & ref listing
        let st_prev = GitStatus::load_against(&dir, Some("HEAD~1"), false);
        assert_eq!(st_prev.base_branch.as_deref(), Some("HEAD~1"));
        assert!(st_prev.files.contains_key("src/new.py"));
        let refs = list_compare_refs(&dir);
        assert!(refs.iter().any(|r| r.kind == "branch" && r.label == "main"));
        assert!(refs.iter().any(|r| r.kind == "commit" && r.subject == "init"));

        // Branch parsed directly from `git status -b` + HEAD fingerprint changes on commit
        assert_eq!(st.branch, "feat");
        let fp1 = git_head_fingerprint(&dir);
        assert!(fp1.is_some());
        std::fs::write(dir.join("src/c.py"), "z\n").unwrap();
        g(&["add", "."]);
        g(&["commit", "-qm", "second"]);
        let fp2 = git_head_fingerprint(&dir);
        assert_ne!(fp1, fp2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_parse_porcelain_branch_variants() {
        assert_eq!(parse_porcelain_branch("main...origin/main [ahead 2]"), "main");
        assert_eq!(parse_porcelain_branch("No commits yet on dev"), "dev");
        assert_eq!(parse_porcelain_branch("HEAD (no branch)"), "");
        assert_eq!(parse_porcelain_branch("feat/perf"), "feat/perf");
    }
}
