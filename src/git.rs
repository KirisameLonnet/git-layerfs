//! Running Git.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use crate::{Result, process};

/// Variables that point Git at one repository, index or work tree. A hook or an outer Git may
/// have set them; they never apply to a worktree named by path.
const LOCATION: [&str; 5] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_PREFIX",
];
/// Time limit of a call nobody watches.
const LIMIT: Duration = Duration::from_secs(120);

/// How Git is run.
#[derive(Clone, Copy, Debug)]
pub struct Git {
    /// Whether a person waits at a terminal. Then Git writes there and takes as long as it takes,
    /// because they can stop it. Otherwise it may not ask anything, and has a time limit.
    pub attended: bool,
}

impl Git {
    /// Git in the repository of the current folder, as the user would run it.
    pub fn here(self) -> Call {
        let mut call = self.call();
        call.command.env_remove("GIT_INDEX_FILE");
        call
    }

    /// Git as someone in the folder `path` runs it.
    pub fn in_folder(self, path: &Path) -> Call {
        let mut call = self.elsewhere();
        call.command.current_dir(path);
        call
    }

    /// Git in the repository of the folder `path`, or in the one of the current folder.
    pub fn in_repository(self, path: Option<&Path>) -> Call {
        path.map_or_else(|| self.here(), |path| self.in_folder(path))
    }

    /// Git on the Git directory `git_dir`, whatever the current folder is.
    pub fn at(self, git_dir: &Path) -> Call {
        self.elsewhere().env("GIT_DIR", git_dir)
    }

    /// Git on the linked worktree `path` whose Git directory is `git_dir`. It needs no `.git` in
    /// `path`.
    pub fn in_worktree(self, git_dir: &Path, path: &Path) -> Call {
        let mut call = self.at(git_dir).env("GIT_WORK_TREE", path);
        call.command.current_dir(path);
        call
    }

    fn elsewhere(self) -> Call {
        let mut call = self.call();
        for name in LOCATION {
            call.command.env_remove(name);
        }
        call
    }

    fn call(self) -> Call {
        let mut command = Command::new("git");
        // Git's file system monitor would keep a mount from being ended.
        command.args(["-c", "core.fsmonitor=false"]);
        if !self.attended {
            command
                .env("GIT_OPTIONAL_LOCKS", "0")
                .env("GIT_TERMINAL_PROMPT", "0")
                .env("GCM_INTERACTIVE", "never")
                .env("SSH_ASKPASS_REQUIRE", "never");
        }
        Call {
            command,
            attended: self.attended,
        }
    }

    /// The Git directory that all worktrees share of the repository `path` is in, or the current
    /// folder.
    pub fn common_dir(self, path: Option<&Path>) -> Result<PathBuf> {
        let text = self.in_repository(path).output(&[
            "rev-parse",
            "--path-format=absolute",
            "--git-common-dir",
        ])?;
        Path::new(&text)
            .canonicalize()
            .map_err(|error| format!("{text}: {error}"))
    }

    /// A Git config value.
    pub fn config(self, name: &str, options: &[&str]) -> Option<String> {
        self.here()
            .output(&[&["config"], options, &["--get", name]].concat())
            .ok()
            .filter(|value| !value.is_empty())
    }

    /// A Git config value that names a path, with a leading `~` resolved.
    pub fn config_path(self, name: &str) -> Option<PathBuf> {
        self.config(name, &["--type=path"]).map(PathBuf::from)
    }

    /// `git worktree <command> <arguments>` with its output and errors as they are.
    pub fn pass_through(self, command: &str, arguments: &[String]) -> Result<()> {
        let status = self
            .here()
            .command
            .args(["worktree", command])
            .args(arguments)
            .status()
            .map_err(|error| format!("cannot run git: {error}"))?;
        if status.success() {
            return Ok(());
        }
        std::process::exit(status.code().unwrap_or(1));
    }
}

/// One call of Git, without its arguments.
pub struct Call {
    command: Command,
    attended: bool,
}

impl Call {
    pub fn env(mut self, name: &str, value: impl AsRef<OsStr>) -> Self {
        self.command.env(name, value);
        self
    }

    /// Run it with `arguments`; its errors go to the user.
    pub fn run<S: AsRef<OsStr>>(mut self, arguments: &[S]) -> Result<()> {
        if !self.attended {
            return self.bytes(arguments).map(drop);
        }
        // Callers parse the standard output of some commands, so nothing else goes there.
        let status = self
            .command
            .args(arguments)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .status()
            .map_err(|error| format!("cannot run git: {error}"))?;
        if status.success() {
            return Ok(());
        }
        Err(format!("`{}` failed", line(arguments)))
    }

    /// Run it with `arguments` and `input` as its standard input.
    pub fn feed<S: AsRef<OsStr>>(self, arguments: &[S], input: &[u8]) -> Result<()> {
        // Nothing it could ask or show, so the limit is right for everyone.
        self.answer(arguments, input, Some(LIMIT)).map(drop)
    }

    /// Its trimmed standard output with `arguments`.
    pub fn output<S: AsRef<OsStr>>(self, arguments: &[S]) -> Result<String> {
        String::from_utf8(self.bytes(arguments)?)
            .map(|text| text.trim_end_matches('\n').to_owned())
            .map_err(|_| format!("`{}` answered text that is not UTF-8", line(arguments)))
    }

    /// The paths it lists with `-z`, which need not be UTF-8.
    pub fn paths<S: AsRef<OsStr>>(self, arguments: &[S]) -> Result<Vec<PathBuf>> {
        let bytes = self.bytes(arguments)?;
        let names = bytes
            .split(|byte| *byte == 0)
            .filter(|name| !name.is_empty());
        Ok(names.map(|name| OsStr::from_bytes(name).into()).collect())
    }

    /// Its standard output with `arguments`.
    pub fn bytes<S: AsRef<OsStr>>(self, arguments: &[S]) -> Result<Vec<u8>> {
        let limit = (!self.attended).then_some(LIMIT);
        Ok(self.answer(arguments, &[], limit)?.stdout)
    }

    fn answer<S: AsRef<OsStr>>(
        mut self,
        arguments: &[S],
        input: &[u8],
        limit: Option<Duration>,
    ) -> Result<Output> {
        self.command.args(arguments);
        let output = match limit {
            Some(limit) => process::run(&mut self.command, input, limit)
                .map_err(|failure| format!("`{}`: {failure}", line(arguments)))?,
            None => self
                .command
                .stdin(Stdio::null())
                .output()
                .map_err(|error| format!("cannot run git: {error}"))?,
        };
        if !output.status.success() {
            let cause = String::from_utf8_lossy(&output.stderr);
            return Err(format!("`{}` failed: {}", line(arguments), cause.trim()));
        }
        Ok(output)
    }
}

fn line<S: AsRef<OsStr>>(arguments: &[S]) -> String {
    let words = arguments
        .iter()
        .map(|word| word.as_ref().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    format!("git {}", words.join(" "))
}
