//! LayerFS-backed isolated workspaces for non-Git directories, with conflict-checked write-back.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::ErrorKind;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::diff;
use crate::layerfs::{self, LayerFs, SHORT_WAIT, store_of, unique};
use crate::mounts::{self, State};
use crate::repo::{in_resolved_parent, load, meanings, names, save};
use crate::{ApplyOutcome, Checkpoint, DirectoryInfo, FileChange, Result};

/// Maximum historical branches kept pinned per directory workspace for rewind / fork-at-commit.
const MAX_PINNED: usize = 64;

#[derive(Clone, Debug, Serialize, Deserialize)]
struct SourceRecord {
    source: PathBuf,
    home: String,
    store: String,
    base_branch: String,
    base_commit: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct DirWorkspaceRecord {
    pub id: String,
    pub group: String,
    pub source: PathBuf,
    pub home: String,
    pub root: PathBuf,
    pub store: String,
    pub branch: String,
    pub base_commit: String,
    pub path: PathBuf,
    pub device: Option<String>,
    pub active: bool,
    #[serde(default)]
    pub pinned: Vec<String>,
}

pub(crate) struct Group {
    pub folder: PathBuf,
    _lock: File,
}

impl Group {
    pub fn open(layerfs: &LayerFs, id: &str) -> Result<Self> {
        Self::with(layerfs, id, layerfs::lock)
    }

    pub fn open_within(layerfs: &LayerFs, id: &str, limit: Duration) -> Result<Self> {
        Self::with(layerfs, id, |path| layerfs::lock_within(path, limit))
    }

    fn with(
        layerfs: &LayerFs,
        id: &str,
        lock_fn: impl FnOnce(&Path) -> Result<File>,
    ) -> Result<Self> {
        let folder = groups_root(layerfs).join(id);
        let make = |dir: &Path| {
            fs::create_dir_all(dir).map_err(|error| format!("{}: {error}", dir.display()))
        };
        make(&folder.join("workspaces"))?;
        make(&folder.join("removed"))?;
        let lock = lock_fn(&folder.join("lock"))?;
        Ok(Self {
            folder,
            _lock: lock,
        })
    }

    fn source_record(&self) -> Result<Option<SourceRecord>> {
        load(&self.folder.join("source.json"))
    }

    pub(crate) fn source_base_branch(&self) -> Result<Option<String>> {
        Ok(self.source_record()?.map(|rec| rec.base_branch))
    }

    fn save_source(&self, record: &SourceRecord) -> Result<()> {
        save(&self.folder.join("source.json"), record)
    }

    pub fn workspaces(&self) -> Result<Vec<DirWorkspaceRecord>> {
        let dir = self.folder.join("workspaces");
        let mut out = Vec::new();
        for name in names(&dir)? {
            if !Path::new(&name)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
            {
                continue;
            }
            if let Some(record) = load::<DirWorkspaceRecord>(&dir.join(name))? {
                out.push(record);
            }
        }
        Ok(out)
    }

    pub fn save_workspace(&self, record: &DirWorkspaceRecord) -> Result<()> {
        save(
            &self
                .folder
                .join("workspaces")
                .join(format!("{}.json", record.id)),
            record,
        )
    }

    fn delete_workspace(&self, id: &str) -> Result<()> {
        let path = self.folder.join("workspaces").join(format!("{id}.json"));
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
            Err(error) => Err(format!("{}: {error}", path.display())),
        }
    }

    pub fn drop_branch(&self, layerfs: &LayerFs, store: &str, branch: &str) -> Result<()> {
        let note = self.folder.join("removed").join(branch);
        layerfs::write(&note, store.as_bytes())?;
        if layerfs.remove_branch(store, branch).is_ok() {
            let _ = fs::remove_file(&note);
            self.set_waste(true);
        }
        Ok(())
    }

    pub fn set_waste(&self, has: bool) {
        let marker = self.folder.join("needs-compact");
        let _ = if has {
            fs::write(marker, "")
        } else {
            fs::remove_file(marker)
        };
    }

    pub fn wants_compact(&self) -> Result<bool> {
        Ok(self.folder.join("needs-compact").is_file()
            && names(&self.folder.join("removed"))?.is_empty())
    }

    pub fn retry_removals(&self, layerfs: &LayerFs) -> Result<()> {
        let mut used = Vec::new();
        if let Some(source) = self.source_record()? {
            used.push(source.base_branch);
        }
        for ws in self.workspaces()? {
            used.push(ws.branch);
            used.extend(ws.pinned);
        }
        for name in names(&self.folder.join("removed"))? {
            let note = self.folder.join("removed").join(&name);
            if used.contains(&name) {
                let _ = fs::remove_file(&note);
                continue;
            }
            let store = fs::read_to_string(&note)
                .map_err(|error| format!("{}: {error}", note.display()))?;
            if let Ok(true) = layerfs.knows(&store, &name) {
                let _ = layerfs.unmount(&name);
            }
            if layerfs.remove_branch(&store, &name).is_ok() {
                let _ = fs::remove_file(&note);
                self.set_waste(true);
            }
        }
        Ok(())
    }
}

fn groups_root(layerfs: &LayerFs) -> PathBuf {
    layerfs.root().join("directories")
}

/// Stable directory-group key derived from canonical `source` path using 128-bit FNV-1a.
fn group_id_for(source: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let bytes = source.as_os_str().as_bytes();
    let hash = bytes
        .iter()
        .fold(0x6c62_272e_07bb_0142_62b8_2175_6295_c58d_u128, |acc, &b| {
            (acc ^ u128::from(b)).wrapping_mul(0x0000_0000_0100_0000_0000_0000_0000_013b)
        });
    format!("d-{hash:032x}")
}

pub(crate) fn group_ids(layerfs: &LayerFs) -> Result<Vec<String>> {
    let root = groups_root(layerfs);
    if !root.is_dir() {
        return Ok(Vec::new());
    }
    Ok(names(&root)?
        .into_iter()
        .filter(|name| name.starts_with("d-"))
        .collect())
}

/// Whether any directory workspace was ever added in this LayerFS home.
pub(crate) fn is_used(layerfs: &LayerFs) -> bool {
    group_ids(layerfs).is_ok_and(|ids| !ids.is_empty())
}

/// Create and mount an isolated LayerFS directory workspace at `target` from `source`.
pub(crate) fn add(layerfs: &LayerFs, source: &Path, target: &Path) -> Result<DirectoryInfo> {
    let source = source
        .canonicalize()
        .map_err(|error| format!("{}: {error}", source.display()))?;
    if !source.is_dir() {
        return Err(format!("{}: not a directory", source.display()));
    }
    let target_resolved = in_resolved_parent(target)
        .ok_or_else(|| format!("{}: not a usable target path", target.display()))?;
    if target_resolved.starts_with(&source) || source.starts_with(&target_resolved) {
        return Err(format!(
            "target {} and source {} cannot contain one another",
            target_resolved.display(),
            source.display()
        ));
    }
    if target_resolved.exists() {
        let mut entries = fs::read_dir(&target_resolved)
            .map_err(|error| format!("{}: {error}", target_resolved.display()))?;
        if entries.next().is_some() {
            return Err(format!(
                "{}: destination already exists and is not empty",
                target_resolved.display()
            ));
        }
    }

    let home = layerfs.prepare_plain()?;
    let gid = group_id_for(&source);
    let group = Group::open(layerfs, &gid)?;

    let source_rec = match group.source_record()? {
        Some(existing) if existing.home == home && existing.source == source => {
            refresh_source_base(layerfs, &group, existing)?
        }
        _ => {
            let store_name = unique("d");
            let (store, base_commit) = layerfs.create_store_from(&store_name, &source)?;
            let base_branch = unique("dbase");
            layerfs.fork_at(&store, &base_branch, &["main"], &base_commit)?;
            let rec = SourceRecord {
                source: source.clone(),
                home: home.clone(),
                store,
                base_branch,
                base_commit,
            };
            group.save_source(&rec)?;
            rec
        }
    };

    let branch = unique("dw");
    layerfs.fork_at(
        &source_rec.store,
        &branch,
        &[source_rec.base_branch.as_str()],
        &source_rec.base_commit,
    )?;
    fs::create_dir_all(&target_resolved)
        .map_err(|error| format!("{}: {error}", target_resolved.display()))?;
    set_writable(&target_resolved, true)?;
    if let Err(error) = layerfs.mount_plain(&source_rec.store, &branch, &target_resolved) {
        let _ = group.drop_branch(layerfs, &source_rec.store, &branch);
        let _ = fs::remove_dir(&target_resolved);
        return Err(error);
    }

    let canonical_target = target_resolved
        .canonicalize()
        .unwrap_or_else(|_| target_resolved.clone());
    let record = DirWorkspaceRecord {
        id: unique("dws"),
        group: gid,
        source: source.clone(),
        home,
        root: layerfs.root(),
        store: source_rec.store.clone(),
        branch,
        base_commit: source_rec.base_commit.clone(),
        path: canonical_target.clone(),
        device: mounts::device(&canonical_target)?,
        active: true,
        pinned: Vec::new(),
    };
    group.save_workspace(&record)?;

    Ok(DirectoryInfo {
        source,
        path: canonical_target,
        store: source_rec.store,
        base_commit: source_rec.base_commit,
    })
}

/// Sync `source` onto a temporary staging mount forked from `existing.base_branch` so unchanged
/// files deduplicate in the existing Store while any new edits in `source` are captured.
fn refresh_source_base(
    layerfs: &LayerFs,
    group: &Group,
    mut existing: SourceRecord,
) -> Result<SourceRecord> {
    let staging_branch = unique("dsync");
    layerfs.fork_at(
        &existing.store,
        &staging_branch,
        &[existing.base_branch.as_str()],
        &existing.base_commit,
    )?;
    let staging_dir = group.folder.join(&staging_branch);
    fs::create_dir_all(&staging_dir)
        .map_err(|error| format!("{}: {error}", staging_dir.display()))?;
    let synced = (|| -> Result<String> {
        layerfs.mount_plain(&existing.store, &staging_branch, &staging_dir)?;
        let res = mirror_tree(&existing.source, &staging_dir).and_then(|()| {
            layerfs
                .commit_id(&staging_branch, "git-layerfs directory sync")
                .map_err(String::from)
        });
        let _ = layerfs.unmount(&staging_branch);
        res
    })();
    let _ = fs::remove_dir(&staging_dir);

    match synced {
        Ok(commit) if !commit.is_empty() && commit != existing.base_commit => {
            let old_branch = std::mem::replace(&mut existing.base_branch, staging_branch);
            existing.base_commit = commit;
            group.save_source(&existing)?;
            let _ = group.drop_branch(layerfs, &existing.store, &old_branch);
            Ok(existing)
        }
        Ok(_) => {
            let _ = group.drop_branch(layerfs, &existing.store, &staging_branch);
            Ok(existing)
        }
        Err(error) => {
            let _ = group.drop_branch(layerfs, &existing.store, &staging_branch);
            Err(error)
        }
    }
}

/// Locate the directory workspace record matching `path` exactly or containing `path` when
/// `allow_subpath` is true, without acquiring group locks.
pub(crate) fn find_record(
    layerfs: &LayerFs,
    path: &Path,
    allow_subpath: bool,
) -> Result<Option<DirWorkspaceRecord>> {
    let candidates = meanings(path).collect::<Vec<_>>();
    if candidates.is_empty() {
        return Ok(None);
    }
    for gid in group_ids(layerfs)? {
        let dir = groups_root(layerfs).join(&gid).join("workspaces");
        for name in names(&dir)? {
            if !Path::new(&name)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
            {
                continue;
            }
            let Some(record) = load::<DirWorkspaceRecord>(&dir.join(name))? else {
                continue;
            };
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
    }
    Ok(None)
}

pub(crate) fn info_at(layerfs: &LayerFs, path: &Path) -> Result<Option<DirectoryInfo>> {
    Ok(find_record(layerfs, path, true)?.map(|rec| DirectoryInfo {
        source: rec.source,
        path: rec.path,
        store: rec.store,
        base_commit: rec.base_commit,
    }))
}

pub(crate) fn has(layerfs: &LayerFs, path: &Path) -> Result<bool> {
    Ok(find_record(layerfs, path, false)?.is_some())
}

/// Unmount and delete the directory workspace at `path`. Returns `Ok(false)` if not ours.
pub(crate) fn remove(layerfs: &LayerFs, path: &Path) -> Result<bool> {
    let Some(found) = find_record(layerfs, path, false)? else {
        return Ok(false);
    };
    let group = Group::open_within(layerfs, &found.group, layerfs.wait)?;
    let Some(record) = group.workspaces()?.into_iter().find(|ws| ws.id == found.id) else {
        return Ok(false);
    };
    let removed_slices = crate::slice::remove_for_parent(layerfs, &record.path)?;
    if removed_slices > 0 {
        group.set_waste(true);
    }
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
    set_writable(&record.path, true).ok();
    match fs::remove_dir_all(&record.path) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(format!("{shown}: {error}")),
    }
    if layerfs.home().as_deref() == Some(&record.home) {
        group.drop_branch(layerfs, &record.store, &record.branch)?;
        for pinned in &record.pinned {
            group.drop_branch(layerfs, &record.store, pinned)?;
        }
    }
    group.delete_workspace(&record.id)?;
    Ok(true)
}

pub(crate) fn mount_all(layerfs: &LayerFs) -> Result<()> {
    let mut failed = 0_usize;
    for gid in group_ids(layerfs)? {
        let Ok(group) = Group::open(layerfs, &gid) else {
            failed += 1;
            continue;
        };
        for mut ws in group.workspaces().unwrap_or_default() {
            if !ws.active || layerfs.home().as_deref() != Some(&ws.home) {
                continue;
            }
            if let Err(error) = mount_one(layerfs, &group, &mut ws) {
                log::warn!("{}: {error}", ws.path.display());
                failed += 1;
            }
        }
    }
    match failed {
        0 => Ok(()),
        n => Err(format!("{n} directory workspaces could not be mounted")),
    }
}

pub(crate) fn mount_one(
    layerfs: &LayerFs,
    group: &Group,
    ws: &mut DirWorkspaceRecord,
) -> Result<()> {
    match mounts::state(&ws.path)? {
        State::Live => return Ok(()),
        State::Foreign => {
            return Err(format!(
                "something else is mounted at {}",
                ws.path.display()
            ));
        }
        State::Dead => mounts::detach_dead(&ws.path)?,
        State::Unmounted => {
            if layerfs.knows(&ws.store, &ws.branch)? {
                let _ = layerfs.commit(&ws.branch, "saved after detach");
                let _ = layerfs.unmount(&ws.branch);
            }
        }
    }
    fs::create_dir_all(&ws.path).map_err(|error| format!("{}: {error}", ws.path.display()))?;
    let mut entries =
        fs::read_dir(&ws.path).map_err(|error| format!("{}: {error}", ws.path.display()))?;
    if entries.next().is_some() {
        return Err(format!(
            "{} has files written while unmounted",
            ws.path.display()
        ));
    }
    set_writable(&ws.path, true)?;
    layerfs.mount_plain(&ws.store, &ws.branch, &ws.path)?;
    ws.device = mounts::device(&ws.path)?;
    ws.root = layerfs.root();
    group.save_workspace(ws)
}

pub(crate) fn protect_unmounted(layerfs: &LayerFs) -> Result<()> {
    for gid in group_ids(layerfs)? {
        let Ok(group) = Group::open_within(layerfs, &gid, SHORT_WAIT) else {
            continue;
        };
        for ws in group.workspaces().unwrap_or_default() {
            if ws.active
                && layerfs.home().as_deref() == Some(&ws.home)
                && !mounts::any_within(&ws.path)?
                && fs::read_dir(&ws.path).is_ok_and(|mut entries| entries.next().is_none())
            {
                let _ = set_writable(&ws.path, false);
            }
        }
    }
    Ok(())
}

pub(crate) fn maintain(layerfs: &LayerFs) -> Result<()> {
    let mut failed = 0_usize;
    for gid in group_ids(layerfs)? {
        let Ok(group) = Group::open_within(layerfs, &gid, SHORT_WAIT) else {
            continue;
        };
        let mut mounted = false;
        for mut ws in group.workspaces().unwrap_or_default() {
            if !ws.active || layerfs.home().as_deref() != Some(&ws.home) {
                continue;
            }
            match mounts::state(&ws.path) {
                Ok(State::Live) => {
                    mounted = true;
                    if let Err(refusal) = layerfs.commit(&ws.branch, "git-layerfs maintain") {
                        log::warn!("{}: {}", ws.path.display(), String::from(refusal));
                        failed += 1;
                    }
                }
                Ok(_) => {
                    if let Err(error) = mount_one(layerfs, &group, &mut ws) {
                        log::warn!("{}: {error}", ws.path.display());
                        failed += 1;
                    } else {
                        mounted = true;
                    }
                }
                Err(error) => {
                    mounted = true;
                    log::warn!("{}: {error}", ws.path.display());
                    failed += 1;
                }
            }
        }
        let _ = group.retry_removals(layerfs);
        if !mounted
            && group.wants_compact().unwrap_or(false)
            && let Ok(Some(source)) = group.source_record()
            && layerfs.compact_now(store_of(&source.store)).is_ok()
        {
            group.set_waste(false);
        }
    }
    match failed {
        0 => Ok(()),
        n => Err(format!("{n} directory workspaces failed upkeep")),
    }
}

pub(crate) fn checkpoint(layerfs: &LayerFs, record: &DirWorkspaceRecord) -> Result<Checkpoint> {
    let group = Group::open(layerfs, &record.group)?;
    let ws = group
        .workspaces()?
        .into_iter()
        .find(|it| it.id == record.id)
        .ok_or_else(|| format!("{} is no longer registered", record.path.display()))?;
    if mounts::state(&ws.path)? != State::Live {
        return Err(format!("{} is not mounted", ws.path.display()));
    }
    let commit = layerfs
        .commit_id(&ws.branch, "git-layerfs checkpoint")
        .map_err(String::from)?;
    Ok(Checkpoint {
        root: ws.path,
        commit,
    })
}

pub(crate) fn diff_commits(
    layerfs: &LayerFs,
    record: &DirWorkspaceRecord,
    from_commit: &str,
    to_commit: &str,
    patch_budget: usize,
) -> Result<Vec<FileChange>> {
    let items = layerfs.commit_diff_items(&record.store, from_commit, to_commit)?;
    diff::build_changes(&items, None, patch_budget)
}

pub(crate) fn rewind(
    layerfs: &LayerFs,
    record: &DirWorkspaceRecord,
    commit: &str,
) -> Result<Checkpoint> {
    let group = Group::open_within(layerfs, &record.group, layerfs.wait)?;
    let mut ws = group
        .workspaces()?
        .into_iter()
        .find(|it| it.id == record.id)
        .ok_or_else(|| format!("{} is no longer registered", record.path.display()))?;
    if mounts::state(&ws.path)? != State::Live {
        return Err(format!("{} is not mounted", ws.path.display()));
    }
    let _ = layerfs.commit_id(&ws.branch, "git-layerfs pre-rewind");

    let new_branch = unique("dw");
    let mut lineage = vec![ws.branch.as_str()];
    lineage.extend(ws.pinned.iter().rev().map(String::as_str));
    let resolved = layerfs.fork_at(&ws.store, &new_branch, &lineage, commit)?;
    if let Err(refusal) = layerfs.unmount(&ws.branch) {
        let _ = group.drop_branch(layerfs, &ws.store, &new_branch);
        return Err(refusal.into());
    }
    let old_branch = std::mem::replace(&mut ws.branch, new_branch);
    ws.pinned.push(old_branch);
    while ws.pinned.len() > MAX_PINNED {
        let evicted = ws.pinned.remove(0);
        let _ = group.drop_branch(layerfs, &ws.store, &evicted);
    }
    group.save_workspace(&ws)?;
    mount_one(layerfs, &group, &mut ws)?;
    Ok(Checkpoint {
        root: ws.path,
        commit: resolved,
    })
}

pub(crate) fn fork_at(
    layerfs: &LayerFs,
    record: &DirWorkspaceRecord,
    target: &Path,
    commit: &str,
) -> Result<()> {
    let target_resolved = in_resolved_parent(target)
        .ok_or_else(|| format!("{}: not a usable target path", target.display()))?;
    if target_resolved.exists()
        && fs::read_dir(&target_resolved)
            .map_err(|error| format!("{}: {error}", target_resolved.display()))?
            .next()
            .is_some()
    {
        return Err(format!(
            "{}: destination already exists and is not empty",
            target_resolved.display()
        ));
    }
    let group = Group::open_within(layerfs, &record.group, layerfs.wait)?;
    let branch = unique("dw");
    let mut lineage = vec![record.branch.as_str()];
    lineage.extend(record.pinned.iter().rev().map(String::as_str));
    if let Ok(Some(src_rec)) = group.source_record() {
        let mut owned_lineage: Vec<String> = lineage.into_iter().map(str::to_owned).collect();
        owned_lineage.push(src_rec.base_branch);
        let refs: Vec<&str> = owned_lineage.iter().map(String::as_str).collect();
        layerfs.fork_at(&record.store, &branch, &refs, commit)?;
    } else {
        layerfs.fork_at(&record.store, &branch, &lineage, commit)?;
    }
    fs::create_dir_all(&target_resolved)
        .map_err(|error| format!("{}: {error}", target_resolved.display()))?;
    set_writable(&target_resolved, true)?;
    if let Err(error) = layerfs.mount_plain(&record.store, &branch, &target_resolved) {
        let _ = group.drop_branch(layerfs, &record.store, &branch);
        let _ = fs::remove_dir(&target_resolved);
        return Err(error);
    }
    let canonical_target = target_resolved.canonicalize().unwrap_or(target_resolved);
    let forked = DirWorkspaceRecord {
        id: unique("dws"),
        group: record.group.clone(),
        source: record.source.clone(),
        home: record.home.clone(),
        root: layerfs.root(),
        store: record.store.clone(),
        branch,
        base_commit: record.base_commit.clone(),
        path: canonical_target.clone(),
        device: mounts::device(&canonical_target)?,
        active: true,
        pinned: Vec::new(),
    };
    group.save_workspace(&forked)
}

/// Apply changes from the isolated directory workspace back to its `source` directory, checking
/// that touched paths in `source` have not diverged from `base_commit` unless `force` is set.
pub(crate) fn apply(
    layerfs: &LayerFs,
    record: &DirWorkspaceRecord,
    force: bool,
) -> Result<ApplyOutcome> {
    let group = Group::open_within(layerfs, &record.group, layerfs.wait)?;
    let mut ws = group
        .workspaces()?
        .into_iter()
        .find(|it| it.id == record.id)
        .ok_or_else(|| format!("{} is no longer registered", record.path.display()))?;
    if mounts::state(&ws.path)? != State::Live {
        return Err(format!("{} is not mounted", ws.path.display()));
    }
    let ws_commit = layerfs
        .commit_id(&ws.branch, "git-layerfs apply")
        .map_err(String::from)?;
    if ws_commit == ws.base_commit {
        return Ok(ApplyOutcome {
            written: 0,
            deleted: 0,
            conflicts: Vec::new(),
        });
    }

    let items = layerfs.commit_diff_items(&ws.store, &ws.base_commit, &ws_commit)?;
    let mut touched: Vec<(String, String)> = Vec::new();
    for item in &items {
        let Some(raw_path) = item["path"].as_str() else {
            continue;
        };
        if item["type"].as_str() == Some("dir") {
            continue;
        }
        let Some(change) = item["change"].as_str() else {
            continue;
        };
        if change == "mtime" {
            continue;
        }
        if change == "modified"
            && item["content"].as_bool() == Some(false)
            && item["identity"].as_bool() == Some(false)
            && item["metadata_fields"]
                .as_array()
                .is_some_and(|fields| fields.iter().all(|f| f.as_str() == Some("mtime")))
        {
            continue;
        }
        let rel = raw_path.strip_prefix('/').unwrap_or(raw_path);
        if !rel.is_empty() {
            touched.push((rel.to_owned(), change.to_owned()));
        }
    }

    if touched.is_empty() {
        ws.base_commit = ws_commit;
        group.save_workspace(&ws)?;
        return Ok(ApplyOutcome {
            written: 0,
            deleted: 0,
            conflicts: Vec::new(),
        });
    }

    if !force {
        let base_export = tempfile::Builder::new()
            .prefix("base-export-")
            .tempdir_in(&group.folder)
            .map_err(|error| error.to_string())?;
        let base_root = base_export.path().join("tree");
        let mut lineage = vec![ws.branch.as_str()];
        lineage.extend(ws.pinned.iter().rev().map(String::as_str));
        layerfs.export_at(&ws.store, &lineage, &ws.base_commit, None, &base_root)?;

        let mut conflicts = BTreeSet::new();
        for (rel, _) in &touched {
            let src_entry = entry_state(&ws.source.join(rel))?;
            let base_entry = entry_state(&base_root.join(rel))?;
            let ws_entry = entry_state(&ws.path.join(rel))?;
            // A directory that gives way to a file takes with it what `source` gained in it.
            let loses_files = src_entry == EntryState::Directory
                && ws_entry != EntryState::Directory
                && has_changes_since(&ws.source.join(rel), &base_root.join(rel))?;
            if (src_entry != base_entry && src_entry != ws_entry)
                || loses_files
                || has_parent_file_collision(&ws.source, Path::new(rel))
            {
                conflicts.insert(rel.clone());
            }
        }
        if !conflicts.is_empty() {
            return Ok(ApplyOutcome {
                written: 0,
                deleted: 0,
                conflicts: conflicts.into_iter().collect(),
            });
        }
    }

    let (mut written, mut deleted) = (0_usize, 0_usize);
    // Delete removed entries first so file-to-directory or directory-to-file replacements succeed.
    for (rel, change) in &touched {
        if change == "removed" {
            let dst = ws.source.join(rel);
            // Below a file or symbolic link, there is nothing of `source` to remove.
            if !has_parent_file_collision(&ws.source, Path::new(rel)) && remove_entry(&dst)? {
                deleted += 1;
                prune_empty_parents(&ws.source, dst.parent());
            }
        }
    }
    for (rel, change) in &touched {
        if change != "removed" {
            let src = ws.path.join(rel);
            let dst = ws.source.join(rel);
            clear_parent_file_collision(&ws.source, Path::new(rel))?;
            copy_entry_atomic(&src, &dst)?;
            written += 1;
        }
    }

    ws.base_commit = ws_commit;
    group.save_workspace(&ws)?;
    Ok(ApplyOutcome {
        written,
        deleted,
        conflicts: Vec::new(),
    })
}

#[derive(PartialEq, Eq)]
enum EntryState {
    Missing,
    Directory,
    Symlink(PathBuf),
    File { mode: u32, bytes: Vec<u8> },
}

fn entry_state(path: &Path) -> Result<EntryState> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(EntryState::Missing);
        }
        Err(error) => return Err(format!("{}: {error}", path.display())),
    };
    let kind = meta.file_type();
    if kind.is_dir() {
        Ok(EntryState::Directory)
    } else if kind.is_symlink() {
        let target = fs::read_link(path).map_err(|error| format!("{}: {error}", path.display()))?;
        Ok(EntryState::Symlink(target))
    } else {
        let bytes = fs::read(path).map_err(|error| format!("{}: {error}", path.display()))?;
        let mode = meta.permissions().mode() & 0o111;
        Ok(EntryState::File { mode, bytes })
    }
}

fn has_parent_file_collision(source_root: &Path, rel: &Path) -> bool {
    let mut cur = source_root.to_path_buf();
    if let Some(parent) = rel.parent() {
        for comp in parent.components() {
            cur.push(comp);
            if let Ok(meta) = fs::symlink_metadata(&cur)
                && !meta.file_type().is_dir()
            {
                return true;
            }
        }
    }
    false
}

/// Remove the file or symbolic link among the parents of `rel`, so that what is written there
/// stays inside `source_root`.
fn clear_parent_file_collision(source_root: &Path, rel: &Path) -> Result<()> {
    let mut cur = source_root.to_path_buf();
    for comp in rel.parent().into_iter().flat_map(Path::components) {
        cur.push(comp);
        match fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_dir() => {}
            Ok(_) => return remove_entry(&cur).map(|_| ()),
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(format!("{}: {error}", cur.display())),
        }
    }
    Ok(())
}

/// Whether the directory `current` holds an entry that `base` lacks or has in another state.
fn has_changes_since(current: &Path, base: &Path) -> Result<bool> {
    let entries =
        fs::read_dir(current).map_err(|error| format!("{}: {error}", current.display()))?;
    for entry in entries {
        let entry = entry
            .map_err(|error| format!("{}: {error}", current.display()))?
            .path();
        let before = base.join(entry.file_name().unwrap_or_default());
        let state = entry_state(&entry)?;
        if state != entry_state(&before)?
            || (state == EntryState::Directory && has_changes_since(&entry, &before)?)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn copy_entry_atomic(src: &Path, dst: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(src).map_err(|error| format!("{}: {error}", src.display()))?;
    if let Some(parent) = dst.parent() {
        if let Ok(existing_parent) = fs::symlink_metadata(parent)
            && !existing_parent.file_type().is_dir()
        {
            remove_entry(parent)?;
        }
        fs::create_dir_all(parent).map_err(|error| format!("{}: {error}", parent.display()))?;
    }
    if let Ok(existing) = fs::symlink_metadata(dst)
        && existing.file_type().is_dir()
    {
        fs::remove_dir_all(dst).map_err(|error| format!("{}: {error}", dst.display()))?;
    }
    let parent = dst.parent().unwrap_or_else(|| Path::new("."));
    let tmp = parent.join(format!(".ait-apply-{}", unique("tmp")));
    if meta.file_type().is_symlink() {
        let target = fs::read_link(src).map_err(|error| format!("{}: {error}", src.display()))?;
        std::os::unix::fs::symlink(&target, &tmp)
            .and_then(|()| fs::rename(&tmp, dst))
            .map_err(|error| {
                let _ = fs::remove_file(&tmp);
                format!("{}: {error}", dst.display())
            })
    } else {
        fs::copy(src, &tmp)
            .and_then(|_| fs::set_permissions(&tmp, meta.permissions()))
            .and_then(|()| fs::rename(&tmp, dst))
            .map_err(|error| {
                let _ = fs::remove_file(&tmp);
                format!("{}: {error}", dst.display())
            })
    }
}

fn remove_entry(path: &Path) -> Result<bool> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(format!("{}: {error}", path.display())),
    };
    if meta.file_type().is_dir() {
        fs::remove_dir_all(path).map_err(|error| format!("{}: {error}", path.display()))?;
    } else {
        fs::remove_file(path).map_err(|error| format!("{}: {error}", path.display()))?;
    }
    Ok(true)
}

fn prune_empty_parents(stop_at: &Path, mut current: Option<&Path>) {
    while let Some(dir) = current {
        if dir == stop_at || !dir.starts_with(stop_at) {
            break;
        }
        if fs::remove_dir(dir).is_err() {
            break;
        }
        current = dir.parent();
    }
}

/// Synchronize `src` directory contents onto mounted `dst` directory incrementally.
fn mirror_tree(src: &Path, dst: &Path) -> Result<()> {
    let src_entries = fs::read_dir(src).map_err(|error| format!("{}: {error}", src.display()))?;
    let mut seen = BTreeSet::new();
    for entry in src_entries {
        let entry = entry.map_err(|error| format!("{}: {error}", src.display()))?;
        let name = entry.file_name();
        seen.insert(name.clone());
        let src_path = src.join(&name);
        let dst_path = dst.join(&name);
        let src_meta = fs::symlink_metadata(&src_path)
            .map_err(|error| format!("{}: {error}", src_path.display()))?;
        if src_meta.file_type().is_dir() {
            if let Ok(dst_meta) = fs::symlink_metadata(&dst_path)
                && !dst_meta.file_type().is_dir()
            {
                remove_entry(&dst_path)?;
            }
            fs::create_dir_all(&dst_path)
                .map_err(|error| format!("{}: {error}", dst_path.display()))?;
            mirror_tree(&src_path, &dst_path)?;
        } else if src_meta.file_type().is_symlink() {
            let target = fs::read_link(&src_path)
                .map_err(|error| format!("{}: {error}", src_path.display()))?;
            let same = fs::read_link(&dst_path).is_ok_and(|cur| cur == target);
            if !same {
                let _ = remove_entry(&dst_path);
                std::os::unix::fs::symlink(&target, &dst_path)
                    .map_err(|error| format!("{}: {error}", dst_path.display()))?;
            }
        } else if src_meta.file_type().is_file() {
            let unchanged = fs::symlink_metadata(&dst_path).is_ok_and(|dst_meta| {
                dst_meta.file_type().is_file()
                    && dst_meta.len() == src_meta.len()
                    && dst_meta.mtime() == src_meta.mtime()
                    && (dst_meta.permissions().mode() & 0o777)
                        == (src_meta.permissions().mode() & 0o777)
            });
            if !unchanged {
                copy_entry_atomic(&src_path, &dst_path)?;
            }
        }
    }

    let dst_entries = fs::read_dir(dst).map_err(|error| format!("{}: {error}", dst.display()))?;
    for entry in dst_entries {
        let entry = entry.map_err(|error| format!("{}: {error}", dst.display()))?;
        let name = entry.file_name();
        if !seen.contains(&name) {
            remove_entry(&dst.join(name))?;
        }
    }
    Ok(())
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
