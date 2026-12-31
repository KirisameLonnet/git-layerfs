//! Git worktrees and isolated directory workspaces whose files live in
//! [LayerFS](https://github.com/Ephemeral-AI-Lab/layerfs).
//!
//! Every Git worktree is an ordinary Git worktree registration whose folder is a mounted LayerFS
//! Branch. The registration (HEAD, index, reflog) stays in the repository, outside LayerFS.
//! Non-Git directories can also be mounted as isolated copy-on-write LayerFS workspaces with
//! conflict-checked write-back to their source directory.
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
mod diff;
mod directory;
mod git;
mod inspect;
mod layerfs;
mod mounts;
mod process;
mod repo;
mod slice;
mod stats;
mod turn;
mod upkeep;
mod worktree;

use std::path::{Path, PathBuf};
use std::time::Duration;

use layerfs::LayerFs;
use serde::{Deserialize, Serialize};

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

/// A persisted LayerFS commit of a mounted workspace.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checkpoint {
    /// Root folder of the mounted workspace.
    pub root: PathBuf,
    /// LayerFS Commit ID capturing the workspace's files at this checkpoint.
    pub commit: String,
}

/// Kind of net file change between two LayerFS commits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileChangeKind {
    /// File did not exist in the starting commit.
    Added,
    /// File existed in both commits and changed content, type, or mode.
    Modified,
    /// File no longer exists in the ending commit.
    Deleted,
}

/// Net change of one file between two LayerFS commits.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChange {
    /// Path relative to the workspace root.
    pub path: String,
    /// Whether the file was added, modified, or deleted.
    pub kind: FileChangeKind,
    /// Added text lines (0 for binary files).
    pub additions: u64,
    /// Removed text lines (0 for binary files).
    pub deletions: u64,
    /// Unified diff hunks, omitted for binary, sensitive, or over-budget patches.
    pub patch: Option<String>,
}

/// Per-workspace logical size and dirty state in LayerFS.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceUsage {
    /// Root folder of the workspace.
    pub root: PathBuf,
    /// Name of the backing LayerFS Store.
    pub store: String,
    /// Logical bytes of files in the workspace's LayerFS Branch.
    pub logical_bytes: u64,
    /// Number of files in the workspace's LayerFS Branch.
    pub file_count: u64,
    /// Whether uncommitted overlay changes exist since the last LayerFS commit.
    pub dirty: bool,
}

/// Physical and deduplicated usage of one LayerFS Store managed by this home.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreUsage {
    /// Store identifier.
    pub store: String,
    /// Physical bytes occupied on disk by the Store database and packs.
    pub physical_bytes: u64,
    /// Logical bytes across live roots in the Store.
    pub logical_bytes: u64,
    /// Deduplicated and compressed stored pack bytes.
    pub stored_bytes: u64,
    /// Reclaimable bytes reported by the Store.
    pub reusable_bytes: u64,
    /// Number of currently mounted workspaces backed by this Store.
    pub mounted_workspaces: usize,
    /// Whether removed branches or reclaimable space await compaction.
    pub needs_compact: bool,
}

/// Outcome of compacting one LayerFS Store.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactOutcome {
    /// Store identifier.
    pub store: String,
    /// Bytes freed as reported by `layerfs store compact`.
    pub freed_bytes: u64,
    /// Physical Store size before compaction.
    pub physical_bytes_before: u64,
    /// Physical Store size after compaction.
    pub physical_bytes_after: u64,
    /// Number of workspaces that were busy and prevented unmounting (`0` when compacted).
    pub busy_workspaces: usize,
}

/// Outcome of checking one LayerFS Store with `store doctor`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorOutcome {
    /// Store identifier.
    pub store: String,
    /// Whether the Store passed all health checks.
    pub ok: bool,
    /// Optional diagnostic summary when reported by LayerFS.
    pub message: Option<String>,
}

/// Metadata of a non-Git isolated directory workspace managed in LayerFS.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectoryInfo {
    /// Canonical path of the original source directory.
    pub source: PathBuf,
    /// Canonical mount path of the isolated workspace.
    pub path: PathBuf,
    /// LayerFS Store identifier backing this workspace.
    pub store: String,
    /// Base LayerFS Commit ID corresponding to `source` at creation or last apply-back.
    pub base_commit: String,
}

/// Result of writing changes from an isolated directory workspace back to its source directory.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplyOutcome {
    /// Number of added or modified entries written to the source directory.
    pub written: usize,
    /// Number of removed entries deleted from the source directory.
    pub deleted: usize,
    /// Relative paths that conflicted with concurrent edits in the source directory. When
    /// non-empty (and `force` was `false`), no files in the source directory were modified.
    pub conflicts: Vec<String>,
}

/// Metadata of a zero-copy sub-slice forked from a LayerFS workspace.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SliceInfo {
    /// Caller-chosen identifier unique within this LayerFS home.
    pub id: String,
    /// Canonical root path of the parent workspace.
    pub parent_root: PathBuf,
    /// Canonical mount path of this slice.
    pub path: PathBuf,
    /// Backing LayerFS Store identifier.
    pub store: String,
    /// LayerFS Commit ID the slice was forked from.
    pub base_commit: String,
}

/// Result of three-way merging a sub-slice back into its parent workspace.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SliceMergeOutcome {
    /// Whether the merge succeeded (`false` when file conflicts prevented merging).
    pub merged: bool,
    /// Resulting LayerFS Commit ID on the parent workspace when `merged` is `true`.
    pub commit: Option<String>,
    /// Sorted, deduplicated workspace-relative paths that conflicted (empty when `merged` is `true`).
    pub conflicts: Vec<String>,
    /// Whether the slice had no net changes to apply onto the parent workspace.
    pub unchanged: bool,
}

/// Kind of filesystem entry in a historical LayerFS commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryType {
    /// Regular file.
    File,
    /// Directory.
    Dir,
    /// Symbolic link.
    Symlink,
    /// Any other entry kind.
    Other,
}

/// One entry returned by historical directory listing or globbing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitEntry {
    /// Final path component (file or directory name).
    pub name: String,
    /// Path relative to the workspace root, without a leading `/`.
    pub path: String,
    /// Entry kind.
    pub kind: EntryType,
    /// File size in bytes when reported by LayerFS.
    pub size: Option<u64>,
}

/// One page of directory entries read from a historical LayerFS commit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitListPage {
    /// Resolved LayerFS Commit ID.
    pub commit: String,
    /// Listed folder path relative to the workspace root (`""` for the root).
    pub path: String,
    /// Entries on this page (excluding `.git`).
    pub items: Vec<CommitEntry>,
    /// Pagination cursor for fetching the next page, if any.
    pub next_cursor: Option<String>,
}

/// Contents or metadata of one file read from a historical LayerFS commit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitFileRead {
    /// Resolved LayerFS Commit ID.
    pub commit: String,
    /// File path relative to the workspace root, without a leading `/`.
    pub path: String,
    /// Total file size in bytes.
    pub size: u64,
    /// Whether LayerFS classified the file as binary.
    pub binary: bool,
    /// UTF-8 text window when `binary` is `false`.
    pub text: Option<String>,
    /// First 1-based line number returned, if any.
    pub start_line: Option<u64>,
    /// Last 1-based line number returned, if any.
    pub end_line: Option<u64>,
    /// Next 1-based line number to pass for continuing the read, if truncated.
    pub next_line: Option<u64>,
    /// Whether any returned line was truncated for length.
    pub line_truncated: bool,
}

/// One page of glob matches read from a historical LayerFS commit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitGlobPage {
    /// Resolved LayerFS Commit ID.
    pub commit: String,
    /// Matching entries on this page (excluding `.git`).
    pub items: Vec<CommitEntry>,
    /// Pagination cursor for fetching the next page, if any.
    pub next_cursor: Option<String>,
}

/// One line match returned by historical grep.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitGrepMatch {
    /// File path relative to the workspace root, without a leading `/`.
    pub path: String,
    /// 1-based line number within the file.
    pub line: u64,
    /// Matched line text.
    pub text: String,
    /// Whether the line text was truncated.
    pub line_truncated: bool,
    /// Whether this entry is a surrounding context line rather than a direct match.
    pub is_context: bool,
}

/// Query options for [`Worktrees::grep_at`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitGrepOptions {
    /// Regular expression or literal string (when `fixed_strings` is `true`) to search for.
    pub pattern: String,
    /// Optional file or folder path relative to the workspace root to restrict the search to.
    pub path: Option<String>,
    /// Optional glob pattern of paths to include.
    pub include: Option<String>,
    /// Optional glob pattern of paths to exclude.
    pub exclude: Option<String>,
    /// Match letters case-insensitively.
    pub case_insensitive: bool,
    /// Treat `pattern` as literal text instead of a regular expression.
    pub fixed_strings: bool,
    /// Maximum number of matches to return (clamped to `1..=1000`).
    pub limit: usize,
    /// Pagination cursor from a previous [`CommitGrepPage`].
    pub cursor: Option<String>,
}

/// One page of grep matches read from a historical LayerFS commit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitGrepPage {
    /// Resolved LayerFS Commit ID.
    pub commit: String,
    /// Matching lines on this page (excluding `.git`).
    pub items: Vec<CommitGrepMatch>,
    /// Pagination cursor for fetching the next page, if any.
    pub next_cursor: Option<String>,
}

/// One uncommitted overlay entry reported by [`Worktrees::dirty_snapshot`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverlayChange {
    /// Path relative to the workspace root, without a leading `/`.
    pub path: String,
    /// Whether the entry was added, modified, or deleted in the overlay.
    pub kind: FileChangeKind,
}

/// Incremental snapshot of uncommitted overlay changes for a mounted LayerFS workspace.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirtySnapshot {
    /// Canonical root folder of the workspace.
    pub root: PathBuf,
    /// Base LayerFS Commit ID the overlay is mounted on.
    pub commit: String,
    /// Whether any non-`.git` uncommitted overlay changes exist.
    pub dirty: bool,
    /// Whether more uncommitted entries exist beyond the requested `limit`.
    pub truncated: bool,
    /// Up to `limit` uncommitted overlay entries (excluding `.git`).
    pub changes: Vec<OverlayChange>,
}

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

/// The worktrees and directory workspaces whose LayerFS data is in one folder.
///
/// Several processes and threads can use the same folder: one call at a time changes a
/// repository or directory group, and the others wait or, where their description says so, fail.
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

    /// Whether a worktree, directory workspace, or sub-slice was ever added with this data.
    #[must_use]
    pub fn is_used(&self) -> bool {
        self.layerfs.is_used() || directory::is_used(&self.layerfs) || slice::is_used(&self.layerfs)
    }

    /// Create a Git worktree at `path` of the repository that the folder `repository` is in.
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

    /// Create and mount an isolated LayerFS workspace at `target` from a non-Git directory
    /// `source`. Repeated workspaces for the same `source` share one deduplicated LayerFS Store.
    ///
    /// # Errors
    /// When `source` is invalid, `target` is non-empty, or LayerFS fails to import or mount.
    pub fn add_directory(
        &self,
        source: &Path,
        target: &Path,
    ) -> std::result::Result<DirectoryInfo, Error> {
        directory::add(&self.layerfs, source, target).map_err(Error)
    }

    /// Inspect the isolated directory workspace matching or containing `path`, if any.
    ///
    /// # Errors
    /// When workspace metadata on disk is unreadable.
    pub fn directory(&self, path: &Path) -> std::result::Result<Option<DirectoryInfo>, Error> {
        directory::info_at(&self.layerfs, path).map_err(Error)
    }

    /// Apply net changes from the isolated directory workspace containing `path` back to its
    /// original `source` directory. When `force` is `false`, concurrent modifications in `source`
    /// on touched paths are returned in [`ApplyOutcome::conflicts`] without modifying `source`.
    ///
    /// # Errors
    /// When `path` is not a mounted isolated directory workspace or I/O fails.
    pub fn apply_directory(
        &self,
        path: &Path,
        force: bool,
    ) -> std::result::Result<ApplyOutcome, Error> {
        let record = directory::find_record(&self.layerfs, path, true)
            .map_err(Error)?
            .ok_or_else(|| {
                Error(format!(
                    "{}: not an isolated directory workspace",
                    path.display()
                ))
            })?;
        directory::apply(&self.layerfs, &record, force).map_err(Error)
    }

    /// Whether the files of the worktree or directory workspace at `path` are in LayerFS, mounted
    /// or not.
    ///
    /// # Errors
    /// When that cannot be told. Then do not delete the folder: its files may only be in LayerFS.
    pub fn has(&self, repository: Option<&Path>, path: &Path) -> std::result::Result<bool, Error> {
        if directory::has(&self.layerfs, path).map_err(Error)? {
            return Ok(true);
        }
        worktree::is_ours(&self.layerfs, repository, path).map_err(Error)
    }

    /// Unmount and delete the worktree or directory workspace at `path`, with its registration.
    ///
    /// # Returns
    /// `false` when [`Self::has`] says so, as for an ordinary Git worktree. Then nothing was done.
    ///
    /// # Errors
    /// When the workspace is in use, belongs to another program, or cannot safely be unmounted.
    pub fn remove(
        &self,
        repository: Option<&Path>,
        path: &Path,
        force: bool,
    ) -> std::result::Result<bool, Error> {
        if directory::remove(&self.layerfs, path).map_err(Error)? {
            return Ok(true);
        }
        worktree::remove_found(&self.layerfs, repository, path, force).map_err(Error)
    }

    /// Run `git worktree prune`, then delete the registrations of LayerFS worktrees whose folder is
    /// gone and of calls that were killed. Worktrees whose files may still be in LayerFS stay.
    ///
    /// # Errors
    /// When something could not be deleted, or another call has the repository for more than a few
    /// seconds.
    pub fn prune(&self, repository: &Path) -> std::result::Result<(), Error> {
        worktree::prune(&self.layerfs, Some(repository), &args::Prune::default()).map_err(Error)
    }

    /// Mount every worktree, directory workspace, and active sub-slice of this data that is not
    /// mounted, as after a reboot.
    ///
    /// # Errors
    /// When some could not be mounted. The others are.
    pub fn mount_all(&self) -> std::result::Result<(), Error> {
        let git_res = worktree::mount_all(&self.layerfs);
        let dir_res = directory::mount_all(&self.layerfs);
        let slice_res = slice::mount_all(&self.layerfs);
        git_res.and(dir_res).and(slice_res).map_err(Error)
    }

    /// Make the empty folders of unmounted worktrees, directory workspaces, and active sub-slices
    /// read-only until they are mounted.
    ///
    /// # Errors
    /// When the list of repositories, directories, or slices cannot be read.
    pub fn protect_unmounted(&self) -> std::result::Result<(), Error> {
        let git_res = worktree::protect_unmounted(&self.layerfs);
        let dir_res = directory::protect_unmounted(&self.layerfs);
        let slice_res = slice::protect_unmounted(&self.layerfs);
        git_res.and(dir_res).and(slice_res).map_err(Error)
    }

    /// Save the files of every workspace in LayerFS, mount those whose daemon has ended, promote
    /// quiescent build caches into shared repository bases, and compact idle Stores.
    ///
    /// # Errors
    /// When something failed. The rest is done.
    pub fn maintain(&self) -> std::result::Result<(), Error> {
        upkeep::maintain(&self.layerfs).map_err(Error)
    }

    /// Like [`Self::maintain`], while excluding `busy_roots` (workspaces with active Agent turns,
    /// scripts, or builds) from background build-cache warming.
    ///
    /// # Errors
    /// When something failed. The rest is done.
    pub fn maintain_idle(&self, busy_roots: &[PathBuf]) -> std::result::Result<(), Error> {
        upkeep::maintain_idle(&self.layerfs, busy_roots).map_err(Error)
    }

    /// Immediately checkpoint the mounted LayerFS workspace containing `path` and return its
    /// LayerFS [`Checkpoint`], or `Ok(None)` when `path` is not inside a LayerFS workspace of this
    /// home.
    ///
    /// # Errors
    /// When the workspace belongs to this home but is unmounted or LayerFS fails to commit.
    pub fn checkpoint(&self, path: &Path) -> std::result::Result<Option<Checkpoint>, Error> {
        turn::checkpoint(&self.layerfs, path).map_err(Error)
    }

    /// Compute net file changes between `from_commit` and `to_commit` for the LayerFS workspace
    /// containing `path`, attaching unified diff patches up to `patch_budget` bytes.
    ///
    /// # Errors
    /// When `path` is not a LayerFS workspace or LayerFS fails to diff the commits.
    pub fn diff(
        &self,
        path: &Path,
        from_commit: &str,
        to_commit: &str,
        patch_budget: usize,
    ) -> std::result::Result<Vec<FileChange>, Error> {
        turn::diff_commits(&self.layerfs, path, from_commit, to_commit, patch_budget).map_err(Error)
    }

    /// Rewind the mounted LayerFS workspace containing `path` to `commit`, keeping the prior
    /// branch pinned so rewinding remains reversible until removal or compaction.
    ///
    /// # Errors
    /// When `path` is not a mounted LayerFS workspace, is busy, or `commit` is unknown.
    pub fn rewind(&self, path: &Path, commit: &str) -> std::result::Result<Checkpoint, Error> {
        turn::rewind(&self.layerfs, path, commit).map_err(Error)
    }

    /// Fork a new LayerFS workspace at `target_path` initialized to the exact file tree of
    /// `commit` from the workspace containing `source_path`.
    ///
    /// # Errors
    /// When `source_path` is not a LayerFS workspace, `target_path` is invalid, or Git/LayerFS
    /// refuses.
    pub fn fork_at(
        &self,
        source_path: &Path,
        target_path: &Path,
        commit: &str,
        git_arguments: &[impl AsRef<str>],
    ) -> std::result::Result<(), Error> {
        let args = git_arguments
            .iter()
            .map(|arg| arg.as_ref().to_owned())
            .collect::<Vec<_>>();
        turn::fork_at(&self.layerfs, source_path, target_path, commit, &args).map_err(Error)
    }

    /// Return logical usage and dirty state for the LayerFS workspace matching or containing
    /// `path`, or `Ok(None)` if not managed by this home.
    ///
    /// # Errors
    /// When LayerFS fails to read project stats.
    pub fn usage(&self, path: &Path) -> std::result::Result<Option<WorkspaceUsage>, Error> {
        stats::usage(&self.layerfs, path).map_err(Error)
    }

    /// Lightweight probe of whether the LayerFS workspace containing `path` has uncommitted
    /// overlay edits since its last LayerFS commit.
    ///
    /// # Errors
    /// When LayerFS fails to query workspace status.
    pub fn is_dirty(&self, path: &Path) -> std::result::Result<Option<bool>, Error> {
        stats::is_dirty(&self.layerfs, path).map_err(Error)
    }

    /// Return an incremental snapshot of uncommitted overlay changes (excluding `.git`) for the
    /// LayerFS workspace containing `path`, capped at `limit` entries, or `Ok(None)` when `path`
    /// is not managed by this home.
    ///
    /// # Errors
    /// When LayerFS fails to query workspace status or paginate overlay changes.
    pub fn dirty_snapshot(
        &self,
        path: &Path,
        limit: usize,
    ) -> std::result::Result<Option<DirtySnapshot>, Error> {
        stats::dirty_snapshot(&self.layerfs, path, limit).map_err(Error)
    }

    /// Fork and mount a zero-copy sub-slice from the mounted LayerFS workspace containing
    /// `parent_path` at `mount_path`.
    ///
    /// The parent workspace is checkpointed first. When `at_commit` is `Some(commit)`, the slice
    /// forks at that historical commit; otherwise it forks at the freshly created parent
    /// checkpoint. Any `.git` pointer inherited from a Git worktree checkpoint is removed from the
    /// slice mount so concurrent sub-agents never contend on the parent's Git index lock.
    ///
    /// # Errors
    /// When `slice_id` or `mount_path` is invalid, `parent_path` is not a mounted workspace of
    /// this home, or LayerFS refuses to fork or mount.
    pub fn create_slice(
        &self,
        parent_path: &Path,
        slice_id: &str,
        mount_path: &Path,
        at_commit: Option<&str>,
    ) -> std::result::Result<SliceInfo, Error> {
        slice::create(&self.layerfs, parent_path, slice_id, mount_path, at_commit).map_err(Error)
    }

    /// List all active sub-slices belonging to the parent workspace containing `parent_path`,
    /// sorted lexicographically by [`SliceInfo::id`].
    ///
    /// # Errors
    /// When slice metadata on disk is unreadable.
    pub fn list_slices(&self, parent_path: &Path) -> std::result::Result<Vec<SliceInfo>, Error> {
        slice::list(&self.layerfs, parent_path).map_err(Error)
    }

    /// Three-way merge `slice_id` back into its parent workspace at `parent_path`.
    ///
    /// Uncommitted edits in the slice and parent workspace are saved before merging. On file
    /// conflicts, the parent workspace mount is left untouched and [`SliceMergeOutcome::merged`]
    /// is `false` with sorted conflict paths in [`SliceMergeOutcome::conflicts`]. The slice itself
    /// remains mounted until explicitly removed with [`Self::remove_slice`].
    ///
    /// # Errors
    /// When the slice or parent workspace is missing, unmounted, or busy during remount.
    pub fn merge_slice(
        &self,
        parent_path: &Path,
        slice_id: &str,
    ) -> std::result::Result<SliceMergeOutcome, Error> {
        slice::merge(&self.layerfs, parent_path, slice_id).map_err(Error)
    }

    /// Unmount and delete the sub-slice `slice_id` and its backing LayerFS branch.
    ///
    /// # Returns
    /// `Ok(false)` when no slice with `slice_id` exists in this home.
    ///
    /// # Errors
    /// When `slice_id` is invalid, the slice mount is busy, or cleanup fails.
    pub fn remove_slice(&self, slice_id: &str) -> std::result::Result<bool, Error> {
        slice::remove(&self.layerfs, slice_id).map_err(Error)
    }

    /// List entries of `folder` at historical `commit` in the workspace containing
    /// `workspace_path`, reading directly from the LayerFS Store without mounting or touching any
    /// live mount.
    ///
    /// # Errors
    /// When `commit` or `folder` is invalid, `.git` is requested, or LayerFS refuses.
    pub fn list_at(
        &self,
        workspace_path: &Path,
        commit: &str,
        folder: &str,
        limit: usize,
        cursor: Option<&str>,
    ) -> std::result::Result<CommitListPage, Error> {
        inspect::list_at(&self.layerfs, workspace_path, commit, folder, limit, cursor)
            .map_err(Error)
    }

    /// Read `file_path` (or a 1-based line window of it) at historical `commit` in the workspace
    /// containing `workspace_path`, directly from the LayerFS Store without mounting.
    ///
    /// # Errors
    /// When `commit`, `file_path`, or line bounds are invalid, `.git` is requested, or LayerFS
    /// refuses.
    pub fn read_at(
        &self,
        workspace_path: &Path,
        commit: &str,
        file_path: &str,
        start_line: Option<u64>,
        max_lines: Option<u64>,
    ) -> std::result::Result<CommitFileRead, Error> {
        inspect::read_at(
            &self.layerfs,
            workspace_path,
            commit,
            file_path,
            start_line,
            max_lines,
        )
        .map_err(Error)
    }

    /// Match files by glob `pattern` under `folder` (defaulting to the workspace root) at
    /// historical `commit` without mounting.
    ///
    /// # Errors
    /// When `commit`, `pattern`, or `folder` is invalid, `.git` is requested, or LayerFS refuses.
    #[allow(clippy::too_many_arguments)]
    pub fn glob_at(
        &self,
        workspace_path: &Path,
        commit: &str,
        pattern: &str,
        folder: Option<&str>,
        exclude: Option<&str>,
        limit: usize,
        cursor: Option<&str>,
    ) -> std::result::Result<CommitGlobPage, Error> {
        inspect::glob_at(
            &self.layerfs,
            workspace_path,
            commit,
            pattern,
            folder,
            exclude,
            limit,
            cursor,
        )
        .map_err(Error)
    }

    /// Search file contents at historical `commit` in the workspace containing `workspace_path`
    /// without mounting.
    ///
    /// # Errors
    /// When `commit` or `options` are invalid, `.git` is requested, or LayerFS refuses.
    pub fn grep_at(
        &self,
        workspace_path: &Path,
        commit: &str,
        options: &CommitGrepOptions,
    ) -> std::result::Result<CommitGrepPage, Error> {
        inspect::grep_at(&self.layerfs, workspace_path, commit, options).map_err(Error)
    }

    /// Summarize physical disk size, logical size, stored bytes, and reclaimable space for every
    /// LayerFS Store in this home.
    ///
    /// # Errors
    /// When LayerFS fails to query Store statistics.
    pub fn stores(&self) -> std::result::Result<Vec<StoreUsage>, Error> {
        stats::stores(&self.layerfs).map_err(Error)
    }

    /// Safely checkpoint, unmount idle workspaces, compact `store` (or all Stores when `None`),
    /// and remount every workspace afterwards.
    ///
    /// # Errors
    /// When compaction or remounting fails.
    pub fn compact(&self, store: Option<&str>) -> std::result::Result<Vec<CompactOutcome>, Error> {
        stats::compact(&self.layerfs, store).map_err(Error)
    }

    /// Run `layerfs store doctor` on `store` (or all Stores when `None`).
    ///
    /// # Errors
    /// When Store enumeration fails.
    pub fn doctor(&self, store: Option<&str>) -> std::result::Result<Vec<DoctorOutcome>, Error> {
        stats::doctor(&self.layerfs, store).map_err(Error)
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
