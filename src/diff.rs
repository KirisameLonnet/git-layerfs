//! Unified-diff formatting, gitignore filtering, and sensitive-path redaction for LayerFS
//! commit diffs.

use std::collections::HashSet;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use serde_json::Value;

use crate::{FileChange, FileChangeKind, Result, process};

/// Context lines retained around each changed span in reconstructed unified hunks.
const CONTEXT_LINES: usize = 3;
/// Time limit for `git check-ignore`.
const IGNORE_LIMIT: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, PartialEq, Eq)]
struct DiffLine<'a> {
    op: char,
    text: &'a str,
}

/// Convert raw `layerfs commit diff --with patch --detail` JSON items into [`FileChange`] rows.
///
/// When `git_worktree` is `Some((git_dir, worktree_root))`, paths ignored by Git in that worktree
/// (such as `target/` or `node_modules/`) are excluded so build artifacts saved in LayerFS do not
/// pollute turn diffs.
pub fn build_changes(
    items: &[Value],
    git_worktree: Option<(&Path, &Path)>,
    patch_budget: usize,
) -> Result<Vec<FileChange>> {
    let mut candidates = Vec::new();
    for item in items {
        let Some(raw_path) = item["path"].as_str() else {
            continue;
        };
        if raw_path == "/.git" || raw_path.starts_with("/.git/") {
            continue;
        }
        if item["type"].as_str() == Some("dir") {
            continue;
        }
        let Some(change) = item["change"].as_str() else {
            continue;
        };
        let kind = match change {
            "added" => FileChangeKind::Added,
            "removed" => FileChangeKind::Deleted,
            "modified" | "type" | "mode" => {
                let content = item["content"].as_bool().unwrap_or(true);
                let identity = item["identity"].as_bool().unwrap_or(false);
                let non_mtime_meta = item["metadata_fields"].as_array().is_some_and(|fields| {
                    fields.iter().any(|field| field.as_str() != Some("mtime"))
                });
                if change == "modified" && !content && !identity && !non_mtime_meta {
                    continue;
                }
                FileChangeKind::Modified
            }
            _ => continue,
        };
        let rel_path = raw_path.strip_prefix('/').unwrap_or(raw_path).to_owned();
        if rel_path.is_empty() {
            continue;
        }
        candidates.push((rel_path, kind, item));
    }

    if candidates.is_empty() {
        return Ok(Vec::new());
    }

    let ignored = match git_worktree {
        Some((git_dir, worktree_root)) => {
            let paths = candidates
                .iter()
                .map(|(path, _, _)| path.as_str())
                .collect::<Vec<_>>();
            ignored_paths(git_dir, worktree_root, &paths)
        }
        None => HashSet::new(),
    };

    let mut remaining = patch_budget;
    let mut out = Vec::with_capacity(candidates.len());
    for (path, kind, item) in candidates {
        if ignored.contains(path.as_str()) {
            continue;
        }
        let binary = item["no_text"].as_str().is_some();
        let (additions, deletions, patch) = if binary {
            (0, 0, None)
        } else if let Some(raw_hunks) = item["hunks"].as_array() {
            render_hunks(raw_hunks)
        } else {
            (0, 0, None)
        };

        let attached_patch = match patch {
            Some(text)
                if !text.is_empty() && !is_sensitive_path(&path) && text.len() <= remaining =>
            {
                remaining -= text.len();
                Some(text)
            }
            _ => None,
        };

        out.push(FileChange {
            path,
            kind,
            additions,
            deletions,
            patch: attached_patch,
        });
    }
    Ok(out)
}

fn render_hunks(raw_hunks: &[Value]) -> (u64, u64, Option<String>) {
    let mut lines = Vec::with_capacity(raw_hunks.len());
    for entry in raw_hunks {
        let op = match entry["op"].as_str() {
            Some(" ") => ' ',
            Some("+") => '+',
            Some("-") => '-',
            _ => continue,
        };
        let text = entry["text"].as_str().unwrap_or_default();
        lines.push(DiffLine { op, text });
    }

    // LayerFS splits file text on `\n`, leaving one trailing empty element when a file ends in a
    // newline. Strip that sentinel so line counts and unified hunks match `git diff`.
    if lines.last().is_some_and(|last| last.text.is_empty()) {
        lines.pop();
    }

    let additions = lines.iter().filter(|line| line.op == '+').count() as u64;
    let deletions = lines.iter().filter(|line| line.op == '-').count() as u64;
    if additions == 0 && deletions == 0 {
        return (0, 0, None);
    }

    // Compute 1-based starting line offsets before each entry.
    let mut positions = Vec::with_capacity(lines.len() + 1);
    let (mut old_no, mut new_no) = (1_usize, 1_usize);
    for line in &lines {
        positions.push((old_no, new_no));
        if line.op != '+' {
            old_no += 1;
        }
        if line.op != '-' {
            new_no += 1;
        }
    }
    positions.push((old_no, new_no));

    // Group edits with `CONTEXT_LINES` of surrounding context.
    let mut windows: Vec<(usize, usize)> = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        if line.op == ' ' {
            continue;
        }
        let start = idx.saturating_sub(CONTEXT_LINES);
        let end = (idx + 1 + CONTEXT_LINES).min(lines.len());
        if let Some(last) = windows.last_mut()
            && start <= last.1
        {
            last.1 = last.1.max(end);
        } else {
            windows.push((start, end));
        }
    }

    let mut rendered = String::new();
    for (idx, (start, end)) in windows.into_iter().enumerate() {
        if idx > 0 {
            rendered.push('\n');
        }
        let slice = &lines[start..end];
        let old_count = slice.iter().filter(|line| line.op != '+').count();
        let new_count = slice.iter().filter(|line| line.op != '-').count();
        let (raw_old_start, raw_new_start) = positions[start];
        let old_start = if old_count == 0 {
            raw_old_start.saturating_sub(1)
        } else {
            raw_old_start
        };
        let new_start = if new_count == 0 {
            raw_new_start.saturating_sub(1)
        } else {
            raw_new_start
        };
        rendered.push_str(&format!(
            "@@ -{old_start},{old_count} +{new_start},{new_count} @@"
        ));
        for line in slice {
            rendered.push('\n');
            rendered.push(line.op);
            rendered.push_str(line.text);
        }
    }
    (additions, deletions, Some(rendered))
}

fn ignored_paths(git_dir: &Path, worktree_root: &Path, paths: &[&str]) -> HashSet<String> {
    if paths.is_empty() {
        return HashSet::new();
    }
    let mut input = Vec::new();
    for path in paths {
        input.extend_from_slice(path.as_bytes());
        input.push(0);
    }
    let mut command = Command::new("git");
    for var in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_PREFIX",
    ] {
        command.env_remove(var);
    }
    command
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_DIR", git_dir)
        .env("GIT_WORK_TREE", worktree_root)
        .current_dir(worktree_root)
        .args([
            "-c",
            "core.fsmonitor=false",
            "check-ignore",
            "-z",
            "--stdin",
        ]);

    // Exit 0 means at least one path matched; exit 1 means none matched.
    let Ok(output) = process::run(&mut command, &input, IGNORE_LIMIT) else {
        return HashSet::new();
    };
    if !matches!(output.status.code(), Some(0 | 1)) {
        return HashSet::new();
    }
    output
        .stdout
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
        .filter_map(|entry| std::str::from_utf8(entry).ok())
        .map(str::to_owned)
        .collect()
}

fn is_sensitive_path(path: &str) -> bool {
    let name = path
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    matches!(
        name.as_str(),
        ".npmrc" | ".netrc" | ".pypirc" | ".git-credentials" | "auth.json"
    ) || name.starts_with(".env")
        || name.contains("credential")
        || name.contains("secret")
        || name.contains("token")
        || path
            .split('/')
            .any(|part| matches!(part, ".ssh" | ".aws" | ".docker" | ".kube"))
        || matches!(
            Path::new(&name).extension().and_then(|ext| ext.to_str()),
            Some("pem" | "key" | "p12" | "pfx")
        )
        || name.starts_with("id_")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn reconstructs_counts_and_unified_hunks_without_trailing_newline_inflation() {
        let items = vec![
            json!({
                "path": "/.git",
                "change": "modified",
                "type": "file",
                "content": true,
                "hunks": [{"op": "+", "text": "gitdir: /tmp/x"}, {"op": "+", "text": ""}]
            }),
            json!({
                "path": "/added.txt",
                "change": "added",
                "type": "file",
                "hunks": [{"op": "+", "text": "new line"}, {"op": "+", "text": ""}]
            }),
            json!({
                "path": "/sub",
                "change": "mtime",
                "type": "dir"
            }),
            json!({
                "path": "/sub/edited.txt",
                "change": "modified",
                "type": "file",
                "content": true,
                "hunks": [
                    {"op": " ", "text": "one"},
                    {"op": "-", "text": "two"},
                    {"op": "+", "text": "TWO"},
                    {"op": " ", "text": "three"},
                    {"op": " ", "text": ""}
                ]
            }),
            json!({
                "path": "/.env.local",
                "change": "added",
                "type": "file",
                "hunks": [{"op": "+", "text": "SECRET=1"}, {"op": "+", "text": ""}]
            }),
        ];

        let changes = build_changes(&items, None, 64 * 1024).unwrap();
        assert_eq!(changes.len(), 3);

        assert_eq!(changes[0].path, "added.txt");
        assert_eq!(changes[0].kind, FileChangeKind::Added);
        assert_eq!((changes[0].additions, changes[0].deletions), (1, 0));
        assert_eq!(
            changes[0].patch.as_deref(),
            Some("@@ -0,0 +1,1 @@\n+new line")
        );

        assert_eq!(changes[1].path, "sub/edited.txt");
        assert_eq!(changes[1].kind, FileChangeKind::Modified);
        assert_eq!((changes[1].additions, changes[1].deletions), (1, 1));
        assert_eq!(
            changes[1].patch.as_deref(),
            Some("@@ -1,3 +1,3 @@\n one\n-two\n+TWO\n three")
        );

        assert_eq!(changes[2].path, ".env.local");
        assert_eq!(changes[2].additions, 1);
        assert!(changes[2].patch.is_none());
    }
}
