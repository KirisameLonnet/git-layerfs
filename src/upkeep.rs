//! The commands that share build output between worktrees and give disk space back.

use std::ffi::OsStr;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::args;
use crate::layerfs::{LayerFs, unique};
use crate::mounts::{self, State};
use crate::repo::{Files, Repo, STAGING, Worktree, copy_index};
use crate::worktree::{PLAIN_INDEX, git_state, is_sparse, mount_one};
use crate::{Result, git};

/// Let new worktrees start from the ignored files of a worktree, such as `target/`, and the
/// files of its HEAD.
pub fn warm(warm: &args::Warm) -> Result<()> {
    let layerfs = LayerFs::from_config()?;
    let repo = Repo::open(git::common_dir()?)?;
    let mut worktree = ready(&layerfs, &repo, &warm.path)?;
    if is_sparse(&worktree) {
        return Err(format!(
            "{} is a sparse checkout; new worktrees would lack the files it leaves out",
            worktree.record.path.display()
        ));
    }
    sync_files(&layerfs, &mut worktree)?;
    let tree = git::output(git::at(&worktree.git_dir), &["rev-parse", "HEAD^{tree}"])?;

    let store = worktree.record.store.clone();
    let staging = unique(STAGING);
    let (folder, index) = repo.stage(&store, &staging)?;
    let copied = clean_copy(&layerfs, &worktree, &tree, &staging, &folder, &index);
    if copied.is_err() {
        let _ = layerfs.unmount(&staging);
    }
    let _ = fs::remove_dir(&folder);
    let done = copied.and_then(|()| {
        let base = repo.new_branch(&store, "base")?;
        layerfs.fork_shallow(&store, &base, &staging)?;
        repo.install_base(&layerfs, &store, base, &index, &tree, true)
    });
    let _ = fs::remove_file(&index);
    repo.drop_branch(&layerfs, &store, &staging)?;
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
    layerfs.mount(store, staging, staging, folder)?;
    let pointer = folder.join(".git");
    match fs::remove_file(&pointer) {
        Err(error) if error.kind() != ErrorKind::NotFound => {
            return Err(format!("{}: {error}", pointer.display()));
        }
        _ => {}
    }
    copy_index(&worktree.git_dir.join("index"), index)?;
    let git = || {
        let mut command = git::in_worktree(&worktree.git_dir, folder);
        command.env("GIT_INDEX_FILE", index);
        command
    };
    let reset = ["read-tree", "-u", "--reset", tree];
    git::run(git(), &[&PLAIN_INDEX[..], &reset].concat())?;
    // Twice `-f` also deletes repositories in untracked folders.
    git::run(git(), &["clean", "-ffd", "--quiet"])?;
    // A submodule's `.git` names the one of `worktree`, which the others must not share.
    let listed = git::paths(git(), &["ls-tree", "-r", "-z", tree])?;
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
pub fn sync(sync: &args::Sync) -> Result<()> {
    let layerfs = LayerFs::from_config()?;
    let path = match &sync.target {
        args::SyncTarget::One(path) => path,
        args::SyncTarget::All => return sync_all(&layerfs, sync),
    };
    let repo = Repo::open(git::common_dir()?)?;
    let mut worktree = ready(&layerfs, &repo, path)?;
    sync_one(&layerfs, &mut worktree, sync)
}

fn sync_all(layerfs: &LayerFs, sync: &args::Sync) -> Result<()> {
    let mut failed = 0_usize;
    let mut report = |what: &Path, error: String| {
        eprintln!("git-layerfs: {}: {error}", what.display());
        failed += 1;
    };
    for common in layerfs.repositories()? {
        if !common.is_dir() {
            continue;
        }
        let repo = match Repo::open(common.clone()) {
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
    layerfs.commit(&worktree.record.branch, "git-layerfs")?;
    worktree.drop_snapshots(Some(&snapshot))
}

/// The worktree at `path`, which must be mounted.
fn ready(layerfs: &LayerFs, repo: &Repo, path: &str) -> Result<Worktree> {
    let worktree = repo
        .worktree(path)?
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

/// Give back the space of old build output and removed worktrees.
pub fn gc(gc: &args::Gc) -> Result<()> {
    let layerfs = LayerFs::from_config()?;
    let mut repositories = vec![];
    if gc.all {
        repositories.extend(layerfs.repositories()?.into_iter().filter(|it| it.is_dir()));
    } else {
        repositories.push(git::common_dir()?);
    }
    let mut failed = 0_usize;
    for common in repositories {
        if let Err(error) = gc_repo(&layerfs, common.clone()) {
            eprintln!("git-layerfs: {}: {error}", common.display());
            failed += 1;
        }
    }
    match failed {
        0 => Ok(()),
        count => Err(format!("gc failed in {count} of the repositories")),
    }
}

fn gc_repo(layerfs: &LayerFs, common: PathBuf) -> Result<()> {
    let repo = Repo::open(common)?;
    let Some(store) = repo.existing_store(layerfs)? else {
        return Ok(());
    };
    let mut unmounted = Vec::new();
    let done = collect(layerfs, &repo, &store, &mut unmounted);
    // Whatever failed, the user gets every worktree back.
    let mut failed = 0_usize;
    for worktree in unmounted {
        let path = worktree.record.path.clone();
        if let Err(error) = mount_one(layerfs, worktree, true) {
            eprintln!("git-layerfs: {}: {error}", path.display());
            failed += 1;
        }
    }
    done?;
    match failed {
        0 => Ok(()),
        count => Err(format!("{count} worktrees could not be mounted again")),
    }
}

/// Unmount the worktrees, noting them in `unmounted`, and compact the Store.
fn collect(
    layerfs: &LayerFs,
    repo: &Repo,
    store: &str,
    unmounted: &mut Vec<Worktree>,
) -> Result<()> {
    let mut busy = 0_usize;
    let shallow = layerfs.forks_shallow();
    for mut worktree in repo.worktrees()? {
        if layerfs.home().as_deref() != Some(&worktree.record.home) {
            continue;
        }
        let idle = match rest(layerfs, &mut worktree) {
            Ok(idle) => idle,
            Err(error) => {
                eprintln!("git-layerfs: {}: {error}", worktree.record.path.display());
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
    if busy > 0 {
        return Err(format!(
            "{busy} worktrees are in use or not mounted properly, so the Store was not compacted; \
             end the programs in them, or run `git layerfs mount --all`"
        ));
    }
    layerfs.compact(store)?;
    Ok(())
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
