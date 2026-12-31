//! Running the `layerfs` program against the home that `git layerfs` keeps for itself.

use std::fs::{self, File, TryLockError};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::git::Git;
use crate::process::{self, Failure};
use crate::repo::meanings;
use crate::{Result, Settings};

/// The most worktrees one repository's daemon holds. LayerFS allows no more, and its own
/// default is 16.
const WORKSPACES: &str = "256";
/// The one project of a Store that only one repository has.
const PROJECT: &str = "repo";
/// The machine LayerFS calls this computer.
const MACHINE: &str = if cfg!(target_os = "macos") {
    "macos-host"
} else {
    "linux-host"
};
/// How long a call waits for another one when its caller has little time, or can try again.
pub const SHORT_WAIT: Duration = Duration::from_secs(5);
/// How long `compact` waits for a daemon that is ending.
const COMPACT_WAIT: Duration = Duration::from_secs(3);

/// Time limits of a call nobody watches: for most, and for those that move the contents of files.
const LIMIT: Duration = Duration::from_secs(120);
const LONG_LIMIT: Duration = Duration::from_secs(15 * 60);
/// Time limit for finding out whether `systemd-run` works.
const SCOPE_LIMIT: Duration = Duration::from_secs(10);
/// [`Refusal::kind`] of a call that was stopped at its time limit.
const TIMED_OUT: &str = "TimedOut";
/// [`Refusal::kind`] of a call that ended without an answer that makes sense.
const BAD_ANSWER: &str = "BadAnswer";

/// Why `layerfs` refused a call.
#[derive(Debug)]
pub struct Refusal {
    /// Its stable name, such as `Busy`; empty when `layerfs` gave none.
    pub kind: String,
    pub message: String,
    /// Conflicting paths reported by `layerfs branch merge` on `Conflict` (exit 125).
    pub conflicts: Vec<String>,
}

/// Successful answer of `layerfs branch merge --into <branch> --detail`.
#[derive(Debug)]
pub struct MergeResult {
    pub commit: String,
    pub unchanged: bool,
}

/// Parsed answer of `layerfs workspace status --detail`.
#[derive(Debug)]
pub struct StatusChanges {
    pub commit: String,
    pub partial: bool,
    pub changes: Vec<(String, String)>,
}

/// One page returned by `layerfs workspace changes`.
#[derive(Debug)]
pub struct WorkspaceChangesPage {
    pub items: Vec<(String, String)>,
    pub next_cursor: Option<String>,
    pub partial: bool,
}

impl Refusal {
    /// Whether the call has done nothing and will do nothing.
    pub fn is_certain(&self) -> bool {
        ![TIMED_OUT, BAD_ANSWER, ""].contains(&self.kind.as_str())
    }

    /// Whether another try can go better: someone uses the files, or there was no answer.
    pub fn is_for_now(&self) -> bool {
        ["Busy", TIMED_OUT].contains(&self.kind.as_str())
    }
}

impl From<Refusal> for String {
    fn from(refusal: Refusal) -> Self {
        format!("layerfs refused ({}): {}", refusal.kind, refusal.message)
    }
}

type Answer = std::result::Result<Value, Refusal>;

#[derive(Clone, Debug)]
pub struct LayerFs {
    /// How to run Git, and whether someone watches the calls of `layerfs` too.
    pub git: Git,
    program: PathBuf,
    build: Option<PathBuf>,
    /// Folder of this tool: the LayerFS root, and the list of repositories.
    root: PathBuf,
    /// How long `remove` of the library waits for another call.
    pub wait: Duration,
    /// Store for the projects of new repositories; each gets one of its own without it.
    store: Option<String>,
}

impl LayerFs {
    /// Settings from Git config, all named `layerfs.*`.
    pub fn from_config() -> Result<Self> {
        let git = Git { attended: true };
        let root = match git.config_path("layerfs.root") {
            Some(root) => root,
            None => std::env::var_os("XDG_DATA_HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .or_else(|| std::env::home_dir().map(|home| home.join(".local/share")))
                .ok_or("no home folder; set the Git config `layerfs.root`")?
                .join("git-layerfs"),
        };
        Ok(Self {
            git,
            program: git
                .config_path("layerfs.program")
                .unwrap_or_else(|| "layerfs".into()),
            build: git.config_path("layerfs.build"),
            root,
            wait: SHORT_WAIT,
            store: git.config("layerfs.store", &[]),
        })
    }

    /// For a program that uses this library.
    pub fn with(settings: Settings) -> Self {
        Self {
            git: Git { attended: false },
            program: settings.program,
            build: settings.build,
            root: settings.root,
            wait: settings.wait,
            store: None,
        }
    }

    /// `text` for someone who uses the commands of this tool, and nothing for other programs.
    pub fn hint(&self, text: &'static str) -> &'static str {
        if self.git.attended { text } else { "" }
    }

    fn command(&self, program: Command) -> Command {
        let mut command = program;
        command
            .env("LAYERFS_ROOT", self.root.join("layerfs"))
            .env("LAYERFS_CALLER", "git_layerfs")
            // `/` is never a worktree, so this program never keeps one busy.
            .current_dir("/")
            .stdin(Stdio::null());
        if let Some(build) = &self.build {
            command.env("LAYERFS_BUILD", build);
        }
        command
    }

    fn call(&self, arguments: &[&str]) -> Answer {
        self.answer(Command::new(&self.program), arguments)
    }

    /// A call that may start the Store's daemon. The daemon lives in the cgroup of whoever
    /// starts it, so it would end, with every uncommitted change, when the service that called
    /// Git restarts. A scope of its own keeps it apart from the caller.
    fn call_in_scope(&self, arguments: &[&str]) -> Answer {
        self.answer(self.scoped(), arguments)
    }

    /// `layerfs` in a scope of its own, where there is a systemd that makes one.
    fn scoped(&self) -> Command {
        // systemd-run replaces `$NAME` in the arguments, also in a path. The versions without
        // the option that stops it do not do so for a scope.
        let literals: &[&[&str]] = match cfg!(target_os = "linux") {
            true => &[&["--expand-environment=no"], &[]],
            false => &[],
        };
        for literal in literals {
            let scope = || {
                let mut command = Command::new("systemd-run");
                command
                    .args(["--user", "--scope", "--quiet", "--collect"])
                    .args(*literal)
                    .arg("--");
                command
            };
            let works = process::run(scope().arg("true"), &[], SCOPE_LIMIT);
            if works.is_ok_and(|output| output.status.success()) {
                let mut command = scope();
                command.arg(&self.program);
                return command;
            }
        }
        Command::new(&self.program)
    }

    /// Run any call of `layerfs` on the home of this tool, with the input and output of this
    /// program, and end with its exit code.
    pub fn pass_through(&self, arguments: &[String]) -> Result<()> {
        self.prepare_home()?;
        let family = arguments.first().map(String::as_str);
        let program = match family {
            // These can start a daemon.
            Some("workspace" | "sandbox" | "machine") => self.scoped(),
            _ => Command::new(&self.program),
        };
        let mut command = self.command(program);
        let here = std::env::current_dir().map_err(|error| format!("this folder: {error}"))?;
        let status = command
            .args(arguments)
            .current_dir(here)
            .stdin(Stdio::inherit())
            .status()
            .map_err(|error| format!("cannot run {}: {error}", self.program.display()))?;
        std::process::exit(status.code().unwrap_or(1));
    }

    fn answer(&self, program: Command, arguments: &[&str]) -> Answer {
        let limit = match arguments {
            ["workspace", "commit" | "status" | "changes", ..]
            | ["branch", "merge", ..]
            | ["store", "compact" | "doctor", ..]
            | ["project", "init" | "export", ..] => LONG_LIMIT,
            _ => LIMIT,
        };
        self.answer_within(program, arguments, limit)
    }

    fn answer_within(&self, program: Command, arguments: &[&str], limit: Duration) -> Answer {
        let mut command = self.command(program);
        command.args(arguments).arg("--json");
        let output = match self.git.attended {
            true => command.output().map_err(Failure::NotRun),
            false => process::run(&mut command, &[], limit),
        };
        let output = output.map_err(|failure| {
            let kind = match &failure {
                Failure::NotRun(_) => "NotRun",
                Failure::TimedOut(_) => TIMED_OUT,
                Failure::PrintedTooMuch => BAD_ANSWER,
            };
            let missing =
                matches!(&failure, Failure::NotRun(error) if error.kind() == ErrorKind::NotFound);
            let message = match (&failure, missing) {
                (_, true) => format!(
                    "cannot run `{}` ({failure}); install official LayerFS so that it is on `PATH`",
                    self.program.display()
                ),
                (Failure::NotRun(_), _) => {
                    format!("cannot run `{}`: {failure}", self.program.display())
                }
                _ => format!("`layerfs {}`: {failure}", arguments.join(" ")),
            };
            Refusal {
                kind: kind.to_owned(),
                message,
                conflicts: Vec::new(),
            }
        })?;
        if output.status.success() {
            return serde_json::from_slice(&output.stdout).map_err(|error| Refusal {
                kind: BAD_ANSWER.to_owned(),
                message: format!("`layerfs {}`: {error}", arguments.join(" ")),
                conflicts: Vec::new(),
            });
        }
        let text = String::from_utf8_lossy(&output.stderr);
        let refused = text
            .lines()
            .find_map(|line| serde_json::from_str::<Value>(line).ok());
        let field = |name| {
            let value = refused.as_ref()?.get(name)?.as_str()?;
            Some(value.to_owned())
        };
        let conflicts = refused
            .as_ref()
            .and_then(|value| value.get("conflicts"))
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        Err(Refusal {
            kind: field("error").unwrap_or_default(),
            message: field("message").unwrap_or_else(|| text.trim().to_owned()),
            conflicts,
        })
    }

    /// Name of the LayerFS home, new for each one created. `None` when there is no home.
    pub fn home(&self) -> Option<String> {
        home_in(&self.root).ok().flatten()
    }

    /// The folder of the LayerFS home, for others to find it.
    pub fn root(&self) -> PathBuf {
        let resolved = meanings(&self.root).last();
        resolved.unwrap_or_else(|| self.root.clone())
    }

    /// Create the LayerFS home if there is none, and return the home's name without registering
    /// a Git repository.
    pub fn prepare_plain(&self) -> Result<String> {
        let _lock = self.prepare_home()?;
        self.home().ok_or("the LayerFS home has no name".to_owned())
    }

    /// Create the LayerFS home if there is none, remember the repository at `common`, and return
    /// the home's name.
    pub fn prepare(&self, common: &Path) -> Result<String> {
        let _lock = self.prepare_home()?;
        self.remember(common)?;
        self.home().ok_or("the LayerFS home has no name".to_owned())
    }

    /// Create the LayerFS home if there is none. Answers the lock of the folder it is in.
    fn prepare_home(&self) -> Result<File> {
        fs::create_dir_all(&self.root)
            .map_err(|error| format!("{}: {error}", self.root.display()))?;
        let lock = lock(&self.root.join("lock"))?;
        if self.home().is_none() {
            let layerfs = self.root.join("layerfs");
            fs::create_dir_all(&layerfs)
                .map_err(|error| format!("{}: {error}", layerfs.display()))?;
            self.call(&["home", "init"])?;
            self.call(&["machine", "update", MACHINE, "--workspaces", WORKSPACES])?;
            write(&self.root.join("home-id"), unique("home").as_bytes())?;
        }
        Ok(lock)
    }

    /// Put the repository at `common` on the list for `mount --all`.
    fn remember(&self, common: &Path) -> Result<()> {
        let common = common
            .to_str()
            .ok_or("the repository's path is not UTF-8")?;
        let mut repositories = self.repositories()?;
        if repositories.iter().any(|known| known == Path::new(common)) {
            return Ok(());
        }
        repositories.push(common.into());
        let bytes = serde_json::to_vec_pretty(&repositories).map_err(|error| error.to_string())?;
        write(&self.root.join("repositories.json"), &bytes)
    }

    /// Whether a worktree was ever added.
    pub fn is_used(&self) -> bool {
        self.root.join("repositories.json").is_file()
    }

    /// Git directories of every repository that a worktree was added in.
    pub fn repositories(&self) -> Result<Vec<PathBuf>> {
        let path = self.root.join("repositories.json");
        match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|error| format!("{}: {error}", path.display())),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(Vec::new()),
            Err(error) => Err(format!("{}: {error}", path.display())),
        }
    }

    /// Create an empty project with the new name `name`, and answer what `store` is in the other
    /// calls: `name`, for a Store of its own, or `<store>/<name>` in the one of `layerfs.store`.
    pub fn create_store(&self, name: &str) -> Result<String> {
        let store = match &self.store {
            Some(shared) => format!("{shared}/{name}"),
            None => name.to_owned(),
        };
        let empty = self.root.join(format!("empty-{name}"));
        fs::create_dir_all(&empty).map_err(|error| format!("{}: {error}", empty.display()))?;
        let made = match &self.store {
            Some(shared) => self.attach(shared),
            None => self.call(&["store", "create", name]),
        };
        let created = made.and_then(|_| {
            let folder = empty.to_string_lossy();
            self.call(&["project", "init", &project(&store), &folder])
        });
        let _ = fs::remove_dir(&empty);
        created?;
        Ok(store)
    }

    /// Create a Store (or project in `layerfs.store`) initialized directly from `source_folder`.
    /// Returns `(store, initial_commit)`.
    pub fn create_store_from(&self, name: &str, source_folder: &Path) -> Result<(String, String)> {
        let folder = source_folder
            .to_str()
            .ok_or("the source folder's path is not UTF-8")?;
        let store = match &self.store {
            Some(shared) => format!("{shared}/{name}"),
            None => name.to_owned(),
        };
        let made = match &self.store {
            Some(shared) => self.attach(shared),
            None => self.call(&["store", "create", name]),
        };
        let created =
            made.and_then(|_| self.call(&["project", "init", &project(&store), folder]))?;
        let commit = created["commit"].as_str().unwrap_or_default().to_owned();
        Ok((store, commit))
    }

    /// Fork `branch` at the exact LayerFS commit `at` in the history of `from_branches`.
    pub fn fork_at(
        &self,
        store: &str,
        branch: &str,
        from_branches: &[&str],
        at: &str,
    ) -> Result<String> {
        let project = project(store);
        let mut candidates: Vec<&str> = Vec::with_capacity(from_branches.len() + 1);
        for &candidate in from_branches {
            if !candidate.is_empty() && !candidates.contains(&candidate) {
                candidates.push(candidate);
            }
        }
        if !candidates.contains(&"main") {
            candidates.push("main");
        }
        let mut last_err: Option<Refusal> = None;
        for from in candidates {
            match self.call(&["branch", "fork", &project, branch, from, "--at", at]) {
                Ok(answer) => return Ok(answer["commit"].as_str().unwrap_or(at).to_owned()),
                Err(refusal) if refusal.kind == "NotFound" => last_err = Some(refusal),
                Err(refusal) => return Err(refusal.into()),
            }
        }
        Err(last_err
            .map(String::from)
            .unwrap_or_else(|| format!("commit {at} not found in {project}")))
    }

    /// Mount `branch` at the empty folder `path` without consulting any Git repository config.
    pub fn mount_plain(&self, store: &str, branch: &str, path: &Path) -> Result<()> {
        let path = path.to_str().ok_or("the workspace's path is not UTF-8")?;
        let project = project(store);
        let mut arguments = vec!["workspace", "mount", &project, branch, "--host"];
        arguments.extend(["--path", path, "--name", branch]);
        if cfg!(target_os = "linux") {
            arguments.push("--writeback");
        }
        self.call_in_scope(&arguments)?;
        Ok(())
    }
    /// Let this computer mount the Branches of `store`. Only a PostgreSQL Store asks for it.
    fn attach(&self, store: &str) -> Answer {
        let found = self.call(&["store", "get", store])?;
        match found["engine"].as_str() {
            Some("postgresql") => self.call(&["store", "attach", store, "--machine", MACHINE]),
            _ => Ok(found),
        }
    }

    pub fn fork(&self, store: &str, branch: &str, from: &str) -> Result<()> {
        self.call(&["branch", "fork", &project(store), branch, from])?;
        Ok(())
    }

    /// Fork a single-Commit shallow snapshot of `from`, dropping earlier Commit ancestry so
    /// removing `from` lets `store compact` reclaim dead intermediate Commits. Returns `Ok(true)`
    /// when shallow fork succeeded, or falls back to a normal fork (`Ok(false)`) on older LayerFS
    /// builds that do not know `--shallow`.
    pub fn fork_shallow(&self, store: &str, branch: &str, from: &str) -> Result<bool> {
        match self.call(&["branch", "fork", &project(store), branch, from, "--shallow"]) {
            Ok(_) => Ok(true),
            Err(refusal)
                if refusal.kind.is_empty()
                    || refusal.kind == "InvalidInput"
                    || refusal.message.contains("shallow") =>
            {
                self.fork(store, branch, from)?;
                Ok(false)
            }
            Err(refusal) => Err(refusal.into()),
        }
    }

    /// Whether [`Self::fork_shallow`] drops earlier Commits. It asks the help text, because a
    /// Branch made to find out would have to be removed, and see [`Self::compact`] for that.
    pub fn forks_shallow(&self) -> bool {
        let mut help = self.command(Command::new(&self.program));
        help.args(["branch", "fork", "--help"])
            .output()
            .is_ok_and(|output| String::from_utf8_lossy(&output.stdout).contains("--shallow"))
    }

    /// Remove `branch`; one that is already gone counts as removed.
    pub fn remove_branch(&self, store: &str, branch: &str) -> Result<()> {
        match self.call(&["branch", "remove", &project(store), branch]) {
            Ok(_) => Ok(()),
            Err(refusal) if refusal.kind == "NotFound" => Ok(()),
            Err(refusal) => Err(refusal.into()),
        }
    }

    /// Mount `branch` at the empty folder `path` as the Workspace of the same name, with the kernel's
    /// write cache on. LayerFS takes no option for that on macOS, where it always is.
    /// Other users may enter it if the repository at `common` says so.
    pub fn mount(&self, common: &Path, store: &str, branch: &str, path: &Path) -> Result<()> {
        let path = path.to_str().ok_or("the worktree's path is not UTF-8")?;
        let project = project(store);
        let mut arguments = vec!["workspace", "mount", &project, branch, "--host"];
        arguments.extend(["--path", path, "--name", branch]);
        if cfg!(target_os = "linux") {
            arguments.push("--writeback");
        }
        let allow_other = ["config", "--type=bool", "--get", "layerfs.allowOther"];
        let allowed = self.git.at(common).output(&allow_other);
        if allowed.is_ok_and(|value| value == "true") {
            arguments.push("--allow-other");
        }
        self.call_in_scope(&arguments)?;
        Ok(())
    }

    /// Whether LayerFS has a record of the Workspace `name`: mounted, left by a dead daemon, or
    /// kept with its changes after one.
    pub fn knows(&self, store: &str, name: &str) -> Result<bool> {
        let project = project(store);
        let mut cursor: Option<String> = None;
        loop {
            let mut arguments = vec!["workspace", "list", "--project", &project];
            arguments.extend(["--limit", "1000"]);
            if let Some(cursor) = &cursor {
                arguments.extend(["--cursor", cursor]);
            }
            let page = self.call(&arguments)?;
            let handle = handle(name);
            let named = |list: &str| {
                let rows = page[list].as_array().map(Vec::as_slice).unwrap_or(&[]);
                rows.iter().any(|row| row["workspace"] == *handle)
            };
            if named("items") || named("kept") {
                return Ok(true);
            }
            match page["next_cursor"].as_str() {
                Some(next) => cursor = Some(next.to_owned()),
                None => return Ok(false),
            }
        }
    }

    pub fn commit(&self, name: &str, message: &str) -> std::result::Result<(), Refusal> {
        self.commit_id(name, message).map(drop)
    }

    /// Commit the Workspace `name` and return its resulting LayerFS Commit ID.
    pub fn commit_id(&self, name: &str, message: &str) -> std::result::Result<String, Refusal> {
        let answer = self.call(&["workspace", "commit", &handle(name), "-m", message])?;
        Ok(answer["commit"].as_str().unwrap_or_default().to_owned())
    }

    /// Return `(head_commit, has_non_git_pointer_changes)` for mounted Workspace `name`.
    pub fn status_detail(&self, name: &str) -> Result<(Option<String>, bool)> {
        let answer = self.call(&["workspace", "status", &handle(name), "--detail"])?;
        let commit = answer["commit"]
            .as_str()
            .filter(|id| !id.is_empty())
            .map(str::to_owned);
        let changes = answer["changes"].as_array().map_or(&[][..], Vec::as_slice);
        let other = |change: &Value| {
            change["path"]
                .as_str()
                .is_none_or(|p| p != "/.git" && !p.starts_with("/.git/"))
        };
        let dirty = answer["partial"] == true || changes.iter().any(other);
        Ok((commit, dirty))
    }

    /// Detailed uncommitted status of mounted Workspace `name`.
    pub fn status_changes(&self, name: &str) -> Result<StatusChanges> {
        let answer = self.call(&["workspace", "status", &handle(name), "--detail"])?;
        let commit = answer["commit"].as_str().unwrap_or_default().to_owned();
        let partial = answer["partial"].as_bool().unwrap_or(false);
        let changes = answer["changes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| {
                let path = item["path"].as_str()?.to_owned();
                let change = item["change"].as_str()?.to_owned();
                Some((path, change))
            })
            .collect();
        Ok(StatusChanges {
            commit,
            partial,
            changes,
        })
    }

    /// Fetch one page of uncommitted changes for mounted Workspace `name`.
    pub fn workspace_changes_page(
        &self,
        name: &str,
        limit: usize,
        cursor: Option<&str>,
    ) -> Result<WorkspaceChangesPage> {
        let limit_s = limit.clamp(1, 1000).to_string();
        let handle = handle(name);
        let mut arguments = vec!["workspace", "changes", &handle, "--limit", &limit_s];
        if let Some(cursor) = cursor {
            arguments.extend(["--cursor", cursor]);
        }
        let answer = self.call(&arguments)?;
        let items = answer["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| {
                let path = item["path"].as_str()?.to_owned();
                let change = item["change"].as_str()?.to_owned();
                Some((path, change))
            })
            .collect();
        let next_cursor = answer["next_cursor"]
            .as_str()
            .filter(|c| !c.is_empty())
            .map(str::to_owned);
        let partial = answer["partial"].as_bool().unwrap_or(false);
        Ok(WorkspaceChangesPage {
            items,
            next_cursor,
            partial,
        })
    }

    /// Three-way merge `from` onto `branch`, writing the result into a new Branch `into`.
    /// On conflict (exit 125), neither `branch` nor `into` is modified and `Refusal::conflicts`
    /// contains the conflicting LayerFS paths.
    pub fn merge_into(
        &self,
        store: &str,
        branch: &str,
        from: &str,
        into: &str,
        message: &str,
    ) -> std::result::Result<MergeResult, Refusal> {
        let project = project(store);
        let answer = self.call(&[
            "branch", "merge", &project, branch, from, "--into", into, "-m", message, "--detail",
        ])?;
        Ok(MergeResult {
            commit: answer["commit"].as_str().unwrap_or_default().to_owned(),
            unchanged: answer["unchanged"].as_bool().unwrap_or(false),
        })
    }

    fn call_on_branches(
        &self,
        store: &str,
        branches: &[&str],
        commit: &str,
        build: impl Fn(&str, &str) -> Vec<String>,
    ) -> Result<Value> {
        let project = project(store);
        let mut candidates: Vec<&str> = Vec::with_capacity(branches.len() + 1);
        for &candidate in branches {
            if !candidate.is_empty() && !candidates.contains(&candidate) {
                candidates.push(candidate);
            }
        }
        if !candidates.contains(&"main") {
            candidates.push("main");
        }
        let mut last_err: Option<Refusal> = None;
        for branch in candidates {
            let owned = build(&project, branch);
            let refs = owned.iter().map(String::as_str).collect::<Vec<_>>();
            match self.call(&refs) {
                Ok(answer) => return Ok(answer),
                Err(refusal) if refusal.kind == "NotFound" => last_err = Some(refusal),
                Err(refusal) => return Err(refusal.into()),
            }
        }
        Err(last_err
            .map(String::from)
            .unwrap_or_else(|| format!("commit {commit} not found in {project}")))
    }

    /// List entries of `folder` (must start with `/`) at `commit` without mounting.
    pub fn file_list(
        &self,
        store: &str,
        branches: &[&str],
        folder: &str,
        commit: &str,
        limit: usize,
        cursor: Option<&str>,
    ) -> Result<Value> {
        let limit_s = limit.clamp(1, 1000).to_string();
        self.call_on_branches(store, branches, commit, |project, branch| {
            let mut args = vec![
                "file".to_owned(),
                "list".to_owned(),
                project.to_owned(),
                branch.to_owned(),
                folder.to_owned(),
                "--at".to_owned(),
                commit.to_owned(),
                "--limit".to_owned(),
                limit_s.clone(),
                "--detail".to_owned(),
            ];
            if let Some(c) = cursor {
                args.push("--cursor".to_owned());
                args.push(c.to_owned());
            }
            args
        })
    }

    /// Read a file (must start with `/`) at `commit` without mounting.
    pub fn file_read(
        &self,
        store: &str,
        branches: &[&str],
        file_path: &str,
        commit: &str,
        start_line: Option<u64>,
        max_lines: Option<u64>,
    ) -> Result<Value> {
        self.call_on_branches(store, branches, commit, |project, branch| {
            let mut args = vec![
                "file".to_owned(),
                "read".to_owned(),
                project.to_owned(),
                branch.to_owned(),
                file_path.to_owned(),
                "--at".to_owned(),
                commit.to_owned(),
                "--detail".to_owned(),
            ];
            if let Some(line) = start_line {
                args.push("--line".to_owned());
                args.push(line.to_string());
            }
            if let Some(limit) = max_lines {
                args.push("--limit".to_owned());
                args.push(limit.to_string());
            }
            args
        })
    }

    /// Glob files under `folder` (must start with `/`) at `commit` without mounting.
    #[allow(clippy::too_many_arguments)]
    pub fn file_glob(
        &self,
        store: &str,
        branches: &[&str],
        pattern: &str,
        folder: &str,
        exclude: Option<&str>,
        commit: &str,
        limit: usize,
        cursor: Option<&str>,
    ) -> Result<Value> {
        let limit_s = limit.clamp(1, 1000).to_string();
        self.call_on_branches(store, branches, commit, |project, branch| {
            let mut args = vec![
                "file".to_owned(),
                "glob".to_owned(),
                project.to_owned(),
                branch.to_owned(),
                "--at".to_owned(),
                commit.to_owned(),
                "--limit".to_owned(),
                limit_s.clone(),
                "--detail".to_owned(),
            ];
            if let Some(ex) = exclude {
                args.push("--exclude".to_owned());
                args.push(ex.to_owned());
            }
            if let Some(c) = cursor {
                args.push("--cursor".to_owned());
                args.push(c.to_owned());
            }
            args.push("--".to_owned());
            args.push(pattern.to_owned());
            args.push(folder.to_owned());
            args
        })
    }

    /// Grep files under `path` (must start with `/`) at `commit` without mounting.
    #[allow(clippy::too_many_arguments)]
    pub fn file_grep(
        &self,
        store: &str,
        branches: &[&str],
        pattern: &str,
        path: &str,
        include: Option<&str>,
        exclude: Option<&str>,
        case_insensitive: bool,
        fixed_strings: bool,
        commit: &str,
        limit: usize,
        cursor: Option<&str>,
    ) -> Result<Value> {
        let limit_s = limit.clamp(1, 1000).to_string();
        self.call_on_branches(store, branches, commit, |project, branch| {
            let mut args = vec![
                "file".to_owned(),
                "grep".to_owned(),
                project.to_owned(),
                branch.to_owned(),
                "--at".to_owned(),
                commit.to_owned(),
                "--limit".to_owned(),
                limit_s.clone(),
                "--detail".to_owned(),
            ];
            if let Some(inc) = include {
                args.push("--include".to_owned());
                args.push(inc.to_owned());
            }
            if let Some(ex) = exclude {
                args.push("--exclude".to_owned());
                args.push(ex.to_owned());
            }
            if case_insensitive {
                args.push("-i".to_owned());
            }
            if fixed_strings {
                args.push("--fixed".to_owned());
            }
            if let Some(c) = cursor {
                args.push("--cursor".to_owned());
                args.push(c.to_owned());
            }
            args.push("--".to_owned());
            args.push(pattern.to_owned());
            args.push(path.to_owned());
            args
        })
    }

    /// Collect all `commit diff --with patch --detail` items from `from` to `to`.
    pub fn commit_diff_items(&self, store: &str, from: &str, to: &str) -> Result<Vec<Value>> {
        if from == to {
            return Ok(Vec::new());
        }
        let project = project(store);
        let mut cursor: Option<String> = None;
        let mut items = Vec::new();
        loop {
            let mut arguments = vec![
                "commit", "diff", &project, to, "--from", from, "--with", "patch", "--detail",
                "--limit", "500",
            ];
            if let Some(current) = &cursor {
                arguments.extend(["--cursor", current]);
            }
            let page = self.call(&arguments)?;
            if let Some(batch) = page["items"].as_array() {
                items.extend(batch.iter().cloned());
            }
            match page["next_cursor"].as_str() {
                Some(next) if !next.is_empty() => cursor = Some(next.to_owned()),
                _ => return Ok(items),
            }
        }
    }

    /// Export `store`'s tree (or a single `rel_path` beginning with `/`) at `commit` in the history
    /// of `branches` to `dest`.
    pub fn export_at(
        &self,
        store: &str,
        branches: &[&str],
        commit: &str,
        rel_path: Option<&str>,
        dest: &Path,
    ) -> Result<()> {
        let dest = dest.to_str().ok_or("the export destination is not UTF-8")?;
        let project = project(store);
        let mut candidates: Vec<&str> = Vec::with_capacity(branches.len() + 1);
        for &b in branches {
            if !b.is_empty() && !candidates.contains(&b) {
                candidates.push(b);
            }
        }
        if !candidates.contains(&"main") {
            candidates.push("main");
        }
        let mut last_err: Option<Refusal> = None;
        for branch in candidates {
            let mut arguments = vec![
                "project", "export", &project, dest, "--branch", branch, "--at", commit,
            ];
            if let Some(path) = rel_path {
                arguments.extend(["--path", path]);
            }
            match self.call(&arguments) {
                Ok(_) => return Ok(()),
                Err(refusal) if refusal.kind == "NotFound" => last_err = Some(refusal),
                Err(refusal) => return Err(refusal.into()),
            }
        }
        Err(last_err
            .map(String::from)
            .unwrap_or_else(|| format!("commit {commit} not found in {project}")))
    }

    /// Logical `(size_bytes, file_count)` of `branch` in `store`.
    pub fn project_stats(&self, store: &str, branch: &str) -> Result<(u64, u64)> {
        let project = project(store);
        let answer = self.call(&["project", "stats", &project, "--branch", branch])?;
        let size = answer["size"].as_u64().unwrap_or(0);
        let files = answer["file_count"].as_u64().unwrap_or(0);
        Ok((size, files))
    }

    /// Physical and deduplicated stats JSON block of `store` (`store get --with stats`).
    pub fn store_stats(&self, store: &str) -> Result<Value> {
        let answer = self.call(&["store", "get", store_of(store), "--with", "stats"])?;
        Ok(answer.get("stats").cloned().unwrap_or(Value::Null))
    }

    /// Run `store compact --detail` on `store` and return `freed_bytes`.
    pub fn compact_freed(&self, store: &str) -> Result<u64> {
        let store = store_of(store);
        let end = Instant::now() + COMPACT_WAIT;
        loop {
            match self.call(&["store", "compact", store, "--detail"]) {
                Ok(answer) => return Ok(answer["freed_bytes"].as_u64().unwrap_or(0)),
                Err(refusal)
                    if matches!(refusal.kind.as_str(), "Busy" | "Conflict")
                        && Instant::now() < end =>
                {
                    std::thread::sleep(Duration::from_millis(200));
                }
                Err(refusal) if refusal.kind == "Conflict" => {
                    return Err(format!(
                        "LayerFS still has the Store open after a recent removal; try again in a \
                         minute ({})",
                        refusal.message
                    ));
                }
                Err(refusal) => return Err(refusal.into()),
            }
        }
    }

    /// Run `store doctor` on `store` and return `(ok, optional_message)`.
    pub fn doctor(&self, store: &str) -> Result<(bool, Option<String>)> {
        let store = store_of(store);
        match self.call(&["store", "doctor", store]) {
            Ok(answer) => {
                let ok = answer["ok"].as_bool().unwrap_or(true);
                let message = answer["message"]
                    .as_str()
                    .or_else(|| answer["reason"].as_str())
                    .map(str::to_owned);
                Ok((ok, message))
            }
            Err(refusal) => Ok((false, Some(refusal.into()))),
        }
    }

    /// End the Workspace `name` and drop what it has not committed. `Busy` changes nothing.
    pub fn unmount(&self, name: &str) -> std::result::Result<(), Refusal> {
        self.call(&["workspace", "unmount", &handle(name), "--discard"])
            .map(drop)
    }

    /// End the Workspace `name` only if it has no uncommitted changes.
    pub fn unmount_clean(&self, name: &str) -> std::result::Result<(), Refusal> {
        self.call(&["workspace", "unmount", &handle(name)])
            .map(drop)
    }

    /// [`Self::compact`] without waiting for LayerFS to close the Store.
    pub fn compact_now(&self, store: &str) -> std::result::Result<(), Refusal> {
        self.call(&["store", "compact", store]).map(drop)
    }

    /// Give back the space of what no Branch of `store` has. Nothing of it may be mounted.
    pub fn compact(&self, store: &str) -> Result<()> {
        let end = Instant::now() + COMPACT_WAIT;
        loop {
            match self.compact_now(store) {
                Ok(()) => return Ok(()),
                // The daemon of the last mount may still be ending, with the Store open.
                Err(refusal)
                    if matches!(refusal.kind.as_str(), "Busy" | "Conflict")
                        && Instant::now() < end =>
                {
                    std::thread::sleep(Duration::from_millis(200));
                }
                // LayerFS 2.0.1 has a background process that keeps the Store open after a Branch
                // with Commits of its own was removed, until it has had no call for a minute.
                Err(refusal) if refusal.kind == "Conflict" => {
                    return Err(format!(
                        "LayerFS still has the Store open, as it does after a worktree was \
                         removed; run `gc` again when no `git layerfs` command has run for a \
                         minute ({})",
                        refusal.message
                    ));
                }
                Err(refusal) => return Err(refusal.into()),
            }
        }
    }

    /// Size on disk and time of the last change of what the Workspace `name` has not committed.
    /// `None` when LayerFS does not keep it in files, as in the released versions: they have no
    /// call that tells.
    pub fn overlay_stats(&self, store: &str, name: &str) -> Result<Option<(u64, SystemTime)>> {
        let project = project(store);
        let handle = handle(name);
        let mut cursor: Option<String> = None;
        let id = loop {
            let mut arguments = vec!["workspace", "list", "--project", &project, "--detail"];
            arguments.extend(["--limit", "1000"]);
            if let Some(cursor) = &cursor {
                arguments.extend(["--cursor", cursor]);
            }
            let page = self.call(&arguments)?;
            if let Some(found) = page["items"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|row| row["workspace"] == *handle)
                .and_then(|row| row["id"].as_str())
            {
                break Some(found.to_owned());
            }
            match page["next_cursor"].as_str() {
                Some(next) => cursor = Some(next.to_owned()),
                None => break None,
            }
        };
        let Some(id) = id else {
            return Ok(None);
        };
        let kept = self.root.join("layerfs/home/sandbox/host/kept");
        let dir = kept.join(store_of(store));
        let db = dir.join(format!("{id}.sqlite"));
        let Ok(db_meta) = fs::symlink_metadata(&db) else {
            return Ok(None);
        };
        let mut bytes = db_meta.len();
        let mut modified = db_meta.modified().unwrap_or(UNIX_EPOCH);
        let wal = dir.join(format!("{id}.sqlite-wal"));
        if let Ok(wal_meta) = fs::symlink_metadata(&wal) {
            bytes = bytes.saturating_add(wal_meta.len());
            if let Ok(wal_time) = wal_meta.modified()
                && wal_time > modified
            {
                modified = wal_time;
            }
        }
        Ok(Some((bytes, modified)))
    }
}

/// The LayerFS Store that has the project a repository's record calls `store`.
pub fn store_of(store: &str) -> &str {
    store.split('/').next().unwrap_or(store)
}

/// The LayerFS name of the project that a repository's record calls `store`.
fn project(store: &str) -> String {
    if store.contains('/') {
        return store.to_owned();
    }
    format!("{store}/{PROJECT}")
}

fn handle(name: &str) -> String {
    format!("host:{name}")
}

/// Name of the LayerFS home in the folder `root`, if there is one. An error when that is unknown.
pub fn home_in(root: &Path) -> std::io::Result<Option<String>> {
    match fs::read_to_string(root.join("home-id")) {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        read => read.map(Some),
    }
}

/// Wait for, and hold, the exclusive lock of the file at `path`.
pub fn lock(path: &Path) -> Result<File> {
    let lock = || {
        let file = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)?;
        file.lock()?;
        Ok(file)
    };
    lock().map_err(|error: std::io::Error| format!("{}: {error}", path.display()))
}

/// Wait for the lock of the file at `path`, but no longer than `limit`.
pub fn lock_within(path: &Path, limit: Duration) -> Result<File> {
    let named = |error: std::io::Error| format!("{}: {error}", path.display());
    let end = Instant::now() + limit;
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .map_err(named)?;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::Error(error)) => return Err(named(error)),
            Err(TryLockError::WouldBlock) if Instant::now() >= end => {
                return Err(
                    "another git-layerfs command is running in this repository; try again"
                        .to_owned(),
                );
            }
            Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

/// Replace the file at `path` with `bytes` in one step that also a power loss leaves whole.
pub fn write(path: &Path, bytes: &[u8]) -> Result<()> {
    let new = path.with_extension("new");
    let replace = || {
        let mut file = File::create(&new)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&new, path)
    };
    replace().map_err(|error: std::io::Error| format!("{}: {error}", path.display()))
}

/// A LayerFS name that was never used: a removed Branch's name stays taken.
pub fn unique(prefix: &str) -> String {
    static COUNT: AtomicU32 = AtomicU32::new(0);
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let count = COUNT.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}-{time:x}-{:x}-{count:x}", std::process::id())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layerfs(script: &str, folder: &Path) -> LayerFs {
        let program = folder.join("layerfs");
        // Written by another process: one that this starts meanwhile, in another test, would
        // have the file open for writing, and then it cannot be run.
        let mut write = Command::new("sh");
        write
            .args(["-c", "cat > \"$1\"; chmod +x \"$1\"", "sh"])
            .arg(&program);
        let text = format!("#!/bin/sh\n{script}\n");
        process::run(&mut write, text.as_bytes(), LIMIT).unwrap();
        LayerFs::with(Settings {
            program,
            ..Settings::new(folder)
        })
    }

    fn refusal(script: &str) -> Refusal {
        let folder = tempfile::tempdir().unwrap();
        let layerfs = layerfs(script, folder.path());
        let program = Command::new(&layerfs.program);
        let limit = Duration::from_millis(300);
        layerfs
            .answer_within(program, &["home", "init"], limit)
            .unwrap_err()
    }

    #[test]
    fn a_refusal_says_what_layerfs_said_and_whether_that_is_certain() {
        let busy =
            refusal(r#"echo warning >&2; echo '{"error":"Busy","message":"in use"}' >&2; exit 1"#);
        assert_eq!((&*busy.kind, &*busy.message), ("Busy", "in use"));
        assert!(busy.is_certain() && busy.is_for_now());

        let plain = refusal("echo boom >&2; exit 1");
        assert_eq!((&*plain.kind, &*plain.message), ("", "boom"));
        assert!(!plain.is_certain());

        let unreadable = refusal("echo no json");
        assert_eq!(unreadable.kind, BAD_ANSWER);
        assert!(!unreadable.is_certain());
    }

    #[test]
    fn a_hanging_layerfs_is_stopped() {
        let hanging = refusal("sleep 600");
        assert_eq!(hanging.kind, TIMED_OUT);
        assert!(!hanging.is_certain() && hanging.is_for_now());
    }

    #[test]
    fn a_missing_layerfs_is_said_to_be_missing() {
        let folder = tempfile::tempdir().unwrap();
        let layerfs = LayerFs::with(Settings {
            program: folder.path().join("none"),
            ..Settings::new(folder.path())
        });
        let refusal = layerfs.call(&["home", "init"]).unwrap_err();
        assert!(
            refusal.message.contains("install official LayerFS"),
            "{refusal:?}"
        );
        assert!(refusal.is_certain());
    }
}
