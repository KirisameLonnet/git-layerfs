//! Mountless browsing, reading, globbing, and grepping of arbitrary historical LayerFS commits.

use std::path::Path;

use serde_json::Value;

use crate::directory::{self, Group};
use crate::layerfs::{LayerFs, SHORT_WAIT};
use crate::repo::{Record, load};
use crate::slice;
use crate::worktree::find_containing;
use crate::{
    CommitEntry, CommitFileRead, CommitGlobPage, CommitGrepMatch, CommitGrepOptions,
    CommitGrepPage, CommitListPage, EntryType, Result,
};

struct Target {
    store: String,
    branches: Vec<String>,
}

/// Validate that `commit` is an 8..=128 character ASCII hexadecimal string.
pub(crate) fn validate_commit(commit: &str) -> Result<()> {
    if !(8..=128).contains(&commit.len()) || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!(
            "invalid commit `{commit}`: expected 8 to 128 hexadecimal characters"
        ));
    }
    Ok(())
}

fn validate_no_nul(label: &str, value: &str) -> Result<()> {
    if value.contains('\0') {
        return Err(format!("{label} must not contain NUL bytes"));
    }
    Ok(())
}

/// Normalize a workspace-relative path into `(rel_without_leading_slash, layerfs_abs_path)`.
/// Rejects NUL bytes, `..` traversal components, and any access to `.git` or `.git/*`.
fn normalize_path(raw: &str, allow_root: bool) -> Result<(String, String)> {
    validate_no_nul("path", raw)?;
    let mut parts = Vec::new();
    for segment in raw.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            return Err(format!("path `{raw}` must not contain `..`"));
        }
        parts.push(segment);
    }
    if parts.first().is_some_and(|first| *first == ".git") {
        return Err("access to `.git` is not allowed".to_owned());
    }
    if parts.is_empty() {
        if !allow_root {
            return Err("file path must not be empty".to_owned());
        }
        return Ok((String::new(), "/".to_owned()));
    }
    let rel = parts.join("/");
    let abs = format!("/{rel}");
    Ok((rel, abs))
}

fn resolve_target(layerfs: &LayerFs, workspace_path: &Path) -> Result<Target> {
    let Some(home) = layerfs.home() else {
        return Err(format!(
            "{}: not a LayerFS workspace of this home",
            workspace_path.display()
        ));
    };

    if let Some((_, git_dir)) = find_containing(layerfs, workspace_path, true)?
        && let Some(record) = load::<Record>(&git_dir.join("layerfs.json"))?
    {
        if record.home != home {
            return Err(format!(
                "{} belongs to another LayerFS home",
                record.path.display()
            ));
        }
        let mut branches = vec![record.branch];
        branches.extend(record.pinned.into_iter().rev());
        return Ok(Target {
            store: record.store,
            branches,
        });
    }

    if let Some(dir_ws) = directory::find_record(layerfs, workspace_path, true)? {
        if dir_ws.home != home {
            return Err(format!(
                "{} belongs to another LayerFS home",
                dir_ws.path.display()
            ));
        }
        let mut branches = vec![dir_ws.branch];
        branches.extend(dir_ws.pinned.into_iter().rev());
        if let Ok(group) = Group::open_within(layerfs, &dir_ws.group, SHORT_WAIT)
            && let Ok(Some(base)) = group.source_base_branch()
        {
            branches.push(base);
        }
        return Ok(Target {
            store: dir_ws.store,
            branches,
        });
    }

    if let Some(sl) = slice::find_record(layerfs, workspace_path, true)? {
        return Ok(Target {
            store: sl.store,
            branches: vec![sl.branch],
        });
    }

    Err(format!(
        "{}: not a LayerFS workspace",
        workspace_path.display()
    ))
}

fn is_git_rel(rel: &str) -> bool {
    rel == ".git" || rel.starts_with(".git/")
}

fn parse_entry_type(raw: Option<&str>) -> EntryType {
    match raw {
        Some("file") => EntryType::File,
        Some("dir") => EntryType::Dir,
        Some("symlink") => EntryType::Symlink,
        _ => EntryType::Other,
    }
}

fn parse_entry(item: &Value) -> Option<CommitEntry> {
    let raw_path = item["path"].as_str()?;
    let rel = raw_path.strip_prefix('/').unwrap_or(raw_path);
    if rel.is_empty() || is_git_rel(rel) {
        return None;
    }
    let name = rel.rsplit('/').next().unwrap_or(rel).to_owned();
    Some(CommitEntry {
        name,
        path: rel.to_owned(),
        kind: parse_entry_type(item["type"].as_str()),
        size: item["size"].as_u64(),
    })
}

fn parse_cursor(answer: &Value) -> Option<String> {
    answer["next_cursor"]
        .as_str()
        .filter(|c| !c.is_empty())
        .map(str::to_owned)
}

fn parse_commit(answer: &Value, fallback: &str) -> String {
    answer["commit"]
        .as_str()
        .filter(|c| !c.is_empty())
        .unwrap_or(fallback)
        .to_owned()
}

/// List entries of `folder` at historical `commit` without mounting.
pub fn list_at(
    layerfs: &LayerFs,
    workspace_path: &Path,
    commit: &str,
    folder: &str,
    limit: usize,
    cursor: Option<&str>,
) -> Result<CommitListPage> {
    validate_commit(commit)?;
    let (rel, abs) = normalize_path(folder, true)?;
    if let Some(c) = cursor {
        validate_no_nul("cursor", c)?;
    }
    let target = resolve_target(layerfs, workspace_path)?;
    let branch_refs = target
        .branches
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>();
    let answer = layerfs.file_list(
        &target.store,
        &branch_refs,
        &abs,
        commit,
        limit.clamp(1, 1000),
        cursor,
    )?;
    let items = answer["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(parse_entry)
        .collect();
    Ok(CommitListPage {
        commit: parse_commit(&answer, commit),
        path: rel,
        items,
        next_cursor: parse_cursor(&answer),
    })
}

/// Read `file_path` (or a line window of it) at historical `commit` without mounting.
pub fn read_at(
    layerfs: &LayerFs,
    workspace_path: &Path,
    commit: &str,
    file_path: &str,
    start_line: Option<u64>,
    max_lines: Option<u64>,
) -> Result<CommitFileRead> {
    validate_commit(commit)?;
    let (rel, abs) = normalize_path(file_path, false)?;
    if start_line == Some(0) {
        return Err("start_line must be >= 1".to_owned());
    }
    if max_lines == Some(0) {
        return Err("max_lines must be >= 1".to_owned());
    }
    let target = resolve_target(layerfs, workspace_path)?;
    let branch_refs = target
        .branches
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>();
    let answer = layerfs.file_read(
        &target.store,
        &branch_refs,
        &abs,
        commit,
        start_line,
        max_lines,
    )?;
    let binary = answer["binary"].as_bool().unwrap_or(false);
    let text = if binary {
        None
    } else {
        answer["text"].as_str().map(str::to_owned)
    };
    Ok(CommitFileRead {
        commit: parse_commit(&answer, commit),
        path: rel,
        size: answer["size"].as_u64().unwrap_or(0),
        binary,
        text,
        start_line: answer["start_line"].as_u64(),
        end_line: answer["end_line"].as_u64(),
        next_line: answer["next_line"].as_u64(),
        line_truncated: answer["line_truncated"].as_bool().unwrap_or(false),
    })
}

/// Glob paths matching `pattern` under `folder` (defaults to workspace root) at historical
/// `commit` without mounting.
#[allow(clippy::too_many_arguments)]
pub fn glob_at(
    layerfs: &LayerFs,
    workspace_path: &Path,
    commit: &str,
    pattern: &str,
    folder: Option<&str>,
    exclude: Option<&str>,
    limit: usize,
    cursor: Option<&str>,
) -> Result<CommitGlobPage> {
    validate_commit(commit)?;
    validate_no_nul("pattern", pattern)?;
    if pattern.is_empty() {
        return Err("glob pattern must not be empty".to_owned());
    }
    let (_, abs_folder) = match folder {
        Some(f) => normalize_path(f, true)?,
        None => (String::new(), "/".to_owned()),
    };
    if let Some(ex) = exclude {
        validate_no_nul("exclude", ex)?;
    }
    if let Some(c) = cursor {
        validate_no_nul("cursor", c)?;
    }
    let target = resolve_target(layerfs, workspace_path)?;
    let branch_refs = target
        .branches
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>();
    let answer = layerfs.file_glob(
        &target.store,
        &branch_refs,
        pattern,
        &abs_folder,
        exclude,
        commit,
        limit.clamp(1, 1000),
        cursor,
    )?;
    let items = answer["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(parse_entry)
        .collect();
    Ok(CommitGlobPage {
        commit: parse_commit(&answer, commit),
        items,
        next_cursor: parse_cursor(&answer),
    })
}

/// Search file contents at historical `commit` without mounting.
pub fn grep_at(
    layerfs: &LayerFs,
    workspace_path: &Path,
    commit: &str,
    options: &CommitGrepOptions,
) -> Result<CommitGrepPage> {
    validate_commit(commit)?;
    validate_no_nul("pattern", &options.pattern)?;
    if options.pattern.is_empty() {
        return Err("grep pattern must not be empty".to_owned());
    }
    let (_, abs_path) = match options.path.as_deref() {
        Some(p) => normalize_path(p, true)?,
        None => (String::new(), "/".to_owned()),
    };
    if let Some(inc) = options.include.as_deref() {
        validate_no_nul("include", inc)?;
    }
    if let Some(ex) = options.exclude.as_deref() {
        validate_no_nul("exclude", ex)?;
    }
    if let Some(c) = options.cursor.as_deref() {
        validate_no_nul("cursor", c)?;
    }
    let target = resolve_target(layerfs, workspace_path)?;
    let branch_refs = target
        .branches
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>();
    let answer = layerfs.file_grep(
        &target.store,
        &branch_refs,
        &options.pattern,
        &abs_path,
        options.include.as_deref(),
        options.exclude.as_deref(),
        options.case_insensitive,
        options.fixed_strings,
        commit,
        options.limit.clamp(1, 1000),
        options.cursor.as_deref(),
    )?;
    let items = answer["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let raw_path = item["path"].as_str()?;
            let rel = raw_path.strip_prefix('/').unwrap_or(raw_path);
            if rel.is_empty() || is_git_rel(rel) {
                return None;
            }
            Some(CommitGrepMatch {
                path: rel.to_owned(),
                line: item["line"].as_u64().unwrap_or(0),
                text: item["text"].as_str().unwrap_or_default().to_owned(),
                line_truncated: item["line_truncated"].as_bool().unwrap_or(false),
                is_context: item["context"].as_bool().unwrap_or(false),
            })
        })
        .collect();
    Ok(CommitGrepPage {
        commit: parse_commit(&answer, commit),
        items,
        next_cursor: parse_cursor(&answer),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_commit_and_paths() {
        assert!(validate_commit("01234567").is_ok());
        assert!(validate_commit("abcdef0123456789ABCDEF").is_ok());
        assert!(validate_commit("1234567").is_err());
        assert!(validate_commit("--help0000").is_err());
        assert!(validate_commit("deadbeef!").is_err());

        assert_eq!(normalize_path("", true).unwrap(), ("".into(), "/".into()));
        assert_eq!(normalize_path("/", true).unwrap(), ("".into(), "/".into()));
        assert_eq!(
            normalize_path("src/lib.rs", false).unwrap(),
            ("src/lib.rs".into(), "/src/lib.rs".into())
        );
        assert_eq!(
            normalize_path("/src//./lib.rs", false).unwrap(),
            ("src/lib.rs".into(), "/src/lib.rs".into())
        );
        assert!(normalize_path("", false).is_err());
        assert!(normalize_path("../secret", true).is_err());
        assert!(normalize_path("a/../b", true).is_err());
        assert!(normalize_path(".git", true).is_err());
        assert!(normalize_path("/.git/config", false).is_err());
        assert!(normalize_path("a\0b", true).is_err());
    }
}
