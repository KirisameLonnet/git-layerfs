# git-layerfs

Git worktrees whose files live in [LayerFS](https://github.com/Ephemeral-AI-Lab/layerfs). Worktrees share the files they have in common, and each one stays an ordinary Git worktree: `git worktree list` shows it, and its HEAD, index and reflog are in your repository, outside LayerFS.

Linux only. It needs Git 2.36, FUSE 3 (`fusermount3`) and the `layerfs` program.

> **Uncommitted files are safe only with a LayerFS that keeps them.** The released LayerFS 2.0.0 drops what its daemon had not committed when the daemon ends, also at a reboot. `git layerfs mount` then gives you a fresh checkout of HEAD: everything you committed with Git is there, and other changes, untracked files and build output are gone. The index of before, and the state of a merge or rebase that had stopped, are put aside in the worktree's Git directory, and the command names the folder. With our LayerFS branch `recoverable-workspaces`, `git layerfs mount` brings back the files as they were.

## Install

```bash
cargo install --path .
git config --global layerfs.program /path/to/layerfs   # when it is not on your PATH
git config --global layerfs.build /path/to/build       # LAYERFS_BUILD, for a LayerFS you built yourself
```

## Commands

| Command | What it does |
|---|---|
| `git layerfs add [-f] [-d] [-b <branch>] <path> [<commit-ish>]` | Creates a worktree. Same arguments as `git worktree add`, without `--orphan`, `--no-checkout` and `--lock` |
| `git layerfs list` | `git worktree list` |
| `git layerfs remove [-f] <worktree>` | Removes a worktree. Without `--force`, one with modified or untracked files or with submodules stays. One that a program is using is refused and stays whole; do not delete its folder after that, because the folder is the live mount. An ordinary worktree goes to `git worktree remove` |
| `git layerfs prune [-n] [-v]` | Removes worktrees whose folder is gone, and what a killed `add` left. A worktree whose files may still be in LayerFS stays, for example when a parent folder was renamed: put the folder back, or use `remove --force`. It waits at most 5 seconds for another `git layerfs` command |
| `git layerfs mount --all` | Mounts every worktree of every repository again, after a reboot |
| `git layerfs mount <worktree>` | Mounts one |
| `git layerfs warm [<worktree>]` | Promotes a worktree's ignored build caches (such as `target/`) and clean `HEAD` into the shared shallow base Branch so future worktrees start warm |
| `git layerfs sync [--all \| <worktree>] [--min-mb <MiB>] [--idle <seconds>]` | Commits dirty mounted worktrees (optionally only those whose overlay grew past `--min-mb` and stayed quiet for `--idle` seconds) so LayerFS deduplicates build output and shrinks overlays online |
| `git layerfs gc [--all]` | Commits mounted worktrees, squashes multi-commit Branch histories of idle worktrees via shallow forks, drops removed branches, compacts the Store when idle, and remounts |

Do not unmount a worktree with `fusermount3` or `umount`. LayerFS cannot mount it again until its daemon ends. If it happened, `git layerfs mount` saves the changes and says so. After `remove --force` of such a worktree, a `prune` after the daemon has ended deletes its data.

`git worktree remove` and `git worktree prune` leave these worktrees alone, because each has a Git lock.

## How it works

1. Each repository gets a LayerFS Store with one daemon, which holds at most 256 worktrees.
2. `add` registers a Git worktree without files, forks a LayerFS Branch from the newest clean checkout, mounts it at the path, and lets Git write only the files that differ.
3. Each step is recorded first, so after a kill the next `mount`, `remove --force` or `prune` finishes or undoes it.
4. The daemon runs in a systemd scope of its own where there is one, so it goes on when the service that ran Git restarts.

After you move a repository, run `git worktree repair` and `git layerfs mount <worktree>` in it once.

LayerFS data and the list of repositories are in `~/.local/share/git-layerfs`, or in the folder of the Git config `layerfs.root`. Records about a repository are in its `.git/layerfs`.

## Tests

```bash
cargo test
cargo build && tests/all.sh /folder/with/layerfs-and-layerfs-daemon
# with a LayerFS that keeps uncommitted changes:
KEEPS=1 tests/all.sh /folder/with/layerfs-and-layerfs-daemon
```

The second one uses a real LayerFS in folders of its own, and takes about 20 seconds.
