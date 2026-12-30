//! What `git layerfs` records in a repository: its Store, the shared starting point of new
//! worktrees, and one record inside each worktree's own Git directory.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::Result;
use crate::git::{Call, Git};
use crate::layerfs::{self, LayerFs, unique};
use crate::mounts::{self, State};
use crate::worktree::PLAIN_INDEX;

/// Reason of the Git lock on each worktree. The lock keeps `git worktree prune` and `git gc`
/// from dropping the registration of a worktree that is not mounted.
pub const LOCK_REASON: &str = "git-layerfs";

/// First part of the names of the Branches, folders and indexes `warm` works in.
pub const STAGING: &str = "warm";

/// The clean checkout new worktrees start from, so that only files that differ are written.
#[derive(Debug, Serialize, Deserialize)]
pub struct Base {
    pub branch: String,
    /// The Git tree its files are a checkout of.
    pub tree: String,
    /// The settings that change what Git writes for the same tree.
    pub conversion: String,
    /// Whether this base carries shared build output (such as `target/`) from `git layerfs warm`.
    #[serde(default)]
    pub warm: bool,
    /// Unix epoch seconds when this base was warmed, used to avoid churning warm bases.
    #[serde(default)]
    pub warmed_at: Option<u64>,
}

/// How far the files of a worktree are. It is saved before each step, so that a command killed
/// at any point is finished, or reported, by the next one.
///
/// Released versions of LayerFS drop what was not committed when their daemon dies, and do not
/// say so. The `.git` file tells: a LayerFS commit has none, or one with another time than the
/// file that is in use since; see [`Record::stamp`]. So after a mount [`Worktree::is_current`]
/// answers whether the changes made since the last commit are there.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Files {
    /// `add` has not finished.
    Adding,
    /// They are the user's.
    Kept,
    /// Being mounted; `.git` says whether LayerFS kept the changes.
    Mounting,
    /// Being replaced with a checkout of HEAD. The value names the folder in the Git directory
    /// that has the index of before, and `files-index`, the one that matches the files.
    Restoring(String),
    /// Being saved to the Branch, together with `.git`, because the mount was detached by hand.
    Detaching,
    /// Saved to the Branch in that way.
    Detached,
}

/// A worktree's record, `layerfs.json` in its Git directory. Git deletes it with the
/// registration.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Record {
    /// The repository's Git directory.
    pub common: PathBuf,
    /// Name of the LayerFS home that has the Store.
    pub home: String,
    /// The folder that home was in at the last mount. Records of version 0.1 do not have it.
    #[serde(default)]
    pub root: Option<PathBuf>,
    pub store: String,
    /// Its LayerFS Branch, which also names its Workspace.
    pub branch: String,
    /// Its folder, with every link resolved.
    pub path: PathBuf,
    /// The kernel's number of its last mount.
    pub device: Option<String>,
    pub files: Files,
    /// The time of the `.git` file in use, once a LayerFS commit was made that has a `.git`. It
    /// is set anew around each such commit, so no commit has a `.git` with this time. The time a
    /// commit does have names its [`Snapshot`].
    #[serde(default)]
    pub stamp: Option<SystemTime>,
    /// Earlier LayerFS Branches kept pinned so turn commits remain reachable for bidirectional
    /// rewind and fork-from-turn until the worktree is removed or compacted.
    #[serde(default)]
    pub pinned: Vec<String>,
}

/// What Git had for the files of one LayerFS commit. It is written before the commit.
pub struct Snapshot {
    folder: PathBuf,
}

impl Snapshot {
    /// The index that matches the files.
    pub fn index(&self) -> PathBuf {
        self.folder.join("index")
    }

    /// See `git_state`.
    pub fn state(&self) -> Option<String> {
        fs::read_to_string(self.folder.join("state")).ok()
    }

    /// Delete it, when there is no commit it belongs to.
    pub fn delete(&self) -> Result<()> {
        fs::remove_dir_all(&self.folder)
            .map_err(|error| format!("{}: {error}", self.folder.display()))
    }
}

/// One worktree of this tool.
pub struct Worktree {
    pub git: Git,
    pub git_dir: PathBuf,
    pub record: Record,
}

impl Worktree {
    pub fn save(&self) -> Result<()> {
        save(&self.git_dir.join("layerfs.json"), &self.record)
    }

    /// Record that the files are at `files`.
    pub fn set(&mut self, files: Files) -> Result<()> {
        self.record.files = files;
        self.save()
    }

    /// Whether its folder was deleted and is something else by now; see [`is_another`].
    pub fn is_replaced(&self) -> bool {
        is_another(&self.record.path, &self.git_dir)
    }

    pub fn pointer(&self) -> PathBuf {
        self.record.path.join(".git")
    }

    fn pointer_time(&self) -> Option<SystemTime> {
        let file = fs::symlink_metadata(self.pointer()).ok()?;
        file.modified().ok()
    }

    /// Whether the mounted files are the ones last in use, and not those of an earlier commit.
    pub fn is_current(&self) -> bool {
        let time = self.pointer_time();
        time.is_some() && (self.record.stamp.is_none() || self.record.stamp == time)
    }

    fn snapshots(&self) -> PathBuf {
        self.git_dir.join("layerfs-snapshots")
    }

    /// The snapshot of the commit whose files are mounted, if that commit has a `.git`.
    pub fn snapshot(&self) -> Option<Snapshot> {
        let folder = self.snapshots().join(name_of(self.pointer_time()?));
        folder.is_dir().then_some(Snapshot { folder })
    }

    /// Prepare a commit that has `.git`, with the Git state `state`: afterwards `.git` has a time
    /// of its own that names the snapshot, and the record has another one, for
    /// [`Self::stamp_pointer`] to set after the commit.
    pub fn take_snapshot(&mut self, state: &str) -> Result<Snapshot> {
        let time = SystemTime::now();
        // No commit has this time yet, so the files still count as the current ones.
        self.record.stamp = Some(time);
        self.save()?;
        self.stamp_pointer()?;
        let folder = self.snapshots().join(name_of(time));
        fs::create_dir_all(&folder).map_err(|error| format!("{}: {error}", folder.display()))?;
        let snapshot = Snapshot { folder };
        let written = self
            .keep_index(&snapshot.index())
            .and_then(|()| layerfs::write(&snapshot.folder.join("state"), state.as_bytes()));
        if let Err(error) = written {
            // It can have a part of the index, on a disk that is full.
            let _ = snapshot.delete();
            return Err(error);
        }
        self.record.stamp = Some(time.max(SystemTime::now()) + Duration::from_nanos(1));
        self.save()?;
        Ok(snapshot)
    }

    /// The state of the only snapshot. There are more when a commit has failed.
    pub fn last_state(&self) -> Option<String> {
        let mut names = names(&self.snapshots()).ok()?.into_iter();
        let folder = self.snapshots().join(names.next()?);
        names
            .next()
            .is_none()
            .then_some(Snapshot { folder })?
            .state()
    }

    /// Delete all snapshots except `kept`.
    pub fn drop_snapshots(&self, kept: Option<&Snapshot>) -> Result<()> {
        for name in names(&self.snapshots())? {
            let folder = self.snapshots().join(name);
            if kept.is_none_or(|kept| kept.folder != folder) {
                Snapshot { folder }.delete()?;
            }
        }
        Ok(())
    }

    /// Give the `.git` file the time that marks it as the one in use.
    pub fn stamp_pointer(&self) -> Result<()> {
        let Some(stamp) = self.record.stamp else {
            return Ok(());
        };
        let path = self.pointer();
        File::options()
            .write(true)
            .open(&path)
            .and_then(|file| file.set_modified(stamp))
            .map_err(|error| format!("{}: {error}", path.display()))
    }

    /// Copy the index to `to`, in one file: Git deletes the shared part of a split index when its
    /// own index no longer uses it. The folder must have the files.
    pub fn keep_index(&self, to: &Path) -> Result<()> {
        copy_index(&self.git_dir.join("index"), to)?;
        if !names(&self.git_dir)?
            .iter()
            .any(|name| name.starts_with("sharedindex."))
        {
            return Ok(());
        }
        let whole = ["update-index", "--no-split-index"];
        self.on_files()
            .env("GIT_INDEX_FILE", to)
            .run(&[&PLAIN_INDEX[..], &whole].concat())
    }

    /// Copy of the index at the last commit of its LayerFS Branch that has no `.git`.
    pub fn saved_index(&self) -> PathBuf {
        self.git_dir.join("layerfs-index")
    }

    /// Git on its Git directory.
    pub fn on_git_dir(&self) -> Call {
        self.git.at(&self.git_dir)
    }

    /// Git on its files, which need no `.git`.
    pub fn on_files(&self) -> Call {
        self.git.in_worktree(&self.git_dir, &self.record.path)
    }
}

pub struct Repo {
    pub git: Git,
    pub common: PathBuf,
    /// The LayerFS home in use, if there is one.
    home: Option<String>,
    /// Folder of what that home has for this repository; see [`state_folder`].
    folder: PathBuf,
    /// Held for as long as this value lives: one command changes a repository at a time.
    _lock: File,
}

#[derive(Serialize, Deserialize)]
struct StoreRecord {
    common: PathBuf,
    home: String,
    store: String,
}

impl Repo {
    pub fn open(layerfs: &LayerFs, common: PathBuf) -> Result<Self> {
        Self::with(layerfs, common, layerfs::lock)
    }

    /// Open the repository unless another command keeps it for longer than `limit`.
    pub fn open_within(layerfs: &LayerFs, common: PathBuf, limit: Duration) -> Result<Self> {
        Self::with(layerfs, common, |path| layerfs::lock_within(path, limit))
    }

    fn with(
        layerfs: &LayerFs,
        common: PathBuf,
        lock: impl FnOnce(&Path) -> Result<File>,
    ) -> Result<Self> {
        let make = |folder: &Path| {
            fs::create_dir_all(folder).map_err(|error| format!("{}: {error}", folder.display()))
        };
        let shared = common.join("layerfs");
        make(&shared)?;
        let lock = lock(&shared.join("lock"))?;
        let home = layerfs.home();
        let folder = state_folder(&common, home.as_deref());
        make(&folder.join("removed"))?;
        Ok(Self {
            git: layerfs.git,
            common,
            home,
            folder,
            _lock: lock,
        })
    }

    /// Whether a record that names `common` is this repository's. A moved repository keeps its
    /// records. In a copy they are the original's, which is still there.
    fn is_ours(&self, common: &Path) -> bool {
        is_of(common, &self.common)
    }

    /// This repository's LayerFS home and Store, which is created at first use. The home must have
    /// been there when the repository was opened; see [`LayerFs::prepare`].
    pub fn store(&self, layerfs: &LayerFs) -> Result<(String, String)> {
        let home = self.home.clone().ok_or("there is no LayerFS home")?;
        let path = self.folder.join("store.json");
        let known = load::<StoreRecord>(&path)?
            .filter(|known| known.home == home && self.is_ours(&known.common));
        let new = known.is_none();
        let mut store = match known {
            Some(known) if known.common == self.common => return Ok((home, known.store)),
            Some(known) => known.store,
            None => unique("r"),
        };
        if new {
            store = layerfs.create_store(&store)?;
            let _ = fs::remove_file(self.folder.join("base.json"));
        }
        let record = StoreRecord {
            common: self.common.clone(),
            home: home.clone(),
            store: store.clone(),
        };
        save(&path, &record)?;
        Ok((home, store))
    }

    /// The starting point for a worktree with the tree `tree`, if there is one that Git would
    /// write the same files for.
    pub fn base_for(&self, tree: &str) -> Result<Option<Base>> {
        let Some(base) = self.base()? else {
            return Ok(None);
        };
        if base.conversion != self.conversion()? {
            return Ok(None);
        }
        // Git rewrites a file when its content differs, not when its attributes do. A tree that
        // Git has since deleted counts as different.
        let changed = self.on_common().output(&[
            "diff-tree",
            "-r",
            "--name-only",
            &base.tree,
            tree,
            "--",
            ":(glob)**/.gitattributes",
        ]);
        Ok(changed.is_ok_and(|names| names.is_empty()).then_some(base))
    }

    /// Git on the repository's Git directory.
    pub fn on_common(&self) -> Call {
        self.git.at(&self.common)
    }

    pub(crate) fn base_record(&self) -> Result<Option<Base>> {
        self.base()
    }

    fn base(&self) -> Result<Option<Base>> {
        load(&self.folder.join("base.json"))
    }

    pub fn has_warm_base(&self) -> Result<bool> {
        Ok(self.base()?.is_some_and(|base| base.warm))
    }

    /// The Store already recorded for this repository in the current LayerFS home, if any.
    pub fn existing_store(&self, layerfs: &LayerFs) -> Result<Option<String>> {
        store_at(&self.common, layerfs)
    }

    pub fn base_index(&self, base: &Base) -> PathBuf {
        self.folder.join(format!("{}.index", base.branch))
    }

    /// Git settings and attributes outside the tree that change the files Git writes.
    fn conversion(&self) -> Result<String> {
        let names = r"^(core\.(autocrlf|eol|symlinks|filemode|attributesfile)|filter\..*)$";
        let settings = self.on_common().output(&["config", "--get-regexp", names]);
        let mut all = vec![settings.unwrap_or_default()];
        // Git LFS leaves its files out with this.
        all.push(std::env::var("GIT_LFS_SKIP_SMUDGE").unwrap_or_default());
        let mut files = vec![self.common.join("info/attributes")];
        files.extend(self.attributes_file().or_else(|| {
            let config = std::env::var_os("XDG_CONFIG_HOME")
                .filter(|folder| !folder.is_empty())
                .map(PathBuf::from)
                .or_else(|| std::env::home_dir().map(|home| home.join(".config")))?;
            Some(config.join("git/attributes"))
        }));
        // Only newer versions of Git say where the system's file is.
        let system = self.on_common().output(&["var", "GIT_ATTR_SYSTEM"]);
        files.extend(system.ok().map(PathBuf::from));
        for file in files {
            match fs::read(&file) {
                Ok(bytes) => all.push(String::from_utf8_lossy(&bytes).into_owned()),
                Err(error)
                    if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) =>
                {
                    all.push(String::new());
                }
                Err(error) => return Err(format!("{}: {error}", file.display())),
            }
        }
        Ok(all.join("\n"))
    }

    fn attributes_file(&self) -> Option<PathBuf> {
        let setting = ["config", "--type=path", "--get", "core.attributesfile"];
        let path = self.on_common().output(&setting).ok()?;
        (!path.is_empty()).then(|| path.into())
    }

    /// Make the clean checkout of `worktree` the starting point of the next ones.
    pub fn replace_base(
        &self,
        layerfs: &LayerFs,
        worktree: &Worktree,
        tree: &str,
        warm: bool,
    ) -> Result<()> {
        let store = &worktree.record.store;
        let branch = self.new_branch(store, "base")?;
        layerfs.fork_shallow(store, &branch, &worktree.record.branch)?;
        self.install_base(layerfs, store, branch, &worktree.saved_index(), tree, warm)
    }

    /// Record `branch` (with `index_path` matching `tree`) as the repository's shared base,
    /// dropping any earlier base Branch.
    pub fn install_base(
        &self,
        layerfs: &LayerFs,
        store: &str,
        branch: String,
        index_path: &Path,
        tree: &str,
        warm: bool,
    ) -> Result<()> {
        let old = self.base()?;
        let warmed_at = warm.then(|| {
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs()
        });
        let base = Base {
            branch,
            tree: tree.to_owned(),
            conversion: self.conversion()?,
            warm,
            warmed_at,
        };
        copy_index(index_path, &self.base_index(&base))?;
        save(&self.folder.join("base.json"), &base)?;
        self.in_use(&base.branch);
        if let Some(old) = old {
            let _ = fs::remove_file(self.base_index(&old));
            self.drop_branch(layerfs, store, &old.branch)?;
        }
        Ok(())
    }

    /// The folder and the index of `warm` for its Branch `staging`, which it has not made yet.
    /// The Branch is noted as one to remove, so that `prune` cleans up after a killed `warm`.
    pub fn stage(&self, store: &str, staging: &str) -> Result<(PathBuf, PathBuf)> {
        self.note_removed(store, staging)?;
        let folder = self.folder.join(staging);
        fs::create_dir(&folder).map_err(|error| format!("{}: {error}", folder.display()))?;
        Ok((folder, self.folder.join(format!("{staging}.index"))))
    }

    /// A name for a Branch to fork. It is noted as one to remove, for `prune`, until the record
    /// that needs it is saved and [`Self::in_use`] says so.
    pub fn new_branch(&self, store: &str, prefix: &str) -> Result<String> {
        let branch = unique(prefix);
        self.note_removed(store, &branch)?;
        Ok(branch)
    }

    pub fn in_use(&self, branch: &str) {
        let _ = fs::remove_file(self.folder.join("removed").join(branch));
    }

    fn note_removed(&self, store: &str, branch: &str) -> Result<()> {
        layerfs::write(&self.folder.join("removed").join(branch), store.as_bytes())
    }

    /// Remove a LayerFS Branch now, or at a later prune if LayerFS still holds it.
    pub fn drop_branch(&self, layerfs: &LayerFs, store: &str, branch: &str) -> Result<()> {
        self.note_removed(store, branch)?;
        if layerfs.remove_branch(store, branch).is_ok() {
            self.in_use(branch);
            self.has_waste(true);
        }
        Ok(())
    }

    /// Record whether the Store has data of removed Branches, which `compact` gives back.
    pub fn has_waste(&self, has: bool) {
        let note = self.waste();
        // Without the note the space is given back after the next removal.
        let _ = match has {
            true => fs::write(note, "").map_err(|error| error.to_string()),
            false => fs::remove_file(note).map_err(|error| error.to_string()),
        };
    }

    /// Whether `compact` can give back something now, as far as this repository knows.
    pub fn wants_compact(&self) -> Result<bool> {
        Ok(self.waste().is_file() && names(&self.folder.join("removed"))?.is_empty())
    }

    fn waste(&self) -> PathBuf {
        self.folder.join("needs-compact")
    }

    /// Try again to remove the Branches LayerFS held before, and what a killed `warm` left.
    pub fn drop_held_branches(&self, layerfs: &LayerFs) -> Result<()> {
        let staged = names(&self.folder)?
            .into_iter()
            .filter(|name| name.starts_with(STAGING))
            .map(|name| self.folder.join(name))
            .collect::<Vec<_>>();
        for path in &staged {
            if mounts::state(path)? == State::Dead {
                mounts::detach_dead(path)?;
            }
        }
        self.retry_removals(layerfs)?;
        for path in staged {
            // The folder is empty unless its Workspace could not be ended.
            let _ = fs::remove_file(&path).or_else(|_| fs::remove_dir(&path));
        }
        Ok(())
    }

    fn retry_removals(&self, layerfs: &LayerFs) -> Result<()> {
        // A command can be killed between saving the record and deleting the note.
        let mut used = self
            .base()?
            .map(|base| base.branch)
            .into_iter()
            .collect::<Vec<_>>();
        for worktree in self.recorded()? {
            used.push(worktree.record.branch);
            used.extend(worktree.record.pinned);
        }
        for name in names(&self.folder.join("removed"))? {
            if used.contains(&name) {
                self.in_use(&name);
                continue;
            }
            let note = self.folder.join("removed").join(&name);
            let store = fs::read_to_string(&note)
                .map_err(|error| format!("{}: {error}", note.display()))?;
            // `remove` could not end the Workspace of a detached mount while its daemon ran.
            match layerfs.knows(&store, &name) {
                Ok(true) => drop(layerfs.unmount(&name)),
                Ok(false) => {}
                Err(_) => continue,
            }
            if layerfs.remove_branch(&store, &name).is_ok() {
                let _ = fs::remove_file(&note);
                self.has_waste(true);
            }
        }
        Ok(())
    }

    /// A new folder for files that a checkout is about to replace. It outlives the worktree.
    pub fn saved_folder(common: &Path, name: &str) -> PathBuf {
        common.join("layerfs/saved").join(name)
    }

    /// Every worktree of this tool that is registered in the repository, except those whose folder
    /// is something else by now.
    pub fn worktrees(&self) -> Result<Vec<Worktree>> {
        let mut worktrees = self.recorded()?;
        worktrees.retain(|worktree| !worktree.is_replaced());
        Ok(worktrees)
    }

    /// Every worktree of this tool that is registered in the repository.
    pub fn recorded(&self) -> Result<Vec<Worktree>> {
        let folder = self.common.join("worktrees");
        let mut found = Vec::new();
        for name in names(&folder)? {
            match self.worktree_in(folder.join(name)) {
                Ok(worktree) => found.extend(worktree),
                // One damaged record must not keep the other worktrees from being used.
                Err(error) => log::warn!("warning: skipped a worktree: {error}"),
            }
        }
        Ok(found)
    }

    /// The worktree whose registration is `git_dir`, if this tool has recorded it.
    pub fn worktree_in(&self, git_dir: PathBuf) -> Result<Option<Worktree>> {
        let record = load::<Record>(&git_dir.join("layerfs.json"))?;
        let Some(mut record) = record.filter(|record| self.is_ours(&record.common)) else {
            return Ok(None);
        };
        let moved = record.common != self.common;
        record.common.clone_from(&self.common);
        let worktree = Worktree {
            git: self.git,
            git_dir,
            record,
        };
        if moved {
            worktree.save()?;
        }
        Ok(Some(worktree))
    }

    /// The worktree at `path`, which need not exist. An error when its record is damaged.
    pub fn worktree(&self, path: &Path) -> Result<Option<Worktree>> {
        let mut worktrees = self.worktrees()?;
        let mut find = |path: PathBuf| {
            let at = worktrees.iter().position(|it| it.record.path == path)?;
            Some(worktrees.swap_remove(at))
        };
        let found = meanings(path).find_map(&mut find);
        if found.is_none() {
            self.check_record(path)?;
        }
        Ok(found)
    }

    /// An error when Git has a worktree at `path` whose record cannot be read.
    fn check_record(&self, path: &Path) -> Result<()> {
        let paths = meanings(path).collect::<Vec<_>>();
        let folder = self.common.join("worktrees");
        for name in names(&folder)? {
            let git_dir = folder.join(name);
            if folder_of(&git_dir).is_some_and(|folder| paths.contains(&folder)) {
                load::<Record>(&git_dir.join("layerfs.json"))?;
            }
        }
        Ok(())
    }

    /// Folders registered by an `add` that was killed before it wrote the worktree's record.
    /// They have no files yet. No `add` is running, because it would hold the lock.
    pub fn unrecorded(&self) -> Result<Vec<PathBuf>> {
        let folder = self.common.join("worktrees");
        let mut found = Vec::new();
        for name in names(&folder)? {
            let git_dir = folder.join(name);
            if !git_dir.join("layerfs.json").exists() && has_our_lock(&git_dir) {
                found.extend(folder_of(&git_dir));
            }
        }
        Ok(found)
    }

    /// Delete the Git registration of the worktree at `path`. Git also deletes the folder if it
    /// is still there, so nothing may be mounted in it.
    pub fn unregister(&self, path: &Path) -> Result<()> {
        let arguments = ["worktree", "remove", "--force", "--force"].map(OsStr::new);
        self.on_common()
            .run(&[&arguments[..], &[path.as_os_str()]].concat())
    }
}

/// The folder of the worktree whose Git directory is `git_dir`, as Git has it.
pub fn folder_of(git_dir: &Path) -> Option<PathBuf> {
    let pointer = fs::read_to_string(git_dir.join("gitdir")).ok()?;
    // Joining keeps an absolute path, and follows a relative one from the Git directory.
    let pointer = git_dir.join(pointer.trim_end());
    in_resolved_parent(pointer.parent()?)
}

/// Whether a record that names `known` is that of the repository at `common`; see
/// [`Repo::is_ours`]. After a move there can be a link at the old place.
fn is_of(known: &Path, common: &Path) -> bool {
    let folder = |path: &Path| path.metadata().ok().map(|it| (it.dev(), it.ino()));
    known == common || folder(known).is_none_or(|known| Some(known) == folder(common))
}

/// The folder in which the LayerFS home `home` keeps what it has for the repository at `common`:
/// its Store, the starting point of new worktrees, and Branches to remove.
///
/// Programs with LayerFS data of their own can use one repository, and what one of them writes
/// means nothing in the home of another. The first has the folder that every version knows.
fn state_folder(common: &Path, home: Option<&str>) -> PathBuf {
    let first = common.join("layerfs");
    let Some(home) = home else {
        return first;
    };
    let own = first.join("homes").join(home);
    match load::<StoreRecord>(&first.join("store.json")) {
        Ok(Some(known)) if known.home != home => own,
        // A damaged one is reported to the home that it can belong to.
        Ok(None) | Err(_) if own.is_dir() => own,
        _ => first,
    }
}

/// The registration, as its Git directory, of the worktree of this tool that is at `path` in the
/// repository at `common`, also when its record is damaged or was not written yet.
///
/// This does not wait for the lock: another call can have it for long, and nobody should wait to
/// learn that a worktree is an ordinary one.
pub fn registration_at(common: &Path, path: &Path) -> Result<Option<PathBuf>> {
    let folder = common.join("worktrees");
    let mut recorded = None;
    for name in names(&folder)? {
        let git_dir = folder.join(name);
        let record = match load::<Record>(&git_dir.join("layerfs.json")) {
            Ok(Some(record)) if !is_of(&record.common, common) => continue,
            Ok(None) if !has_our_lock(&git_dir) => continue,
            Ok(record) => record,
            Err(_) => None,
        };
        // Git knows it when a worktree was moved, and then another can be at the recorded place.
        let registered = folder_of(&git_dir);
        let is_here = registered.as_deref() == Some(path);
        let was_here = || {
            let leads_away = |folder: PathBuf| folder.canonicalize().is_ok_and(|it| it != path);
            record.is_some_and(|record| record.path == path) && !registered.is_some_and(leads_away)
        };
        if is_here && !is_another(path, &git_dir) {
            return Ok(Some(git_dir));
        }
        if !is_here && was_here() && !is_another(path, &git_dir) {
            recorded = Some(git_dir);
        }
    }
    Ok(recorded)
}

/// Whether the folder at `path` was deleted and is now a repository, or a worktree with another
/// Git directory than `git_dir`. Its files have nothing to do with the registration then.
fn is_another(path: &Path, git_dir: &Path) -> bool {
    // Files in LayerFS are never those of someone else, whatever the user did to `.git`. Nothing
    // here may use the mount, which can hang.
    if mounts::is_layerfs(path).unwrap_or(true) {
        return false;
    }
    let pointer = path.join(".git");
    if pointer.symlink_metadata().is_err() {
        return false;
    }
    // The empty folder below a mount has no `.git`, or the one Git wrote for `add`. What names
    // nothing that is there belongs to a repository that was moved, or is on another disk.
    let text = fs::read_to_string(&pointer).unwrap_or_default();
    let named = text
        .strip_prefix("gitdir:")
        .and_then(|named| path.join(named.trim()).canonicalize().ok());
    named.is_none() || named != git_dir.canonicalize().ok()
}

/// Whether Git's lock on the registration `git_dir` is the one this tool sets.
fn has_our_lock(git_dir: &Path) -> bool {
    let reason = fs::read_to_string(git_dir.join("locked"));
    reason.is_ok_and(|reason| reason.trim_end() == LOCK_REASON)
}

/// [`Repo::existing_store`] of the repository at `common`, without waiting for its lock.
pub fn store_at(common: &Path, layerfs: &LayerFs) -> Result<Option<String>> {
    let Some(home) = layerfs.home() else {
        return Ok(None);
    };
    let known = load::<StoreRecord>(&state_folder(common, Some(&home)).join("store.json"))?
        .filter(|known| known.home == home && is_of(&known.common, common));
    Ok(known.map(|known| known.store))
}

/// The paths that `path` can mean in a record: with only its parent resolved, for a folder that is
/// missing or a mount that only answers errors, and with every link resolved. That one comes last
/// because it uses the mount, which is slow on macOS if it is dead.
pub fn meanings(path: &Path) -> impl Iterator<Item = PathBuf> + '_ {
    let ways: [fn(&Path) -> Option<PathBuf>; 2] =
        [in_resolved_parent, |path| path.canonicalize().ok()];
    ways.into_iter().filter_map(move |way| way(path))
}

pub(crate) fn in_resolved_parent(path: &Path) -> Option<PathBuf> {
    let absolute = std::path::absolute(path).ok()?;
    let name = absolute.file_name()?;
    // The parent is gone too when a folder of several worktrees was moved.
    Some(match absolute.parent()?.canonicalize() {
        Ok(parent) => parent.join(name),
        Err(_) => absolute,
    })
}

fn name_of(time: SystemTime) -> String {
    let since = time.duration_since(SystemTime::UNIX_EPOCH);
    format!("{:020}", since.unwrap_or_default().as_nanos())
}

/// Copy an index with its time, which tells Git which files it must read again.
pub fn copy_index(from: &Path, to: &Path) -> Result<()> {
    let new = to.with_extension("copy");
    let copy = || {
        fs::copy(from, &new)?;
        let time = fs::metadata(from)?.modified()?;
        File::options().write(true).open(&new)?.set_modified(time)?;
        fs::rename(&new, to)
    };
    copy().map_err(|error: std::io::Error| format!("{}: {error}", from.display()))
}

pub(crate) fn names(folder: &Path) -> Result<Vec<String>> {
    let entries = match fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("{}: {error}", folder.display())),
    };
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| format!("{}: {error}", folder.display()))?;
        names.extend(entry.file_name().into_string().ok());
    }
    names.sort();
    Ok(names)
}

pub(crate) fn load<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|error| format!("{}: {error}", path.display())),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("{}: {error}", path.display())),
    }
}

pub(crate) fn save<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(value).map_err(|error| error.to_string())?;
    layerfs::write(path, &bytes)
}
