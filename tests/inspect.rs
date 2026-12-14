//! Drive the public binary in disposable repositories, without real Rex state.
use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Fixture {
    base: PathBuf,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let base = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "inspect-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&base).unwrap();
        let root = base.join("work");
        fs::create_dir_all(root.join("sub")).unwrap();
        let f = Self { base, root };
        f.git(&["init", "-q", "-b", "test"]);
        f.write("sub/data file", "before\noriginal\nafter\n");
        f.write(".gitignore", "ignored/\n");
        f.git(&["add", "."]);
        f.git(&["commit", "-qm", "baseline"]);
        f.trust("");
        f
    }
    fn write(&self, path: &str, data: impl AsRef<[u8]>) {
        let p = self.root.join(path);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, data).unwrap();
    }
    fn trust(&self, folder: &str) {
        fs::create_dir_all(self.base.join("state")).unwrap();
        fs::write(
            self.base.join("state/settings.json"),
            json!({"trusted_workspaces":[self.root.join(folder)]}).to_string(),
        )
        .unwrap();
    }
    fn git(&self, args: &[&str]) {
        let out = Command::new("git")
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/opt/homebrew/bin:/usr/local/bin")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("HOME", &self.base)
            .current_dir(&self.root)
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?} {out:?}");
    }
    fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rexbench"));
        cmd.env_clear()
            .env("HOME", &self.base)
            .env("REXBENCH_STATE", self.base.join("state"))
            .env("GIT_DIR", self.base.join("wrong"))
            .env("GIT_TRACE", "1")
            .current_dir(self.root.join("sub"))
            .arg("--inspect-json");
        cmd
    }
    fn call(&self, args: &[&str], expected: i32) -> Value {
        let out = self.command().args(args).output().unwrap();
        assert!(out.stderr.is_empty(), "{out:?}");
        assert!(out.stdout.len() <= 1024 * 1024);
        assert_eq!(out.stdout.iter().filter(|b| **b == b'\n').count(), 1);
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(out.status.code(), Some(expected), "{args:?} {v}");
        assert_eq!(v["schema_version"], 1);
        assert_eq!(v["ok"], expected == 0);
        if expected == 0 {
            assert_eq!(v["operation"], args[0]);
        }
        v
    }
    fn ok(&self, args: &[&str]) -> Value {
        self.call(args, 0)
    }
    fn error(&self, args: &[&str], code: &str) {
        let v = self.call(args, if code == "usage" { 2 } else { 1 });
        assert_eq!(v["error"]["code"], code, "{args:?} {v}");
        assert!(!v.to_string().contains("PRIVATE"));
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

#[test]
fn mixed_edits_diff_current_contents_and_detect_actual_cancellation() {
    let f = Fixture::new();
    let path = "sub/data file";
    f.write(path, "before\nstaged\nafter\n");
    f.git(&["add", path]);
    f.write(path, "before\nworking\nsecond\nafter\n");
    let v = f.ok(&["changes"]);
    assert_eq!(v["branch"], "test");
    assert_eq!(
        v["files"],
        json!([{"path":path,"xy":"MM","staged":true,"unstaged":true,"conflict":false}])
    );
    let diff = f.ok(&["diff", path]);
    assert_eq!(diff["cancelled"], false);
    let lines = &diff["hunks"][0]["lines"];
    assert_eq!(
        lines[1],
        json!({"kind":"delete","old_line":2,"new_line":null,"text":"original","newline":true})
    );
    assert_eq!(
        lines[2],
        json!({"kind":"add","old_line":null,"new_line":2,"text":"working","newline":true})
    );
    assert_eq!(lines[4]["old_line"], 3);
    assert_eq!(lines[4]["new_line"], 4);
    f.write(path, "before\noriginal\nafter\n");
    let diff = f.ok(&["diff", path]);
    assert_eq!(diff["cancelled"], true);
    assert_eq!(diff["hunks"], json!([]));
    f.git(&["reset", "-q", "HEAD", "--", path]);
    fs::remove_file(f.root.join(path)).unwrap();
    let diff = f.ok(&["diff", path]);
    assert_eq!(diff["xy"], " D");
    assert_eq!(diff["hunks"][0]["lines"][2]["old_line"], 3);
}

#[test]
fn nested_untracked_and_literal_paths_are_repo_relative() {
    let f = Fixture::new();
    f.write("new/deep/example", "first\nlast");
    f.write("new/[a]*", "literal");
    f.write("new/a", "other");
    f.write("ignored/output", "PRIVATE");
    assert_eq!(
        f.ok(&["list"])["entries"],
        json!([{"kind":"directory","path":"new"},{"kind":"directory","path":"sub"}])
    );
    assert_eq!(
        f.ok(&["list", "new/deep"])["entries"][0]["path"],
        "new/deep/example"
    );
    assert_eq!(f.ok(&["read", "new/[a]*"])["text"], "literal");
    assert_eq!(
        f.ok(&["read", "sub/data file"])["text"],
        "before\noriginal\nafter\n"
    );
    let changes = f.ok(&["changes"]);
    assert_eq!(changes["files"].as_array().unwrap().len(), 3);
    let diff = f.ok(&["diff", "new/deep/example"]);
    assert_eq!(diff["xy"], "??");
    assert_eq!(diff["staged"], false);
    assert_eq!(
        diff["hunks"][0]["lines"][1],
        json!({"kind":"add","text":"last","newline":false,"old_line":null,"new_line":2})
    );
    f.error(&["read", "ignored/output"], "not_found");
    f.error(&["diff", "ignored/output"], "not_found");
    f.git(&["add", "new"]);
    assert_eq!(f.ok(&["diff", "new/deep/example"])["xy"], "A ");
}

#[test]
fn trust_checks_root_and_never_creates_state_or_starts_ui() {
    let f = Fixture::new();
    f.trust("sub");
    for args in [
        &["list"][..],
        &["changes"],
        &["read", "sub/data file"],
        &["diff", "sub/data file"],
    ] {
        f.error(args, "untrusted");
    }
    fs::remove_dir_all(f.base.join("state")).unwrap();
    f.error(&["changes"], "untrusted");
    assert!(!f.base.join("state").exists());
    f.error(&["bogus"], "usage");
    f.error(&["read"], "usage");
    f.error(&["read", "path", "extra"], "usage");
    let out = f
        .command()
        .current_dir(&f.base)
        .arg("changes")
        .output()
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["error"]["code"],
        "not_repository"
    );
}

#[test]
fn blocked_paths_are_neither_listed_nor_read() {
    let f = Fixture::new();
    f.write(".env", "PRIVATE");
    f.write("keys/credentials.json", "PRIVATE");
    f.write("key.PEM", "PRIVATE");
    f.write("outside", "PRIVATE");
    fs::rename(f.root.join("outside"), f.base.join("outside")).unwrap();
    symlink(f.base.join("outside"), f.root.join("link")).unwrap();
    symlink(&f.base, f.root.join("parent")).unwrap();
    symlink(".env", f.root.join("alias")).unwrap();
    fs::hard_link(f.base.join("outside"), f.root.join("hard")).unwrap();
    for path in [
        "../outside",
        "/etc/hosts",
        "sub/../outside",
        "sub//bad",
        ".git/config",
        ".env",
        "keys/credentials.json",
        "key.PEM",
        "alias",
        "link",
        "parent/outside",
        "hard",
    ] {
        for op in ["read", "diff"] {
            let response = f.call(&[op, path], 1);
            assert!(!response.to_string().contains("PRIVATE"));
        }
    }
    f.error(&["list", "parent"], "blocked");
    assert_eq!(f.ok(&["changes"])["files"], json!([]));
    assert_eq!(
        f.ok(&["list"])["entries"],
        json!([{"kind":"directory","path":"sub"}])
    );
}

#[test]
fn git_helpers_do_not_run_or_refresh_the_index() {
    let f = Fixture::new();
    f.write("sub/data file", "working\n");
    f.write(".git/check", "#!/bin/sh\ntouch unwanted\nexit 1\n");
    fs::set_permissions(f.root.join(".git/check"), fs::Permissions::from_mode(0o755)).unwrap();
    f.git(&["config", "core.fsmonitor", ".git/check"]);
    f.git(&["config", "diff.external", ".git/check"]);
    f.git(&["config", "diff.demo.textconv", ".git/check"]);
    f.write(".gitattributes", "* diff=demo filter=demo\n");
    let index = fs::read(f.root.join(".git/index")).unwrap();
    assert_eq!(f.ok(&["diff", "sub/data file"])["xy"], " M");
    f.git(&["config", "filter.demo.clean", ".git/check"]);
    f.error(&["changes"], "unsupported_config");
    assert!(!f.root.join("unwanted").exists());
    assert_eq!(fs::read(f.root.join(".git/index")).unwrap(), index);
    fs::write(f.root.join(".git/index"), "invalid").unwrap();
    f.git(&["config", "--unset", "filter.demo.clean"]);
    f.error(&["changes"], "git_error");
}

#[test]
fn bounds_and_non_text_are_explicit() {
    let f = Fixture::new();
    f.write("binary", b"a\0b");
    f.write("invalid", [0xff]);
    for op in ["read", "diff"] {
        f.error(&[op, "binary"], "not_text");
        f.error(&[op, "invalid"], "not_text");
    }
    let prefix = "a".repeat(128 * 1024 - 1);
    f.write("big", format!("{prefix}💾more"));
    let v = f.ok(&["read", "big"]);
    assert_eq!(v["truncated"], true);
    assert_eq!(v["text"], prefix);
    f.error(&["diff", "big"], "limit_exceeded");
    f.write("lines", "a\n".repeat(4001));
    f.error(&["diff", "lines"], "limit_exceeded");
}

#[test]
fn deletion_with_ignored_replacement_never_reads_ignored_bytes() {
    let f = Fixture::new();
    let path = "sub/data file";
    f.git(&["rm", "--cached", "--", path]);
    f.write(path, "PRIVATE");
    f.write(".gitignore", "sub/\n");
    f.error(&["read", path], "not_found");
    let v = f.ok(&["diff", path]);
    assert_eq!(v["xy"], "D ");
    assert!(!v.to_string().contains("PRIVATE"));
    assert_eq!(v["hunks"][0]["lines"][0]["kind"], "delete");
    f.write(".gitignore", "");
    let v = f.ok(&["diff", path]);
    assert_eq!(v["xy"], "D?");
    assert_eq!(v["hunks"][0]["lines"][3]["kind"], "add");
}

#[test]
fn mode_only_and_empty_file_are_not_cancellations() {
    let f = Fixture::new();
    let path = "sub/data file";
    f.git(&["config", "core.filemode", "true"]);
    f.write(path, "staged");
    f.git(&["add", path]);
    f.write(path, "before\noriginal\nafter\n");
    fs::set_permissions(f.root.join(path), fs::Permissions::from_mode(0o755)).unwrap();
    let diff = f.ok(&["diff", path]);
    assert_eq!(diff["xy"], "MM");
    assert_eq!(diff["cancelled"], false);
    assert_eq!(diff["hunks"], json!([]));
    f.write("empty", "");
    assert_eq!(f.ok(&["diff", "empty"])["cancelled"], false);
}

#[test]
fn head_blob_and_entry_limits_fail_instead_of_partial_success() {
    let f = Fixture::new();
    f.write("large", "X".repeat(128 * 1024 + 1));
    f.git(&["add", "large"]);
    f.git(&["commit", "-qm", "large"]);
    f.write("large", "small");
    f.error(&["diff", "large"], "limit_exceeded");
    for n in 0..2001 {
        f.write(&format!("many/file-{n}"), "");
    }
    f.error(&["changes"], "limit_exceeded");
    f.error(&["list", "many"], "limit_exceeded");
}

/// Pins the v1 contract: every documented field exists with its documented
/// type. Extra fields are allowed (additive changes); removing or retyping one
/// fails here and requires schema_version 2. See docs/INSPECT.md.
#[test]
fn v1_documented_fields_keep_their_types() {
    fn has(v: &Value, fields: &[(&str, fn(&Value) -> bool)]) {
        for (name, check) in fields {
            assert!(check(&v[*name]), "field {name:?} missing or retyped in {v}");
        }
    }
    let string = Value::is_string as fn(&Value) -> bool;
    let boolean = Value::is_boolean as fn(&Value) -> bool;
    let array = Value::is_array as fn(&Value) -> bool;
    let number = Value::is_u64 as fn(&Value) -> bool;
    let line_no = (|v: &Value| v.is_u64() || v.is_null()) as fn(&Value) -> bool;
    let status = [
        ("path", string),
        ("xy", string),
        ("staged", boolean),
        ("unstaged", boolean),
        ("conflict", boolean),
    ];
    let envelope = [("schema_version", number), ("ok", boolean), ("operation", string)];

    let f = Fixture::new();
    let path = "sub/data file";
    f.write(path, "before\nchanged\nafter\n");

    let v = f.ok(&["changes"]);
    has(&v, &envelope);
    has(&v, &[("branch", string), ("files", array)]);
    has(&v["files"][0], &status);

    let v = f.ok(&["diff", path]);
    has(&v, &envelope);
    has(&v, &status);
    has(&v, &[("cancelled", boolean), ("hunks", array)]);
    let hunk = &v["hunks"][0];
    has(hunk, &[("old_start", number), ("new_start", number), ("lines", array)]);
    has(
        &hunk["lines"][0],
        &[
            ("kind", string),
            ("old_line", line_no),
            ("new_line", line_no),
            ("text", string),
            ("newline", boolean),
        ],
    );

    let v = f.ok(&["list"]);
    has(&v, &envelope);
    has(&v, &[("path", string), ("entries", array)]);
    has(&v["entries"][0], &[("path", string), ("kind", string)]);

    let v = f.ok(&["read", path]);
    has(&v, &envelope);
    has(&v, &[("path", string), ("text", string), ("truncated", boolean)]);

    let v = f.call(&["read", "missing"], 1);
    has(&v, &envelope);
    has(&v["error"], &[("code", string), ("message", string)]);
    let v = f.call(&["bogus"], 2);
    assert!(v["operation"].is_null() && v["error"]["code"] == "usage");
}
