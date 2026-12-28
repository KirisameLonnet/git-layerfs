//! Running Git.

use std::ffi::OsStr;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::Result;

/// Variables that point Git at one repository, index or work tree. A hook or an outer Git may
/// have set them; they never apply to a worktree named by path.
const LOCATION: [&str; 5] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_PREFIX",
];

/// Git in the repository of the current folder, as the user would run it.
pub fn here() -> Command {
    let mut command = Command::new("git");
    command.env_remove("GIT_INDEX_FILE");
    command
}

/// Git on the Git directory `git_dir`, whatever the current folder is.
pub fn at(git_dir: &Path) -> Command {
    let mut command = Command::new("git");
    for name in LOCATION {
        command.env_remove(name);
    }
    command.env("GIT_DIR", git_dir);
    command
}

/// Git on the linked worktree `path` whose Git directory is `git_dir`. It needs no `.git` in
/// `path`.
pub fn in_worktree(git_dir: &Path, path: &Path) -> Command {
    let mut command = at(git_dir);
    command.env("GIT_WORK_TREE", path).current_dir(path);
    command
}

/// Run `command` with `arguments`; its stderr goes to the user.
pub fn run<S: AsRef<OsStr>>(mut command: Command, arguments: &[S]) -> Result<()> {
    command.args(arguments).stdin(Stdio::null());
    // Callers parse the standard output of some commands, so nothing else goes there.
    command.stdout(Stdio::null());
    let status = command
        .status()
        .map_err(|error| format!("cannot run git: {error}"))?;
    if status.success() {
        return Ok(());
    }
    Err(format!("`{}` failed", line(arguments)))
}

/// Run `command` with `arguments` and `input` as its standard input.
pub fn feed<S: AsRef<OsStr>>(mut command: Command, arguments: &[S], input: &[u8]) -> Result<()> {
    let failed = |error| format!("`{}` failed: {error}", line(arguments));
    let mut child = command
        .args(arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .map_err(failed)?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(input).map_err(failed)?;
    }
    match child.wait().map_err(failed)?.success() {
        true => Ok(()),
        false => Err(format!("`{}` failed", line(arguments))),
    }
}

/// The trimmed standard output of `command` with `arguments`.
pub fn output<S: AsRef<OsStr>>(command: Command, arguments: &[S]) -> Result<String> {
    String::from_utf8(bytes(command, arguments)?)
        .map(|text| text.trim_end_matches('\n').to_owned())
        .map_err(|_| format!("`{}` answered text that is not UTF-8", line(arguments)))
}

/// The paths `command` lists with `-z`, which need not be UTF-8.
pub fn paths<S: AsRef<OsStr>>(command: Command, arguments: &[S]) -> Result<Vec<PathBuf>> {
    let bytes = bytes(command, arguments)?;
    let names = bytes
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty());
    Ok(names.map(|name| OsStr::from_bytes(name).into()).collect())
}

/// The standard output of `command` with `arguments`.
pub fn bytes<S: AsRef<OsStr>>(mut command: Command, arguments: &[S]) -> Result<Vec<u8>> {
    let output = command
        .args(arguments)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("cannot run git: {error}"))?;
    if !output.status.success() {
        let cause = String::from_utf8_lossy(&output.stderr);
        return Err(format!("`{}` failed: {}", line(arguments), cause.trim()));
    }
    Ok(output.stdout)
}

/// `git worktree <command> <arguments>` with its output and errors as they are.
pub fn pass_through(command: &str, arguments: &[String]) -> Result<()> {
    let status = here()
        .args(["worktree", command])
        .args(arguments)
        .status()
        .map_err(|error| format!("cannot run git: {error}"))?;
    if status.success() {
        return Ok(());
    }
    std::process::exit(status.code().unwrap_or(1));
}

/// The Git directory that all worktrees of the current repository share.
pub fn common_dir() -> Result<PathBuf> {
    let text = output(
        here(),
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    Path::new(&text)
        .canonicalize()
        .map_err(|error| format!("{text}: {error}"))
}

/// A Git config value.
pub fn config(name: &str, options: &[&str]) -> Option<String> {
    output(here(), &[&["config"], options, &["--get", name]].concat())
        .ok()
        .filter(|value| !value.is_empty())
}

/// A Git config value that names a path, with a leading `~` resolved.
pub fn config_path(name: &str) -> Option<PathBuf> {
    config(name, &["--type=path"]).map(PathBuf::from)
}

fn line<S: AsRef<OsStr>>(arguments: &[S]) -> String {
    let words = arguments
        .iter()
        .map(|word| word.as_ref().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    format!("git {}", words.join(" "))
}
