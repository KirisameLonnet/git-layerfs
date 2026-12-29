# git-layerfs

Git worktrees that share their files, build output included.

`git layerfs add` is `git worktree add` with one difference: the files live in [LayerFS](https://github.com/Ephemeral-AI-Lab/layerfs), a file system that stores what worktrees have in common once. Each worktree stays an ordinary Git worktree: `git worktree list` shows it, and its HEAD, index and reflog are in your repository, outside LayerFS.

It is useful when you keep many worktrees of one repository, for example one for each coding agent, and each would otherwise have its own copy of the files and of `target/` or `node_modules/`.

> [!WARNING]
> **Uncommitted files are lost when the LayerFS daemon ends, also at a reboot.** No released LayerFS keeps them. What you committed with Git is safe. `git layerfs mount` then gives you the files of the last `git layerfs sync`, or a fresh checkout of HEAD; see [After a reboot](#after-a-reboot).

This is an early version. It runs where LayerFS mounts folders:

| System | How LayerFS mounts | Tested |
|---|---|---|
| Linux, x86_64 and arm64 | FUSE | in CI |
| macOS, Apple silicon and Intel | NFS on this computer | in CI |
| Windows, inside WSL2 | FUSE, as on Linux | not yet |

## Install

You need Git 2.36 or newer, Rust 1.89 or newer, FUSE 3 (`fusermount3`) on Linux, and [LayerFS](https://github.com/Ephemeral-AI-Lab/layerfs/blob/main/docs/install/README.md) 2.0.1.

```bash
cargo install --git https://github.com/KirisameLonnet/git-layerfs
```

Settings, all optional:

| Git config | Meaning | Default |
|---|---|---|
| `layerfs.program` | The `layerfs` program | the one on your `PATH` |
| `layerfs.build` | `LAYERFS_BUILD`, for a LayerFS you built yourself | not set |
| `layerfs.root` | Folder for the LayerFS data and the list of repositories | `~/.local/share/git-layerfs` |
| `layerfs.store` | A Store you made, for repositories that do not have one yet; see [One Store for several repositories](#one-store-for-several-repositories) | a SQLite Store for each repository |
| `layerfs.allowOther` | `true` lets other users enter the worktrees, as Windows programs do through `\\wsl.localhost` on WSL2. Linux only; needs the line `user_allow_other` in `/etc/fuse.conf` | `false` |

## Use

```bash
git layerfs add ../feature -b feature   # a worktree, as with `git worktree add`
cd ../feature && cargo build
git layerfs warm                        # new worktrees start with this build output
git layerfs add ../other -b other       # has target/ already
git layerfs remove ../feature
```

| Command | What it does |
|---|---|
| `add [-f] [-d] [-q] [-b <branch>] <path> [<commit-ish>]` | Creates a worktree. Takes the arguments of `git worktree add`, without `--orphan`, `--no-checkout` and `--lock` |
| `list` | `git worktree list` |
| `remove [-f] <worktree>` | Removes a worktree. Without `--force`, one with modified or untracked files or with submodules stays. One that a program is using is refused and stays whole. An ordinary worktree goes to `git worktree remove` |
| `prune [-n] [-v]` | Removes worktrees whose folder is gone, and what a killed command left. A worktree whose files may still be in LayerFS stays: put the folder back, or use `remove --force` |
| `mount (--all \| <worktree>)` | Mounts every worktree of every repository again, or one, after a reboot |
| `warm [<worktree>]` | Lets new worktrees start with the ignored files of this one, such as `target/` |
| `sync [--all \| <worktree>]` | Stores the current files in LayerFS, which removes duplicates, and keeps them for the next `mount` |
| `gc [--all]` | Gives back disk space. It unmounts the worktrees for a moment, and needs all of the repository's worktrees to be free: no program and no shell may be in them |
| `fs <call>` | Runs any call of `layerfs` on the data of this tool, such as `git layerfs fs store list` or `git layerfs fs backup create …` |

`warm` copies **every** ignored file, so also a `.env` with secrets. Run it in a worktree whose ignored files the others may have.

## Use it as a library

A Rust program that manages worktrees itself can do so without the command:

```toml
[target.'cfg(any(target_os = "linux", target_os = "macos"))'.dependencies]
git-layerfs = { git = "https://github.com/KirisameLonnet/git-layerfs", rev = "<commit>" }
```

```rust
let worktrees = git_layerfs::Worktrees::new(git_layerfs::Settings::new("/data/my-program/layerfs"));
worktrees.mount_all()?;                                     // when the program starts
worktrees.add(repository, path, &["-b", "feature", "main"])?;
worktrees.maintain()?;                                      // every few minutes
worktrees.remove(Some(repository), path, false)?;
```

`cargo doc --open` describes each call. The library reads no `layerfs.*` settings except `layerfs.allowOther`, prints nothing (messages go to the [`log`](https://docs.rs/log) crate), and gives every program it runs a time limit. Every program has its own LayerFS data, and so has the command. They can add worktrees to the same repository; each mounts, saves and removes only its own.

## One Store for several repositories

Files that several repositories have in common are stored once if the repositories use the same Store. It can also be a PostgreSQL database:

```bash
git layerfs fs store create shared          # SQLite, or:
echo "$PASSWORD" | tr -d '\n' | git layerfs fs store connect shared postgresql://db.local:5432/layerfs --user layerfs --password-stdin

git config --global layerfs.store shared
```

A repository keeps the Store it got at its first `add`. `gc` in one of these repositories unmounts the worktrees of all of them for a moment. Do not remove or unmount with `fs` what `git layerfs` has made.

## After a reboot

Run `git layerfs mount --all`, for example at login. Each worktree then has:

| Since the last `sync` or `gc` | The files |
|---|---|
| Git has committed or staged nothing | are those of the last `sync` |
| Git has committed, staged or checked out something | are a fresh checkout of HEAD, plus the ignored and untracked files of the last `sync`. Older versions of files that this replaces, and that had uncommitted changes at the `sync`, are in `.git/layerfs/saved` |
| There was no `sync` | are a fresh checkout of HEAD |

The command says which it was. In the last two cases the index of before, and the state of a merge or rebase that had stopped, are put aside in the worktree's Git directory. The same happens when only the daemon dies. If a mount is cut off halfway, Git says that `index.lock` exists; run `git layerfs mount` again, and do not delete that file.

So a regular `git layerfs sync --all`, from a timer, limits what a crash can cost.

## Limits

- Do not unmount a worktree with `fusermount3` or `umount`, and do not delete its folder: the folder is the live mount. LayerFS cannot mount a worktree again that was unmounted by hand until its daemon ends. `git layerfs mount` then saves the changes and says so.
- `gc` refuses for about a minute after a worktree was removed or a call changed the Store, because LayerFS 2.0.1 keeps the Store open for that long.
- With LayerFS 2.0.1, `gc` does not give back the space of old versions of files in a worktree that still exists, only that of removed worktrees and bases.
- One Store can have 256 mounted worktrees on one computer. LayerFS allows no more.
- On macOS, programs that use a worktree whose daemon has died wait about 8 seconds and then get an error. `git layerfs mount` does not wait.
- Worktrees are always folders of this computer. LayerFS can also mount in Docker, Lima and Apple containers; use `git layerfs fs` for that.
- `sync --min-mb <MiB>` and `--idle <seconds>` skip worktrees with few or recent changes. They need a LayerFS that keeps uncommitted changes in files, which no released one does.

## How it works

1. Each repository gets a LayerFS Store with one daemon.
2. `add` registers a Git worktree without files, forks a LayerFS Branch from the newest clean checkout, mounts it at the path, and lets Git write only the files that differ.
3. Each step is recorded first, so after a kill the next `mount`, `remove --force` or `prune` finishes or undoes it.
4. The daemon runs in a systemd scope of its own where there is one, so it goes on when the service that ran Git restarts.

`git worktree remove` and `git worktree prune` leave these worktrees alone, because each has a Git lock. After you move a repository, run `git worktree repair` and `git layerfs mount <worktree>` in it once.

Records about a repository are in its `.git/layerfs`, and those about a worktree in `layerfs.json` in its Git directory.

## Tests

```bash
cargo test
cargo build && tests/all.sh /folder/with/layerfs-and-layerfs-daemon
```

The first one has a script in the place of LayerFS. The second one uses a real LayerFS in folders of its own, kills its daemons, and takes about 80 seconds. `KEEPS=1` is for a LayerFS that keeps uncommitted changes when its daemon dies.

## License

[MIT](LICENSE)
