//! Deduplicated Store and per-workspace storage metrics, dirty probes, safe online compaction,
//! and Store health checks across Git worktrees and non-Git directory workspaces.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::directory::{self, DirWorkspaceRecord, Group};
use crate::layerfs::{LayerFs, SHORT_WAIT, store_of, unique};
use crate::mounts::{self, State};
use crate::repo::{Files, Record, Repo, load, store_at};
use crate::slice::{self, SliceRecord};
use crate::upkeep::{collect, distinct};
use crate::worktree::{find_containing, mount_one};
use crate::{
    CompactOutcome, DirtySnapshot, DoctorOutcome, FileChangeKind, OverlayChange, Result,
    StoreUsage, WorkspaceUsage,
};

/// Return logical usage and dirty state for the LayerFS workspace matching or containing `path`,
/// or `Ok(None)` if `path` is not managed by this LayerFS home.
pub fn usage(layerfs: &LayerFs, path: &Path) -> Result<Option<WorkspaceUsage>> {
    if let Some((_, git_dir)) = find_containing(layerfs, path, true)? {
        let Some(record) = load::<Record>(&git_dir.join("layerfs.json"))? else {
            return Ok(None);
        };
        if layerfs.home().as_deref() != Some(&record.home) {
            return Ok(None);
        }
        let (logical_bytes, file_count) = layerfs.project_stats(&record.store, &record.branch)?;
        let dirty = if mounts::state(&record.path)? == State::Live {
            layerfs.status_detail(&record.branch)?.1
        } else {
            false
        };
        return Ok(Some(WorkspaceUsage {
            root: record.path,
            store: store_of(&record.store).to_owned(),
            logical_bytes,
            file_count,
            dirty,
        }));
    }

    if let Some(dir_ws) = directory::find_record(layerfs, path, true)? {
        if layerfs.home().as_deref() != Some(&dir_ws.home) {
            return Ok(None);
        }
        let (logical_bytes, file_count) = layerfs.project_stats(&dir_ws.store, &dir_ws.branch)?;
        let dirty = if mounts::state(&dir_ws.path)? == State::Live {
            layerfs.status_detail(&dir_ws.branch)?.1
        } else {
            false
        };
        return Ok(Some(WorkspaceUsage {
            root: dir_ws.path,
            store: store_of(&dir_ws.store).to_owned(),
            logical_bytes,
            file_count,
            dirty,
        }));
    }

    Ok(None)
}

/// Fast check whether a LayerFS workspace has uncommitted overlay edits since its last LayerFS
/// commit. Returns `Ok(None)` when `path` is not managed by this LayerFS home.
pub fn is_dirty(layerfs: &LayerFs, path: &Path) -> Result<Option<bool>> {
    if let Some((_, git_dir)) = find_containing(layerfs, path, true)? {
        let Some(record) = load::<Record>(&git_dir.join("layerfs.json"))? else {
            return Ok(None);
        };
        if layerfs.home().as_deref() != Some(&record.home) {
            return Ok(None);
        }
        if mounts::state(&record.path)? != State::Live {
            return Ok(Some(false));
        }
        return layerfs
            .status_detail(&record.branch)
            .map(|(_, dirty)| Some(dirty));
    }

    if let Some(dir_ws) = directory::find_record(layerfs, path, true)? {
        if layerfs.home().as_deref() != Some(&dir_ws.home) {
            return Ok(None);
        }
        if mounts::state(&dir_ws.path)? != State::Live {
            return Ok(Some(false));
        }
        return layerfs
            .status_detail(&dir_ws.branch)
            .map(|(_, dirty)| Some(dirty));
    }

    Ok(None)
}

/// Incremental snapshot of uncommitted overlay changes for the LayerFS workspace matching or
/// containing `path`, capped at `limit` entries. Returns `Ok(None)` when `path` is not managed
/// by this LayerFS home.
pub fn dirty_snapshot(
    layerfs: &LayerFs,
    path: &Path,
    limit: usize,
) -> Result<Option<DirtySnapshot>> {
    let Some((root, branch)) = resolve_mounted_target(layerfs, path)? else {
        return Ok(None);
    };
    if mounts::state(&root)? != State::Live {
        return Ok(Some(DirtySnapshot {
            root,
            commit: String::new(),
            dirty: false,
            truncated: false,
            changes: Vec::new(),
        }));
    }

    let status = layerfs.status_changes(&branch)?;
    collect_dirty_snapshot(layerfs, root, &branch, status, limit).map(Some)
}

fn collect_dirty_snapshot(
    layerfs: &LayerFs,
    root: PathBuf,
    branch: &str,
    status: crate::layerfs::StatusChanges,
    limit: usize,
) -> Result<DirtySnapshot> {
    if !status.partial {
        let mut filtered = status
            .changes
            .into_iter()
            .filter_map(|(raw_path, raw_change)| to_overlay_change(&raw_path, &raw_change))
            .collect::<Vec<_>>();
        let dirty = !filtered.is_empty();
        let truncated = filtered.len() > limit;
        filtered.truncate(limit);
        return Ok(DirtySnapshot {
            root,
            commit: status.commit,
            dirty,
            truncated,
            changes: filtered,
        });
    }

    // Large overlay (`partial == true`): paginate via `workspace changes` up to `limit`.
    let page_size = limit.saturating_add(2).clamp(1, 1000);
    let mut cursor: Option<String> = None;
    let mut collected = Vec::with_capacity(limit.min(1000));
    let mut dirty = false;
    let mut truncated = false;

    loop {
        let page = layerfs.workspace_changes_page(branch, page_size, cursor.as_deref())?;
        for (raw_path, raw_change) in page.items {
            let Some(change) = to_overlay_change(&raw_path, &raw_change) else {
                continue;
            };
            dirty = true;
            if collected.len() < limit {
                collected.push(change);
            } else {
                truncated = true;
                break;
            }
        }
        if truncated {
            break;
        }
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => {
                if page.partial {
                    dirty = true;
                    truncated = true;
                }
                break;
            }
        }
    }

    Ok(DirtySnapshot {
        root,
        commit: status.commit,
        dirty,
        truncated,
        changes: collected,
    })
}

fn resolve_mounted_target(layerfs: &LayerFs, path: &Path) -> Result<Option<(PathBuf, String)>> {
    let Some(home) = layerfs.home() else {
        return Ok(None);
    };
    if let Some((_, git_dir)) = find_containing(layerfs, path, true)? {
        let Some(record) = load::<Record>(&git_dir.join("layerfs.json"))? else {
            return Ok(None);
        };
        if record.home != home {
            return Ok(None);
        }
        return Ok(Some((record.path, record.branch)));
    }
    if let Some(dir_ws) = directory::find_record(layerfs, path, true)? {
        if dir_ws.home != home {
            return Ok(None);
        }
        return Ok(Some((dir_ws.path, dir_ws.branch)));
    }
    if let Some(sl) = slice::find_record(layerfs, path, true)? {
        return Ok(Some((sl.path, sl.branch)));
    }
    Ok(None)
}

fn to_overlay_change(raw_path: &str, raw_change: &str) -> Option<OverlayChange> {
    let rel = raw_path.strip_prefix('/').unwrap_or(raw_path);
    if rel.is_empty() || rel == ".git" || rel.starts_with(".git/") {
        return None;
    }
    let kind = match raw_change {
        "added" => FileChangeKind::Added,
        "removed" | "deleted" => FileChangeKind::Deleted,
        _ => FileChangeKind::Modified,
    };
    Some(OverlayChange {
        path: rel.to_owned(),
        kind,
    })
}

#[derive(Default)]
struct StoreAccumulator {
    mounted_workspaces: usize,
    needs_compact: bool,
}

/// Summarize physical disk footprint, logical size, stored bytes, and reclaimable waste for every
/// LayerFS Store in this home.
pub fn stores(layerfs: &LayerFs) -> Result<Vec<StoreUsage>> {
    if layerfs.home().is_none() {
        return Ok(Vec::new());
    }
    let mut map: BTreeMap<String, StoreAccumulator> = BTreeMap::new();

    for common in distinct(layerfs.repositories()?.into_iter()) {
        let Ok(Some(raw_store)) = store_at(&common, layerfs) else {
            continue;
        };
        let store = store_of(&raw_store).to_owned();
        let entry = map.entry(store).or_default();
        if let Ok(repo) = Repo::open_within(layerfs, common, SHORT_WAIT) {
            entry.needs_compact |= repo.wants_compact().unwrap_or(false);
            for wt in repo.worktrees().unwrap_or_default() {
                if layerfs.home().as_deref() == Some(&wt.record.home)
                    && wt.record.files == Files::Kept
                    && matches!(mounts::state(&wt.record.path), Ok(State::Live))
                {
                    entry.mounted_workspaces += 1;
                }
            }
        }
    }

    for gid in directory::group_ids(layerfs)? {
        let Ok(group) = Group::open_within(layerfs, &gid, SHORT_WAIT) else {
            continue;
        };
        for ws in group.workspaces().unwrap_or_default() {
            if layerfs.home().as_deref() != Some(&ws.home) {
                continue;
            }
            let entry = map.entry(store_of(&ws.store).to_owned()).or_default();
            entry.needs_compact |= group.wants_compact().unwrap_or(false);
            if ws.active && matches!(mounts::state(&ws.path), Ok(State::Live)) {
                entry.mounted_workspaces += 1;
            }
        }
    }

    for (store, count) in slice::count_mounted_by_store(layerfs)? {
        let entry = map.entry(store).or_default();
        entry.mounted_workspaces += count;
    }

    let mut out = Vec::with_capacity(map.len());
    for (store, acc) in map {
        let stats = layerfs.store_stats(&store)?;
        let physical_bytes = stats["size"].as_u64().unwrap_or(0);
        let logical_bytes = stats["logical_bytes"].as_u64().unwrap_or(0);
        let stored_bytes = stats["stored_bytes"].as_u64().unwrap_or(0);
        let reusable_bytes = stats["reusable_bytes"].as_u64().unwrap_or(0);
        out.push(StoreUsage {
            store,
            physical_bytes,
            logical_bytes,
            stored_bytes,
            reusable_bytes,
            mounted_workspaces: acc.mounted_workspaces,
            needs_compact: acc.needs_compact || reusable_bytes > 0,
        });
    }
    Ok(out)
}

/// Safely checkpoint, temporarily unmount idle workspaces, compact matching Stores (all Stores when
/// `store_filter` is `None`), and remount every workspace afterwards.
pub fn compact(layerfs: &LayerFs, store_filter: Option<&str>) -> Result<Vec<CompactOutcome>> {
    let known_stores = stores(layerfs)?;
    let known_repos = distinct(layerfs.repositories()?.into_iter());
    let known_groups = directory::group_ids(layerfs)?;

    let mut outcomes = Vec::new();
    for item in known_stores {
        if store_filter.is_some_and(|wanted| wanted != item.store) {
            continue;
        }
        outcomes.push(compact_one(
            layerfs,
            &item.store,
            item.physical_bytes,
            &known_repos,
            &known_groups,
        )?);
    }
    Ok(outcomes)
}

fn compact_one(
    layerfs: &LayerFs,
    store: &str,
    physical_before: u64,
    known_repos: &[PathBuf],
    known_groups: &[String],
) -> Result<CompactOutcome> {
    let mut repos = Vec::new();
    for common in known_repos {
        if !matches!(store_at(common, layerfs), Ok(Some(ref used)) if store_of(used) == store) {
            continue;
        }
        let repo = Repo::open_within(layerfs, common.clone(), layerfs.wait)?;
        if let Some(used) = repo
            .existing_store(layerfs)?
            .filter(|u| store_of(u) == store)
        {
            repos.push((repo, used));
        }
    }

    let mut groups = Vec::new();
    for gid in known_groups {
        let group = Group::open_within(layerfs, gid, layerfs.wait)?;
        let uses_store = group
            .workspaces()?
            .iter()
            .any(|ws| store_of(&ws.store) == store);
        if uses_store {
            groups.push(group);
        }
    }

    let mut unmounted_git = Vec::new();
    let mut unmounted_dirs: Vec<(usize, DirWorkspaceRecord)> = Vec::new();
    let mut unmounted_slices: Vec<SliceRecord> = Vec::new();
    let mut busy = 0_usize;

    for (repo, used) in &repos {
        busy += collect(layerfs, repo, used, &mut unmounted_git)?;
    }
    for (g_idx, group) in groups.iter().enumerate() {
        busy += collect_dir_group(layerfs, group, store, g_idx, &mut unmounted_dirs)?;
    }
    busy += slice::collect_for_store(layerfs, store, &mut unmounted_slices)?;

    let compact_res = if busy == 0 {
        Some(layerfs.compact_freed(store))
    } else {
        None
    };

    let mut remount_failures = 0_usize;
    for wt in unmounted_git {
        let path = wt.record.path.clone();
        if let Err(error) = mount_one(layerfs, wt, true) {
            log::warn!("{}: {error}", path.display());
            remount_failures += 1;
        }
    }
    for (g_idx, mut ws) in unmounted_dirs {
        let path = ws.path.clone();
        if let Err(error) = directory::mount_one(layerfs, &groups[g_idx], &mut ws) {
            log::warn!("{}: {error}", path.display());
            remount_failures += 1;
        }
    }
    for sl in unmounted_slices {
        let path = sl.path.clone();
        if let Err(error) = slice::mount_one(layerfs, &sl) {
            log::warn!("{}: {error}", path.display());
            remount_failures += 1;
        }
    }

    let freed_bytes = match compact_res {
        Some(Ok(freed)) => {
            for (repo, _) in &repos {
                repo.has_waste(false);
            }
            for group in &groups {
                group.set_waste(false);
            }
            freed
        }
        Some(Err(error)) => return Err(error),
        None => 0,
    };

    if remount_failures > 0 {
        return Err(format!(
            "{remount_failures} workspaces could not be mounted again after compaction"
        ));
    }

    let physical_after = layerfs
        .store_stats(store)
        .ok()
        .and_then(|s| s["size"].as_u64())
        .unwrap_or(physical_before.saturating_sub(freed_bytes));

    Ok(CompactOutcome {
        store: store.to_owned(),
        freed_bytes,
        physical_bytes_before: physical_before,
        physical_bytes_after: physical_after,
        busy_workspaces: busy,
    })
}

fn collect_dir_group(
    layerfs: &LayerFs,
    group: &Group,
    store: &str,
    group_index: usize,
    unmounted: &mut Vec<(usize, DirWorkspaceRecord)>,
) -> Result<usize> {
    let mut busy = 0_usize;
    let shallow = layerfs.forks_shallow();
    for mut ws in group.workspaces()? {
        if layerfs.home().as_deref() != Some(&ws.home) || store_of(&ws.store) != store {
            continue;
        }
        match mounts::state(&ws.path)? {
            State::Live => {
                if layerfs.commit(&ws.branch, "git-layerfs compact").is_err()
                    || layerfs.unmount_clean(&ws.branch).is_err()
                {
                    busy += 1;
                    continue;
                }
                if shallow && !slice::has_active_for_parent(layerfs, &ws.path) {
                    let old = ws.branch.clone();
                    let new = unique("dw");
                    if layerfs.fork_shallow(&ws.store, &new, &old).is_ok() {
                        ws.branch = new;
                        for pinned in ws.pinned.drain(..) {
                            let _ = group.drop_branch(layerfs, &ws.store, &pinned);
                        }
                        let _ = group.save_workspace(&ws);
                        let _ = group.drop_branch(layerfs, &ws.store, &old);
                    }
                }
                unmounted.push((group_index, ws));
            }
            State::Unmounted => {}
            State::Dead | State::Foreign => {
                busy += 1;
            }
        }
    }
    let _ = group.retry_removals(layerfs);
    Ok(busy)
}

/// Run `store doctor` on matching Stores (or all Stores when `store_filter` is `None`).
pub fn doctor(layerfs: &LayerFs, store_filter: Option<&str>) -> Result<Vec<DoctorOutcome>> {
    let known = stores(layerfs)?;
    let mut out = Vec::with_capacity(known.len());
    for item in known {
        if store_filter.is_some_and(|wanted| wanted != item.store) {
            continue;
        }
        let (ok, message) = layerfs.doctor(&item.store)?;
        out.push(DoctorOutcome {
            store: item.store,
            ok,
            message,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::process::Command;
    use std::time::Duration;

    use super::*;
    use crate::layerfs::StatusChanges;
    use crate::{Settings, process};

    fn fake_layerfs(script: &str, folder: &Path) -> LayerFs {
        let program = folder.join("layerfs");
        let mut write = Command::new("sh");
        write
            .args(["-c", "cat > \"$1\"; chmod +x \"$1\"", "sh"])
            .arg(&program);
        let text = format!("#!/bin/sh\n{script}\n");
        process::run(&mut write, text.as_bytes(), Duration::from_secs(10)).unwrap();
        LayerFs::with(Settings {
            program,
            ..Settings::new(folder)
        })
    }

    #[test]
    fn partial_dirty_snapshot_paginates_filters_git_and_truncates() {
        let tmp = tempfile::tempdir().unwrap();
        let lfs = fake_layerfs(
            r#"
case "$*" in
  *"--cursor c2"*)
    echo '{"items":[{"path":"/c.txt","change":"removed"},{"path":"/d.txt","change":"added"}],"next_cursor":null,"partial":false}'
    ;;
  *)
    echo '{"items":[{"path":"/.git","change":"modified"},{"path":"/a.txt","change":"added"},{"path":"/b.txt","change":"modified"}],"next_cursor":"c2","partial":false}'
    ;;
esac
"#,
            tmp.path(),
        );
        let status = StatusChanges {
            commit: "0123456789abcdef".to_owned(),
            partial: true,
            changes: Vec::new(),
        };
        let snap = collect_dirty_snapshot(&lfs, PathBuf::from("/ws"), "w1", status, 3).unwrap();
        assert!(snap.dirty);
        assert!(snap.truncated);
        assert_eq!(snap.commit, "0123456789abcdef");
        assert_eq!(
            snap.changes,
            vec![
                OverlayChange {
                    path: "a.txt".into(),
                    kind: FileChangeKind::Added
                },
                OverlayChange {
                    path: "b.txt".into(),
                    kind: FileChangeKind::Modified
                },
                OverlayChange {
                    path: "c.txt".into(),
                    kind: FileChangeKind::Deleted
                },
            ]
        );
    }
}
