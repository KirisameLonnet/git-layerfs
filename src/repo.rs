//! What `git layerfs` records in a repository: its Store, the shared starting point of new
//! worktrees, and one record inside each worktree's own Git directory.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::layerfs::{self, LayerFs, unique};
use crate::{Result, git};

/// Reason of the Git lock on each worktree. The lock keeps `git worktree prune` and `git gc`
/// from dropping the registration of a worktree that is not mounted.
pub const LOCK_REASON: &str = "git-layerfs";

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
}

/// How far the files of a worktree are. It is saved before each step, so that a command killed
/// at any point is finished, or reported, by the next one.
///
/// A commit of the LayerFS Branch has no `.git`, except between `Detaching` and `Kept`. So
/// finding `.git` after a mount proves that LayerFS kept the changes made since that commit.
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
    /// that has the index of before.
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
    pub store: String,
    /// Its LayerFS Branch, which also names its Workspace.
    pub branch: String,
    /// Its folder, with every link resolved.
    pub path: PathBuf,
    /// The kernel's number of its last mount.
    pub device: Option<String>,
    pub files: Files,
}

/// One worktree of this tool.
pub struct Worktree {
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

    /// Copy of the index at the last commit of its LayerFS Branch.
    pub fn saved_index(&self) -> PathBuf {
        self.git_dir.join("layerfs-index")
    }
}

pub struct Repo {
    pub common: PathBuf,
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
    pub fn open(common: PathBuf) -> Result<Self> {
        Self::with(common, layerfs::lock)
    }

    /// Open the repository unless another command keeps it for longer than `limit`.
    pub fn open_within(common: PathBuf, limit: Duration) -> Result<Self> {
        Self::with(common, |path| layerfs::lock_within(path, limit))
    }

    fn with(common: PathBuf, lock: impl FnOnce(&Path) -> Result<File>) -> Result<Self> {
        let folder = common.join("layerfs");
        fs::create_dir_all(folder.join("removed"))
            .map_err(|error| format!("{}: {error}", folder.display()))?;
        let lock = lock(&folder.join("lock"))?;
        Ok(Self {
            common,
            folder,
            _lock: lock,
        })
    }

    /// Whether a record that names `common` is this repository's. A moved repository keeps its
    /// records. In a copy they are the original's, which is still there.
    fn is_ours(&self, common: &Path) -> bool {
        common == self.common || !common.exists()
    }

    /// This repository's LayerFS home and Store, created at first use.
    pub fn store(&self, layerfs: &LayerFs) -> Result<(String, String)> {
        let home = layerfs.prepare(&self.common)?;
        let path = self.folder.join("store.json");
        let known = load::<StoreRecord>(&path)?
            .filter(|known| known.home == home && self.is_ours(&known.common));
        let new = known.is_none();
        let store = match known {
            Some(known) if known.common == self.common => return Ok((home, known.store)),
            Some(known) => known.store,
            None => unique("r"),
        };
        if new {
            layerfs.create_store(&store)?;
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
        let changed = git::output(
            git::at(&self.common),
            &[
                "diff-tree",
                "-r",
                "--name-only",
                &base.tree,
                tree,
                "--",
                ":(glob)**/.gitattributes",
            ],
        );
        Ok(changed.is_ok_and(|names| names.is_empty()).then_some(base))
    }

    fn base(&self) -> Result<Option<Base>> {
        load(&self.folder.join("base.json"))
    }

    pub fn has_warm_base(&self) -> Result<bool> {
        Ok(self.base()?.is_some_and(|base| base.warm))
    }

    /// The Store already recorded for this repository in the current LayerFS home, if any.
    pub fn existing_store(&self, layerfs: &LayerFs) -> Result<Option<String>> {
        let Some(home) = layerfs.home() else {
            return Ok(None);
        };
        let known = load::<StoreRecord>(&self.folder.join("store.json"))?
            .filter(|known| known.home == home && self.is_ours(&known.common));
        Ok(known.map(|known| known.store))
    }

    pub fn base_index(&self, base: &Base) -> PathBuf {
        self.folder.join(format!("{}.index", base.branch))
    }

    /// Git settings and attributes outside the tree that change the files Git writes.
    fn conversion(&self) -> Result<String> {
        let names = r"^(core\.(autocrlf|eol|symlinks|filemode|attributesfile)|filter\..*)$";
        let settings = git::output(git::at(&self.common), &["config", "--get-regexp", names]);
        let mut all = vec![settings.unwrap_or_default()];
        // Git LFS leaves its files out with this.
        all.push(std::env::var("GIT_LFS_SKIP_SMUDGE").unwrap_or_default());
        let mut files = vec![self.common.join("info/attributes")];
        files.extend(git::config_path("core.attributesfile").or_else(|| {
            let config = std::env::var_os("XDG_CONFIG_HOME")
                .filter(|folder| !folder.is_empty())
                .map(PathBuf::from)
                .or_else(|| std::env::home_dir().map(|home| home.join(".config")))?;
            Some(config.join("git/attributes"))
        }));
        // Only newer versions of Git say where the system's file is.
        let system = git::output(git::at(&self.common), &["var", "GIT_ATTR_SYSTEM"]);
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

    /// Make the clean checkout of `worktree` the starting point of the next ones.
    pub fn replace_base(
        &self,
        layerfs: &LayerFs,
        worktree: &Worktree,
        tree: &str,
        warm: bool,
    ) -> Result<()> {
        let store = &worktree.record.store;
        let branch = unique("base");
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
        let base = Base {
            branch,
            tree: tree.to_owned(),
            conversion: self.conversion()?,
            warm,
        };
        copy_index(index_path, &self.base_index(&base))?;
        save(&self.folder.join("base.json"), &base)?;
        if let Some(old) = old {
            let _ = fs::remove_file(self.base_index(&old));
            self.drop_branch(layerfs, store, &old.branch)?;
        }
        Ok(())
    }

    /// Directory inside `.git/layerfs` for temporary staging folders.
    pub fn scratch_dir(&self) -> &Path {
        &self.folder
    }

    /// Remove a LayerFS Branch now, or at a later prune if LayerFS still holds it.
    pub fn drop_branch(&self, layerfs: &LayerFs, store: &str, branch: &str) -> Result<()> {
        let note = self.folder.join("removed").join(branch);
        layerfs::write(&note, store.as_bytes())?;
        if layerfs.remove_branch(store, branch).is_ok() {
            let _ = fs::remove_file(&note);
        }
        Ok(())
    }

    /// Try again to remove the Branches LayerFS held before.
    pub fn drop_held_branches(&self, layerfs: &LayerFs) -> Result<()> {
        for name in names(&self.folder.join("removed"))? {
            let note = self.folder.join("removed").join(&name);
            let store = fs::read_to_string(&note)
                .map_err(|error| format!("{}: {error}", note.display()))?;
            // `remove` could not end the Workspace of a detached mount while its daemon ran.
            if layerfs.knows(&store, &name)? {
                let _ = layerfs.unmount(&name);
            }
            if layerfs.remove_branch(&store, &name).is_ok() {
                let _ = fs::remove_file(&note);
            }
        }
        Ok(())
    }

    /// Every worktree of this tool that is registered in the repository.
    pub fn worktrees(&self) -> Result<Vec<Worktree>> {
        let folder = self.common.join("worktrees");
        let mut found = Vec::new();
        for name in names(&folder)? {
            let git_dir = folder.join(name);
            let record = match load::<Record>(&git_dir.join("layerfs.json")) {
                Ok(record) => record,
                // One damaged record must not keep the other worktrees from being used.
                Err(error) => {
                    eprintln!("git-layerfs: warning: skipped a worktree: {error}");
                    continue;
                }
            };
            let Some(mut record) = record.filter(|record| self.is_ours(&record.common)) else {
                continue;
            };
            let moved = record.common != self.common;
            record.common.clone_from(&self.common);
            let worktree = Worktree { git_dir, record };
            if moved {
                worktree.save()?;
            }
            found.push(worktree);
        }
        Ok(found)
    }

    /// The worktree at `path`, which need not exist.
    pub fn worktree(&self, path: &str) -> Result<Option<Worktree>> {
        let paths = candidates(path);
        Ok(self
            .worktrees()?
            .into_iter()
            .find(|worktree| paths.contains(&worktree.record.path)))
    }

    /// Folders registered by an `add` that was killed before it wrote the worktree's record.
    /// They have no files yet. No `add` is running, because it would hold the lock.
    pub fn unrecorded(&self) -> Result<Vec<PathBuf>> {
        let folder = self.common.join("worktrees");
        let mut found = Vec::new();
        for name in names(&folder)? {
            let git_dir = folder.join(name);
            let locked = fs::read_to_string(git_dir.join("locked"));
            if git_dir.join("layerfs.json").exists()
                || !locked.is_ok_and(|reason| reason.trim_end() == LOCK_REASON)
            {
                continue;
            }
            let Ok(pointer) = fs::read_to_string(git_dir.join("gitdir")) else {
                continue;
            };
            // Joining keeps an absolute path, and follows a relative one from the Git directory.
            let pointer = git_dir.join(pointer.trim_end());
            found.extend(pointer.parent().map(Path::to_path_buf));
        }
        Ok(found)
    }

    /// Delete the Git registration of the worktree at `path`. Git also deletes the folder if it
    /// is still there, so nothing may be mounted in it.
    pub fn unregister(&self, path: &Path) -> Result<()> {
        let arguments = ["worktree", "remove", "--force", "--force"].map(OsStr::new);
        git::run(
            git::at(&self.common),
            &[&arguments[..], &[path.as_os_str()]].concat(),
        )
    }
}

/// The paths that `path` can mean in a record: with every link resolved, and with only its
/// parent resolved, for a folder that is missing or a mount that only answers errors.
pub fn candidates(path: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    found.extend(Path::new(path).canonicalize().ok());
    if let Ok(absolute) = std::path::absolute(path)
        && let (Some(parent), Some(name)) = (absolute.parent(), absolute.file_name())
    {
        // The parent is gone too when a folder of several worktrees was moved.
        found.push(match parent.canonicalize() {
            Ok(parent) => parent.join(name),
            Err(_) => absolute.clone(),
        });
    }
    found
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

fn names(folder: &Path) -> Result<Vec<String>> {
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

fn load<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|error| format!("{}: {error}", path.display())),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("{}: {error}", path.display())),
    }
}

fn save<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(value).map_err(|error| error.to_string())?;
    layerfs::write(path, &bytes)
}
