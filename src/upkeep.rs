//! The commands that share build output between worktrees and give disk space back.

use std::ffi::OsStr;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::Result;
use crate::args;
use crate::layerfs::{LayerFs, SHORT_WAIT, store_of, unique};
use crate::mounts::{self, State};
use crate::repo::{Files, Repo, STAGING, Worktree, copy_index, store_at};
use crate::worktree::{PLAIN_INDEX, data_elsewhere, git_state, is_sparse, mount_one};

/// Let new worktrees start from the ignored files of a worktree, such as `target/`, and the
/// files of its HEAD.
pub fn warm(layerfs: &LayerFs, warm: &args::Warm) -> Result<()> {
    let repo = Repo::open(layerfs, layerfs.git.common_dir(None)?)?;
    let mut worktree = ready(layerfs, &repo, &warm.path)?;
    if is_sparse(&worktree) {
        return Err(format!(
            "{} is a sparse checkout; new worktrees would lack the files it leaves out",
            worktree.record.path.display()
        ));
    }
    sync_files(layerfs, &mut worktree)?;
    let tree = worktree
        .on_git_dir()
        .output(&["rev-parse", "HEAD^{tree}"])?;

    let store = worktree.record.store.clone();
    let staging = unique(STAGING);
    let (folder, index) = repo.stage(&store, &staging)?;
    let copied = clean_copy(layerfs, &worktree, &tree, &staging, &folder, &index);
    if copied.is_err() {
        let _ = layerfs.unmount(&staging);
    }
    let _ = fs::remove_dir(&folder);
    let done = copied.and_then(|()| {
        let base = repo.new_branch(&store, "base")?;
        layerfs.fork_shallow(&store, &base, &staging)?;
        repo.install_base(layerfs, &store, base, &index, &tree, true)
    });
    let _ = fs::remove_file(&index);
    repo.drop_branch(layerfs, &store, &staging)?;
    done
}

/// Give the Branch `staging` the ignored files of `worktree`'s last LayerFS commit and the files of
/// `tree`, with the index `index`. The user's own files and index are not touched.
fn clean_copy(
    layerfs: &LayerFs,
    worktree: &Worktree,
    tree: &str,
    staging: &str,
    folder: &Path,
    index: &Path,
) -> Result<()> {
    let store = &worktree.record.store;
    layerfs.fork_shallow(store, staging, &worktree.record.branch)?;
    layerfs.mount(&worktree.record.common, store, staging, folder)?;
    let pointer = folder.join(".git");
    match fs::remove_file(&pointer) {
        Err(error) if error.kind() != ErrorKind::NotFound => {
            return Err(format!("{}: {error}", pointer.display()));
        }
        _ => {}
    }
    copy_index(&worktree.git_dir.join("index"), index)?;
    let git = || {
        let call = worktree.git.in_worktree(&worktree.git_dir, folder);
        call.env("GIT_INDEX_FILE", index)
    };
    let reset = ["read-tree", "-u", "--reset", tree];
    git().run(&[&PLAIN_INDEX[..], &reset].concat())?;
    // Twice `-f` also deletes repositories in untracked folders.
    git().run(&["clean", "-ffd", "--quiet"])?;
    // A submodule's `.git` names the one of `worktree`, which the others must not share.
    let listed = git().paths(&["ls-tree", "-r", "-z", tree])?;
    for line in listed.iter().map(|line| line.as_os_str().as_bytes()) {
        let Some(tab) = line.iter().position(|byte| *byte == b'\t') else {
            continue;
        };
        if line.starts_with(b"160000 ") {
            let path = folder.join(OsStr::from_bytes(&line[tab + 1..]));
            fs::remove_dir_all(&path)
                .and_then(|()| fs::create_dir(&path))
                .map_err(|error| format!("{}: {error}", path.display()))?;
        }
    }
    layerfs.commit(staging, "git-layerfs warm")?;
    layerfs.unmount(staging)?;
    Ok(())
}

/// Commit the files of worktrees to LayerFS, which stores what they have in common once.
pub fn sync(layerfs: &LayerFs, sync: &args::Sync) -> Result<()> {
    let path = match &sync.target {
        args::SyncTarget::One(path) => path,
        args::SyncTarget::All => return sync_all(layerfs, sync),
    };
    let repo = Repo::open(layerfs, layerfs.git.common_dir(None)?)?;
    let mut worktree = ready(layerfs, &repo, path)?;
    sync_one(layerfs, &mut worktree, sync)
}

fn sync_all(layerfs: &LayerFs, sync: &args::Sync) -> Result<()> {
    let mut failed = 0_usize;
    let mut report = |what: &Path, error: String| {
        log::warn!("{}: {error}", what.display());
        failed += 1;
    };
    for common in layerfs.repositories()? {
        if !common.is_dir() {
            continue;
        }
        let repo = match Repo::open(layerfs, common.clone()) {
            Ok(repo) => repo,
            Err(error) => {
                report(&common, error);
                continue;
            }
        };
        let worktrees = repo.worktrees().unwrap_or_else(|error| {
            report(&common, error);
            Vec::new()
        });
        for mut worktree in worktrees {
            if data_elsewhere(layerfs, &worktree).is_some() {
                continue;
            }
            let done = match (is_ready(layerfs, &worktree), &worktree.record.files) {
                (Ok(true), _) => sync_one(layerfs, &mut worktree, sync),
                // Nothing changes in it.
                (Ok(false), Files::Kept | Files::Adding) => Ok(()),
                (Ok(false), _) => Err("run `git layerfs mount` to finish mounting it".to_owned()),
                (Err(error), _) => Err(error),
            };
            if let Err(error) = done {
                report(&worktree.record.path, error);
            }
        }
    }
    match failed {
        0 => Ok(()),
        count => Err(format!("{count} could not be synced")),
    }
}

fn sync_one(layerfs: &LayerFs, worktree: &mut Worktree, sync: &args::Sync) -> Result<()> {
    if sync.min_mb > 0 || sync.idle_secs > 0 {
        let store = &worktree.record.store;
        let Some((bytes, changed)) = layerfs.overlay_stats(store, &worktree.record.branch)? else {
            return Err(
                "this LayerFS does not tell how much is not committed; use `sync` without \
                 `--min-mb` and `--idle`"
                    .to_owned(),
            );
        };
        let idle = SystemTime::now()
            .duration_since(changed)
            .unwrap_or(Duration::ZERO);
        if bytes < sync.min_mb.saturating_mul(1 << 20) || idle < Duration::from_secs(sync.idle_secs)
        {
            return Ok(());
        }
    }
    sync_files(layerfs, worktree)
}

/// Commit the files of a worktree in use, unless they and what Git has are as in its last commit.
fn sync_files(layerfs: &LayerFs, worktree: &mut Worktree) -> Result<()> {
    let state = git_state(worktree)?;
    if worktree.last_state() == Some(state) && !layerfs.has_changes(&worktree.record.branch)? {
        return worktree.stamp_pointer();
    }
    let committed = commit(layerfs, worktree);
    committed.and(worktree.stamp_pointer())
}

/// Commit the files, with `.git`, while the user may be changing them. The caller gives `.git`
/// its new time afterwards, also when this fails; until then `.git` is not the current one, so a
/// command that is killed here never makes old files pass for the latest.
fn commit(layerfs: &LayerFs, worktree: &mut Worktree) -> Result<()> {
    // When Git runs meanwhile, its state is another one afterwards, and the files do not pass
    // for those of that state.
    let state = git_state(worktree)?;
    let snapshot = worktree.take_snapshot(&state)?;
    if let Err(refusal) = layerfs.commit(&worktree.record.branch, "git-layerfs") {
        // Each one has a copy of the index. Without a clear refusal the commit can exist, or still
        // be made.
        if refusal.is_certain() {
            snapshot.delete()?;
        }
        return Err(refusal.into());
    }
    worktree.drop_snapshots(Some(&snapshot))
}

/// The worktree at `path`, which must be mounted.
fn ready(layerfs: &LayerFs, repo: &Repo, path: &str) -> Result<Worktree> {
    let worktree = repo
        .worktree(Path::new(path))?
        .ok_or_else(|| format!("{path} is not a worktree of git-layerfs"))?;
    if is_ready(layerfs, &worktree)? {
        return Ok(worktree);
    }
    let shown = worktree.record.path.display();
    Err(format!(
        "{shown} is not mounted; run `git layerfs mount {shown}` first"
    ))
}

fn is_ready(layerfs: &LayerFs, worktree: &Worktree) -> Result<bool> {
    Ok(worktree.record.files == Files::Kept
        && layerfs.home().as_deref() == Some(&worktree.record.home)
        && mounts::state(&worktree.record.path)? == State::Live)
}

/// Save the files of every worktree, mount those whose daemon has ended, and compact the Stores
/// that have no mounted worktree and something to give back. For a program that calls this often.
pub fn maintain(layerfs: &LayerFs) -> Result<()> {
    let mut failed = 0_usize;
    let mut report = |what: &Path, error: String| {
        log::warn!("{}: {error}", what.display());
        failed += 1;
    };
    for common in layerfs.repositories()? {
        if !common.is_dir() {
            continue;
        }
        // Another call has it, and maybe for long. The next time comes.
        let Ok(repo) = Repo::open_within(layerfs, common.clone(), SHORT_WAIT) else {
            continue;
        };
        let worktrees = repo.worktrees().map_err(|error| report(&common, error));
        let mut mounted = worktrees.is_err();
        for worktree in worktrees.unwrap_or_default() {
            let path = worktree.record.path.clone();
            if let Err(error) = maintain_one(layerfs, worktree, &mut mounted) {
                report(&path, error);
            }
        }
        if let Err(error) = repo.drop_held_branches(layerfs) {
            report(&common, error);
        }
        if mounted || !repo.wants_compact().unwrap_or(false) {
            continue;
        }
        // LayerFS refuses while another repository uses the Store, and for a minute after a Branch
        // was removed.
        if let Ok(Some(store)) = repo.existing_store(layerfs)
            && layerfs.compact_now(store_of(&store)).is_ok()
        {
            repo.has_waste(false);
        }
    }
    match failed {
        0 => Ok(()),
        count => Err(format!("{count} failed")),
    }
}

/// Save the files of `worktree`, or mount it. Sets `mounted` when it uses its Store afterwards.
fn maintain_one(layerfs: &LayerFs, mut worktree: Worktree, mounted: &mut bool) -> Result<()> {
    let record = &worktree.record;
    if record.files == Files::Adding || layerfs.home().as_deref() != Some(&record.home) {
        return Ok(());
    }
    let path = record.path.clone();
    let state = mounts::state(&path);
    if matches!(state, Ok(State::Live)) && record.files == Files::Kept {
        *mounted = true;
        return sync_files(layerfs, &mut worktree);
    }
    if let Err(error) = state {
        *mounted = true;
        return Err(error);
    }
    // Its daemon has ended since, or an earlier mount did not finish.
    let done = mount_one(layerfs, worktree, false);
    let state = mounts::state(&path);
    *mounted |= !matches!(state, Ok(State::Unmounted | State::Foreign));
    done
}

/// Give back the space of old build output and removed worktrees.
pub fn gc(layerfs: &LayerFs, gc: &args::Gc) -> Result<()> {
    let known = distinct(
        layerfs
            .repositories()?
            .into_iter()
            .chain(layerfs.git.common_dir(None).ok()),
    );
    let wanted = match gc.all {
        true => known.clone(),
        false => vec![layerfs.git.common_dir(None)?],
    };
    let mut stores = Vec::<String>::new();
    let mut failed = 0_usize;
    let mut report = |what: &str, error: String| {
        log::warn!("{what}: {error}");
        failed += 1;
    };
    for common in wanted {
        match store_at(&common, layerfs) {
            Ok(Some(store)) => stores.push(store_of(&store).to_owned()),
            Ok(None) => {}
            Err(error) => report(&common.display().to_string(), error),
        }
    }
    stores.sort();
    stores.dedup();
    for store in stores {
        if let Err(error) = gc_store(layerfs, &store, &known) {
            report(&store, error);
        }
    }
    match failed {
        0 => Ok(()),
        count => Err(format!("gc failed for {count}")),
    }
}

/// The folders among `paths` that exist, each once however many paths lead to it: a command that
/// locked one twice would wait for itself. The order is the same in every command, because `gc`
/// locks several.
fn distinct(paths: impl Iterator<Item = PathBuf>) -> Vec<PathBuf> {
    let mut found = paths
        .filter_map(|path| {
            let path = path.canonicalize().ok()?;
            let folder = path.metadata().ok().filter(fs::Metadata::is_dir)?;
            Some(((folder.dev(), folder.ino()), path))
        })
        .collect::<Vec<_>>();
    found.sort();
    found.dedup_by_key(|(folder, _)| *folder);
    found.into_iter().map(|(_, path)| path).collect()
}

/// Compact `store`, with the worktrees of all `repositories` that use it unmounted meanwhile.
fn gc_store(layerfs: &LayerFs, store: &str, repositories: &[PathBuf]) -> Result<()> {
    let mut repos = Vec::new();
    let uses = |common: &Path| match store_at(common, layerfs) {
        Ok(used) => used.is_some_and(|used| store_of(&used) == store),
        // Had it worktrees mounted from this Store, LayerFS would refuse to compact it.
        Err(error) => {
            log::warn!("warning: passed over a repository: {error}");
            false
        }
    };
    // Others need not be free, or in order.
    for common in repositories.iter().filter(|common| uses(common)) {
        let repo = Repo::open(layerfs, common.clone())?;
        let used = repo.existing_store(layerfs)?;
        if let Some(used) = used.filter(|used| store_of(used) == store) {
            repos.push((repo, used));
        }
    }
    let mut unmounted = Vec::new();
    let done = repos
        .iter()
        .try_fold(0, |busy, (repo, used)| {
            Ok(busy + collect(layerfs, repo, used, &mut unmounted)?)
        })
        .and_then(|busy| match busy {
            0 => layerfs.compact(store),
            busy => Err(format!(
                "{busy} worktrees are in use or not mounted properly, so the Store was not \
                 compacted; end the programs in them, or run `git layerfs mount --all`"
            )),
        });
    // Whatever failed, the user gets every worktree back.
    let mut failed = 0_usize;
    for worktree in unmounted {
        let path = worktree.record.path.clone();
        if let Err(error) = mount_one(layerfs, worktree, true) {
            log::warn!("{}: {error}", path.display());
            failed += 1;
        }
    }
    done?;
    for (repo, _) in &repos {
        repo.has_waste(false);
    }
    match failed {
        0 => Ok(()),
        count => Err(format!("{count} worktrees could not be mounted again")),
    }
}

/// Unmount the worktrees of `repo`, noting them in `unmounted`, and answer how many are busy.
fn collect(
    layerfs: &LayerFs,
    repo: &Repo,
    store: &str,
    unmounted: &mut Vec<Worktree>,
) -> Result<usize> {
    let mut busy = 0_usize;
    let shallow = layerfs.forks_shallow();
    for mut worktree in repo.worktrees()? {
        if layerfs.home().as_deref() != Some(&worktree.record.home) {
            continue;
        }
        let idle = match rest(layerfs, &mut worktree) {
            Ok(idle) => idle,
            Err(error) => {
                log::warn!("{}: {error}", worktree.record.path.display());
                None
            }
        };
        let Some(was_mounted) = idle else {
            busy += 1;
            continue;
        };
        let squashed = match shallow {
            true => squash(layerfs, repo, store, &mut worktree),
            false => Ok(()),
        };
        if was_mounted {
            unmounted.push(worktree);
        }
        squashed?;
    }
    repo.drop_held_branches(layerfs)?;
    Ok(busy)
}

/// Unmount a worktree with all its files committed. Answers whether it was mounted, or `None`
/// when it has to stay as it is.
fn rest(layerfs: &LayerFs, worktree: &mut Worktree) -> Result<Option<bool>> {
    let known = |worktree: &Worktree| {
        let record = &worktree.record;
        layerfs.knows(&record.store, &record.branch)
    };
    match (
        mounts::state(&worktree.record.path)?,
        &worktree.record.files,
    ) {
        (State::Live, Files::Kept) => {}
        // LayerFS knows it when it kept changes of a daemon that has died.
        (State::Unmounted, Files::Kept) if !known(worktree)? => {
            return Ok(Some(false));
        }
        _ => return Ok(None),
    }
    let committed = commit(layerfs, worktree);
    if committed.is_ok() && layerfs.unmount_clean(&worktree.record.branch).is_ok() {
        return Ok(Some(true));
    }
    worktree.stamp_pointer()?;
    committed.map(|()| None)
}

/// Replace the Branch of an unmounted worktree with one that has only its last commit, so that
/// the Store can drop what the earlier ones had.
fn squash(layerfs: &LayerFs, repo: &Repo, store: &str, worktree: &mut Worktree) -> Result<()> {
    let old = worktree.record.branch.clone();
    let new = repo.new_branch(store, "w")?;
    layerfs.fork_shallow(store, &new, &old)?;
    worktree.record.branch.clone_from(&new);
    worktree.save()?;
    repo.in_use(&new);
    repo.drop_branch(layerfs, store, &old)
}
