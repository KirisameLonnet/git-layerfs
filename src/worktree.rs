//! The commands that make, delete and mount worktrees.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::Result;
use crate::args;
use crate::layerfs::{LayerFs, SHORT_WAIT, home_in, unique};
use crate::mounts::{self, State};
use crate::repo::{
    Files, LOCK_REASON, Record, Repo, Worktree, copy_index, folder_of, meanings, registration_at,
};

/// Files in a worktree's Git directory that belong to a merge, cherry-pick, revert or rebase
/// that has stopped. With the files of HEAD they would let the next commit drop the other side.
const STOPPED: [&str; 11] = [
    "MERGE_HEAD",
    "MERGE_MSG",
    "MERGE_MODE",
    "MERGE_AUTOSTASH",
    "AUTO_MERGE",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "REBASE_HEAD",
    "sequencer",
    "rebase-merge",
    "rebase-apply",
];

/// Settings for an index that is copied to other worktrees, so nothing in it may depend on one.
pub const PLAIN_INDEX: [&str; 6] = [
    "-c",
    "core.splitIndex=false",
    "-c",
    "core.untrackedCache=false",
    "-c",
    "core.fsmonitor=false",
];

/// Add a worktree to the repository that the folder `repository`, or the current one, is in.
pub fn add(layerfs: &LayerFs, repository: Option<&Path>, add: &args::Add) -> Result<()> {
    let git = layerfs.git;
    let common = git.common_dir(repository)?;
    layerfs.prepare(&common)?;
    let repo = Repo::open(layerfs, common)?;
    let (home, store) = repo.store(layerfs)?;
    let branches = local_branches(&repo)?;

    let mut arguments = vec!["worktree", "add"];
    arguments.extend(["--no-checkout", "--lock", "--reason", LOCK_REASON]);
    arguments.extend(add.options.iter().map(String::as_str));
    arguments.extend(["--", &add.path]);
    arguments.extend(add.commit.as_deref());
    git.in_repository(repository).run(&arguments)?;

    let path = Path::new(&add.path)
        .canonicalize()
        .map_err(|error| format!("{}: {error}", add.path))?;
    let git_dir = git
        .in_folder(&path)
        .output(&["rev-parse", "--absolute-git-dir"])?;
    let mut worktree = Worktree {
        git,
        git_dir: git_dir.into(),
        record: Record {
            common: repo.common.clone(),
            home,
            root: Some(layerfs.root()),
            store,
            branch: unique("w"),
            path,
            device: None,
            files: Files::Adding,
            stamp: None,
            pinned: Vec::new(),
        },
    };
    if let Err(cause) = fill(layerfs, &repo, &mut worktree) {
        let head = worktree
            .on_git_dir()
            .output(&["symbolic-ref", "-q", "HEAD"]);
        if let Err(error) = discard(layerfs, &repo, &worktree, true) {
            return Err(format!(
                "{cause}\nand cleaning up {} failed: {error}{}",
                worktree.record.path.display(),
                layerfs.hint("\nrun `git layerfs remove --force` for it")
            ));
        }
        if let Some(created) = head.ok().filter(|head| !branches.contains(head)) {
            let _ = repo.on_common().run(&["update-ref", "-d", &created]);
        }
        return Err(cause);
    }

    // The hook can run for long, and can call this program.
    drop(repo);
    let head = worktree.on_git_dir().output(&["rev-parse", "HEAD"])?;
    let zero = "0".repeat(head.len());
    let hook = ["hook", "run", "--ignore-missing", "post-checkout", "--"];
    let hook = [&hook[..], &[&zero, &head, "1"]].concat();
    if let Err(error) = git.in_folder(&worktree.record.path).run(&hook) {
        log::warn!("warning: {error}");
    }
    Ok(())
}

/// Put the files of a new registration's HEAD into LayerFS and mount them.
fn fill(layerfs: &LayerFs, repo: &Repo, worktree: &mut Worktree) -> Result<()> {
    worktree.save()?;
    let tree = worktree
        .on_git_dir()
        .output(&["rev-parse", "HEAD^{tree}"])?;
    let base = repo.base_for(&tree)?;
    let from = base.as_ref().map_or("main", |base| &base.branch);
    layerfs.fork(&worktree.record.store, &worktree.record.branch, from)?;

    let pointer = worktree.record.path.join(".git");
    fs::remove_file(&pointer).map_err(|error| format!("{}: {error}", pointer.display()))?;
    mount_files(layerfs, worktree)?;
    if let Some(base) = &base {
        copy_index(&repo.base_index(base), &worktree.git_dir.join("index"))?;
    }
    check_out(worktree, &tree)?;
    let inherited_warm = base.as_ref().is_some_and(|base| base.warm);
    if inherited_warm && base.as_ref().is_some_and(|base| base.tree != tree) {
        forget_cargo_workspace_fingerprints(&worktree.record.path);
    }
    save_files(layerfs, worktree)?;

    // A sparse checkout leaves files out, so other worktrees cannot start from it.
    // Never replace a warm base with a cold checkout.
    let sparse = is_sparse(worktree);
    if !sparse && base.as_ref().is_none_or(|base| base.tree != tree) {
        let existing_warm = base.is_none() && repo.has_warm_base()?;
        if !existing_warm {
            repo.replace_base(layerfs, worktree, &tree, inherited_warm)?;
        }
    }
    write_pointer(worktree)?;
    worktree.set(Files::Kept)
}

pub fn remove(layerfs: &LayerFs, remove: &args::Remove, arguments: &[String]) -> Result<()> {
    let path = Path::new(&remove.path);
    let common = layerfs.git.common_dir(None)?;
    if let Some((common, _)) = search(&[common], path)? {
        let repo = Repo::open(layerfs, common)?;
        if let Some(found) = find_in(&repo, path)? {
            return remove_from(layerfs, &repo, found, remove.force);
        }
    }
    layerfs.git.pass_through("remove", arguments)
}

/// Remove the worktree at `path`, or answer `false` when it is none of this tool; see [`find`].
pub fn remove_found(
    layerfs: &LayerFs,
    repository: Option<&Path>,
    path: &Path,
    force: bool,
) -> Result<bool> {
    let Some(common) = find(layerfs, repository, path)? else {
        return Ok(false);
    };
    let repo = Repo::open_within(layerfs, common, layerfs.wait)?;
    match find_in(&repo, path)? {
        Some(found) => remove_from(layerfs, &repo, found, force).map(|()| true),
        // The call this one waited for has removed it.
        None => Ok(false),
    }
}

/// Whether the worktree at `path` is one of this tool; see [`find`].
pub fn is_ours(layerfs: &LayerFs, repository: Option<&Path>, path: &Path) -> Result<bool> {
    Ok(find(layerfs, repository, path)?.is_some())
}

/// A registration of this tool.
enum Found {
    Recorded(Box<Worktree>),
    /// `add` was killed before it wrote the record.
    Unrecorded(PathBuf),
}

/// The registration at `path` in `repo`. An error when it cannot be removed under that path.
fn find_in(repo: &Repo, path: &Path) -> Result<Option<Found>> {
    let Some(git_dir) = search(std::slice::from_ref(&repo.common), path)?.map(|found| found.1)
    else {
        return Ok(None);
    };
    let Some(worktree) = repo.worktree_in(git_dir.clone())? else {
        return Ok(folder_of(&git_dir).map(Found::Unrecorded));
    };
    let recorded = &worktree.record.path;
    if !meanings(path).any(|path| path == *recorded) {
        return Err(format!(
            "{} was moved from {}; move it back first",
            path.display(),
            recorded.display()
        ));
    }
    Ok(Some(Found::Recorded(worktree.into())))
}

/// The Git directory of the repository that has a worktree of this tool at `path`. It looks in
/// the one that the folder `repository` is in, in every one that this tool was used in, and in
/// the one that the folder's own `.git` names. It waits for no other call.
fn find(layerfs: &LayerFs, repository: Option<&Path>, path: &Path) -> Result<Option<PathBuf>> {
    let common = |folder: &Path| layerfs.git.common_dir(Some(folder)).ok();
    let mut repositories = repository.and_then(common).into_iter().collect::<Vec<_>>();
    repositories.extend(layerfs.repositories()?);
    if let Some((common, _)) = search(&repositories, path)? {
        return Ok(Some(common));
    }
    // Without a `.git` of its own the folder can be in a repository it does not belong to.
    let named = has_pointer(path).then(|| common(path)).flatten();
    let found = search(&Vec::from_iter(named), path)?;
    if found.is_none() && mounts::is_layerfs(path)? {
        // Nobody may take it for an ordinary folder and delete the files in the mount.
        return Err(format!(
            "{} has a LayerFS mount, but no worktree is registered there; if its folder or its \
             repository was moved, move it back or run `git worktree repair`",
            path.display()
        ));
    }
    Ok(found.map(|(common, _)| common))
}

/// The one of `repositories` that has a worktree of this tool at `path`, with its registration.
fn search(repositories: &[PathBuf], path: &Path) -> Result<Option<(PathBuf, PathBuf)>> {
    for path in meanings(path) {
        for common in repositories {
            if let Some(git_dir) = registration_at(common, &path)? {
                return Ok(Some((common.clone(), git_dir)));
            }
        }
    }
    Ok(None)
}

fn remove_from(layerfs: &LayerFs, repo: &Repo, found: Found, force: bool) -> Result<()> {
    let worktree = match found {
        Found::Recorded(worktree) => worktree,
        Found::Unrecorded(path) => return unregister_unrecorded(repo, &path),
    };
    let path = &worktree.record.path;
    let locked = worktree.git_dir.join("locked");
    let reason = fs::read_to_string(&locked).unwrap_or_default();
    if locked.exists() && reason.trim_end() != LOCK_REASON {
        return Err(format!("{} is locked: {reason}", path.display()));
    }
    if !force {
        check_clean(layerfs, &worktree)?;
    }
    discard(layerfs, repo, &worktree, force)
}

/// Refuse a worktree that holds something only it has.
fn check_clean(layerfs: &LayerFs, worktree: &Worktree) -> Result<()> {
    let path = &worktree.record.path;
    let shown = path.display();
    if mounts::state(path)? != State::Live || worktree.record.files != Files::Kept {
        return Err(format!(
            "{shown} is not mounted, so its changes cannot be checked{}",
            layerfs.hint("; mount it or use --force")
        ));
    }
    // Commits made in a submodule are in this worktree's Git directory, and maybe only there.
    if worktree.git_dir.join("modules").exists() {
        return Err(format!(
            "{shown} contains submodules{}",
            layerfs.hint("; use --force to delete it with their commits")
        ));
    }
    let status = [
        "status",
        "--porcelain",
        "--untracked-files=normal",
        "--ignore-submodules=none",
    ];
    if worktree.git.in_folder(path).output(&status)?.is_empty() {
        return Ok(());
    }
    Err(format!(
        "{shown} has modified or untracked files{}",
        layerfs.hint("; use --force to delete it")
    ))
}

/// Unmount `worktree` and delete it everywhere. When its files cannot be unmounted, nothing is
/// deleted.
pub(crate) fn discard(
    layerfs: &LayerFs,
    repo: &Repo,
    worktree: &Worktree,
    force: bool,
) -> Result<()> {
    let Record {
        store,
        branch,
        path,
        ..
    } = &worktree.record;
    let shown = path.display();
    let data = data_of(layerfs, worktree);
    if let Data::Elsewhere(_) = data {
        return Err(wrong_home(layerfs, worktree));
    }
    let state = mounts::state(path)?;
    if layerfs.home().as_deref() != Some(&worktree.record.home) {
        let is_gone = match data {
            Data::Gone => true,
            // It can be on a disk that is not there now. A person can know better.
            Data::Missing(_) => layerfs.git.attended,
            Data::Here | Data::Elsewhere(_) => false,
        };
        if state != State::Unmounted || !force || !is_gone {
            return Err(wrong_home(layerfs, worktree));
        }
        // Its LayerFS data was deleted, so only the registration is left.
    } else {
        let removed_slices = crate::slice::remove_for_parent(layerfs, path)?;
        if removed_slices > 0 {
            repo.has_waste(true);
        }
        match state {
            State::Foreign => return Err(format!("{shown} is not a LayerFS mount")),
            State::Live => match layerfs.unmount(branch) {
                // Its mount ended since.
                Err(refusal)
                    if refusal.kind == "NotFound" && mounts::state(path)? == State::Unmounted => {}
                done => done?,
            },
            State::Dead => mounts::detach_dead(path)?,
            State::Unmounted => {}
        }
        // The Workspace of a dead daemon, or of a mount that was detached or moved.
        if state != State::Live && layerfs.knows(store, branch)? {
            if let Some(moved) = moved(worktree)? {
                // LayerFS would fail to detach it, and then could not even commit it.
                return Err(format!("{shown} is still mounted, at {moved}"));
            }
            match layerfs.unmount(branch) {
                // LayerFS cannot end the Workspace of a mount that was detached by hand before
                // its daemon ends. A later prune does, from the note of `drop_branch`.
                Err(refusal) if state == State::Unmounted && force && !refusal.is_for_now() => {}
                done => done?,
            }
        }
    }
    if mounts::any_within(path)? {
        return Err(format!("something is still mounted in {shown}"));
    }
    // Only the empty folder below the mount, or files someone wrote while it was not mounted.
    let deleted = match force {
        true => fs::remove_dir_all(path),
        false => fs::remove_dir(path),
    };
    match deleted {
        Err(error) if error.kind() != ErrorKind::NotFound => {
            return Err(format!("{shown}: {error}"));
        }
        _ => {}
    }
    if layerfs.home().as_deref() == Some(&worktree.record.home) {
        repo.drop_branch(layerfs, store, branch)?;
        for pinned in &worktree.record.pinned {
            repo.drop_branch(layerfs, store, pinned)?;
        }
    }
    repo.unregister(path)
}

/// Where the mount of `worktree` is, if a parent folder was renamed.
fn moved(worktree: &Worktree) -> Result<Option<String>> {
    let Some(device) = &worktree.record.device else {
        return Ok(None);
    };
    let Some(path) = mounts::with_device(device)? else {
        return Ok(None);
    };
    // The kernel gives the number to a new mount once this one has ended. That one is dead, or
    // its `.git` names another worktree. A moved mount may have lost its `.git`.
    // Nor has the mount of an `add` that is running elsewhere, but only for a moment.
    let mut pointer = fs::read_to_string(path.join(".git"));
    for _ in 0..10 {
        if pointer.is_ok() || path == worktree.record.path {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
        pointer = fs::read_to_string(path.join(".git"));
    }
    let other = pointer
        .ok()
        .and_then(|text| {
            let git_dir = path.join(text.strip_prefix("gitdir:")?.trim());
            git_dir.canonicalize().ok()
        })
        .is_some_and(|git_dir| git_dir != worktree.git_dir);
    // Only a folder above a mount can be renamed, never the mount's own.
    let other = other || path.file_name() != worktree.record.path.file_name();
    if path == worktree.record.path || other || mounts::state(&path)? != State::Live {
        return Ok(None);
    }
    Ok(Some(path.display().to_string()))
}

/// Where the LayerFS files of a worktree are.
enum Data {
    /// In the home in use.
    Here,
    /// In the home of another program or setting, in this folder.
    Elsewhere(PathBuf),
    /// Not in this folder, where they were at the last mount. Version 0.1 did not record it.
    Missing(Option<PathBuf>),
    /// Nowhere: another home has taken the place of theirs.
    Gone,
}

fn data_of(layerfs: &LayerFs, worktree: &Worktree) -> Data {
    let Record { home, root, .. } = &worktree.record;
    if layerfs.home().as_ref() == Some(home) {
        return Data::Here;
    }
    let Some(root) = root else {
        return Data::Missing(None);
    };
    match home_in(root) {
        Ok(Some(there)) if there != *home => Data::Gone,
        Ok(None) if *root == layerfs.root() => Data::Gone,
        Ok(None) => Data::Missing(Some(root.clone())),
        // One that cannot be read is there.
        Ok(Some(_)) | Err(_) => Data::Elsewhere(root.clone()),
    }
}

/// Whether the files of `worktree` are a matter of another program or setting.
pub fn is_elsewhere(layerfs: &LayerFs, worktree: &Worktree) -> bool {
    matches!(
        data_of(layerfs, worktree),
        Data::Elsewhere(_) | Data::Missing(Some(_))
    )
}

fn wrong_home(layerfs: &LayerFs, worktree: &Worktree) -> String {
    let shown = worktree.record.path.display();
    match data_of(layerfs, worktree) {
        Data::Elsewhere(root) => format!(
            "the LayerFS data of {shown} is in {}, which another program or setting uses{}",
            root.display(),
            layerfs.hint("; set `layerfs.root` to that folder to work with it")
        ),
        Data::Missing(Some(root)) => format!(
            "the LayerFS data of {shown} was in {}, where it is not now; if it is gone, delete the \
             worktree with `git layerfs remove --force`",
            root.display()
        ),
        Data::Here | Data::Missing(None) | Data::Gone => format!(
            "the LayerFS data of {shown} is not here{}",
            layerfs.hint(
                " in the folder of `layerfs.root`; set that back, or use `remove --force` if the \
                 data is gone"
            )
        ),
    }
}

/// Delete a registration that has only the `.git` file Git wrote.
fn unregister_unrecorded(repo: &Repo, path: &Path) -> Result<()> {
    let shown = path.display();
    if mounts::any_within(path)? {
        return Err(format!("something is mounted in {shown}"));
    }
    if let Ok(files) = fs::read_dir(path) {
        for file in files.flatten() {
            if file.file_name() != ".git" {
                return Err(format!(
                    "{shown} has files, but `add` did not finish; move them away first"
                ));
            }
        }
    }
    repo.unregister(path)
}

pub fn prune(layerfs: &LayerFs, repository: Option<&Path>, prune: &args::Prune) -> Result<()> {
    let common = layerfs.git.common_dir(repository)?;
    // Git's own worktrees need not wait. Those of this tool have a lock that Git respects.
    let mut arguments = vec!["worktree", "prune"];
    if prune.dry_run {
        arguments.push("--dry-run");
    }
    if prune.verbose {
        arguments.push("--verbose");
    }
    layerfs.git.at(&common).run(&arguments)?;

    let repo = Repo::open_within(layerfs, common, SHORT_WAIT)?;
    let mut kept = 0_usize;
    let mut delete = |path: &Path, reason: &str, action: &dyn Fn() -> Result<()>| {
        if prune.dry_run || prune.verbose {
            log::info!("Removing {}: {reason}", path.display());
        }
        if !prune.dry_run
            && let Err(error) = action()
        {
            log::warn!("kept {}: {error}", path.display());
            kept += 1;
        }
    };
    for worktree in repo.recorded()? {
        let path = &worktree.record.path;
        if worktree.is_replaced() {
            log::warn!(
                "kept the registration of {}: something else is there now; move that away first",
                path.display()
            );
            continue;
        }
        let gone =
            matches!(path.symlink_metadata(), Err(error) if error.kind() == ErrorKind::NotFound);
        if is_elsewhere(layerfs, &worktree) {
            if gone {
                log::warn!(
                    "kept {}: {}",
                    path.display(),
                    wrong_home(layerfs, &worktree)
                );
            }
            continue;
        }
        let unfinished = worktree.record.files == Files::Adding && !is_ready(&worktree)?;
        if gone && moved(&worktree)?.is_none() && holds_changes(layerfs, &worktree)? {
            // Its folder is only the place of the mount: the files are in LayerFS.
            log::warn!(
                "kept {}: its folder is gone, but its files are still in LayerFS{}",
                path.display(),
                layerfs.hint(
                    "; put the folder back and run `git layerfs mount`, or use `remove --force`"
                )
            );
        } else if gone {
            delete(path, "its folder is gone", &|| {
                discard(layerfs, &repo, &worktree, true)
            });
        } else if unfinished {
            delete(path, "`add` did not finish", &|| {
                if mounts::state(path)? == State::Unmounted && has_pointer(path) {
                    // Git wrote it for `add`, which had not yet taken it away.
                    fs::remove_file(path.join(".git")).map_err(|error| error.to_string())?;
                }
                discard(layerfs, &repo, &worktree, false)
            });
        }
    }
    for path in repo.unrecorded()? {
        delete(&path, "`add` did not finish", &|| {
            unregister_unrecorded(&repo, &path)
        });
    }
    if !prune.dry_run && layerfs.home().is_some() {
        repo.drop_held_branches(layerfs)?;
    }
    match kept {
        0 => Ok(()),
        count => Err(format!("{count} could not be removed")),
    }
}

/// Whether LayerFS may hold files of `worktree` that Git does not have.
fn holds_changes(layerfs: &LayerFs, worktree: &Worktree) -> Result<bool> {
    let Record {
        home,
        store,
        branch,
        files,
        ..
    } = &worktree.record;
    if *files == Files::Adding {
        return Ok(false);
    }
    // They are gone, or the folder of `layerfs.root` was moved. Only a person knows.
    if layerfs.home().as_deref() != Some(home) {
        return Ok(true);
    }
    // A worktree with a stamp has been in a `sync` or a `gc`.
    let committed =
        matches!(files, Files::Detaching | Files::Detached) || worktree.record.stamp.is_some();
    Ok(committed || layerfs.knows(store, branch)?)
}

pub fn mount(layerfs: &LayerFs, mount: &args::Mount) -> Result<()> {
    let git = layerfs.git;
    match mount {
        args::Mount::All => mount_all(layerfs),
        args::Mount::One(path) => {
            // The folder of an unmounted worktree has no `.git`, so the current folder may not
            // say which repository it belongs to. The list lacks a repository that was moved.
            let mut repositories = layerfs.repositories()?;
            repositories.extend(git.common_dir(None).ok());
            for common in repositories.into_iter().filter(|common| common.is_dir()) {
                let repo = Repo::open(layerfs, common)?;
                if let Some(worktree) = repo.worktree(Path::new(path))? {
                    layerfs.prepare(&repo.common)?;
                    return mount_one(layerfs, worktree, false);
                }
            }
            Err(format!("{path} is not a worktree of git-layerfs"))
        }
    }
}

pub fn mount_all(layerfs: &LayerFs) -> Result<()> {
    let mut failed = 0_usize;
    let mut report = |what: &Path, done: Result<()>| {
        if let Err(error) = done {
            log::warn!("{}: {error}", what.display());
            failed += 1;
        }
    };
    for common in layerfs.repositories()? {
        if !common.is_dir() {
            log::warn!(
                "{} is gone{}",
                common.display(),
                layerfs.hint(
                    "; if the repository was moved, run `git layerfs mount <worktree>` in it once"
                )
            );
            continue;
        }
        let worktrees = Repo::open(layerfs, common.clone()).and_then(|repo| repo.recorded());
        let worktrees = match worktrees {
            Ok(worktrees) => worktrees,
            Err(error) => {
                report(&common, Err(error));
                continue;
            }
        };
        // The lock is free between two mounts, so that other commands need not wait for all.
        for listed in worktrees {
            if is_elsewhere(layerfs, &listed) {
                continue;
            }
            if listed.is_replaced() {
                log::warn!(
                    "{} is something else now, so its worktree is not mounted",
                    listed.record.path.display()
                );
                continue;
            }
            let path = listed.record.path;
            let done = Repo::open(layerfs, common.clone()).and_then(|repo| {
                let now = repo.worktrees()?;
                let same = |now: &Worktree| now.git_dir == listed.git_dir;
                now.into_iter()
                    .find(same)
                    .map_or(Ok(()), |worktree| mount_one(layerfs, worktree, false))
            });
            report(&path, done);
        }
    }
    match failed {
        0 => Ok(()),
        count => Err(format!("{count} could not be mounted")),
    }
}

/// Mount `worktree` unless it is mounted, and finish what an earlier command left undone. With
/// `quiet` it is no news that the files are those of the last commit.
pub fn mount_one(layerfs: &LayerFs, mut worktree: Worktree, quiet: bool) -> Result<()> {
    let path = worktree.record.path.clone();
    let shown = path.display();
    if layerfs.home().as_deref() != Some(&worktree.record.home) {
        return Err(wrong_home(layerfs, &worktree));
    }
    if is_ready(&worktree)? {
        worktree.set(Files::Kept)?;
    }
    if worktree.record.files == Files::Adding {
        return Err("`add` did not finish; use `remove --force` and add it again".to_owned());
    }
    match mounts::state(&path)? {
        State::Live => return settle(layerfs, &mut worktree, quiet),
        State::Foreign => return Err(format!("something else is mounted at {shown}")),
        State::Dead => mounts::detach_dead(&path)?,
        State::Unmounted => {
            if layerfs.knows(&worktree.record.store, &worktree.record.branch)? {
                if let Some(moved) = moved(&worktree)? {
                    return Err(format!("it is still mounted, at {moved}"));
                }
                save_detached(layerfs, &mut worktree)?;
            }
        }
    }
    match fs::create_dir(&path) {
        Err(error) if error.kind() != ErrorKind::AlreadyExists => {
            return Err(format!("{shown}: {error}"));
        }
        _ => {}
    }
    let mut files = fs::read_dir(&path).map_err(|error| format!("{shown}: {error}"))?;
    if files.next().is_some() {
        return Err(format!(
            "{shown} has files that were written while it was not mounted; move them away first"
        ));
    }
    if worktree.record.files == Files::Kept {
        worktree.set(Files::Mounting)?;
    }
    lock(&worktree)?;
    set_writable(&path, true)?;
    if let Err(error) = mount_files(layerfs, &mut worktree) {
        unlock(&worktree);
        return Err(match worktree.record.files {
            Files::Detached => format!(
                "it was unmounted without LayerFS, which cannot mount it again while its daemon \
                 runs; its changes are saved, and `mount` brings them back once the daemon has \
                 ended ({error})"
            ),
            _ => error,
        });
    }
    settle(layerfs, &mut worktree, quiet)
}

/// Make the empty folders of unmounted worktrees read-only until they are mounted.
///
/// Files written there meanwhile would keep the worktree from being mounted. This only reads the
/// mounts and the records, so a LayerFS that hangs does not delay it.
pub fn protect_unmounted(layerfs: &LayerFs) -> Result<()> {
    for common in layerfs.repositories()? {
        if common.is_dir()
            && let Err(error) = protect_in(layerfs, common.clone())
        {
            log::warn!("{}: {error}", common.display());
        }
    }
    Ok(())
}

fn protect_in(layerfs: &LayerFs, common: PathBuf) -> Result<()> {
    for worktree in Repo::open_within(layerfs, common, SHORT_WAIT)?.worktrees()? {
        let Record {
            path, files, home, ..
        } = &worktree.record;
        let is_ours = *files != Files::Adding && layerfs.home().as_ref() == Some(home);
        // One with files is not mounted over, and someone may still need them.
        if is_ours
            && !mounts::any_within(path)?
            && fs::read_dir(path).is_ok_and(|mut files| files.next().is_none())
        {
            set_writable(path, false)?;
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

/// Keep Git from changing anything until `settle` knows which files these are. A commit of the
/// files can have a `.git`, and then Git would take old ones for the user's latest. If this
/// program is killed, the lock stays, and the next `mount` goes on.
fn lock(worktree: &Worktree) -> Result<()> {
    let path = worktree.git_dir.join("index.lock");
    if is_locked(worktree) {
        return Ok(());
    }
    // A Git process that was cut off when the files went away leaves one too.
    let aside = worktree.git_dir.join(unique("before-mount.lock"));
    match fs::rename(&path, &aside) {
        Err(error) if error.kind() != ErrorKind::NotFound => {
            return Err(format!("{}: {error}", path.display()));
        }
        _ => {}
    }
    fs::write(&path, LOCK_REASON).map_err(|error| format!("{}: {error}", path.display()))
}

/// Whether the lock on the index is that of `lock`.
fn is_locked(worktree: &Worktree) -> bool {
    let path = worktree.git_dir.join("index.lock");
    fs::read(path).is_ok_and(|text| text == LOCK_REASON.as_bytes())
}

fn unlock(worktree: &Worktree) {
    if is_locked(worktree) {
        let _ = fs::remove_file(worktree.git_dir.join("index.lock"));
    }
}

/// Bring the files of a mounted worktree to `Kept`.
fn settle(layerfs: &LayerFs, worktree: &mut Worktree, quiet: bool) -> Result<()> {
    let current = worktree.is_current();
    match worktree.record.files.clone() {
        Files::Adding => return Ok(()),
        // `git worktree repair` writes `.git` again, which changes its time.
        Files::Kept if has_pointer(&worktree.record.path) => worktree.stamp_pointer()?,
        Files::Kept => {}
        Files::Detached => take_back(layerfs, worktree)?,
        Files::Detaching if current => take_back(layerfs, worktree)?,
        // Writing `.git` was the last step.
        Files::Mounting | Files::Restoring(_) if current => worktree.set(Files::Kept)?,
        Files::Restoring(folder) => restore(worktree, &folder)?,
        Files::Mounting | Files::Detaching => {
            // The files are those of a commit. Git has moved on if it has others checked out or
            // staged by now, and they would look like someone had reverted that.
            let state = worktree.snapshot().and_then(|snapshot| snapshot.state());
            if state.is_some() && state == Some(git_state(worktree)?) {
                write_pointer(worktree)?;
                worktree.set(Files::Kept)?;
                if !quiet {
                    log::warn!(
                        "{}: LayerFS had not kept the changes since they were last saved{}; the \
                         files are as they were then",
                        worktree.record.path.display(),
                        layerfs.hint(" by `sync` or `gc`")
                    );
                }
            } else {
                let folder = set_aside(worktree)?;
                worktree.set(Files::Restoring(folder.clone()))?;
                restore(worktree, &folder)?;
            }
        }
    }
    unlock(worktree);
    Ok(())
}

/// Save what `restore` replaces: the index, in a new folder of the Git directory that this
/// answers, and changes in the files, which can be nowhere else.
fn set_aside(worktree: &Worktree) -> Result<String> {
    let folder = unique("before-mount");
    let lost = worktree.git_dir.join(&folder);
    let saved = Repo::saved_folder(&worktree.record.common, &folder);
    fs::create_dir(&lost).map_err(|error| format!("{}: {error}", lost.display()))?;
    let copy = || -> Result<()> {
        let index = worktree.git_dir.join("index");
        if index.exists() {
            copy_index(&index, &lost.join("index"))?;
        }
        let snapshot = worktree.snapshot();
        let matching = snapshot.map_or_else(|| worktree.saved_index(), |known| known.index());
        copy_index(&matching, &lost.join("files-index"))?;
        show_all(worktree, &lost.join("files-index"))?;
        for path in replaced(worktree, &lost.join("files-index"))? {
            save_path(&worktree.record.path, &path, &saved)?;
        }
        Ok(())
    };
    if let Err(error) = copy() {
        let _ = fs::remove_dir_all(&lost);
        let _ = fs::remove_dir_all(&saved);
        return Err(format!(
            "the files are those that were last saved in LayerFS, and copying the changes in them \
             failed: {error}; mount it again when that is solved"
        ));
    }
    if saved.exists() {
        log::warn!(
            "{}: files with uncommitted changes, as they were last saved in LayerFS, are in {}",
            worktree.record.path.display(),
            saved.display()
        );
    }
    Ok(folder)
}

/// Take the marks off the entries of `index` that keep Git from looking at a file: the user's
/// `assume-unchanged` and `skip-worktree`. Their files have changes too, and a checkout fails or
/// leaves files out because of them. Files that a sparse checkout leaves out keep theirs.
fn show_all(worktree: &Worktree, index: &Path) -> Result<()> {
    let git = || worktree.on_files().env("GIT_INDEX_FILE", index);
    let sparse = is_sparse(worktree);
    let (mut assumed, mut skipped) = (Vec::new(), Vec::new());
    // Lines such as `H path`; a small letter is `assume-unchanged`.
    let listed = git().bytes(&["ls-files", "-v", "-z"])?;
    for line in listed.split_inclusive(|byte| *byte == 0) {
        let [tag, b' ', path @ .., 0] = line else {
            continue;
        };
        let name = || path.iter().copied().chain([0]);
        if tag.is_ascii_lowercase() {
            assumed.extend(name());
        }
        let file = worktree.record.path.join(OsStr::from_bytes(path));
        if tag.eq_ignore_ascii_case(&b'S') && (!sparse || file.symlink_metadata().is_ok()) {
            skipped.extend(name());
        }
    }
    for (mark, paths) in [
        ("--no-assume-unchanged", assumed),
        ("--no-skip-worktree", skipped),
    ] {
        if !paths.is_empty() {
            git().feed(&["update-index", mark, "-z", "--stdin"], &paths)?;
        }
    }
    Ok(())
}

/// Paths whose files a checkout of HEAD replaces although Git may not have them, when `index`
/// matches the files.
fn replaced(worktree: &Worktree, index: &Path) -> Result<Vec<PathBuf>> {
    let git = || worktree.on_files().env("GIT_INDEX_FILE", index);
    // It fails when a file has changed.
    let refresh = ["update-index", "-q", "--refresh"];
    let _ = git().output(&[&PLAIN_INDEX[..], &refresh].concat());
    let changed = ["diff-files", "--name-only", "--ignore-submodules=all", "-z"];
    let mut paths = git().paths(&changed)?;
    // Files that Git did not track then, and does now.
    let since = ["diff-index", "--cached", "--name-only", "--diff-filter=D"];
    let since = [&since[..], &["--ignore-submodules=all", "-z", "HEAD"]].concat();
    // There is no HEAD on a branch without commits.
    paths.extend(git().paths(&since).unwrap_or_default());
    Ok(paths)
}

/// Copy the file at `path` below `from`, or the file that is in the place of one of its folders,
/// to the same place below `to`.
fn save_path(from: &Path, path: &Path, to: &Path) -> Result<()> {
    let mut found = PathBuf::new();
    for part in path {
        found.push(part);
        let source = from.join(&found);
        let kind = match source.symlink_metadata() {
            Ok(file) => file.file_type(),
            Err(error)
                if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) =>
            {
                return Ok(());
            }
            Err(error) => return Err(format!("{}: {error}", source.display())),
        };
        if kind.is_dir() {
            continue;
        }
        let target = to.join(&found);
        // It is in the place of a folder of several paths.
        if target.symlink_metadata().is_ok() {
            return Ok(());
        }
        let copy = || {
            fs::create_dir_all(target.parent().unwrap_or(to))?;
            if kind.is_symlink() {
                std::os::unix::fs::symlink(fs::read_link(&source)?, &target)
            } else if kind.is_file() {
                fs::copy(&source, &target).map(drop)
            } else {
                Ok(())
            }
        };
        return copy().map_err(|error| format!("{}: {error}", source.display()));
    }
    // A folder where HEAD has a file.
    let folder = from.join(&found);
    let entries =
        fs::read_dir(&folder).map_err(|error| format!("{}: {error}", folder.display()))?;
    for entry in entries {
        let entry = entry.map_err(|error| format!("{}: {error}", folder.display()))?;
        save_path(from, &found.join(entry.file_name()), to)?;
    }
    Ok(())
}

/// What Git has checked out and staged in `worktree`: HEAD, a hash of the index, and what has
/// stopped halfway.
pub fn git_state(worktree: &Worktree) -> Result<String> {
    // It fails on a branch without commits.
    let head = ["rev-parse", "--verify", "--quiet", "HEAD"];
    let head = worktree.on_files().output(&head).unwrap_or_default();
    // `-v` tells which files Git does not look at.
    let staged = worktree
        .on_files()
        .bytes(&["ls-files", "-v", "--stage", "-z"])?;
    // FNV-1a: the standard library's hash can differ in the next build.
    let hash = staged.iter().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
    });
    let stopped = STOPPED.iter().filter(|name| {
        let path = worktree.git_dir.join(name);
        path.symlink_metadata().is_ok()
    });
    let stopped = stopped.copied().collect::<Vec<_>>().join(",");
    Ok(format!("{head} {hash:x} {stopped}"))
}

/// Make the Branch as after `add` again: without `.git`, which it got in `save_detached`.
fn take_back(layerfs: &LayerFs, worktree: &mut Worktree) -> Result<()> {
    if worktree.record.files != Files::Detached {
        worktree.set(Files::Detached)?;
    }
    remove_pointer(worktree)?;
    save_files(layerfs, worktree)?;
    // They are of earlier commits, and this one has no `.git`.
    worktree.drop_snapshots(None)?;
    write_pointer(worktree)?;
    worktree.set(Files::Kept)
}

/// Make the files those of HEAD. LayerFS has only those of the Branch's last commit, such as
/// the ones of `add`. Under a HEAD that has moved they would look like someone had reverted the
/// commits since.
fn restore(worktree: &mut Worktree, folder: &str) -> Result<()> {
    let lost = worktree.git_dir.join(folder);
    // From here on the folder is no worktree for Git, until all is done.
    remove_pointer(worktree)?;
    // So a lock that is not ours is from a Git process that was killed, maybe in the last try.
    lock(worktree)?;
    let mut stopped = false;
    for name in STOPPED {
        match fs::rename(worktree.git_dir.join(name), lost.join(name)) {
            Ok(()) => stopped = true,
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(format!("{name}: {error}")),
        }
    }
    // On a branch without commits, what is staged takes the place of HEAD.
    let tree = worktree.on_git_dir().output(&["rev-parse", "HEAD^{tree}"]);
    let tree = tree.or_else(|_| {
        worktree
            .on_git_dir()
            .env("GIT_INDEX_FILE", lost.join("index"))
            .output(&["write-tree"])
    })?;
    let index = worktree.git_dir.join("index");
    copy_index(&lost.join("files-index"), &index)?;
    unlock(worktree);
    check_out(worktree, &tree)?;
    write_pointer(worktree)?;
    worktree.set(Files::Kept)?;
    let _ = fs::remove_file(lost.join("files-index"));
    let more = match stopped {
        true => " and the state of the merge or rebase that had stopped",
        false => "",
    };
    log::warn!(
        "{}: LayerFS had not kept the changes since the last commit; the files are \
         a fresh checkout of HEAD. The index of before{more} is in {}",
        worktree.record.path.display(),
        lost.display()
    );
    Ok(())
}

/// Save the changes of a Workspace whose mount was detached by hand while its daemon runs on.
/// LayerFS can neither end such a Workspace nor mount its path again before that daemon ends.
/// Nothing is dropped here: without a daemon LayerFS may still have the changes.
fn save_detached(layerfs: &LayerFs, worktree: &mut Worktree) -> Result<()> {
    let before = worktree.record.files.clone();
    match before {
        Files::Kept | Files::Mounting => worktree.set(Files::Detaching)?,
        // A command that was cut off did not say whether it had saved them.
        Files::Detaching | Files::Detached => {}
        // Not the user's files yet.
        Files::Adding | Files::Restoring(_) => return Ok(()),
    }
    let branch = &worktree.record.branch;
    match layerfs.commit(branch, "saved after a detach") {
        Ok(()) => worktree.set(Files::Detached),
        // Its daemon is gone, or refuses; then it refuses the mount that follows too.
        Err(_) => worktree.set(before),
    }
}

/// Mount the worktree's Branch at its folder.
pub(crate) fn mount_files(layerfs: &LayerFs, worktree: &mut Worktree) -> Result<()> {
    let Record {
        common,
        store,
        branch,
        path,
        ..
    } = &worktree.record;
    layerfs.mount(common, store, branch, path)?;
    worktree.record.device = mounts::device(path)?;
    worktree.record.root = Some(layerfs.root());
    worktree.save()
}

/// Commit the files to the worktree's LayerFS Branch, with the index that matches them. The
/// folder must have no `.git`; see [`Files`].
pub(crate) fn save_files(layerfs: &LayerFs, worktree: &Worktree) -> Result<()> {
    layerfs.commit(&worktree.record.branch, "git-layerfs")?;
    worktree.keep_index(&worktree.saved_index())
}

/// Make the files and the index those of `tree`, writing only files that differ from the index.
pub(crate) fn check_out(worktree: &Worktree, tree: &str) -> Result<()> {
    let command = ["read-tree", "-u", "--reset", tree];
    worktree
        .on_files()
        .run(&[&PLAIN_INDEX[..], &command].concat())
}

/// Write the `.git` file that makes the folder a worktree.
pub(crate) fn write_pointer(worktree: &Worktree) -> Result<()> {
    let path = worktree.pointer();
    let text = format!("gitdir: {}\n", worktree.git_dir.display());
    fs::write(&path, text).map_err(|error| format!("{}: {error}", path.display()))?;
    worktree.stamp_pointer()
}

pub(crate) fn remove_pointer(worktree: &Worktree) -> Result<()> {
    let path = worktree.pointer();
    match fs::remove_file(&path) {
        Err(error) if error.kind() != ErrorKind::NotFound => {
            Err(format!("{}: {error}", path.display()))
        }
        _ => Ok(()),
    }
}

/// Whether Git leaves files of HEAD out of the folder.
pub fn is_sparse(worktree: &Worktree) -> bool {
    let setting = ["config", "--type=bool", "--get", "core.sparseCheckout"];
    worktree
        .on_git_dir()
        .output(&setting)
        .is_ok_and(|value| value == "true")
}

/// Whether an `add` that was killed had only to record that it was done.
fn is_ready(worktree: &Worktree) -> Result<bool> {
    let path = &worktree.record.path;
    Ok(worktree.record.files == Files::Adding
        && mounts::state(path)? == State::Live
        && has_pointer(path))
}

fn has_pointer(path: &Path) -> bool {
    path.join(".git").symlink_metadata().is_ok()
}

pub(crate) fn local_branches(repo: &Repo) -> Result<HashSet<String>> {
    let arguments = ["for-each-ref", "--format=%(refname)", "refs/heads"];
    let text = repo.on_common().output(&arguments)?;
    Ok(text.lines().map(str::to_owned).collect())
}

/// Find `(common_git_dir, git_dir)` for a `git-layerfs` worktree matching or containing `path`
/// without waiting on repository locks.
pub(crate) fn find_containing(
    layerfs: &LayerFs,
    path: &Path,
    allow_subpath: bool,
) -> Result<Option<(PathBuf, PathBuf)>> {
    let candidates = meanings(path).collect::<Vec<_>>();
    if candidates.is_empty() {
        return Ok(None);
    }
    let mut repositories = layerfs.repositories()?;
    if let Ok(common) = layerfs.git.common_dir(Some(path))
        && !repositories.contains(&common)
    {
        repositories.push(common);
    }
    for common in repositories {
        let folder = common.join("worktrees");
        let Ok(entries) = fs::read_dir(&folder) else {
            continue;
        };
        for entry in entries.flatten() {
            let git_dir = entry.path();
            if !git_dir.join("layerfs.json").is_file() {
                continue;
            }
            let Some(registered) = folder_of(&git_dir) else {
                continue;
            };
            let hit = candidates.iter().any(|candidate| {
                if allow_subpath {
                    candidate.starts_with(&registered)
                } else {
                    candidate == &registered
                }
            });
            if hit {
                return Ok(Some((common, git_dir)));
            }
        }
    }
    Ok(None)
}

/// Remove workspace-crate Cargo fingerprints inherited from another branch's warm `target/` so
/// Cargo recompiles local crates against the checked-out sources while keeping dependency artifacts.
fn forget_cargo_workspace_fingerprints(worktree_root: &Path) {
    let fingerprints = worktree_root.join("target/debug/.fingerprint");
    if !fingerprints.is_dir() {
        return;
    }
    let mut crates = HashSet::new();
    collect_cargo_package_names(worktree_root, 0, &mut crates);
    if crates.is_empty() {
        return;
    }
    let Ok(entries) = fs::read_dir(&fingerprints) else {
        return;
    };
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().into_string().ok() else {
            continue;
        };
        let Some((prefix, hash)) = name.rsplit_once('-') else {
            continue;
        };
        if hash.len() == 16
            && hash.bytes().all(|b| b.is_ascii_hexdigit())
            && (crates.contains(prefix) || crates.contains(&prefix.replace('-', "_")))
        {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

fn collect_cargo_package_names(dir: &Path, depth: usize, names: &mut HashSet<String>) {
    let manifest = dir.join("Cargo.toml");
    if let Ok(text) = fs::read_to_string(&manifest) {
        let mut in_package = false;
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with('[') {
                in_package = trimmed == "[package]";
            } else if in_package
                && let Some(rest) = trimmed.strip_prefix("name")
                && let Some(eq) = rest.trim_start().strip_prefix('=')
            {
                let value = eq.trim().trim_matches('"').trim_matches('\'');
                if !value.is_empty() {
                    names.insert(value.to_owned());
                    names.insert(value.replace('_', "-"));
                }
                break;
            }
        }
    }
    if depth >= 3 {
        return;
    }
    for subdir in ["crates", "bins", "packages", "libs"] {
        let candidate = if depth == 0 {
            dir.join(subdir)
        } else {
            continue;
        };
        collect_subdirs(&candidate, depth + 1, names);
    }
    if depth > 0 {
        collect_subdirs(dir, depth + 1, names);
    }
}

fn collect_subdirs(dir: &Path, next_depth: usize, names: &mut HashSet<String>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_cargo_package_names(&path, next_depth, names);
        }
    }
}
