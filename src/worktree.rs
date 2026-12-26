//! The commands.

use std::collections::HashSet;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::time::{Duration, SystemTime};

use crate::args;
use crate::layerfs::{LayerFs, unique};
use crate::mounts::{self, State};
use crate::repo::{Files, LOCK_REASON, Record, Repo, Worktree, copy_index};
use crate::{Result, git};

/// How long `prune` waits for another command. Callers give it little time.
const PRUNE_WAIT: Duration = Duration::from_secs(5);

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

pub fn add(add: &args::Add) -> Result<()> {
    let layerfs = LayerFs::from_config()?;
    let repo = Repo::open(git::common_dir()?)?;
    let (home, store) = repo.store(&layerfs)?;
    let branches = local_branches(&repo)?;

    let mut arguments = vec!["worktree", "add"];
    arguments.extend(["--no-checkout", "--lock", "--reason", LOCK_REASON]);
    arguments.extend(add.options.iter().map(String::as_str));
    arguments.extend(["--", &add.path]);
    arguments.extend(add.commit.as_deref());
    git::run(git::here(), &arguments)?;

    let path = Path::new(&add.path)
        .canonicalize()
        .map_err(|error| format!("{}: {error}", add.path))?;
    let git_dir = git::output(git_in(&path), &["rev-parse", "--absolute-git-dir"])?;
    let mut worktree = Worktree {
        git_dir: git_dir.into(),
        record: Record {
            common: repo.common.clone(),
            home,
            store,
            branch: unique("w"),
            path,
            device: None,
            files: Files::Adding,
        },
    };
    if let Err(cause) = fill(&layerfs, &repo, &mut worktree) {
        let head = git::output(git::at(&worktree.git_dir), &["symbolic-ref", "-q", "HEAD"]);
        if let Err(error) = discard(&layerfs, &repo, &worktree, true) {
            return Err(format!(
                "{cause}\nand cleaning up failed: {error}\nrun `git layerfs remove --force {}`",
                worktree.record.path.display()
            ));
        }
        if let Some(created) = head.ok().filter(|head| !branches.contains(head)) {
            let _ = git::run(git::at(&repo.common), &["update-ref", "-d", &created]);
        }
        return Err(cause);
    }

    // The hook can run for long, and can call this program.
    drop(repo);
    let head = git::output(git::at(&worktree.git_dir), &["rev-parse", "HEAD"])?;
    let zero = "0".repeat(head.len());
    let hook = ["hook", "run", "--ignore-missing", "post-checkout", "--"];
    let hook = [&hook[..], &[&zero, &head, "1"]].concat();
    if let Err(error) = git::run(git_in(&worktree.record.path), &hook) {
        eprintln!("git-layerfs: warning: {error}");
    }
    Ok(())
}

/// Put the files of a new registration's HEAD into LayerFS and mount them.
fn fill(layerfs: &LayerFs, repo: &Repo, worktree: &mut Worktree) -> Result<()> {
    worktree.save()?;
    let tree = git::output(git::at(&worktree.git_dir), &["rev-parse", "HEAD^{tree}"])?;
    let base = repo.base_for(&tree)?;
    let from = base.as_ref().map_or("main", |base| &base.branch);
    layerfs.fork(&worktree.record.store, &worktree.record.branch, from)?;

    let pointer = worktree.record.path.join(".git");
    fs::remove_file(&pointer).map_err(|error| format!("{}: {error}", pointer.display()))?;
    mount_files(layerfs, worktree)?;
    if let Some(base) = &base {
        copy_index(&repo.base_index(base), &worktree.git_dir.join("index"))?;
    }
    check_out(worktree)?;
    save_files(layerfs, worktree)?;

    // A sparse checkout leaves files out, so other worktrees cannot start from it.
    // Never replace a warm base with a cold checkout.
    let sparse = git::output(
        git::at(&worktree.git_dir),
        &["config", "--type=bool", "--get", "core.sparseCheckout"],
    )
    .is_ok_and(|value| value == "true");
    let inherited_warm = base.as_ref().is_some_and(|base| base.warm);
    if !sparse && base.as_ref().is_none_or(|base| base.tree != tree) {
        let existing_warm = base.is_none() && repo.has_warm_base()?;
        if !existing_warm {
            repo.replace_base(layerfs, worktree, &tree, inherited_warm)?;
        }
    }
    write_pointer(worktree)?;
    worktree.set(Files::Kept)
}

pub fn remove(remove: &args::Remove, arguments: &[String]) -> Result<()> {
    let layerfs = LayerFs::from_config()?;
    let repo = Repo::open(git::common_dir()?)?;
    let Some(worktree) = repo.worktree(&remove.path)? else {
        let paths = crate::repo::candidates(&remove.path);
        if let Some(path) = repo
            .unrecorded()?
            .into_iter()
            .find(|path| paths.contains(path))
        {
            return unregister_unrecorded(&repo, &path);
        }
        drop(repo);
        return git::pass_through("remove", arguments);
    };
    let path = &worktree.record.path;
    let locked = worktree.git_dir.join("locked");
    let reason = fs::read_to_string(&locked).unwrap_or_default();
    if locked.exists() && reason.trim_end() != LOCK_REASON {
        return Err(format!("{} is locked: {reason}", path.display()));
    }
    if !remove.force {
        check_clean(&worktree)?;
    }
    discard(&layerfs, &repo, &worktree, remove.force)
}

/// Refuse a worktree that holds something only it has.
fn check_clean(worktree: &Worktree) -> Result<()> {
    let path = &worktree.record.path;
    let shown = path.display();
    if mounts::state(path)? != State::Live || worktree.record.files != Files::Kept {
        return Err(format!(
            "{shown} is not mounted, so its changes cannot be checked; mount it or use --force"
        ));
    }
    // Commits made in a submodule are in this worktree's Git directory, and maybe only there.
    if worktree.git_dir.join("modules").exists() {
        return Err(format!(
            "{shown} contains submodules; use --force to delete it with their commits"
        ));
    }
    let status = [
        "status",
        "--porcelain",
        "--untracked-files=normal",
        "--ignore-submodules=none",
    ];
    if git::output(git_in(path), &status)?.is_empty() {
        return Ok(());
    }
    Err(format!(
        "{shown} has modified or untracked files; use --force to delete it"
    ))
}

/// Unmount `worktree` and delete it everywhere. When its files cannot be unmounted, nothing is
/// deleted.
fn discard(layerfs: &LayerFs, repo: &Repo, worktree: &Worktree, force: bool) -> Result<()> {
    let Record {
        store,
        branch,
        path,
        ..
    } = &worktree.record;
    let shown = path.display();
    let state = mounts::state(path)?;
    if layerfs.home().as_deref() != Some(&worktree.record.home) {
        if state != State::Unmounted || !force {
            return Err(wrong_home(worktree));
        }
        // Its LayerFS data was deleted, so only the registration is left.
    } else {
        match state {
            State::Foreign => return Err(format!("{shown} is not a LayerFS mount")),
            State::Live => layerfs.unmount(branch)?,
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
                Err(_) if state == State::Unmounted && force => {}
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
    let other = fs::read_to_string(path.join(".git"))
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

fn wrong_home(worktree: &Worktree) -> String {
    format!(
        "the LayerFS data of {} is not in the folder of `layerfs.root`; set that back, or use \
         `remove --force` if the data is gone",
        worktree.record.path.display()
    )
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

pub fn prune(prune: &args::Prune) -> Result<()> {
    let layerfs = LayerFs::from_config()?;
    let repo = Repo::open_within(git::common_dir()?, PRUNE_WAIT)?;
    let mut kept = 0_usize;
    let mut delete = |path: &Path, reason: &str, action: &dyn Fn() -> Result<()>| {
        if prune.dry_run || prune.verbose {
            eprintln!("Removing {}: {reason}", path.display());
        }
        if !prune.dry_run
            && let Err(error) = action()
        {
            eprintln!("git-layerfs: kept {}: {error}", path.display());
            kept += 1;
        }
    };
    for worktree in repo.worktrees()? {
        let path = &worktree.record.path;
        let gone =
            matches!(path.symlink_metadata(), Err(error) if error.kind() == ErrorKind::NotFound);
        let unfinished = worktree.record.files == Files::Adding && !is_ready(&worktree)?;
        if gone && moved(&worktree)?.is_none() && holds_changes(&layerfs, &worktree)? {
            // Its folder is only the place of the mount: the files are in LayerFS.
            eprintln!(
                "git-layerfs: kept {}: its folder is gone, but its files are still in LayerFS; \
                 put the folder back and run `git layerfs mount`, or use `remove --force`",
                path.display()
            );
        } else if gone {
            delete(path, "its folder is gone", &|| {
                discard(&layerfs, &repo, &worktree, true)
            });
        } else if unfinished {
            delete(path, "`add` did not finish", &|| {
                if mounts::state(path)? == State::Unmounted && has_pointer(path) {
                    // Git wrote it for `add`, which had not yet taken it away.
                    fs::remove_file(path.join(".git")).map_err(|error| error.to_string())?;
                }
                discard(&layerfs, &repo, &worktree, false)
            });
        }
    }
    for path in repo.unrecorded()? {
        delete(&path, "`add` did not finish", &|| {
            unregister_unrecorded(&repo, &path)
        });
    }
    let mut arguments = vec!["worktree", "prune"];
    if prune.dry_run {
        arguments.push("--dry-run");
    } else if layerfs.home().is_some() {
        repo.drop_held_branches(&layerfs)?;
    }
    if prune.verbose {
        arguments.push("--verbose");
    }
    git::run(git::at(&repo.common), &arguments)?;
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
    if *files == Files::Adding || layerfs.home().as_deref() != Some(home) {
        return Ok(false);
    }
    Ok(matches!(files, Files::Detaching | Files::Detached) || layerfs.knows(store, branch)?)
}

pub fn mount(mount: &args::Mount) -> Result<()> {
    let layerfs = LayerFs::from_config()?;
    match mount {
        args::Mount::All => mount_all(&layerfs),
        args::Mount::One(path) => {
            // The folder of an unmounted worktree has no `.git`, so the current folder may not
            // say which repository it belongs to. The list lacks a repository that was moved.
            let mut repositories = layerfs.repositories()?;
            repositories.extend(git::common_dir().ok());
            for common in repositories.into_iter().filter(|common| common.is_dir()) {
                let repo = Repo::open(common)?;
                if let Some(worktree) = repo.worktree(path)? {
                    layerfs.prepare(&repo.common)?;
                    return mount_one(&layerfs, worktree);
                }
            }
            Err(format!("{path} is not a worktree of git-layerfs"))
        }
    }
}

fn mount_all(layerfs: &LayerFs) -> Result<()> {
    let mut failed = 0_usize;
    let mut report = |what: &Path, done: Result<()>| {
        if let Err(error) = done {
            eprintln!("git-layerfs: {}: {error}", what.display());
            failed += 1;
        }
    };
    for common in layerfs.repositories()? {
        if !common.is_dir() {
            eprintln!(
                "git-layerfs: {} is gone; if the repository was moved, run `git layerfs mount \
                 <worktree>` in it once",
                common.display()
            );
            continue;
        }
        let worktrees = Repo::open(common.clone()).and_then(|repo| repo.worktrees());
        let worktrees = match worktrees {
            Ok(worktrees) => worktrees,
            Err(error) => {
                report(&common, Err(error));
                continue;
            }
        };
        // The lock is free between two mounts, so that other commands need not wait for all.
        for listed in worktrees {
            let path = listed.record.path;
            let done = Repo::open(common.clone()).and_then(|repo| {
                let now = repo.worktrees()?;
                let same = |now: &Worktree| now.git_dir == listed.git_dir;
                now.into_iter()
                    .find(same)
                    .map_or(Ok(()), |worktree| mount_one(layerfs, worktree))
            });
            report(&path, done);
        }
    }
    match failed {
        0 => Ok(()),
        count => Err(format!("{count} could not be mounted")),
    }
}

/// Mount `worktree` unless it is mounted, and finish what an earlier command left undone.
fn mount_one(layerfs: &LayerFs, mut worktree: Worktree) -> Result<()> {
    let path = worktree.record.path.clone();
    let shown = path.display();
    if layerfs.home().as_deref() != Some(&worktree.record.home) {
        return Err(wrong_home(&worktree));
    }
    if is_ready(&worktree)? {
        worktree.set(Files::Kept)?;
    }
    if worktree.record.files == Files::Adding {
        return Err("`add` did not finish; use `remove --force` and add it again".to_owned());
    }
    match mounts::state(&path)? {
        State::Live => return settle(layerfs, &mut worktree),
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
    mount_files(layerfs, &mut worktree).map_err(|error| match worktree.record.files {
        Files::Detached => format!(
            "it was unmounted without LayerFS, which cannot mount it again while its daemon \
             runs; its changes are saved, and `mount` brings them back once the daemon has \
             ended ({error})"
        ),
        _ => error,
    })?;
    if has_pointer(&path) {
        set_lock_aside(&worktree)?;
    }
    settle(layerfs, &mut worktree)
}

/// Move away the `index.lock` that a Git process left when the files went away under it. Git
/// refuses every command while it is there.
fn set_lock_aside(worktree: &Worktree) -> Result<()> {
    let lock = worktree.git_dir.join("index.lock");
    let aside = worktree.git_dir.join(unique("before-mount.lock"));
    match fs::rename(&lock, &aside) {
        Err(error) if error.kind() != ErrorKind::NotFound => {
            Err(format!("{}: {error}", lock.display()))
        }
        _ => Ok(()),
    }
}

/// Bring the files of a mounted worktree to `Kept`.
fn settle(layerfs: &LayerFs, worktree: &mut Worktree) -> Result<()> {
    let kept = has_pointer(&worktree.record.path);
    match worktree.record.files.clone() {
        Files::Adding | Files::Kept => Ok(()),
        Files::Mounting if kept => worktree.set(Files::Kept),
        Files::Detached => take_back(layerfs, worktree),
        Files::Detaching if kept => take_back(layerfs, worktree),
        Files::Mounting | Files::Detaching => {
            let folder = unique("before-mount");
            let lost = worktree.git_dir.join(&folder);
            fs::create_dir(&lost).map_err(|error| format!("{}: {error}", lost.display()))?;
            let index = worktree.git_dir.join("index");
            if index.exists() {
                copy_index(&index, &lost.join("index"))?;
            }
            worktree.set(Files::Restoring(folder.clone()))?;
            restore(worktree, &folder)
        }
        // Writing `.git` was the last step.
        Files::Restoring(_) if kept => worktree.set(Files::Kept),
        Files::Restoring(folder) => restore(worktree, &folder),
    }
}

/// Make the Branch as after `add` again: without `.git`, which it got in `save_detached`.
fn take_back(layerfs: &LayerFs, worktree: &mut Worktree) -> Result<()> {
    if worktree.record.files != Files::Detached {
        worktree.set(Files::Detached)?;
    }
    let pointer = worktree.record.path.join(".git");
    match fs::remove_file(&pointer) {
        Err(error) if error.kind() != ErrorKind::NotFound => {
            return Err(format!("{}: {error}", pointer.display()));
        }
        _ => {}
    }
    save_files(layerfs, worktree)?;
    write_pointer(worktree)?;
    worktree.set(Files::Kept)
}

/// Make the files those of HEAD. LayerFS has only those of the Branch's last commit, such as
/// the ones of `add`. Under a HEAD that has moved they would look like someone had reverted the
/// commits since.
fn restore(worktree: &mut Worktree, folder: &str) -> Result<()> {
    let lost = worktree.git_dir.join(folder);
    let mut stopped = false;
    // A Git process that was cut off leaves `index.lock`, and Git then refuses every command.
    for name in STOPPED.iter().chain(&["index.lock"]) {
        match fs::rename(worktree.git_dir.join(name), lost.join(name)) {
            Ok(()) => stopped |= *name != "index.lock",
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(format!("{name}: {error}")),
        }
    }
    copy_index(&worktree.saved_index(), &worktree.git_dir.join("index"))?;
    check_out(worktree)?;
    write_pointer(worktree)?;
    worktree.set(Files::Kept)?;
    let more = match stopped {
        true => " and the state of the merge or rebase that had stopped",
        false => "",
    };
    eprintln!(
        "git-layerfs: {}: LayerFS had not kept the changes since the last commit; the files are \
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
fn mount_files(layerfs: &LayerFs, worktree: &mut Worktree) -> Result<()> {
    let Record {
        store,
        branch,
        path,
        ..
    } = &worktree.record;
    layerfs.mount(store, branch, branch, path)?;
    worktree.record.device = mounts::device(path)?;
    worktree.save()
}

/// Commit the files to the worktree's LayerFS Branch, with the index that matches them. The
/// folder must have no `.git`; see [`Files`].
fn save_files(layerfs: &LayerFs, worktree: &Worktree) -> Result<()> {
    layerfs.commit(&worktree.record.branch, "git-layerfs")?;
    copy_index(&worktree.git_dir.join("index"), &worktree.saved_index())
}

/// Make the files and the index those of HEAD, writing only files that differ from the index.
fn check_out(worktree: &Worktree) -> Result<()> {
    // The index is copied to other worktrees, so nothing in it may depend on this one.
    let settings = [
        "-c",
        "core.splitIndex=false",
        "-c",
        "core.untrackedCache=false",
        "-c",
        "core.fsmonitor=false",
    ];
    let command = ["read-tree", "-u", "--reset", "HEAD"];
    git::run(
        git::in_worktree(&worktree.git_dir, &worktree.record.path),
        &[&settings[..], &command].concat(),
    )
}

/// Write the `.git` file that makes the folder a worktree.
fn write_pointer(worktree: &Worktree) -> Result<()> {
    let path = worktree.record.path.join(".git");
    let text = format!("gitdir: {}\n", worktree.git_dir.display());
    fs::write(&path, text).map_err(|error| format!("{}: {error}", path.display()))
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

/// Promote the build output (ignored files such as `target/`) of a mounted worktree into the
/// repository's shared shallow base Branch, with tracked files reset cleanly to `HEAD` and
/// untracked non-ignored files removed.
pub fn warm(warm: &args::Warm) -> Result<()> {
    let layerfs = LayerFs::from_config()?;
    let repo = Repo::open(git::common_dir()?)?;
    let Some(worktree) = repo.worktree(&warm.path)? else {
        return Err(format!("{} is not a worktree of git-layerfs", warm.path));
    };
    let path = &worktree.record.path;
    if mounts::state(path)? != State::Live || worktree.record.files != Files::Kept {
        return Err(format!(
            "{} is not mounted; run `git layerfs mount {}` first",
            path.display(),
            path.display()
        ));
    }
    let store = &worktree.record.store;
    layerfs.commit_if_dirty(&worktree.record.branch, "git-layerfs warm")?;
    let tree = git::output(git::at(&worktree.git_dir), &["rev-parse", "HEAD^{tree}"])?;

    let staging = unique("warm");
    layerfs.fork_shallow(store, &staging, &worktree.record.branch)?;
    let mount_dir = repo.scratch_dir().join(&staging);
    let temp_index = repo.scratch_dir().join(format!("{staging}.index"));
    fs::create_dir(&mount_dir).map_err(|error| format!("{}: {error}", mount_dir.display()))?;

    let prepared = (|| -> Result<String> {
        layerfs.mount(store, &staging, &staging, &mount_dir)?;
        let pointer = mount_dir.join(".git");
        match fs::remove_file(&pointer) {
            Err(error) if error.kind() != ErrorKind::NotFound => {
                return Err(format!("{}: {error}", pointer.display()));
            }
            _ => {}
        }
        let seed_index = worktree.git_dir.join("index");
        if seed_index.exists() {
            copy_index(&seed_index, &temp_index)?;
        }
        let settings = [
            "-c",
            "core.splitIndex=false",
            "-c",
            "core.untrackedCache=false",
            "-c",
            "core.fsmonitor=false",
        ];
        let mut reset_cmd = git::in_worktree(&worktree.git_dir, &mount_dir);
        reset_cmd.env("GIT_INDEX_FILE", &temp_index);
        git::run(
            reset_cmd,
            &[&settings[..], &["read-tree", "-u", "--reset", &tree]].concat(),
        )?;
        // Remove untracked non-ignored files so new worktrees start with clean `git status`,
        // while keeping ignored build caches (such as `target/` and `node_modules/`).
        let mut clean_cmd = git::in_worktree(&worktree.git_dir, &mount_dir);
        clean_cmd.env("GIT_INDEX_FILE", &temp_index);
        git::run(clean_cmd, &["clean", "-fd", "--quiet"])?;

        let committed = layerfs.commit_if_dirty(&staging, "git-layerfs warm base")?;
        layerfs.unmount(&staging)?;
        if committed {
            let final_base = unique("base");
            layerfs.fork_shallow(store, &final_base, &staging)?;
            repo.drop_branch(&layerfs, store, &staging)?;
            Ok(final_base)
        } else {
            Ok(staging.clone())
        }
    })();

    if prepared.is_err() {
        let _ = layerfs.unmount(&staging);
        let _ = repo.drop_branch(&layerfs, store, &staging);
    }
    let _ = fs::remove_dir(&mount_dir);

    let base_branch = match prepared {
        Ok(branch) => branch,
        Err(error) => {
            let _ = fs::remove_file(&temp_index);
            return Err(error);
        }
    };
    let installed = repo.install_base(&layerfs, store, base_branch, &temp_index, &tree, true);
    let _ = fs::remove_file(&temp_index);
    installed
}

/// Commit mounted worktrees so LayerFS deduplicates changed build output into the Store and
/// shrinks their overlays online.
pub fn sync(sync: &args::Sync) -> Result<()> {
    let layerfs = LayerFs::from_config()?;
    match &sync.target {
        args::SyncTarget::All => {
            let mut failed = 0_usize;
            for common in layerfs.repositories()? {
                if !common.is_dir() {
                    continue;
                }
                let Ok(repo) = Repo::open(common) else {
                    failed += 1;
                    continue;
                };
                for worktree in repo.worktrees().unwrap_or_default() {
                    if let Err(error) = sync_one(&layerfs, &worktree, sync.min_mb, sync.idle_secs) {
                        eprintln!("git-layerfs: {}: {error}", worktree.record.path.display());
                        failed += 1;
                    }
                }
            }
            match failed {
                0 => Ok(()),
                count => Err(format!("{count} could not be synced")),
            }
        }
        args::SyncTarget::One(path) => {
            let repo = Repo::open(git::common_dir()?)?;
            let Some(worktree) = repo.worktree(path)? else {
                return Err(format!("{path} is not a worktree of git-layerfs"));
            };
            sync_one(&layerfs, &worktree, sync.min_mb, sync.idle_secs)
        }
    }
}

fn sync_one(layerfs: &LayerFs, worktree: &Worktree, min_mb: u64, idle_secs: u64) -> Result<()> {
    let path = &worktree.record.path;
    if worktree.record.files != Files::Kept
        || layerfs.home().as_deref() != Some(&worktree.record.home)
        || mounts::state(path)? != State::Live
    {
        return Ok(());
    }
    if min_mb > 0 || idle_secs > 0 {
        let Some((bytes, modified)) =
            layerfs.overlay_stats(&worktree.record.store, &worktree.record.branch)?
        else {
            return Ok(());
        };
        if bytes < min_mb.saturating_mul(1024 * 1024) {
            return Ok(());
        }
        let elapsed = SystemTime::now()
            .duration_since(modified)
            .unwrap_or(Duration::ZERO);
        if elapsed < Duration::from_secs(idle_secs) {
            return Ok(());
        }
    }
    layerfs.commit_if_dirty(&worktree.record.branch, "git-layerfs sync")?;
    Ok(())
}

/// Commit live worktrees, squash multi-commit histories of idle worktrees via shallow forks,
/// drop removed branches, compact the Store when no worktree is held busy, and remount.
pub fn gc(gc: &args::Gc) -> Result<()> {
    let layerfs = LayerFs::from_config()?;
    let repos = if gc.all {
        layerfs
            .repositories()?
            .into_iter()
            .filter(|common| common.is_dir())
            .collect()
    } else {
        vec![git::common_dir()?]
    };
    let mut failed = 0_usize;
    for common in repos {
        if let Err(error) = gc_repo(&layerfs, common) {
            eprintln!("git-layerfs: gc: {error}");
            failed += 1;
        }
    }
    match failed {
        0 => Ok(()),
        count => Err(format!("gc failed for {count} repository(s)")),
    }
}

fn gc_repo(layerfs: &LayerFs, common: std::path::PathBuf) -> Result<()> {
    let repo = Repo::open(common)?;
    let Some(store) = repo.existing_store(layerfs)? else {
        return Ok(());
    };
    let mut unmounted = Vec::new();
    let mut busy = 0_usize;
    let worktrees = repo.worktrees()?;

    let outcome = (|| -> Result<()> {
        for mut worktree in worktrees {
            if worktree.record.files != Files::Kept
                || layerfs.home().as_deref() != Some(&worktree.record.home)
            {
                continue;
            }
            let path = worktree.record.path.clone();
            match mounts::state(&path)? {
                State::Live => {
                    layerfs.commit_if_dirty(&worktree.record.branch, "git-layerfs gc")?;
                    if layerfs.unmount_clean(&worktree.record.branch).is_ok() {
                        unmounted.push(worktree.git_dir.clone());
                    } else {
                        busy += 1;
                        continue;
                    }
                }
                State::Unmounted => {
                    if layerfs.knows(&worktree.record.store, &worktree.record.branch)? {
                        // Kept crash overlay with uncommitted changes: leave intact.
                        busy += 1;
                        continue;
                    }
                }
                State::Dead | State::Foreign => {
                    busy += 1;
                    continue;
                }
            }
            // Squash this worktree's accumulated Commit history into one shallow snapshot.
            let old_branch = worktree.record.branch.clone();
            let new_branch = unique("w");
            match layerfs.fork_shallow(&store, &new_branch, &old_branch) {
                Ok(true) => {
                    worktree.record.branch = new_branch;
                    worktree.save()?;
                    repo.drop_branch(layerfs, &store, &old_branch)?;
                }
                Ok(false) => {
                    let _ = repo.drop_branch(layerfs, &store, &new_branch);
                }
                Err(error) => return Err(error),
            }
        }
        repo.drop_held_branches(layerfs)?;
        if busy == 0 {
            let _ = layerfs.compact(&store);
        }
        Ok(())
    })();

    // Always remount every worktree that `gc` unmounted.
    let mut remount_err = None;
    for git_dir in unmounted {
        if let Some(worktree) = repo
            .worktrees()?
            .into_iter()
            .find(|worktree| worktree.git_dir == git_dir)
            && let Err(error) = mount_one(layerfs, worktree)
            && remount_err.is_none()
        {
            remount_err = Some(error);
        }
    }
    outcome?;
    if let Some(error) = remount_err {
        return Err(error);
    }
    Ok(())
}

/// Git as someone in the folder `path` runs it.
fn git_in(path: &Path) -> std::process::Command {
    let mut command = git::at(Path::new(""));
    command.env_remove("GIT_DIR").current_dir(path);
    command
}

fn local_branches(repo: &Repo) -> Result<HashSet<String>> {
    let arguments = ["for-each-ref", "--format=%(refname)", "refs/heads"];
    let text = git::output(git::at(&repo.common), &arguments)?;
    Ok(text.lines().map(str::to_owned).collect())
}
