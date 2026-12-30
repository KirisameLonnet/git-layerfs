//! End-to-end tests of checkpoints, turn diffs, bidirectional rewind, fork-at-commit, automatic
//! build-cache warming, Store usage/compaction/doctor, and isolated non-Git directory workspaces
//! against the real `layerfs` CLI when installed.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use git_layerfs::{FileChangeKind, Settings, Worktrees};

fn real_layerfs() -> Option<PathBuf> {
    if let Some(program) = std::env::var_os("LAYERFS_PROGRAM") {
        let path = PathBuf::from(program);
        if path.is_file() {
            return Some(path);
        }
    }
    let default = PathBuf::from("/usr/bin/layerfs");
    default.is_file().then_some(default)
}

fn git(repo: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(args)
        .current_dir(repo)
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?} failed");
}

#[test]
fn real_layerfs_turn_snapshots_diffs_rewind_fork_auto_warm_and_stats() {
    let Some(program) = real_layerfs() else {
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    fs::write(repo.join(".gitignore"), "target/\n").unwrap();
    fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname = \"demo-app\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(repo.join("src/lib.rs"), "pub fn v() -> u32 {\n    1\n}\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "init"]);

    let mut settings = Settings::new(tmp.path().join("lfs-data"));
    settings.program = program;
    let worktrees = Worktrees::new(settings);

    let w1 = tmp.path().join("w1");
    worktrees
        .add(&repo, &w1, &["-b", "feat-1", "--no-track", "main"])
        .unwrap();

    // Baseline checkpoint at turn 0 (from a subdirectory to verify subpath resolution).
    let c0 = worktrees.checkpoint(&w1.join("src")).unwrap().unwrap();
    assert_eq!(c0.root, w1.canonicalize().unwrap());
    assert_eq!(worktrees.is_dirty(&w1).unwrap(), Some(false));

    // Simulate Turn 1: edit source, add file, plus generate gitignored target/ output.
    fs::write(w1.join("src/lib.rs"), "pub fn v() -> u32 {\n    2\n}\n").unwrap();
    fs::write(w1.join("src/extra.rs"), "pub const K: u32 = 7;\n").unwrap();
    fs::create_dir_all(w1.join("target/debug/.fingerprint/demo_app-0123456789abcdef")).unwrap();
    fs::create_dir_all(w1.join("target/debug/.fingerprint/serde-fedcba9876543210")).unwrap();
    fs::create_dir_all(w1.join("target/debug/incremental/junk")).unwrap();
    fs::write(w1.join("target/debug/dep.rlib"), vec![42_u8; 4096]).unwrap();
    fs::write(w1.join("target/.cargo-lock"), "").unwrap();

    assert_eq!(worktrees.is_dirty(&w1).unwrap(), Some(true));
    let c1 = worktrees.checkpoint(&w1).unwrap().unwrap();
    assert_ne!(c0.commit, c1.commit);
    assert_eq!(worktrees.is_dirty(&w1).unwrap(), Some(false));

    // Turn diff excludes gitignored `target/` files while reporting `src/extra.rs` and `src/lib.rs`.
    let changes = worktrees
        .diff(&w1, &c0.commit, &c1.commit, 64 * 1024)
        .unwrap();
    let paths: Vec<&str> = changes.iter().map(|c| c.path.as_str()).collect();
    assert_eq!(paths, vec!["src/extra.rs", "src/lib.rs"]);
    assert_eq!(changes[0].kind, FileChangeKind::Added);
    assert_eq!(changes[0].additions, 1);
    assert_eq!(changes[1].kind, FileChangeKind::Modified);
    assert_eq!((changes[1].additions, changes[1].deletions), (1, 1));
    assert!(changes[1].patch.as_deref().unwrap().contains("+    2"));

    // While w1 is marked busy, `maintain_idle` does NOT auto-warm; once idle, it auto-warms!
    worktrees.maintain_idle(std::slice::from_ref(&w1)).unwrap();
    worktrees.maintain_idle(&[]).unwrap();

    // Creating w2 on a new branch automatically inherits warm `target/debug/dep.rlib` while having
    // clean tracked source files and stripped `incremental` / `.cargo-lock`.
    let w2 = tmp.path().join("w2");
    worktrees
        .add(&repo, &w2, &["-b", "feat-2", "--no-track", "main"])
        .unwrap();
    assert!(w2.join("target/debug/dep.rlib").is_file());
    assert!(!w2.join("target/debug/incremental").exists());
    assert!(!w2.join("target/.cargo-lock").exists());
    assert!(!w2.join("src/extra.rs").exists());
    assert!(
        fs::read_to_string(w2.join("src/lib.rs"))
            .unwrap()
            .contains("1")
    );

    // Simulate Turn 2 on w1, then rewind back to Turn 0 and forward to Turn 1, plus fork w3 at Turn 1.
    fs::write(w1.join("src/lib.rs"), "pub fn v() -> u32 {\n    3\n}\n").unwrap();
    let c2 = worktrees.checkpoint(&w1).unwrap().unwrap();

    worktrees.rewind(&w1, &c0.commit).unwrap();
    assert!(
        fs::read_to_string(w1.join("src/lib.rs"))
            .unwrap()
            .contains("1")
    );
    assert!(!w1.join("src/extra.rs").exists());

    worktrees.rewind(&w1, &c1.commit).unwrap();
    assert!(
        fs::read_to_string(w1.join("src/lib.rs"))
            .unwrap()
            .contains("2")
    );
    assert!(w1.join("src/extra.rs").is_file());

    let w3 = tmp.path().join("w3");
    worktrees
        .fork_at(
            &w1,
            &w3,
            &c2.commit,
            &["-b", "feat-3", "--no-track", "main"],
        )
        .unwrap();
    assert!(
        fs::read_to_string(w3.join("src/lib.rs"))
            .unwrap()
            .contains("3")
    );

    // Storage metrics, doctor, and live compaction across mounted worktrees.
    let usage = worktrees.usage(&w1).unwrap().unwrap();
    assert!(usage.logical_bytes > 0);
    let stores = worktrees.stores().unwrap();
    assert_eq!(stores.len(), 1);
    assert_eq!(stores[0].mounted_workspaces, 3);
    assert!(stores[0].physical_bytes > 0);

    let doctors = worktrees.doctor(None).unwrap();
    assert_eq!(doctors.len(), 1);
    assert!(doctors[0].ok);

    let compacted = worktrees.compact(None).unwrap();
    assert_eq!(compacted.len(), 1);
    assert_eq!(compacted[0].busy_workspaces, 0);
    // All 3 worktrees were automatically remounted after compaction!
    assert!(w1.join("src/extra.rs").is_file());
    assert!(w2.join("src/lib.rs").is_file());
    assert!(w3.join("src/lib.rs").is_file());

    assert!(worktrees.remove(Some(&repo), &w1, true).unwrap());
    assert!(worktrees.remove(Some(&repo), &w2, true).unwrap());
    assert!(worktrees.remove(Some(&repo), &w3, true).unwrap());
}

#[test]
fn real_layerfs_non_git_directory_workspaces_and_conflict_checked_apply() {
    let Some(program) = real_layerfs() else {
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("plain-project");
    fs::create_dir_all(src.join("notes")).unwrap();
    fs::write(src.join("readme.md"), "original\n").unwrap();
    fs::write(src.join("notes/todo.txt"), "step 1\n").unwrap();

    let mut settings = Settings::new(tmp.path().join("lfs-dir-data"));
    settings.program = program;
    let worktrees = Worktrees::new(settings);

    let d1 = tmp.path().join("dir-ws-1");
    let info = worktrees.add_directory(&src, &d1).unwrap();
    assert_eq!(info.source, src.canonicalize().unwrap());
    assert!(worktrees.has(None, &d1).unwrap());
    assert!(worktrees.directory(&d1.join("notes")).unwrap().is_some());

    let c0 = worktrees.checkpoint(&d1).unwrap().unwrap();
    fs::write(d1.join("readme.md"), "edited in isolated workspace\n").unwrap();
    fs::write(d1.join("added.txt"), "brand new\n").unwrap();
    fs::remove_file(d1.join("notes/todo.txt")).unwrap();
    let c1 = worktrees.checkpoint(&d1).unwrap().unwrap();

    // Source directory remains untouched while isolated workspace edits files.
    assert_eq!(
        fs::read_to_string(src.join("readme.md")).unwrap(),
        "original\n"
    );
    assert!(src.join("notes/todo.txt").is_file());

    let diff = worktrees
        .diff(&d1, &c0.commit, &c1.commit, 64 * 1024)
        .unwrap();
    assert_eq!(diff.len(), 3);

    // Concurrent conflicting edit in `src/readme.md` is caught without mutating `src`!
    fs::write(src.join("readme.md"), "edited concurrently on host\n").unwrap();
    let conflict = worktrees.apply_directory(&d1, false).unwrap();
    assert_eq!(conflict.conflicts, vec!["readme.md".to_owned()]);
    assert_eq!(conflict.written, 0);
    assert!(!src.join("added.txt").exists());
    assert!(src.join("notes/todo.txt").is_file());

    // Restoring `src/readme.md` to original allows clean apply-back!
    fs::write(src.join("readme.md"), "original\n").unwrap();
    let applied = worktrees.apply_directory(&d1, false).unwrap();
    assert!(applied.conflicts.is_empty());
    assert_eq!(applied.written, 2);
    assert_eq!(applied.deleted, 1);
    assert_eq!(
        fs::read_to_string(src.join("readme.md")).unwrap(),
        "edited in isolated workspace\n"
    );
    assert_eq!(
        fs::read_to_string(src.join("added.txt")).unwrap(),
        "brand new\n"
    );
    assert!(!src.join("notes/todo.txt").exists());

    // Second workspace on the same source reuses the same deduplicated Store and picks up latest `src`.
    let d2 = tmp.path().join("dir-ws-2");
    let info2 = worktrees.add_directory(&src, &d2).unwrap();
    assert_eq!(info.store, info2.store);
    assert_eq!(
        fs::read_to_string(d2.join("added.txt")).unwrap(),
        "brand new\n"
    );

    assert!(worktrees.remove(None, &d1, true).unwrap());
    assert!(worktrees.remove(None, &d2, true).unwrap());
}

#[test]
fn directory_workspaces_apply_repeatedly_and_never_lose_or_leave_the_source() {
    let Some(program) = real_layerfs() else {
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("plain-project");
    let outside = tmp.path().join("outside");
    fs::create_dir_all(src.join("report")).unwrap();
    fs::create_dir_all(outside.join("sub")).unwrap();
    fs::write(outside.join("sub/kept"), "kept\n").unwrap();
    fs::write(src.join("report/old.md"), "old\n").unwrap();
    std::os::unix::fs::symlink(&outside, src.join("link")).unwrap();
    let mut settings = Settings::new(tmp.path().join("lfs-dir-data"));
    settings.program = program;
    let worktrees = Worktrees::new(settings);

    // The base of a second apply is a commit of the workspace's own branch.
    let first = tmp.path().join("first");
    worktrees.add_directory(&src, &first).unwrap();
    for name in ["one", "two"] {
        fs::write(first.join(name), name).unwrap();
        let applied = worktrees.apply_directory(&first, false).unwrap();
        assert_eq!((applied.written, applied.deleted), (1, 0));
        assert!(applied.conflicts.is_empty());
    }

    // So is the base of a workspace added after `src` changed.
    let second = tmp.path().join("second");
    worktrees.add_directory(&src, &second).unwrap();
    fs::remove_dir_all(second.join("report")).unwrap();
    fs::write(second.join("report"), "a file now\n").unwrap();
    fs::write(src.join("report/new.md"), "new\n").unwrap();
    let conflict = worktrees.apply_directory(&second, false).unwrap();
    assert_eq!(conflict.conflicts, vec!["report".to_owned()]);
    assert!(src.join("report/new.md").is_file());
    fs::remove_file(src.join("report/new.md")).unwrap();
    let applied = worktrees.apply_directory(&second, false).unwrap();
    assert!(applied.conflicts.is_empty());
    assert!(src.join("report").is_file());

    // A forced apply replaces a symbolic link in `src` instead of writing through it.
    fs::remove_file(second.join("link")).unwrap();
    fs::create_dir_all(second.join("link/sub")).unwrap();
    fs::write(second.join("link/sub/escaped"), "x\n").unwrap();
    worktrees.apply_directory(&second, true).unwrap();
    assert!(src.join("link/sub/escaped").is_file());
    assert!(!src.join("link").is_symlink());
    assert!(!outside.join("sub/escaped").exists());
    assert!(outside.join("sub/kept").is_file());

    assert!(worktrees.remove(None, &first, true).unwrap());
    assert!(worktrees.remove(None, &second, true).unwrap());
}
