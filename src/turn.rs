//! Turn-level LayerFS checkpoints, commit diffs, bidirectional file rewind, and fork-at-commit
//! across both Git worktrees and non-Git directory workspaces.

use std::fs;
use std::path::Path;

use crate::layerfs::LayerFs;
use crate::mounts::{self, State};
use crate::repo::{Files, LOCK_REASON, Record, Repo, Worktree, copy_index, load};
use crate::worktree::{
    PLAIN_INDEX, discard, find_containing, local_branches, mount_files, remove_pointer,
    write_pointer,
};
use crate::{Checkpoint, FileChange, Result, diff, directory, upkeep};

/// Maximum historical branches kept pinned per Git worktree for rewind / fork-at-commit.
const MAX_PINNED: usize = 64;

/// Checkpoint the mounted LayerFS workspace (Git worktree or directory workspace) containing
/// `path`. Returns `Ok(None)` when `path` is not inside a workspace of this LayerFS home.
pub fn checkpoint(layerfs: &LayerFs, path: &Path) -> Result<Option<Checkpoint>> {
    if let Some((common, git_dir)) = find_containing(layerfs, path, true)? {
        let repo = Repo::open_within(layerfs, common, layerfs.wait)?;
        let Some(mut worktree) = repo.worktree_in(git_dir)? else {
            return Ok(None);
        };
        if layerfs.home().as_deref() != Some(&worktree.record.home) {
            return Ok(None);
        }
        if worktree.record.files != Files::Kept
            || mounts::state(&worktree.record.path)? != State::Live
        {
            return Err(format!("{} is not mounted", worktree.record.path.display()));
        }
        let (commit, _) = upkeep::checkpoint_worktree(layerfs, &mut worktree)?;
        return Ok(Some(Checkpoint {
            root: worktree.record.path,
            commit,
        }));
    }

    if let Some(dir_ws) = directory::find_record(layerfs, path, true)? {
        if layerfs.home().as_deref() != Some(&dir_ws.home) {
            return Ok(None);
        }
        return directory::checkpoint(layerfs, &dir_ws).map(Some);
    }

    Ok(None)
}

/// Compute net file changes between `from_commit` and `to_commit` for the LayerFS workspace
/// containing `path`, excluding `.git` and (for Git worktrees) gitignored build artifacts.
pub fn diff_commits(
    layerfs: &LayerFs,
    path: &Path,
    from_commit: &str,
    to_commit: &str,
    patch_budget: usize,
) -> Result<Vec<FileChange>> {
    if from_commit == to_commit {
        return Ok(Vec::new());
    }
    if let Some((_, git_dir)) = find_containing(layerfs, path, true)? {
        let Some(record) = load::<Record>(&git_dir.join("layerfs.json"))? else {
            return Err(format!(
                "{}: missing LayerFS worktree record",
                path.display()
            ));
        };
        let items = layerfs.commit_diff_items(&record.store, from_commit, to_commit)?;
        return diff::build_changes(&items, Some((&git_dir, &record.path)), patch_budget);
    }

    if let Some(dir_ws) = directory::find_record(layerfs, path, true)? {
        return directory::diff_commits(layerfs, &dir_ws, from_commit, to_commit, patch_budget);
    }

    Err(format!("{}: not a LayerFS workspace", path.display()))
}

/// Rewind the files of the mounted LayerFS workspace containing `path` to `commit`, preserving
/// the prior branch so rewinding remains reversible until the workspace is removed or compacted.
pub fn rewind(layerfs: &LayerFs, path: &Path, commit: &str) -> Result<Checkpoint> {
    if let Some((common, git_dir)) = find_containing(layerfs, path, true)? {
        let repo = Repo::open_within(layerfs, common, layerfs.wait)?;
        let mut worktree = repo
            .worktree_in(git_dir)?
            .ok_or_else(|| format!("{}: worktree is no longer registered", path.display()))?;
        if layerfs.home().as_deref() != Some(&worktree.record.home) {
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

        // Save any dirty changes before switching branches so nothing is lost without a commit.
        let _ = upkeep::checkpoint_worktree(layerfs, &mut worktree);

        let store = worktree.record.store.clone();
        let new_branch = repo.new_branch(&store, "w")?;
        let mut lineage = vec![worktree.record.branch.as_str()];
        lineage.extend(worktree.record.pinned.iter().rev().map(String::as_str));
        let resolved = match layerfs.fork_at(&store, &new_branch, &lineage, commit) {
            Ok(id) => id,
            Err(error) => {
                let _ = repo.drop_branch(layerfs, &store, &new_branch);
                return Err(error);
            }
        };

        if let Err(refusal) = layerfs.unmount(&worktree.record.branch) {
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
        restore_git_index(&worktree, &resolved)?;
        write_pointer(&worktree)?;
        worktree.set(Files::Kept)?;
        return Ok(Checkpoint {
            root: worktree.record.path,
            commit: resolved,
        });
    }

    if let Some(dir_ws) = directory::find_record(layerfs, path, true)? {
        return directory::rewind(layerfs, &dir_ws, commit);
    }

    Err(format!("{}: not a LayerFS workspace", path.display()))
}

/// Create a new LayerFS workspace at `target_path` initialized directly to the exact file tree of
/// `commit` from the workspace containing `source_path`.
///
/// For Git worktrees, `git_arguments` are passed to `git worktree add` (such as
/// `["-b", "experiment-2", "HEAD"]`). For non-Git directory workspaces, `git_arguments` are
/// ignored.
pub fn fork_at(
    layerfs: &LayerFs,
    source_path: &Path,
    target_path: &Path,
    commit: &str,
    git_arguments: &[String],
) -> Result<()> {
    if let Some((common, source_git_dir)) = find_containing(layerfs, source_path, true)? {
        let git = layerfs.git;
        layerfs.prepare(&common)?;
        let repo = Repo::open_within(layerfs, common, layerfs.wait)?;
        let source_wt = repo.worktree_in(source_git_dir)?.ok_or_else(|| {
            format!(
                "{}: source worktree is no longer registered",
                source_path.display()
            )
        })?;
        let target_str = std::path::absolute(target_path)
            .ok()
            .and_then(|abs| abs.into_os_string().into_string().ok())
            .ok_or_else(|| format!("{}: not a usable path", target_path.display()))?;

        let branches = local_branches(&repo)?;
        let mut arguments = vec![
            "worktree",
            "add",
            "--no-checkout",
            "--lock",
            "--reason",
            LOCK_REASON,
        ];
        let mut options = Vec::new();
        let mut commit_ref: Option<&str> = None;
        for arg in git_arguments {
            if commit_ref.is_none()
                && !arg.starts_with('-')
                && options
                    .last()
                    .is_none_or(|prev: &&str| !matches!(*prev, "-b" | "-B"))
            {
                commit_ref = Some(arg.as_str());
            } else {
                options.push(arg.as_str());
            }
        }
        arguments.extend(options);
        arguments.extend(["--", &target_str]);
        if let Some(git_ref) = commit_ref {
            arguments.push(git_ref);
        }
        git.in_folder(&source_wt.record.path).run(&arguments)?;

        let canonical_target = Path::new(&target_str)
            .canonicalize()
            .map_err(|error| format!("{target_str}: {error}"))?;
        let new_git_dir = git
            .in_folder(&canonical_target)
            .output(&["rev-parse", "--absolute-git-dir"])?;
        let store = source_wt.record.store.clone();
        let branch = repo.new_branch(&store, "w")?;
        let mut worktree = Worktree {
            git,
            git_dir: new_git_dir.into(),
            record: Record {
                common: repo.common.clone(),
                home: source_wt.record.home.clone(),
                root: Some(layerfs.root()),
                store: store.clone(),
                branch: branch.clone(),
                path: canonical_target,
                device: None,
                files: Files::Adding,
                stamp: None,
                pinned: Vec::new(),
            },
        };

        let setup = (|| -> Result<()> {
            worktree.save()?;
            let mut lineage = vec![source_wt.record.branch.as_str()];
            lineage.extend(source_wt.record.pinned.iter().rev().map(String::as_str));
            let resolved = layerfs.fork_at(&store, &branch, &lineage, commit)?;
            repo.in_use(&branch);
            remove_pointer(&worktree)?;
            mount_files(layerfs, &mut worktree)?;
            // Strip any `.git` pointer stored inside a checkpointed LayerFS commit.
            remove_pointer(&worktree)?;
            restore_git_index(&worktree, &resolved)?;
            let _ = layerfs.commit(&worktree.record.branch, "git-layerfs fork-at");
            let _ = worktree.keep_index(&worktree.saved_index());
            write_pointer(&worktree)?;
            worktree.set(Files::Kept)
        })();

        if let Err(cause) = setup {
            let head = worktree
                .on_git_dir()
                .output(&["symbolic-ref", "-q", "HEAD"]);
            let _ = discard(layerfs, &repo, &worktree, true);
            if let Some(created) = head.ok().filter(|head| !branches.contains(head)) {
                let _ = repo.on_common().run(&["update-ref", "-d", &created]);
            }
            return Err(cause);
        }
        return Ok(());
    }

    if let Some(dir_ws) = directory::find_record(layerfs, source_path, true)? {
        return directory::fork_at(layerfs, &dir_ws, target_path, commit);
    }

    Err(format!(
        "{}: not a LayerFS workspace",
        source_path.display()
    ))
}

fn restore_git_index(worktree: &Worktree, commit: &str) -> Result<()> {
    let slot = worktree.git_dir.join("layerfs-turns").join(commit);
    let current_head = worktree
        .on_git_dir()
        .output(&["rev-parse", "--verify", "--quiet", "HEAD"])
        .unwrap_or_default();
    if slot.join("index").is_file()
        && let Ok(saved_state) = fs::read_to_string(slot.join("state"))
        && saved_state
            .split_whitespace()
            .next()
            .is_some_and(|saved_head| saved_head == current_head)
    {
        copy_index(&slot.join("index"), &worktree.git_dir.join("index"))?;
        let _ = worktree.keep_index(&worktree.saved_index());
        return Ok(());
    }
    if !current_head.is_empty() {
        let reset = ["read-tree", "--reset", "HEAD"];
        worktree
            .on_git_dir()
            .run(&[&PLAIN_INDEX[..], &reset].concat())?;
    }
    let _ = worktree.keep_index(&worktree.saved_index());
    Ok(())
}
