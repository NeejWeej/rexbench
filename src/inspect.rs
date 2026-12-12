//! Opt-in, one-shot inspection. No workbench, terminal or IPC initialization.
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CString;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::{Value, json};
use similar::{ChangeTag, TextDiff};

use crate::{ipc, webdiff};

const MAX_GIT: usize = 4 * 1024 * 1024;
const MAX_JSON: usize = 1024 * 1024;
const MAX_FILE: usize = 128 * 1024;
const MAX_ENTRIES: usize = 2000;
const MAX_LINES: usize = 4000;

#[derive(Clone, Copy, Debug, PartialEq)]
struct Error(&'static str, &'static str);
type Result<T> = std::result::Result<T, Error>;
const USAGE: Error = Error(
    "usage",
    "Expected changes, diff PATH, list [DIR] or read PATH.",
);
const NO_REPO: Error = Error("not_repository", "Start in a Git working tree.");
const TRUST: Error = Error(
    "untrusted",
    "The repository root requires existing workspace trust.",
);
const DENIED: Error = Error("blocked", "This path is unavailable for inspection.");
const MISSING: Error = Error("not_found", "No matching file, directory or change.");
const GIT: Error = Error("git_error", "Git inspection failed.");
const LIMIT: Error = Error(
    "limit_exceeded",
    "Inspection exceeds a size or entry limit.",
);
const BINARY: Error = Error("not_text", "Expected UTF-8 text without NUL bytes.");
const IO: Error = Error("io_error", "Cannot read workspace data.");

pub fn run() -> i32 {
    let args: Vec<_> = std::env::args_os().skip(2).take(3).collect();
    let op = args
        .first()
        .and_then(|s| s.to_str())
        .filter(|s| matches!(*s, "changes" | "diff" | "list" | "read"));
    let result = args
        .iter()
        .map(|s| s.to_str().ok_or(USAGE))
        .collect::<Result<Vec<_>>>()
        .and_then(|args| execute(&args))
        .and_then(|mut response| {
            response["schema_version"] = json!(1);
            response["operation"] = json!(op);
            response["ok"] = json!(true);
            let encoded = response.to_string();
            if encoded.len() >= MAX_JSON {
                Err(LIMIT)
            } else {
                Ok(encoded)
            }
        });
    let (code, body) = match result {
        Ok(body) => (0, body),
        Err(Error(code, message)) => {
            let body = json!({
                "schema_version": 1, "operation": op, "ok": false,
                "error": {"code": code, "message": message}
            });
            (if code == "usage" { 2 } else { 1 }, body.to_string())
        }
    };
    if writeln!(io::stdout().lock(), "{body}").is_err() {
        return 1;
    }
    code
}

fn execute(args: &[&str]) -> Result<Value> {
    match args {
        ["changes"] => Repo::discover()?.changes(None),
        ["list"] | ["list", "."] => Repo::discover()?.list("."),
        [op @ ("list" | "read" | "diff"), path] => {
            if !allowed(path) {
                return Err(DENIED);
            }
            let repo = Repo::discover()?;
            match *op {
                "list" => repo.list(path),
                "read" => repo.read(path),
                _ => repo.changes(Some(path)),
            }
        }
        _ => Err(USAGE),
    }
}

fn allowed(path: &str) -> bool {
    webdiff::is_safe_diff_rel_path(path) && !path.split('/').any(|s| s.starts_with('.'))
}

struct Repo {
    root: PathBuf,
    dir: File,
}

impl Repo {
    fn discover() -> Result<Self> {
        let cwd = std::env::current_dir().map_err(|_| NO_REPO)?;
        let mut root = None;
        for dir in cwd.ancestors() {
            match fs::symlink_metadata(dir.join(".git")) {
                Ok(meta)
                    if meta.is_file() || (meta.is_dir() && dir.join(".git/HEAD").is_file()) =>
                {
                    root = Some(dir.to_owned());
                    break;
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                _ => return Err(NO_REPO),
            }
        }
        let root = root.ok_or(NO_REPO)?;
        if !["REXBENCH_STATE", "XDG_STATE_HOME", "HOME"]
            .iter()
            .any(|key| std::env::var(key).is_ok_and(|value| !value.is_empty()))
            || !ipc::state_dir().is_absolute()
            || !ipc::load_settings().is_workspace_trusted(&root)
        {
            return Err(TRUST);
        }
        let repo = Self {
            dir: File::open(&root).map_err(|_| IO)?,
            root,
        };
        // Even status can run clean/process filters. Refuse such configurations
        // before scanning the work tree. Read names only, never configuration values.
        let keys = repo.git(
            &["config", "--includes", "--name-only", "--list", "-z"],
            MAX_GIT,
        )?;
        if keys.split(|b| *b == 0).any(|key| {
            key.starts_with(b"filter.") && (key.ends_with(b".clean") || key.ends_with(b".process"))
        }) {
            return Err(Error(
                "unsupported_config",
                "Git clean or process filters are configured.",
            ));
        }
        Ok(repo)
    }

    fn git(&self, args: &[&str], limit: usize) -> Result<Vec<u8>> {
        // Never inherit an alternate index, work tree, config, trace or transport.
        let mut command = Command::new("git");
        command.current_dir(&self.root).env_clear();
        // Preserve Git's default per-user ignore file, without loading global config.
        for key in ["HOME", "XDG_CONFIG_HOME"] {
            if let Some(value) =
                std::env::var_os(key).filter(|v| std::path::Path::new(v).is_absolute())
            {
                command.env(key, value);
            }
        }
        let mut child = command
            .env("PATH", "/usr/bin:/bin:/usr/local/bin:/opt/homebrew/bin")
            .env("LC_ALL", "C")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_ALLOW_PROTOCOL", "")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .args([
                "--git-dir=.git",
                "--work-tree=.",
                "--no-pager",
                "--no-optional-locks",
                "--literal-pathspecs",
                "--no-replace-objects",
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.untrackedCache=false",
            ])
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|_| GIT)?;
        let mut bytes = Vec::new();
        let read = child
            .stdout
            .take()
            .unwrap()
            .take(limit as u64 + 1)
            .read_to_end(&mut bytes);
        if read.is_err() || bytes.len() > limit {
            let _ = child.kill();
        }
        let status = child.wait().map_err(|_| GIT)?;
        read.map_err(|_| GIT)?;
        if bytes.len() > limit {
            return Err(LIMIT);
        }
        if !status.success() {
            return Err(GIT);
        }
        Ok(bytes)
    }

    // Walk one component at a time. The next open is relative to the already
    // opened parent descriptor, so replacing a parent with a link cannot redirect it.
    fn open(&self, path: &str, directory: bool) -> Result<File> {
        if !allowed(path) {
            return Err(DENIED);
        }
        let mut parent = self.dir.try_clone().map_err(|_| IO)?;
        let mut parts = path.split('/').peekable();
        while let Some(part) = parts.next() {
            let name = CString::new(part).map_err(|_| DENIED)?;
            let dir = directory || parts.peek().is_some();
            let flags = libc::O_RDONLY
                | libc::O_CLOEXEC
                | libc::O_NOFOLLOW
                | libc::O_NONBLOCK
                | libc::O_NOCTTY
                | if dir { libc::O_DIRECTORY } else { 0 };
            // SAFETY: parent and name live for this call, no creation flags.
            let fd = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), flags) };
            if fd < 0 {
                return Err(
                    if io::Error::last_os_error().kind() == io::ErrorKind::NotFound {
                        MISSING
                    } else {
                        DENIED
                    },
                );
            }
            // SAFETY: openat returned a newly owned file descriptor.
            parent = unsafe { File::from_raw_fd(fd) };
            let meta = parent.metadata().map_err(|_| IO)?;
            if !dir && (!meta.is_file() || meta.nlink() != 1) {
                return Err(DENIED);
            }
        }
        Ok(parent)
    }

    fn paths(&self, path: &str) -> Result<Vec<u8>> {
        self.git(
            &[
                "ls-files",
                "--cached",
                "--others",
                "--exclude-standard",
                "-z",
                "--",
                path,
            ],
            MAX_GIT,
        )
    }

    fn list(&self, path: &str) -> Result<Value> {
        if path != "." {
            self.open(path, true)?;
        }
        let prefix = if path == "." {
            String::new()
        } else {
            format!("{path}/")
        };
        let mut seen = BTreeSet::new();
        let mut entries = Vec::new();
        let paths = self.paths(path)?;
        for name in paths.split(|b| *b == 0) {
            let Ok(name) = std::str::from_utf8(name) else {
                continue;
            };
            if !allowed(name) {
                continue;
            }
            let Some(rest) = name.strip_prefix(&prefix) else {
                continue;
            };
            let (part, dir) = match rest.split_once('/') {
                Some((part, _)) => (part, true),
                None => (rest, false),
            };
            let child = format!("{prefix}{part}");
            if seen.contains(&child) || self.open(&child, dir).is_err() {
                continue;
            }
            seen.insert(child.clone());
            if seen.len() > MAX_ENTRIES {
                return Err(LIMIT);
            }
            entries.push(json!({"path":child,"kind":if dir {"directory"} else {"file"}}));
        }
        entries.sort_by(|a, b| a["path"].as_str().cmp(&b["path"].as_str()));
        Ok(json!({"path":path,"entries":entries}))
    }

    fn read(&self, path: &str) -> Result<Value> {
        let file = self.open(path, false)?;
        if !self
            .paths(path)?
            .split(|b| *b == 0)
            .any(|p| p == path.as_bytes())
        {
            return Err(MISSING);
        }
        let mut bytes = read_bytes(file)?;
        let truncated = bytes.len() > MAX_FILE;
        if truncated {
            bytes.truncate(MAX_FILE);
            if let Err(e) = std::str::from_utf8(&bytes)
                && e.error_len().is_none()
            {
                bytes.truncate(e.valid_up_to());
            }
        }
        Ok(json!({"path":path,"text":text(&bytes)?,"truncated":truncated}))
    }
}

fn read_bytes(file: File) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take(MAX_FILE as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| IO)?;
    Ok(bytes)
}

fn text(bytes: &[u8]) -> Result<&str> {
    if bytes.contains(&0) {
        return Err(BINARY);
    }
    std::str::from_utf8(bytes).map_err(|_| BINARY)
}

struct Change<'a> {
    xy: &'a str,
    head: &'a str,
    old_mode: &'a str,
    new_mode: &'a str,
    conflict: bool,
}

impl Change<'_> {
    fn describe(&self, path: &str) -> Value {
        let xy = self.xy.replace('.', " ");
        json!({"path":path, "xy":xy, "staged":xy != "??" && !xy.starts_with(' '),
               "unstaged":!xy.ends_with(' '), "conflict":self.conflict})
    }
}

impl Repo {
    fn changes(&self, target: Option<&str>) -> Result<Value> {
        // v2 includes the HEAD blob ID and modes. Never ask Git to render a
        // diff or open a worktree path on our behalf for its content.
        let mut args = vec![
            "status",
            "--porcelain=v2",
            "--branch",
            "--no-ahead-behind",
            "-z",
            "--no-renames",
            "--ignore-submodules=all",
            "--untracked-files=all",
        ];
        if let Some(path) = target {
            args.extend(["--", path]);
        }
        let raw = self.git(&args, MAX_GIT)?;
        let mut branch = None;
        let mut changes = BTreeMap::new();
        for record in raw.split(|b| *b == 0) {
            let Ok(record) = std::str::from_utf8(record) else {
                continue;
            };
            if let Some(name) = record.strip_prefix("# branch.head ") {
                branch = (name != "(detached)").then_some(name);
                continue;
            }
            if record.is_empty() || record.starts_with('#') {
                continue;
            }
            let (path, change) = if let Some(path) = record.strip_prefix("? ") {
                (
                    path,
                    Change {
                        xy: "??",
                        head: "",
                        old_mode: "000000",
                        new_mode: "",
                        conflict: false,
                    },
                )
            } else if record.starts_with("u ") {
                let fields: Vec<_> = record.splitn(11, ' ').collect();
                if fields.len() != 11 {
                    return Err(GIT);
                }
                (
                    fields[10],
                    Change {
                        xy: fields[1],
                        head: "",
                        old_mode: "",
                        new_mode: "",
                        conflict: true,
                    },
                )
            } else {
                let fields: Vec<_> = record.splitn(9, ' ').collect();
                if fields.len() != 9 || fields[0] != "1" {
                    return Err(GIT);
                }
                (
                    fields[8],
                    Change {
                        xy: fields[1],
                        head: fields[6],
                        old_mode: fields[3],
                        new_mode: fields[5],
                        conflict: false,
                    },
                )
            };
            if !allowed(path) || target.is_some_and(|p| p != path) {
                continue;
            }
            if matches!(change.old_mode, "120000" | "160000")
                || matches!(change.new_mode, "120000" | "160000")
            {
                if target.is_some() {
                    return Err(DENIED);
                }
                continue;
            }
            // A staged deletion and an untracked replacement share one name.
            changes
                .entry(path)
                .and_modify(|prior: &mut Change| {
                    if change.xy == "??" {
                        prior.xy = "D?";
                        prior.new_mode = "";
                    }
                })
                .or_insert(change);
            if changes.len() > MAX_ENTRIES {
                return Err(LIMIT);
            }
        }
        let mut files = Vec::new();
        for (path, change) in changes {
            let file = match self.open(path, false) {
                // A staged deletion can leave an ignored file at the old path.
                // Never read that file as the current side of a deletion.
                Ok(_) if change.new_mode == "000000" => None,
                Ok(f) => Some(f),
                Err(MISSING) if change.new_mode == "000000" || change.conflict => None,
                Err(_) if target.is_none() => continue,
                Err(e) => return Err(e),
            };
            if target.is_some() {
                return self.diff(path, change, file);
            }
            files.push(change.describe(path));
        }
        if target.is_some() {
            return Err(MISSING);
        }
        Ok(json!({"branch":branch,"files":files}))
    }

    fn diff(&self, path: &str, change: Change<'_>, file: Option<File>) -> Result<Value> {
        if change.conflict {
            return Err(Error(
                "conflict",
                "Resolve the index conflict before inspecting this diff.",
            ));
        }
        let old = if change.old_mode == "000000" {
            Vec::new()
        } else {
            if change.head.is_empty() || !change.head.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(GIT);
            }
            self.git(&["cat-file", "blob", change.head], MAX_FILE)?
        };
        let new = file.map(read_bytes).transpose()?.unwrap_or_default();
        if new.len() > MAX_FILE {
            return Err(LIMIT);
        }
        let mut response = change.describe(path);
        response["cancelled"] = json!(
            response["staged"] == true
                && response["unstaged"] == true
                && old == new
                && change.old_mode == change.new_mode
        );
        response["hunks"] = hunks(text(&old)?, text(&new)?)?;
        Ok(response)
    }
}

fn hunks(old: &str, new: &str) -> Result<Value> {
    if old == new {
        return Ok(json!([]));
    }
    let diff = TextDiff::configure()
        .timeout(Duration::from_millis(250))
        .diff_lines(old, new);
    let mut groups = Vec::new();
    let mut count = 0;
    for ops in diff.grouped_ops(3) {
        let mut lines = Vec::new();
        let Some(first) = ops.first() else { continue };
        let old_start = first.old_range().start + 1;
        let new_start = first.new_range().start + 1;
        for op in &ops {
            for change in diff.iter_changes(op) {
                count += 1;
                if count > MAX_LINES {
                    return Err(LIMIT);
                }
                let kind = match change.tag() {
                    ChangeTag::Equal => "context",
                    ChangeTag::Insert => "add",
                    ChangeTag::Delete => "delete",
                };
                let value = change.value();
                lines.push(json!({"kind":kind,"old_line":change.old_index().map(|n|n+1),
                    "new_line":change.new_index().map(|n|n+1),
                    "text":value.strip_suffix('\n').unwrap_or(value),"newline": value.ends_with('\n')}));
            }
        }
        groups.push(json!({"old_start":old_start,"new_start":new_start,"lines":lines}));
    }
    Ok(Value::Array(groups))
}
