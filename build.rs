use std::env;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=REXBENCH_BUILD_CHANNEL");
    println!("cargo:rerun-if-env-changed=REXBENCH_BUILD_SHA");

    let pkg_version = env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".into());
    let channel = env::var("REXBENCH_BUILD_CHANNEL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let version = if let Some(ch) = channel {
        let sha = env::var("REXBENCH_BUILD_SHA")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .or_else(git_short_sha)
            .map(|s| s.chars().take(7).collect::<String>())
            .filter(|s| !s.is_empty());

        match sha {
            Some(sha) => format!("{pkg_version}-{ch}+{sha}"),
            None => format!("{pkg_version}-{ch}"),
        }
    } else {
        pkg_version
    };

    println!("cargo:rustc-env=REXBENCH_VERSION={version}");
}

fn git_short_sha() -> Option<String> {
    let out = Command::new("git")
        .args(["rev-parse", "--short=7", "HEAD"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}
