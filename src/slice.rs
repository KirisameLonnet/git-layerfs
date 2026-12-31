//! Zero-copy sub-slices forked from a mounted LayerFS workspace (Git worktree or isolated
//! directory workspace), with three-way merge back into the parent workspace.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::directory::{self, Group};
use crate::inspect::validate_commit;
use crate::layerfs::{self, LayerFs, SHORT_WAIT, store_of, unique};
use crate::mounts::{self, State};
use crate::repo::{Files, Record, Repo, in_resolved_parent, load, meanings, names, save};
use crate::worktree::{PLAIN_INDEX, find_containing, mount_files, remove_pointer, write_pointer};
use crate::{Result, SliceInfo, SliceMergeOutcome, upkeep};

/// Maximum historical branches kept pinned per parent workspace after slice merges.
const MAX_PINNED: usize = 64;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct SliceRecord {
    pub id: String,
    pub home: String,
    pub parent_root: PathBuf,
    pub store: String,
    pub branch: String,
    pub base_commit: String,
    pub path: PathBuf,
    #[serde(default)]
    pub git_common: Option<PathBuf>,
    #[serde(default)]
    pub dir_group: Option<String>,
    pub active: bool,
}

impl SliceRecord {
    fn info(&self) -> SliceInfo {
        SliceInfo {
            id: self.id.clone(),
            parent_root: self.parent_root.clone(),
            path: self.path.clone(),
            store: store_of(&self.store).to_owned(),
            base_commit: self.base_commit.clone(),
        }
    }
}

struct SlicesLock {
    dir: PathBuf,
    _lock: File,
}

impl SlicesLock {
    fn open(layerfs: &LayerFs) -> Result<Self> {
        Self::with(layerfs, layerfs::lock)
    }

    fn open_within(layerfs: &LayerFs, limit: Duration) -> Result<Self> {
        Self::with(layerfs, |path| layerfs::lock_within(path, limit))
    }

    fn with(layerfs: &LayerFs, lock_fn: impl FnOnce(&Path) -> Result<File>) -> Result<Self> {
        let dir = slices_dir(layerfs);
        fs::create_dir_all(&dir).map_err(|error| format!("{}: {error}", dir.display()))?;
        let lock = lock_fn(&dir.join("lock"))?;
        Ok(Self { dir, _lock: lock })
    }

    fn record_path(&self, slice_id: &str) -> PathBuf {
        self.dir.join(format!("{slice_id}.json"))
    }

    fn load(&self, slice_id: &str) -> Result<Option<SliceRecord>> {
        load(&self.record_path(slice_id))
    }

    fn save(&self, record: &SliceRecord) -> Result<()> {
        save(&self.record_path(&record.id), record)
    }

    fn delete(&self, slice_id: &str) -> Result<()> {
        let path = self.record_path(slice_id);
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
            Err(error) => Err(format!("{}: {error}", path.display())),
        }
    }

    fn all(&self) -> Result<Vec<SliceRecord>> {
        load_all_in(&self.dir)
    }
}

fn slices_dir(layerfs: &LayerFs) -> PathBuf {
    layerfs.root().join("slices")
}

fn load_all_in(dir: &Path) -> Result<Vec<SliceRecord>> {
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for name in names(dir)? {
        if !Path::new(&name)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        {
            continue;
        }
        if let Some(record) = load::<SliceRecord>(&dir.join(name))? {
            out.push(record);
        }
    }
    Ok(out)
}

/// Validate a slice identifier: non-empty, `<= 64` bytes, ASCII `[A-Za-z0-9_-]`, cannot start
/// with `-` or `.`.
pub(crate) fn validate_slice_id(slice_id: &str) -> Result<()> {
    if slice_id.is_empty() || slice_id.len() > 64 {
        return Err("slice_id must be 1 to 64 ASCII characters".to_owned());
    }
    if slice_id.starts_with('-') || slice_id.starts_with('.') {
        return Err(format!(
            "slice_id `{slice_id}` cannot start with `-` or `.`"
        ));
    }
    if !slice_id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(format!(
            "slice_id `{slice_id}` may only contain ASCII letters, digits, `-`, and `_`"
        ));
    }
    Ok(())
}

/// Whether any slice record currently exists in this LayerFS home.
pub(crate) fn is_used(layerfs: &LayerFs) -> bool {
    load_all_in(&slices_dir(layerfs)).is_ok_and(|items| !items.is_empty())
}

/// Locate a slice record matching `path` (or containing `path` when `allow_subpath` is true)
/// without acquiring locks.
pub(crate) fn find_record(
    layerfs: &LayerFs,
    path: &Path,
    allow_subpath: bool,
) -> Result<Option<SliceRecord>> {
    let candidates = meanings(path).collect::<Vec<_>>();
    if candidates.is_empty() {
        return Ok(None);
    }
    let home = layerfs.home();
    for record in load_all_in(&slices_dir(layerfs))? {
        if !record.active || home.as_deref() != Some(&record.home) {
            continue;
        }
        let matches = candidates.iter().any(|candidate| {
            if allow_subpath {
                candidate.starts_with(&record.path)
            } else {
                candidate == &record.path
            }
        });
        if matches {
            return Ok(Some(record));
        }
    }
    Ok(None)
}

/// Whether `parent_root` currently has any active slices in this home.
pub(crate) fn has_active_for_parent(layerfs: &LayerFs, parent_root: &Path) -> bool {
    let Some(home) = layerfs.home() else {
        return false;
    };
    load_all_in(&slices_dir(layerfs)).is_ok_and(|items| {
        items
            .into_iter()
            .any(|rec| rec.active && rec.home == home && rec.parent_root == parent_root)
    })
}

/// Create and mount a zero-copy sub-slice forked from the parent workspace containing
/// `parent_path`.
pub fn create(
    layerfs: &LayerFs,
    parent_path: &Path,
    slice_id: &str,
    mount_path: &Path,
    at_commit: Option<&str>,
) -> Result<SliceInfo> {
    validate_slice_id(slice_id)?;
    if let Some(commit) = at_commit {
        validate_commit(commit)?;
    }

    let mount_resolved = in_resolved_parent(mount_path)
        .ok_or_else(|| format!("{}: not a usable mount path", mount_path.display()))?;
    let lfs_root = layerfs.root();
    if mount_resolved.starts_with(&lfs_root) || lfs_root.starts_with(&mount_resolved) {
        return Err(format!(
            "mount path {} cannot overlap LayerFS root {}",
            mount_resolved.display(),
            lfs_root.display()
        ));
    }
    if mounts::any_within(&mount_resolved)? {
        return Err(format!(
            "{}: something is already mounted there",
            mount_resolved.display()
        ));
    }
    if mount_resolved.exists() {
        if !mount_resolved.is_dir() {
            return Err(format!(
                "{}: mount destination exists and is not a directory",
                mount_resolved.display()
            ));
        }
        let mut entries = fs::read_dir(&mount_resolved)
            .map_err(|error| format!("{}: {error}", mount_resolved.display()))?;
        if entries.next().is_some() {
            return Err(format!(
                "{}: mount destination already exists and is not empty",
                mount_resolved.display()
            ));
        }
    }

    // Fail fast if `slice_id` is already taken before checkpointing or forking.
    {
        let slices = SlicesLock::open(layerfs)?;
        if slices.load(slice_id)?.is_some() {
            return Err(format!("slice `{slice_id}` already exists"));
        }
    }

    let Some(home) = layerfs.home() else {
        return Err(format!(
            "{}: not a LayerFS workspace of this home",
            parent_path.display()
        ));
    };

    if let Some((common, git_dir)) = find_containing(layerfs, parent_path, true)? {
        let repo = Repo::open_within(layerfs, common.clone(), layerfs.wait)?;
        let mut worktree = repo.worktree_in(git_dir)?.ok_or_else(|| {
            format!(
                "{}: worktree is no longer registered",
                parent_path.display()
            )
        })?;
        if worktree.record.home != home {
            return Err(format!(
                "{} belongs to another LayerFS home",
                worktree.record.path.display()
            ));
        }
        if worktree.record.files != Files::Kept
            || mounts::state(&worktree.record.path)? != State::Live
        {
            return Err(format!("{} is not mounted", worktree.record.path.display()));
        }
        validate_mount_against_parent(&mount_resolved, &worktree.record.path)?;

        let (parent_commit, _) = upkeep::checkpoint_worktree(layerfs, &mut worktree)?;
        let target_commit = at_commit.unwrap_or(&parent_commit);
        let store = worktree.record.store.clone();
        let mut lineage = vec![worktree.record.branch.as_str()];
        lineage.extend(worktree.record.pinned.iter().rev().map(String::as_str));

        return finish_create_slice(
            layerfs,
            &home,
            worktree.record.path,
            &store,
            &lineage,
            target_commit,
            slice_id,
            &mount_resolved,
            Some(common),
            None,
        );
    }

    if let Some(dir_ws) = directory::find_record(layerfs, parent_path, true)? {
        if dir_ws.home != home {
            return Err(format!(
                "{} belongs to another LayerFS home",
                dir_ws.path.display()
            ));
        }
        let group = Group::open_within(layerfs, &dir_ws.group, layerfs.wait)?;
        let ws = group
            .workspaces()?
            .into_iter()
            .find(|it| it.id == dir_ws.id)
            .ok_or_else(|| format!("{} is no longer registered", dir_ws.path.display()))?;
        if !ws.active || mounts::state(&ws.path)? != State::Live {
            return Err(format!("{} is not mounted", ws.path.display()));
        }
        validate_mount_against_parent(&mount_resolved, &ws.path)?;

        let parent_commit = layerfs
            .commit_id(&ws.branch, "git-layerfs slice base")
            .map_err(String::from)?;
        let target_commit = at_commit.unwrap_or(&parent_commit);
        let mut owned_lineage = vec![ws.branch.clone()];
        owned_lineage.extend(ws.pinned.iter().rev().cloned());
        if let Some(base_branch) = group.source_base_branch()? {
            owned_lineage.push(base_branch);
        }
        let lineage = owned_lineage.iter().map(String::as_str).collect::<Vec<_>>();

        return finish_create_slice(
            layerfs,
            &home,
            ws.path,
            &ws.store,
            &lineage,
            target_commit,
            slice_id,
            &mount_resolved,
            None,
            Some(ws.group),
        );
    }

    Err(format!(
        "{}: not a LayerFS workspace",
        parent_path.display()
    ))
}

fn validate_mount_against_parent(mount_resolved: &Path, parent_root: &Path) -> Result<()> {
    if mount_resolved.starts_with(parent_root) || parent_root.starts_with(mount_resolved) {
        return Err(format!(
            "slice mount path {} and parent workspace {} cannot contain one another",
            mount_resolved.display(),
            parent_root.display()
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn finish_create_slice(
    layerfs: &LayerFs,
    home: &str,
    parent_root: PathBuf,
    store: &str,
    lineage: &[&str],
    target_commit: &str,
    slice_id: &str,
    mount_resolved: &Path,
    git_common: Option<PathBuf>,
    dir_group: Option<String>,
) -> Result<SliceInfo> {
    let branch = unique("sl");
    let resolved_commit = layerfs.fork_at(store, &branch, lineage, target_commit)?;

    let created_dir = !mount_resolved.exists();
    fs::create_dir_all(mount_resolved)
        .map_err(|error| format!("{}: {error}", mount_resolved.display()))?;
    set_writable(mount_resolved, true)?;

    if let Err(error) = layerfs.mount_plain(store, &branch, mount_resolved) {
        let _ = layerfs.remove_branch(store, &branch);
        if created_dir {
            let _ = fs::remove_dir(mount_resolved);
        }
        return Err(error);
    }

    // Strip any `.git` pointer inherited from a Git worktree checkpoint so concurrent sub-agents
    // running commands inside slices never contend on the parent worktree's `.git/index.lock`.
    if let Err(error) = strip_dot_git(mount_resolved) {
        let _ = layerfs.unmount(&branch);
        let _ = layerfs.remove_branch(store, &branch);
        if created_dir {
            let _ = fs::remove_dir(mount_resolved);
        }
        return Err(error);
    }

    let canonical_mount = mount_resolved
        .canonicalize()
        .unwrap_or_else(|_| mount_resolved.to_path_buf());
    let record = SliceRecord {
        id: slice_id.to_owned(),
        home: home.to_owned(),
        parent_root,
        store: store.to_owned(),
        branch: branch.clone(),
        base_commit: resolved_commit,
        path: canonical_mount,
        git_common,
        dir_group,
        active: true,
    };

    let slices = SlicesLock::open(layerfs)?;
    if slices.load(slice_id)?.is_some() {
        let _ = layerfs.unmount(&branch);
        let _ = layerfs.remove_branch(store, &branch);
        if created_dir {
            let _ = fs::remove_dir(&record.path);
        }
        return Err(format!("slice `{slice_id}` already exists"));
    }
    slices.save(&record)?;
    Ok(record.info())
}

/// List all active slices belonging to the parent workspace containing `parent_path`, sorted by
/// `id`.
pub fn list(layerfs: &LayerFs, parent_path: &Path) -> Result<Vec<SliceInfo>> {
    let Some(home) = layerfs.home() else {
        return Ok(Vec::new());
    };
    let parent_root = resolve_parent_root(layerfs, parent_path)?;
    let mut out = Vec::new();
    for record in load_all_in(&slices_dir(layerfs))? {
        if !record.active || record.home != home {
            continue;
        }
        let matches = match &parent_root {
            Some(root) => record.parent_root == *root,
            None => meanings(parent_path).any(|candidate| candidate == record.parent_root),
        };
        if matches {
            out.push(record.info());
        }
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(out)
}

fn resolve_parent_root(layerfs: &LayerFs, parent_path: &Path) -> Result<Option<PathBuf>> {
    let home = layerfs.home();
    if let Some((_, git_dir)) = find_containing(layerfs, parent_path, true)?
        && let Some(record) = load::<Record>(&git_dir.join("layerfs.json"))?
        && home.as_deref() == Some(&record.home)
    {
        return Ok(Some(record.path));
    }
    if let Some(dir_ws) = directory::find_record(layerfs, parent_path, true)?
        && home.as_deref() == Some(&dir_ws.home)
    {
        return Ok(Some(dir_ws.path));
    }
    Ok(None)
}

/// Three-way merge `slice_id` back into its parent workspace at `parent_path`.
pub fn merge(layerfs: &LayerFs, parent_path: &Path, slice_id: &str) -> Result<SliceMergeOutcome> {
    validate_slice_id(slice_id)?;
    let Some(home) = layerfs.home() else {
        return Err(format!("slice `{slice_id}` not found"));
    };

    let slice = {
        let slices = SlicesLock::open_within(layerfs, layerfs.wait)?;
        slices
            .load(slice_id)?
            .filter(|rec| rec.active && rec.home == home)
            .ok_or_else(|| format!("slice `{slice_id}` not found"))?
    };

    if let Some((common, git_dir)) = find_containing(layerfs, parent_path, true)? {
        let repo = Repo::open_within(layerfs, common, layerfs.wait)?;
        let mut worktree = repo.worktree_in(git_dir)?.ok_or_else(|| {
            format!(
                "{}: worktree is no longer registered",
                parent_path.display()
            )
        })?;
        if worktree.record.home != home {
            return Err(format!(
                "{} belongs to another LayerFS home",
                worktree.record.path.display()
            ));
        }
        if worktree.record.path != slice.parent_root {
            return Err(format!(
                "slice `{slice_id}` belongs to {}, not {}",
                slice.parent_root.display(),
                worktree.record.path.display()
            ));
        }
        if worktree.record.files != Files::Kept
            || mounts::state(&worktree.record.path)? != State::Live
        {
            return Err(format!("{} is not mounted", worktree.record.path.display()));
        }

        commit_slice_if_needed(layerfs, &slice)?;
        let (parent_commit, _) = upkeep::checkpoint_worktree(layerfs, &mut worktree)?;
        let store = worktree.record.store.clone();
        let parent_branch = worktree.record.branch.clone();
        let new_branch = repo.new_branch(&store, "w")?;
        let message = format!("git-layerfs merge slice {slice_id}");

        match layerfs.merge_into(&store, &parent_branch, &slice.branch, &new_branch, &message) {
            Err(refusal) if refusal.kind == "Conflict" => {
                // LayerFS guarantees nothing changed on Conflict; clear the unused note.
                repo.in_use(&new_branch);
                return Ok(conflict_outcome(refusal.conflicts));
            }
            Err(refusal) => {
                let _ = repo.drop_branch(layerfs, &store, &new_branch);
                return Err(refusal.into());
            }
            Ok(merged) => {
                let is_unchanged = merged.unchanged
                    || (!parent_commit.is_empty() && merged.commit == parent_commit);
                if is_unchanged {
                    let _ = repo.drop_branch(layerfs, &store, &new_branch);
                    let commit = if merged.commit.is_empty() {
                        parent_commit
                    } else {
                        merged.commit
                    };
                    return Ok(SliceMergeOutcome {
                        merged: true,
                        commit: Some(commit),
                        conflicts: Vec::new(),
                        unchanged: true,
                    });
                }

                // Switch the live mount to `new_branch`. If the parent directory is busy, leave
                // the parent mount intact and discard `new_branch`.
                if let Err(refusal) = layerfs.unmount(&parent_branch) {
                    let _ = repo.drop_branch(layerfs, &store, &new_branch);
                    return Err(refusal.into());
                }

                let old_branch = std::mem::replace(&mut worktree.record.branch, new_branch.clone());
                repo.in_use(&new_branch);
                worktree.record.pinned.push(old_branch);
                while worktree.record.pinned.len() > MAX_PINNED {
                    let evicted = worktree.record.pinned.remove(0);
                    let _ = repo.drop_branch(layerfs, &store, &evicted);
                }
                worktree.save()?;

                mount_files(layerfs, &mut worktree)?;
                remove_pointer(&worktree)?;
                // Keep Git HEAD unchanged and align the index to HEAD without touching working
                // tree files so every merged slice edit appears cleanly in `git status`.
                let current_head = worktree
                    .on_git_dir()
                    .output(&["rev-parse", "--verify", "--quiet", "HEAD"])
                    .unwrap_or_default();
                if !current_head.is_empty() {
                    let reset = ["read-tree", "--reset", "HEAD"];
                    worktree
                        .on_git_dir()
                        .run(&[&PLAIN_INDEX[..], &reset].concat())?;
                }
                let _ = worktree.keep_index(&worktree.saved_index());
                write_pointer(&worktree)?;
                worktree.set(Files::Kept)?;

                return Ok(SliceMergeOutcome {
                    merged: true,
                    commit: Some(merged.commit),
                    conflicts: Vec::new(),
                    unchanged: false,
                });
            }
        }
    }

    if let Some(dir_ws) = directory::find_record(layerfs, parent_path, true)? {
        if dir_ws.home != home {
            return Err(format!(
                "{} belongs to another LayerFS home",
                dir_ws.path.display()
            ));
        }
        let group = Group::open_within(layerfs, &dir_ws.group, layerfs.wait)?;
        let mut ws = group
            .workspaces()?
            .into_iter()
            .find(|it| it.id == dir_ws.id)
            .ok_or_else(|| format!("{} is no longer registered", dir_ws.path.display()))?;
        if ws.path != slice.parent_root {
            return Err(format!(
                "slice `{slice_id}` belongs to {}, not {}",
                slice.parent_root.display(),
                ws.path.display()
            ));
        }
        if !ws.active || mounts::state(&ws.path)? != State::Live {
            return Err(format!("{} is not mounted", ws.path.display()));
        }

        commit_slice_if_needed(layerfs, &slice)?;
        let parent_commit = layerfs
            .commit_id(&ws.branch, "git-layerfs pre-merge")
            .map_err(String::from)?;
        let store = ws.store.clone();
        let parent_branch = ws.branch.clone();
        let new_branch = unique("dw");
        let message = format!("git-layerfs merge slice {slice_id}");

        match layerfs.merge_into(&store, &parent_branch, &slice.branch, &new_branch, &message) {
            Err(refusal) if refusal.kind == "Conflict" => {
                return Ok(conflict_outcome(refusal.conflicts));
            }
            Err(refusal) => {
                let _ = group.drop_branch(layerfs, &store, &new_branch);
                return Err(refusal.into());
            }
            Ok(merged) => {
                let is_unchanged = merged.unchanged
                    || (!parent_commit.is_empty() && merged.commit == parent_commit);
                if is_unchanged {
                    let _ = group.drop_branch(layerfs, &store, &new_branch);
                    let commit = if merged.commit.is_empty() {
                        parent_commit
                    } else {
                        merged.commit
                    };
                    return Ok(SliceMergeOutcome {
                        merged: true,
                        commit: Some(commit),
                        conflicts: Vec::new(),
                        unchanged: true,
                    });
                }

                if let Err(refusal) = layerfs.unmount(&parent_branch) {
                    let _ = group.drop_branch(layerfs, &store, &new_branch);
                    return Err(refusal.into());
                }

                let old_branch = std::mem::replace(&mut ws.branch, new_branch);
                ws.pinned.push(old_branch);
                while ws.pinned.len() > MAX_PINNED {
                    let evicted = ws.pinned.remove(0);
                    let _ = group.drop_branch(layerfs, &store, &evicted);
                }
                group.save_workspace(&ws)?;
                directory::mount_one(layerfs, &group, &mut ws)?;

                return Ok(SliceMergeOutcome {
                    merged: true,
                    commit: Some(merged.commit),
                    conflicts: Vec::new(),
                    unchanged: false,
                });
            }
        }
    }

    Err(format!(
        "{}: not a LayerFS workspace",
        parent_path.display()
    ))
}

fn commit_slice_if_needed(layerfs: &LayerFs, slice: &SliceRecord) -> Result<()> {
    match mounts::state(&slice.path)? {
        State::Live => {
            let (_, dirty) = layerfs.status_detail(&slice.branch)?;
            if dirty {
                layerfs
                    .commit_id(&slice.branch, "git-layerfs slice merge")
                    .map_err(String::from)?;
            }
            Ok(())
        }
        State::Unmounted => Ok(()),
        State::Dead => Err(format!(
            "slice `{}` at {} has a dead mount; remount it first",
            slice.id,
            slice.path.display()
        )),
        State::Foreign => Err(format!("{} is not a LayerFS mount", slice.path.display())),
    }
}

fn conflict_outcome(raw_conflicts: Vec<String>) -> SliceMergeOutcome {
    let mut conflicts = raw_conflicts
        .into_iter()
        .map(|p| p.strip_prefix('/').unwrap_or(&p).to_owned())
        .filter(|p| !p.is_empty() && p != ".git" && !p.starts_with(".git/"))
        .collect::<Vec<_>>();
    conflicts.sort();
    conflicts.dedup();
    SliceMergeOutcome {
        merged: false,
        commit: None,
        conflicts,
        unchanged: false,
    }
}

/// Unmount and delete the slice `slice_id`. Returns `Ok(false)` when no such slice exists.
pub fn remove(layerfs: &LayerFs, slice_id: &str) -> Result<bool> {
    validate_slice_id(slice_id)?;
    let (record, branch_err) = {
        let slices = SlicesLock::open_within(layerfs, layerfs.wait)?;
        let Some(record) = slices.load(slice_id)? else {
            return Ok(false);
        };
        if layerfs.home().as_deref() != Some(&record.home) {
            return Err(format!(
                "slice `{slice_id}` belongs to another LayerFS home"
            ));
        }
        let branch_err = teardown_slice_mount_and_branch(layerfs, &record)?;
        slices.delete(slice_id)?;
        (record, branch_err)
    };

    // Mark parent repo or directory group as having reclaimable waste after releasing `SlicesLock`.
    let mut deferred = false;
    if let Some(common) = &record.git_common {
        if let Ok(repo) = Repo::open_within(layerfs, common.clone(), SHORT_WAIT) {
            if branch_err.is_some() {
                let _ = repo.drop_branch(layerfs, &record.store, &record.branch);
                deferred = true;
            } else {
                repo.has_waste(true);
            }
        }
    } else if let Some(gid) = &record.dir_group
        && let Ok(group) = Group::open_within(layerfs, gid, SHORT_WAIT)
    {
        if branch_err.is_some() {
            let _ = group.drop_branch(layerfs, &record.store, &record.branch);
            deferred = true;
        } else {
            group.set_waste(true);
        }
    }

    if let Some(error) = branch_err
        && !deferred
    {
        return Err(error);
    }
    Ok(true)
}

/// Unmount and delete every slice belonging to `parent_root` while the caller holds the parent
/// repository or directory-group lock. Returns the number of slices removed.
pub(crate) fn remove_for_parent(layerfs: &LayerFs, parent_root: &Path) -> Result<usize> {
    let Some(home) = layerfs.home() else {
        return Ok(0);
    };
    if !slices_dir(layerfs).is_dir() {
        return Ok(0);
    }
    let slices = SlicesLock::open_within(layerfs, layerfs.wait)?;
    let matching = slices
        .all()?
        .into_iter()
        .filter(|rec| rec.home == home && rec.parent_root == parent_root)
        .collect::<Vec<_>>();
    let mut removed = 0_usize;
    for record in matching {
        let branch_err = teardown_slice_mount_and_branch(layerfs, &record)?;
        slices.delete(&record.id)?;
        if let Some(error) = branch_err {
            log::warn!(
                "slice `{}` branch `{}` could not be removed immediately: {error}",
                record.id,
                record.branch
            );
        }
        removed += 1;
    }
    Ok(removed)
}

/// Unmount a slice, delete its mount directory, and try to remove its LayerFS branch.
/// Returns `Ok(Some(err))` if unmounting and directory deletion succeeded but `remove_branch`
/// failed (so the caller can record deferred removal).
fn teardown_slice_mount_and_branch(
    layerfs: &LayerFs,
    record: &SliceRecord,
) -> Result<Option<String>> {
    let shown = record.path.display();
    match mounts::state(&record.path)? {
        State::Foreign => return Err(format!("{shown} is not a LayerFS mount")),
        State::Live => match layerfs.unmount(&record.branch) {
            Err(refusal)
                if refusal.kind == "NotFound"
                    && mounts::state(&record.path)? == State::Unmounted => {}
            done => done?,
        },
        State::Dead => mounts::detach_dead(&record.path)?,
        State::Unmounted => {
            if layerfs.knows(&record.store, &record.branch)? {
                let _ = layerfs.unmount(&record.branch);
            }
        }
    }
    if mounts::any_within(&record.path)? {
        return Err(format!("something is still mounted in {shown}"));
    }
    let _ = set_writable(&record.path, true);
    match fs::remove_dir_all(&record.path) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(format!("{shown}: {error}")),
    }
    match layerfs.remove_branch(&record.store, &record.branch) {
        Ok(()) => Ok(None),
        Err(error) => Ok(Some(error)),
    }
}

pub(crate) fn mount_all(layerfs: &LayerFs) -> Result<()> {
    let Some(home) = layerfs.home() else {
        return Ok(());
    };
    if !slices_dir(layerfs).is_dir() {
        return Ok(());
    }
    let slices = SlicesLock::open(layerfs)?;
    let mut failed = 0_usize;
    for record in slices.all()? {
        if !record.active || record.home != home {
            continue;
        }
        if let Err(error) = mount_one(layerfs, &record) {
            log::warn!("{}: {error}", record.path.display());
            failed += 1;
        }
    }
    match failed {
        0 => Ok(()),
        n => Err(format!("{n} slices could not be mounted")),
    }
}

pub(crate) fn mount_one(layerfs: &LayerFs, record: &SliceRecord) -> Result<()> {
    match mounts::state(&record.path)? {
        State::Live => return Ok(()),
        State::Foreign => {
            return Err(format!(
                "something else is mounted at {}",
                record.path.display()
            ));
        }
        State::Dead => mounts::detach_dead(&record.path)?,
        State::Unmounted => {
            if layerfs.knows(&record.store, &record.branch)? {
                let _ = layerfs.commit(&record.branch, "saved after detach");
                let _ = layerfs.unmount(&record.branch);
            }
        }
    }
    fs::create_dir_all(&record.path)
        .map_err(|error| format!("{}: {error}", record.path.display()))?;
    let mut entries = fs::read_dir(&record.path)
        .map_err(|error| format!("{}: {error}", record.path.display()))?;
    if entries.next().is_some() {
        return Err(format!(
            "{} has files written while unmounted",
            record.path.display()
        ));
    }
    set_writable(&record.path, true)?;
    layerfs.mount_plain(&record.store, &record.branch, &record.path)?;
    strip_dot_git(&record.path)?;
    Ok(())
}

pub(crate) fn protect_unmounted(layerfs: &LayerFs) -> Result<()> {
    let Some(home) = layerfs.home() else {
        return Ok(());
    };
    if !slices_dir(layerfs).is_dir() {
        return Ok(());
    }
    let Ok(slices) = SlicesLock::open_within(layerfs, SHORT_WAIT) else {
        return Ok(());
    };
    for record in slices.all()? {
        if record.active
            && record.home == home
            && !mounts::any_within(&record.path)?
            && fs::read_dir(&record.path).is_ok_and(|mut entries| entries.next().is_none())
        {
            let _ = set_writable(&record.path, false);
        }
    }
    Ok(())
}

/// Checkpoint active mounted slices and remount any slice whose daemon has exited.
/// Never promotes warm build-cache bases from slices.
pub(crate) fn maintain(layerfs: &LayerFs) -> Result<()> {
    let Some(home) = layerfs.home() else {
        return Ok(());
    };
    if !slices_dir(layerfs).is_dir() {
        return Ok(());
    }
    let Ok(slices) = SlicesLock::open_within(layerfs, SHORT_WAIT) else {
        return Ok(());
    };
    let mut failed = 0_usize;
    for record in slices.all()? {
        if !record.active || record.home != home {
            continue;
        }
        match mounts::state(&record.path) {
            Ok(State::Live) => match layerfs.status_detail(&record.branch) {
                Ok((_, true)) => {
                    if let Err(refusal) = layerfs.commit(&record.branch, "git-layerfs maintain") {
                        log::warn!("{}: {}", record.path.display(), String::from(refusal));
                        failed += 1;
                    }
                }
                Ok((_, false)) => {}
                Err(error) => {
                    log::warn!("{}: {error}", record.path.display());
                    failed += 1;
                }
            },
            Ok(_) => {
                if let Err(error) = mount_one(layerfs, &record) {
                    log::warn!("{}: {error}", record.path.display());
                    failed += 1;
                }
            }
            Err(error) => {
                log::warn!("{}: {error}", record.path.display());
                failed += 1;
            }
        }
    }
    match failed {
        0 => Ok(()),
        n => Err(format!("{n} slices failed upkeep")),
    }
}

/// Count currently mounted active slices grouped by Store name.
pub(crate) fn count_mounted_by_store(layerfs: &LayerFs) -> Result<BTreeMap<String, usize>> {
    let mut counts = BTreeMap::new();
    let Some(home) = layerfs.home() else {
        return Ok(counts);
    };
    for record in load_all_in(&slices_dir(layerfs))? {
        if record.active
            && record.home == home
            && matches!(mounts::state(&record.path), Ok(State::Live))
        {
            *counts
                .entry(store_of(&record.store).to_owned())
                .or_insert(0) += 1;
        }
    }
    Ok(counts)
}

/// Temporarily checkpoint and unmount idle active slices backed by `store` during Store
/// compaction, returning how many slices were busy and could not be unmounted.
pub(crate) fn collect_for_store(
    layerfs: &LayerFs,
    store: &str,
    unmounted: &mut Vec<SliceRecord>,
) -> Result<usize> {
    let Some(home) = layerfs.home() else {
        return Ok(0);
    };
    if !slices_dir(layerfs).is_dir() {
        return Ok(0);
    }
    let slices = SlicesLock::open_within(layerfs, layerfs.wait)?;
    let mut busy = 0_usize;
    for record in slices.all()? {
        if !record.active || record.home != home || store_of(&record.store) != store {
            continue;
        }
        match mounts::state(&record.path)? {
            State::Live => {
                let unmounted_ok = match layerfs.status_changes(&record.branch) {
                    Ok(status) if !status.partial && status.changes.is_empty() => {
                        layerfs.unmount_clean(&record.branch).is_ok()
                    }
                    Ok(status)
                        if !status.partial
                            && status
                                .changes
                                .iter()
                                .all(|(p, _)| p == "/.git" || p.starts_with("/.git/")) =>
                    {
                        // Only the stripped `.git` pointer differs from the base commit; discard
                        // it instead of creating a `.git`-only commit that would break `unchanged`.
                        layerfs.unmount(&record.branch).is_ok()
                    }
                    Ok(_) => {
                        layerfs
                            .commit(&record.branch, "git-layerfs compact")
                            .is_ok()
                            && layerfs.unmount_clean(&record.branch).is_ok()
                    }
                    Err(_) => false,
                };
                if !unmounted_ok {
                    busy += 1;
                    continue;
                }
                unmounted.push(record);
            }
            State::Unmounted => {}
            State::Dead | State::Foreign => {
                busy += 1;
            }
        }
    }
    Ok(busy)
}

fn strip_dot_git(root: &Path) -> Result<()> {
    let dot_git = root.join(".git");
    let meta = match fs::symlink_metadata(&dot_git) {
        Ok(meta) => meta,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("{}: {error}", dot_git.display())),
    };
    let res = if meta.file_type().is_dir() {
        fs::remove_dir_all(&dot_git)
    } else {
        fs::remove_file(&dot_git)
    };
    res.map_err(|error| format!("{}: {error}", dot_git.display()))
}

fn set_writable(folder: &Path, writable: bool) -> Result<()> {
    let set = || {
        let mode = fs::metadata(folder)?.permissions().mode() & 0o777;
        let mode = if writable {
            mode | 0o200
        } else {
            mode & !0o222
        };
        fs::set_permissions(folder, fs::Permissions::from_mode(mode))
    };
    set().map_err(|error| format!("{}: {error}", folder.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_slice_ids() {
        assert!(validate_slice_id("agent-1_a").is_ok());
        assert!(validate_slice_id("s").is_ok());
        assert!(validate_slice_id(&"a".repeat(64)).is_ok());

        assert!(validate_slice_id("").is_err());
        assert!(validate_slice_id(&"a".repeat(65)).is_err());
        assert!(validate_slice_id("-bad").is_err());
        assert!(validate_slice_id(".bad").is_err());
        assert!(validate_slice_id("a.b").is_err());
        assert!(validate_slice_id("a/b").is_err());
        assert!(validate_slice_id("a b").is_err());
    }
}
