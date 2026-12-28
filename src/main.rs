//! `git layerfs`: Git worktrees whose files live in LayerFS.
//!
//! Every worktree is an ordinary Git worktree registration whose folder is a mounted LayerFS
//! Branch. The registration (HEAD, index, reflog) stays in the repository, outside LayerFS.

mod args;
mod git;
mod layerfs;
mod mounts;
mod repo;
mod upkeep;
mod worktree;

use std::process::ExitCode;

type Result<T> = std::result::Result<T, String>;

const USAGE: &str = "\
usage: git layerfs add [-f] [-d] [-q] [-b <branch> | -B <branch>] [--[no-]track] [--[no-]guess-remote] <path> [<commit-ish>]
   or: git layerfs list [<git worktree list options>]
   or: git layerfs remove [-f] <worktree>
   or: git layerfs prune [-n] [-v]
   or: git layerfs mount (--all | <worktree>)
   or: git layerfs warm [<worktree>]
   or: git layerfs sync [--all | <worktree>] [--min-mb <MiB>] [--idle <seconds>]
   or: git layerfs gc [--all]
   or: git layerfs fs <any call of layerfs>";

fn main() -> ExitCode {
    let mut arguments = Vec::new();
    for argument in std::env::args_os().skip(1) {
        match argument.into_string() {
            Ok(text) => arguments.push(text),
            Err(_) => return fail("arguments must be UTF-8"),
        }
    }
    let Some((command, rest)) = arguments.split_first() else {
        eprintln!("{USAGE}");
        return ExitCode::from(129);
    };
    let done = match command.as_str() {
        "add" => args::Add::parse(rest).and_then(|add| worktree::add(&add)),
        "list" => git::pass_through("list", rest),
        "remove" => args::Remove::parse(rest).and_then(|remove| worktree::remove(&remove, rest)),
        "prune" => args::Prune::parse(rest).and_then(|prune| worktree::prune(&prune)),
        "mount" => args::Mount::parse(rest).and_then(|mount| worktree::mount(&mount)),
        "warm" => args::Warm::parse(rest).and_then(|warm| upkeep::warm(&warm)),
        "sync" => args::Sync::parse(rest).and_then(|sync| upkeep::sync(&sync)),
        "gc" => args::Gc::parse(rest).and_then(|gc| upkeep::gc(&gc)),
        "fs" => layerfs::LayerFs::from_config().and_then(|it| it.pass_through(rest)),
        "-h" | "--help" | "help" => {
            println!("{USAGE}");
            Ok(())
        }
        "--version" => {
            println!("git-layerfs {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        other => Err(format!("unknown command `{other}`\n{USAGE}")),
    };
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => fail(&message),
    }
}

fn fail(message: &str) -> ExitCode {
    eprintln!("git-layerfs: {message}");
    ExitCode::FAILURE
}
