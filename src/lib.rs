//! Git worktrees whose files live in [LayerFS](https://github.com/Ephemeral-AI-Lab/layerfs).
//!
//! Every worktree is an ordinary Git worktree registration whose folder is a mounted LayerFS
//! Branch. The registration (HEAD, index, reflog) stays in the repository, outside LayerFS.
//!
//! This is the library behind the command `git layerfs`, for programs that manage worktrees
//! themselves. They need the official `layerfs` program 2.0.1 or newer and Git 2.36 or newer, but
//! not the command. Start with [`Worktrees`].
//!
//! ```no_run
//! use std::path::Path;
//! use git_layerfs::{Settings, Worktrees};
//!
//! # fn main() -> Result<(), git_layerfs::Error> {
//! let worktrees = Worktrees::new(Settings::new("/data/my-program/layerfs"));
//! let repository = Path::new("/src/project");
//! let path = Path::new("/data/my-program/worktrees/feature");
//!
//! // At the start of the program, because a reboot ends every mount.
//! worktrees.mount_all()?;
//! worktrees.add(repository, path, &["-b", "feature", "main"])?;
//! // Every few minutes: a crash of LayerFS costs what changed since.
//! worktrees.maintain()?;
//! worktrees.remove(Some(repository), path, false)?;
//! # Ok(())
//! # }
//! ```
//!
//! Every call can take long, and blocks. What a caller cannot see from the result, such as files
//! that were put back after a crash, goes to the [`log`] facade.

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
compile_error!("git-layerfs needs Linux or macOS, as LayerFS does");

mod args;
#[doc(hidden)]
pub mod command_line;
mod git;
mod layerfs;
mod mounts;
mod process;
mod repo;
mod upkeep;
mod worktree;

use std::path::{Path, PathBuf};
use std::time::Duration;

use layerfs::LayerFs;

type Result<T> = std::result::Result<T, String>;

/// Why a call failed, in words for a person.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error(String);

impl std::fmt::Display for Error {
    fn fmt(&self, to: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        to.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

/// Where LayerFS is, and where its data goes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    /// Folder for the LayerFS data and the list of repositories. It is made when it is needed, and
    /// must be on a file system of this computer.
    ///
    /// The command `git layerfs` has another one, as other programs do. Several can add worktrees
    /// to one repository. Each mounts, saves and removes only its own.
    pub root: PathBuf,
    /// The `layerfs` program.
    pub program: PathBuf,
    /// `LAYERFS_BUILD`, for a LayerFS that was not installed.
    pub build: Option<PathBuf>,
    /// How long [`Worktrees::remove`] waits for another call that has the repository before it
    /// fails.
    pub wait: Duration,
}

impl Settings {
    /// Settings with the data in `root`, the `layerfs` on `PATH`, and a minute to wait.
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            program: "layerfs".into(),
            build: None,
            wait: Duration::from_secs(60),
        }
    }
}

/// The worktrees whose LayerFS data is in one folder.
///
/// Several processes and threads can use the same folder: one call at a time changes a
/// repository, and the others wait or, where their description says so, fail.
#[derive(Clone, Debug)]
pub struct Worktrees {
    layerfs: LayerFs,
}

impl Worktrees {
    /// Use the LayerFS data that `settings` name. This does nothing yet.
    #[must_use]
    pub fn new(settings: Settings) -> Self {
        Self {
            layerfs: LayerFs::with(settings),
        }
    }

    /// Whether a worktree was ever added with this data. Without one there is nothing to mount or
    /// maintain. [`Self::has`] and [`Self::remove`] also know the worktrees of other programs.
    #[must_use]
    pub fn is_used(&self) -> bool {
        self.layerfs.is_used()
    }

    /// Create a worktree at `path` of the repository that the folder `repository` is in.
    ///
    /// `arguments` are the options and the commit of `git worktree add`, such as
    /// `["-b", "feature", "main"]`.
    ///
    /// # Errors
    /// When Git or LayerFS refuses. Then the worktree and a branch made for it are gone again.
    pub fn add(
        &self,
        repository: &Path,
        path: &Path,
        arguments: &[impl AsRef<str>],
    ) -> std::result::Result<(), Error> {
        let path = std::path::absolute(path)
            .ok()
            .and_then(|path| path.into_os_string().into_string().ok())
            .ok_or_else(|| Error(format!("{}: not a usable path", path.display())))?;
        let arguments = arguments.iter().map(|word| word.as_ref().to_owned());
        let words = [path].into_iter().chain(arguments).collect::<Vec<_>>();
        args::Add::parse(&words)
            .and_then(|add| worktree::add(&self.layerfs, Some(repository), &add))
            .map_err(Error)
    }

    /// Whether the files of the worktree at `path` are in LayerFS, mounted or not. They can be
    /// those of another program that uses this library, or of the command.
    ///
    /// `repository` is a folder of its repository, if that is known. Every repository that this
    /// data has worktrees of is asked too, and the one that the folder's `.git` names. So without
    /// `repository` this may not know an unmounted worktree of another program, whose folder is
    /// empty. This waits for no other call.
    ///
    /// # Errors
    /// When that cannot be told. Then do not delete the folder: its files may only be in LayerFS.
    pub fn has(&self, repository: Option<&Path>, path: &Path) -> std::result::Result<bool, Error> {
        worktree::is_ours(&self.layerfs, repository, path).map_err(Error)
    }

    /// Unmount and delete the worktree at `path`, with its registration. The branch stays.
    ///
    /// Without `force`, one with changes that Git does not have stays. `repository` is as in
    /// [`Self::has`].
    ///
    /// # Returns
    /// `false` when [`Self::has`] says so, as for an ordinary Git worktree. Then nothing was done.
    ///
    /// # Errors
    /// When the worktree is in use, belongs to another program, or it is not certain that it can be
    /// deleted, and when another call has the repository for longer than [`Settings::wait`]. Then
    /// it keeps its files.
    pub fn remove(
        &self,
        repository: Option<&Path>,
        path: &Path,
        force: bool,
    ) -> std::result::Result<bool, Error> {
        worktree::remove_found(&self.layerfs, repository, path, force).map_err(Error)
    }

    /// Run `git worktree prune`, then delete the registrations of LayerFS worktrees whose folder is
    /// gone and of calls that were killed. Worktrees whose files may still be in LayerFS stay.
    ///
    /// # Errors
    /// When something could not be deleted, or another call has the repository for more than a few
    /// seconds. What Git can prune by itself is done even then.
    pub fn prune(&self, repository: &Path) -> std::result::Result<(), Error> {
        worktree::prune(&self.layerfs, Some(repository), &args::Prune::default()).map_err(Error)
    }

    /// Mount every worktree of this data that is not mounted, as after a reboot.
    ///
    /// After a crash of LayerFS a worktree has the files of the last [`Self::maintain`], or, if Git
    /// has committed or staged something since, those of HEAD. Changes that this replaces go to
    /// `layerfs/saved` in the repository's Git directory, and a warning to the log.
    ///
    /// # Errors
    /// When some could not be mounted. The others are.
    pub fn mount_all(&self) -> std::result::Result<(), Error> {
        worktree::mount_all(&self.layerfs).map_err(Error)
    }

    /// Make the empty folders of unmounted worktrees read-only until they are mounted.
    ///
    /// Files written there meanwhile would keep a worktree from being mounted. This does not call
    /// LayerFS, so it is quick even when [`Self::mount_all`] will not be.
    ///
    /// # Errors
    /// When the list of repositories cannot be read.
    pub fn protect_unmounted(&self) -> std::result::Result<(), Error> {
        worktree::protect_unmounted(&self.layerfs).map_err(Error)
    }

    /// Save the files of every worktree in LayerFS, mount those whose daemon has ended, and give
    /// back the space of removed worktrees where no other is mounted. Call it every few minutes.
    ///
    /// A repository that another call has is left for the next time.
    ///
    /// # Errors
    /// When something failed. The rest is done.
    pub fn maintain(&self) -> std::result::Result<(), Error> {
        upkeep::maintain(&self.layerfs).map_err(Error)
    }
}

/// Whether anything is mounted at `path` or below it, by LayerFS or not. Deleting such a folder
/// would delete the files in the mount.
///
/// # Errors
/// When the system's list of mounts cannot be read.
pub fn contains_mount(path: &Path) -> std::result::Result<bool, Error> {
    mounts::any_within(path).map_err(Error)
}
