//! The command `git layerfs`. Its program is only a call of [`main`].

use std::process::ExitCode;

use log::{Level, LevelFilter, Log, Metadata};

use crate::git::Git;
use crate::layerfs::LayerFs;
use crate::{Result, args, upkeep, worktree};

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

/// Shows what the library reports to the person at the terminal.
struct Terminal;

impl Log for Terminal {
    fn enabled(&self, about: &Metadata<'_>) -> bool {
        about.level() <= Level::Info && about.target().starts_with("git_layerfs")
    }

    fn log(&self, record: &log::Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        match record.level() {
            Level::Info => eprintln!("{}", record.args()),
            _ => eprintln!("git-layerfs: {}", record.args()),
        }
    }

    fn flush(&self) {}
}

/// Run the command that the arguments of this program name.
pub fn main() -> ExitCode {
    if log::set_logger(&Terminal).is_ok() {
        log::set_max_level(LevelFilter::Info);
    }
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
    match run(command, rest) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => fail(&message),
    }
}

fn run(command: &str, rest: &[String]) -> Result<()> {
    let layerfs = LayerFs::from_config;
    match command {
        "add" => {
            let add = args::Add::parse(rest)?;
            worktree::add(&layerfs()?, None, &add)
        }
        "list" => Git { attended: true }.pass_through("list", rest),
        "remove" => {
            let remove = args::Remove::parse(rest)?;
            worktree::remove(&layerfs()?, &remove, rest)
        }
        "prune" => {
            let prune = args::Prune::parse(rest)?;
            worktree::prune(&layerfs()?, None, &prune)
        }
        "mount" => {
            let mount = args::Mount::parse(rest)?;
            worktree::mount(&layerfs()?, &mount)
        }
        "warm" => {
            let warm = args::Warm::parse(rest)?;
            upkeep::warm(&layerfs()?, &warm)
        }
        "sync" => {
            let sync = args::Sync::parse(rest)?;
            upkeep::sync(&layerfs()?, &sync)
        }
        "gc" => {
            let gc = args::Gc::parse(rest)?;
            upkeep::gc(&layerfs()?, &gc)
        }
        "fs" => layerfs()?.pass_through(rest),
        "-h" | "--help" | "help" => {
            println!("{USAGE}");
            Ok(())
        }
        "--version" => {
            println!("git-layerfs {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        other => Err(format!("unknown command `{other}`\n{USAGE}")),
    }
}

fn fail(message: &str) -> ExitCode {
    eprintln!("git-layerfs: {message}");
    ExitCode::FAILURE
}
