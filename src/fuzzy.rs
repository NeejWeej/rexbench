//! Path-aware fuzzy matcher (IntelliJ Go-to-File style) with `:LINE[:COL]` suffix support.

use std::path::Path;
use std::process::{Command, Stdio};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FuzzyMatch {
    pub score: i32,
    pub positions: Vec<usize>, // byte indices into the candidate string
}

/// Split `Day.java:42:10` -> `("day.java", Some(42), Some(10))`.
pub fn parse_query(raw: &str) -> (String, Option<usize>, Option<usize>) {
    let s = raw.trim();
    if let Some((left, right)) = s.rsplit_once(':') {
        if !right.is_empty() && right.chars().all(|c| c.is_ascii_digit()) {
            let n2 = right.parse::<usize>().ok();
            if let Some((base, mid)) = left.rsplit_once(':') {
                if !mid.is_empty() && mid.chars().all(|c| c.is_ascii_digit()) {
                    return (
                        base.trim().to_ascii_lowercase(),
                        mid.parse::<usize>().ok(),
                        n2,
                    );
                }
            }
            return (left.trim().to_ascii_lowercase(), n2, None);
        }
    }
    (s.to_ascii_lowercase(), None, None)
}

/// Score a lowercase query against a candidate path.
/// Prefers filename matches, word-boundary starts (camelCase, `/`, `_`, `-`, `.`),
/// contiguous runs, and shorter paths.
pub fn fuzzy_match(query_lower: &str, path: &str) -> Option<FuzzyMatch> {
    if query_lower.is_empty() {
        return Some(FuzzyMatch {
            score: 0,
            positions: Vec::new(),
        });
    }

    let q: Vec<char> = query_lower.chars().collect();
    let p_chars: Vec<(usize, char)> = path.char_indices().collect();
    let p_lower: Vec<char> = p_chars.iter().map(|(_, c)| c.to_ascii_lowercase()).collect();

    // Quick subsequence check
    let mut qi = 0;
    for &ch in &p_lower {
        if ch == q[qi] {
            qi += 1;
            if qi == q.len() {
                break;
            }
        }
    }
    if qi < q.len() {
        return None;
    }

    let fname_start = path.rfind('/').map(|i| i + 1).unwrap_or(0);

    // Try matching strictly in the filename first if the query has no '/'
    let mut best = score_subseq(&q, &p_chars, &p_lower, fname_start, 0);
    if !query_lower.contains('/') {
        let fname_char_idx = p_chars
            .iter()
            .position(|(byte_i, _)| *byte_i >= fname_start)
            .unwrap_or(0);
        if let Some(m) = score_subseq(&q, &p_chars, &p_lower, fname_start, fname_char_idx) {
            if best.as_ref().is_none_or(|b| m.score > b.score) {
                best = Some(m);
            }
        }
    }
    best
}

fn is_boundary(p_chars: &[(usize, char)], idx: usize) -> bool {
    if idx == 0 {
        return true;
    }
    let prev = p_chars[idx - 1].1;
    let cur = p_chars[idx].1;
    matches!(prev, '/' | '\\' | '_' | '-' | '.' | ' ')
        || (cur.is_ascii_uppercase() && prev.is_ascii_lowercase())
}

fn score_subseq(
    q: &[char],
    p_chars: &[(usize, char)],
    p_lower: &[char],
    fname_start_byte: usize,
    start_idx: usize,
) -> Option<FuzzyMatch> {
    let mut positions = Vec::with_capacity(q.len());
    let mut idx = start_idx;
    let mut prev_match: Option<usize> = None;
    let mut run = 0i32;
    let mut score = 0i32;

    for &qc in q {
        // Prefer the earliest boundary match if one exists without sacrificing reachability
        let mut found = None;
        let mut first_any = None;
        for i in idx..p_lower.len() {
            if p_lower[i] == qc {
                if first_any.is_none() {
                    first_any = Some(i);
                }
                if prev_match == Some(i.saturating_sub(1)) || is_boundary(p_chars, i) {
                    found = Some(i);
                    break;
                }
            }
        }
        let chosen = match found {
            Some(pos) => {
                // Verify remaining query chars still fit after `pos`
                let rem_q = &q[positions.len() + 1..];
                if can_fit(rem_q, &p_lower[pos + 1..]) {
                    pos
                } else {
                    first_any?
                }
            }
            None => first_any?,
        };

        let byte_pos = p_chars[chosen].0;
        positions.push(byte_pos);

        if prev_match == Some(chosen.saturating_sub(1)) {
            run += 1;
            score += 18 + run * 4;
        } else {
            run = 0;
            score += 8;
        }
        if is_boundary(p_chars, chosen) {
            score += 22;
        }
        if byte_pos >= fname_start_byte {
            score += 26;
            if byte_pos == fname_start_byte {
                score += 20;
            }
        }
        prev_match = Some(chosen);
        idx = chosen + 1;
    }

    // Prefer shorter paths on ties
    score -= (p_chars.len() as i32) / 2;
    Some(FuzzyMatch { score, positions })
}

fn can_fit(q: &[char], hay: &[char]) -> bool {
    if q.is_empty() {
        return true;
    }
    let mut qi = 0;
    for &c in hay {
        if c == q[qi] {
            qi += 1;
            if qi == q.len() {
                return true;
            }
        }
    }
    false
}

const SKIP_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    "build",
    "dist",
    "__pycache__",
    ".venv",
    "venv",
    ".mypy_cache",
    ".ruff_cache",
    ".pytest_cache",
    ".next",
    ".cargo",
];

/// List project files fast: uses `git ls-files` inside git repos, else walks directories.
pub fn list_project_files(root: &Path) -> Vec<String> {
    if let Ok(out) = Command::new("git")
        .args(["ls-files", "-co", "--exclude-standard", "-z"])
        .current_dir(root)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        if out.status.success() {
            let mut files: Vec<String> = out
                .stdout
                .split(|&b| b == 0)
                .filter(|s| !s.is_empty())
                .map(|s| String::from_utf8_lossy(s).into_owned())
                .collect();
            files.sort();
            files.dedup();
            return files;
        }
    }

    let mut files = Vec::new();
    walk_dir(root, root, &mut files, 0);
    files.sort();
    files
}

fn walk_dir(root: &Path, dir: &Path, out: &mut Vec<String>, depth: usize) {
    if depth > 14 || out.len() > 25_000 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let path = entry.path();
        if path.is_dir() {
            if SKIP_DIRS.contains(&name_str.as_ref()) {
                continue;
            }
            walk_dir(root, &path, out, depth + 1);
        } else if let Ok(rel) = path.strip_prefix(root) {
            out.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_fuzzy_ranking() {
        let files = [
            "kernel/src/main/java/org/school/kernel/domain/Day.java",
            "notes/school-day-policies.md",
            "spec/01-kernel/rules.md",
            "spec/02-verification/rules.md",
            "pom.xml",
            "kernel/pom.xml",
        ];
        let rank = |q: &str| -> Vec<&str> {
            let (ql, _, _) = parse_query(q);
            let mut m: Vec<(i32, &str)> = files
                .iter()
                .filter_map(|&f| fuzzy_match(&ql, f).map(|r| (r.score, f)))
                .collect();
            m.sort_by(|a, b| b.0.cmp(&a.0));
            m.into_iter().map(|(_, f)| f).collect()
        };
        assert_eq!(rank("day")[0], files[0]);
        assert_eq!(rank("pom")[0], "pom.xml");
        assert_eq!(rank("02/rules")[0], "spec/02-verification/rules.md");
        assert!(rank("zzz").is_empty());
    }

    #[test]
    fn test_parse_line_col() {
        assert_eq!(parse_query("Day.java:42"), ("day.java".into(), Some(42), None));
        assert_eq!(
            parse_query("main.rs:12:5"),
            ("main.rs".into(), Some(12), Some(5))
        );
        assert_eq!(parse_query("  foo  "), ("foo".into(), None, None));
    }
}
