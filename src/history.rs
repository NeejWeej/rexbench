//! Local File History snapshots: saves a copy of a file before editing
//! (throttled to 2 minutes per file, <= 2 MB, keeps newest 50 copies).

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::ipc::state_dir;

const MAX_BYTES: u64 = 2 * 1024 * 1024;
const MAX_SNAPSHOTS: usize = 50;

#[derive(Debug, Clone)]
pub struct Snapshot {
    pub path: PathBuf,
    pub label: String,
    pub diff_lines: usize,
}

pub fn history_dir_for(file: &Path) -> PathBuf {
    let encoded = file.to_string_lossy().replace('/', "%");
    state_dir().join("history").join(encoded)
}

fn timestamp_now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // Format YYYYMMDD-HHMMSS in local time using libc::localtime_r
    let t = secs as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&t, &mut tm);
    }
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

pub fn format_time_hms(t: SystemTime) -> String {
    let secs = t
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0) as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&secs, &mut tm);
    }
    format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec)
}

pub fn save_snapshot(file: &Path, suffix: Option<&str>) -> bool {
    let Ok(meta) = fs::metadata(file) else {
        return false;
    };
    if !meta.is_file() || meta.len() > MAX_BYTES {
        return false;
    }
    let dir = history_dir_for(file);
    if fs::create_dir_all(&dir).is_err() {
        return false;
    }
    let stamp = timestamp_now();
    let fname = match suffix {
        Some(suf) => format!("{stamp}-{suf}"),
        None => stamp,
    };
    let dest = dir.join(fname);
    if fs::copy(file, &dest).is_err() {
        return false;
    }
    prune(&dir);
    true
}

fn prune(dir: &Path) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let mut names: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    names.sort();
    names.reverse();
    for old in names.into_iter().skip(MAX_SNAPSHOTS) {
        let _ = fs::remove_file(old);
    }
}

fn pretty_label(name: &str, today: &str) -> String {
    if name.len() < 15 {
        return name.to_string();
    }
    let day = &name[..8];
    let hms = format!("{}:{}:{}", &name[9..11], &name[11..13], &name[13..15]);
    let base = if day == today {
        format!("today {hms}")
    } else {
        format!("{}-{}-{} {hms}", &day[..4], &day[4..6], &day[6..8])
    };
    if name.ends_with("-before-restore") {
        format!("{base} (before restore)")
    } else {
        base
    }
}

pub fn list_snapshots(file: &Path) -> Vec<Snapshot> {
    let dir = history_dir_for(file);
    let Ok(rd) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let current = fs::read_to_string(file).unwrap_or_default();
    let today = timestamp_now()[..8].to_string();

    let mut entries: Vec<(String, PathBuf)> = rd
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            if p.is_file() {
                Some((e.file_name().to_string_lossy().into_owned(), p))
            } else {
                None
            }
        })
        .collect();
    entries.sort_by(|a, b| b.0.cmp(&a.0));
    entries.truncate(MAX_SNAPSHOTS);

    entries
        .into_iter()
        .map(|(name, path)| {
            let snap_text = fs::read_to_string(&path).unwrap_or_default();
            let diff_lines = similar::TextDiff::from_lines(&snap_text, &current)
                .iter_all_changes()
                .filter(|c| c.tag() != similar::ChangeTag::Equal)
                .count();
            Snapshot {
                label: pretty_label(&name, &today),
                path,
                diff_lines,
            }
        })
        .collect()
}

pub fn restore_snapshot(file: &Path, snap: &Snapshot) -> std::io::Result<()> {
    let _ = save_snapshot(file, Some("before-restore"));
    fs::copy(&snap.path, file)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_snapshot_and_restore() {
        let _guard = crate::ipc::TEST_STATE_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("rexbench-hist-test-{}", std::process::id()));
        let state = dir.join("state");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&state).unwrap();
        let prev_state = std::env::var("REXBENCH_STATE").ok();
        unsafe { std::env::set_var("REXBENCH_STATE", &state) };
        let file = dir.join("note.txt");
        fs::write(&file, "v1\n").unwrap();
        assert!(save_snapshot(&file, None));
        fs::write(&file, "v2\nchanged\n").unwrap();
        let snaps = list_snapshots(&file);
        assert!(!snaps.is_empty());
        assert!(snaps[0].diff_lines > 0);
        restore_snapshot(&file, &snaps[0]).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "v1\n");
        match prev_state {
            Some(v) => unsafe { std::env::set_var("REXBENCH_STATE", v) },
            None => unsafe { std::env::remove_var("REXBENCH_STATE") },
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
