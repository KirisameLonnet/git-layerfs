//! End-to-end tests of checkpoints, turn diffs, bidirectional rewind, fork-at-commit, automatic
//! build-cache warming, Store usage/compaction/doctor, and isolated non-Git directory workspaces
//! against the real `layerfs` CLI when installed.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use git_layerfs::{
    CommitGrepOptions, EntryType, FileChangeKind, OverlayChange, Settings, Worktrees,
};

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

fn git_output(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(repo)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn real_layerfs_slices_concurrent_merge_conflict_compact_and_cascade_remove() {
    let Some(program) = real_layerfs() else {
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(repo.join("src/lib.rs"), "pub fn ver() -> u32 {\n    1\n}\n").unwrap();
    fs::write(repo.join("shared.txt"), "base line\n").unwrap();
    fs::write(repo.join("obsolete.txt"), "delete me\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "init"]);

    let mut settings = Settings::new(tmp.path().join("lfs-slice-data"));
    settings.program = program.clone();
    let worktrees = Worktrees::new(settings);

    let parent = tmp.path().join("parent");
    worktrees
        .add(&repo, &parent, &["-b", "feat-parent", "--no-track", "main"])
        .unwrap();
    let head_before = git_output(&parent, &["rev-parse", "HEAD"]);
    let c0 = worktrees.checkpoint(&parent).unwrap().unwrap();

    // Advance parent to c1 so we can also test `at_commit: Some(&c0)`.
    fs::write(parent.join("parent_only.txt"), "from parent\n").unwrap();
    let _c1 = worktrees.checkpoint(&parent).unwrap().unwrap();

    let slices_root = tmp.path().join(".slices");
    let s_alpha_path = slices_root.join("alpha");
    let s_beta_path = slices_root.join("beta");
    let s_hist_path = slices_root.join("hist");
    let s_noop_path = slices_root.join("noop");

    let alpha = worktrees
        .create_slice(&parent, "alpha", &s_alpha_path, None)
        .unwrap();
    let beta = worktrees
        .create_slice(&parent, "beta", &s_beta_path, None)
        .unwrap();
    let hist = worktrees
        .create_slice(&parent, "hist", &s_hist_path, Some(&c0.commit))
        .unwrap();
    let noop = worktrees
        .create_slice(&parent, "noop", &s_noop_path, None)
        .unwrap();

    assert_eq!(alpha.parent_root, parent.canonicalize().unwrap());
    assert_eq!(hist.base_commit, c0.commit);
    // Slices strip `.git` so concurrent sub-agents never contend on parent's Git index lock.
    assert!(!alpha.path.join(".git").exists());
    assert!(!beta.path.join(".git").exists());
    assert!(!hist.path.join("parent_only.txt").exists());
    assert!(alpha.path.join("parent_only.txt").is_file());

    // `list_slices` returns active slices sorted by id.
    let listed = worktrees.list_slices(&parent.join("src")).unwrap();
    let ids: Vec<&str> = listed.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, vec!["alpha", "beta", "hist", "noop"]);

    // `stores()` counts parent + all 4 mounted slices = 5.
    let stores = worktrees.stores().unwrap();
    assert_eq!(stores.len(), 1);
    assert_eq!(stores[0].mounted_workspaces, 5);

    // Concurrent edits in `alpha` and `beta` on disjoint files.
    fs::write(
        alpha.path.join("src/lib.rs"),
        "pub fn ver() -> u32 {\n    2\n}\n",
    )
    .unwrap();
    fs::write(alpha.path.join("src/alpha.rs"), "pub const A: u32 = 1;\n").unwrap();
    fs::remove_file(alpha.path.join("obsolete.txt")).unwrap();

    fs::write(beta.path.join("src/beta.rs"), "pub const B: u32 = 2;\n").unwrap();

    // `maintain_idle` saves mounted slices without failing, and `compact` preserves merge-base!
    worktrees.maintain_idle(&[]).unwrap();
    let compacted = worktrees.compact(None).unwrap();
    assert_eq!(compacted.len(), 1);
    assert_eq!(compacted[0].busy_workspaces, 0);
    assert!(alpha.path.join("src/alpha.rs").is_file());
    assert!(beta.path.join("src/beta.rs").is_file());

    // Merge untouched `noop` slice -> unchanged = true, no parent remount needed.
    let noop_merge = worktrees.merge_slice(&parent, "noop").unwrap();
    assert!(noop_merge.merged);
    assert!(noop_merge.unchanged);
    assert!(noop_merge.conflicts.is_empty());
    assert!(noop_merge.commit.is_some());

    // Merge `alpha` into parent -> parent disk files & `git status` immediately reflect edits.
    let m_alpha = worktrees.merge_slice(&parent, "alpha").unwrap();
    assert!(m_alpha.merged);
    assert!(!m_alpha.unchanged);
    assert!(m_alpha.conflicts.is_empty());
    assert!(m_alpha.commit.is_some());
    assert_eq!(
        fs::read_to_string(parent.join("src/lib.rs")).unwrap(),
        "pub fn ver() -> u32 {\n    2\n}\n"
    );
    assert_eq!(
        fs::read_to_string(parent.join("src/alpha.rs")).unwrap(),
        "pub const A: u32 = 1;\n"
    );
    assert!(!parent.join("obsolete.txt").exists());
    assert_eq!(git_output(&parent, &["rev-parse", "HEAD"]), head_before);
    let status_after_alpha = git_output(&parent, &["status", "--porcelain"]);
    assert!(
        status_after_alpha.contains(" M src/lib.rs"),
        "unexpected git status:\n{status_after_alpha}"
    );
    assert!(
        status_after_alpha.contains(" D obsolete.txt"),
        "unexpected git status:\n{status_after_alpha}"
    );
    assert!(
        status_after_alpha.contains("?? src/alpha.rs"),
        "unexpected git status:\n{status_after_alpha}"
    );

    // Merge `beta` sequentially into the updated parent -> both slices' edits are present!
    let m_beta = worktrees.merge_slice(&parent, "beta").unwrap();
    assert!(m_beta.merged);
    assert!(!m_beta.unchanged);
    assert!(m_beta.conflicts.is_empty());
    assert!(parent.join("src/alpha.rs").is_file());
    assert_eq!(
        fs::read_to_string(parent.join("src/beta.rs")).unwrap(),
        "pub const B: u32 = 2;\n"
    );
    let status_after_beta = git_output(&parent, &["status", "--porcelain"]);
    assert!(status_after_beta.contains("?? src/alpha.rs"));
    assert!(status_after_beta.contains("?? src/beta.rs"));

    // Conflict scenario: parent and `hist` both edit `shared.txt` differently.
    fs::write(parent.join("shared.txt"), "parent edit\n").unwrap();
    fs::write(hist.path.join("shared.txt"), "hist conflicting edit\n").unwrap();
    let conflict = worktrees.merge_slice(&parent, "hist").unwrap();
    assert!(!conflict.merged);
    assert!(conflict.commit.is_none());
    assert!(!conflict.unchanged);
    assert_eq!(conflict.conflicts, vec!["shared.txt".to_owned()]);
    // Parent mount stays completely intact with parent's version of `shared.txt`!
    assert_eq!(
        fs::read_to_string(parent.join("shared.txt")).unwrap(),
        "parent edit\n"
    );
    assert!(parent.join("src/beta.rs").is_file());

    // Explicitly remove one slice, verify idempotent `Ok(false)` on second remove.
    assert!(worktrees.remove_slice("noop").unwrap());
    assert!(!worktrees.remove_slice("noop").unwrap());
    assert!(!noop.path.exists());

    // Removing the parent Git worktree automatically cascades and removes remaining slices!
    assert!(worktrees.remove(Some(&repo), &parent, true).unwrap());
    assert!(!alpha.path.exists());
    assert!(!beta.path.exists());
    assert!(!hist.path.exists());
    assert!(worktrees.list_slices(&parent).unwrap().is_empty());

    // Also test slices on a non-Git directory workspace (create, merge, conflict, apply, cascade).
    let src_dir = tmp.path().join("plain-src");
    fs::create_dir(&src_dir).unwrap();
    fs::write(src_dir.join("note.txt"), "v1\n").unwrap();
    let dir_parent = tmp.path().join("dir-parent");
    worktrees.add_directory(&src_dir, &dir_parent).unwrap();

    let ds1 = worktrees
        .create_slice(&dir_parent, "dir_s1", &slices_root.join("dir_s1"), None)
        .unwrap();
    let ds2 = worktrees
        .create_slice(&dir_parent, "dir_s2", &slices_root.join("dir_s2"), None)
        .unwrap();
    fs::write(ds1.path.join("added.txt"), "from dir slice\n").unwrap();
    let dm1 = worktrees.merge_slice(&dir_parent, "dir_s1").unwrap();
    assert!(dm1.merged && !dm1.unchanged);
    assert_eq!(
        fs::read_to_string(dir_parent.join("added.txt")).unwrap(),
        "from dir slice\n"
    );

    // Conflict on directory slice leaves parent untouched.
    fs::write(dir_parent.join("note.txt"), "parent v2\n").unwrap();
    fs::write(ds2.path.join("note.txt"), "slice v2\n").unwrap();
    let dm2 = worktrees.merge_slice(&dir_parent, "dir_s2").unwrap();
    assert!(!dm2.merged);
    assert_eq!(dm2.conflicts, vec!["note.txt".to_owned()]);
    assert_eq!(
        fs::read_to_string(dir_parent.join("note.txt")).unwrap(),
        "parent v2\n"
    );

    // Parent directory removal cascades cleanup of both directory slices.
    assert!(worktrees.remove(None, &dir_parent, true).unwrap());
    assert!(!ds1.path.exists());
    assert!(!ds2.path.exists());
}

#[test]
fn real_layerfs_mountless_history_inspect_and_dirty_snapshot() {
    let Some(program) = real_layerfs() else {
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::create_dir_all(repo.join("docs")).unwrap();
    fs::write(
        repo.join("src/lib.rs"),
        "line 1: alpha\nline 2: Beta.Value\nline 3: -flag-literal\nline 4: omega\n",
    )
    .unwrap();
    fs::write(repo.join("docs/guide.md"), "hello guide\n").unwrap();
    fs::write(repo.join("raw.bin"), [0_u8, 1, 2, 3, 255]).unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "init"]);

    let data_root = tmp.path().join("lfs-inspect-data");
    let mut settings = Settings::new(&data_root);
    settings.program = program.clone();
    let worktrees = Worktrees::new(settings);

    // Unmanaged path returns Ok(None) for dirty_snapshot.
    assert_eq!(worktrees.dirty_snapshot(tmp.path(), 100).unwrap(), None);

    let wt = tmp.path().join("wt");
    worktrees
        .add(&repo, &wt, &["-b", "inspect-branch", "--no-track", "main"])
        .unwrap();

    // Clean Git worktree (even with `.git` pointer file present) MUST report dirty == false!
    let c0 = worktrees.checkpoint(&wt).unwrap().unwrap();
    let clean = worktrees.dirty_snapshot(&wt, 100).unwrap().unwrap();
    assert_eq!(clean.root, wt.canonicalize().unwrap());
    assert_eq!(clean.commit, c0.commit);
    assert!(!clean.dirty);
    assert!(!clean.truncated);
    assert!(clean.changes.is_empty());

    // Mutate files in live mount (add, modify, delete) without checkpointing yet.
    fs::write(wt.join("src/lib.rs"), "changed in live mount\n").unwrap();
    fs::write(wt.join("new_a.txt"), "a\n").unwrap();
    fs::write(wt.join("new_b.txt"), "b\n").unwrap();
    fs::remove_file(wt.join("docs/guide.md")).unwrap();

    let dirty_all = worktrees.dirty_snapshot(&wt, 100).unwrap().unwrap();
    assert!(dirty_all.dirty);
    assert!(!dirty_all.truncated);
    assert_eq!(dirty_all.commit, c0.commit);
    assert!(
        dirty_all
            .changes
            .iter()
            .all(|c| !c.path.starts_with(".git"))
    );
    assert!(dirty_all.changes.contains(&OverlayChange {
        path: "src/lib.rs".into(),
        kind: FileChangeKind::Modified,
    }));
    assert!(dirty_all.changes.contains(&OverlayChange {
        path: "new_a.txt".into(),
        kind: FileChangeKind::Added,
    }));
    assert!(dirty_all.changes.contains(&OverlayChange {
        path: "docs/guide.md".into(),
        kind: FileChangeKind::Deleted,
    }));

    // Small limit triggers `truncated == true`.
    let dirty_small = worktrees.dirty_snapshot(&wt, 2).unwrap().unwrap();
    assert!(dirty_small.dirty);
    assert!(dirty_small.truncated);
    assert_eq!(dirty_small.changes.len(), 2);

    // Inspect historical commit `c0` while live mount has diverged edits — `.git` is excluded!
    let root_page = worktrees.list_at(&wt, &c0.commit, "", 100, None).unwrap();
    assert_eq!(root_page.commit, c0.commit);
    assert_eq!(root_page.path, "");
    let names: Vec<&str> = root_page.items.iter().map(|e| e.path.as_str()).collect();
    assert!(!names.contains(&".git"));
    assert!(names.contains(&"docs"));
    assert!(names.contains(&"src"));
    assert!(names.contains(&"raw.bin"));
    let src_entry = root_page.items.iter().find(|e| e.path == "src").unwrap();
    assert_eq!(src_entry.kind, EntryType::Dir);

    // Read a line window of `src/lib.rs` at `c0` (must see original text, not live mount edit!).
    let read_win = worktrees
        .read_at(&wt, &c0.commit, "src/lib.rs", Some(2), Some(2))
        .unwrap();
    assert!(!read_win.binary);
    assert_eq!(read_win.path, "src/lib.rs");
    assert_eq!(read_win.start_line, Some(2));
    assert_eq!(read_win.end_line, Some(3));
    assert_eq!(read_win.next_line, Some(4));
    assert_eq!(
        read_win.text.as_deref(),
        Some("line 2: Beta.Value\nline 3: -flag-literal\n")
    );

    // Read binary file at `c0`.
    let bin_read = worktrees
        .read_at(&wt, &c0.commit, "raw.bin", None, None)
        .unwrap();
    assert!(bin_read.binary);
    assert!(bin_read.text.is_none());
    assert_eq!(bin_read.size, 5);

    // Glob at `c0` with folder and exclude.
    let glob_page = worktrees
        .glob_at(&wt, &c0.commit, "**/*", None, Some("*.bin"), 100, None)
        .unwrap();
    let glob_paths: Vec<&str> = glob_page.items.iter().map(|e| e.path.as_str()).collect();
    assert!(glob_paths.contains(&"src/lib.rs"));
    assert!(glob_paths.contains(&"docs/guide.md"));
    assert!(!glob_paths.contains(&"raw.bin"));
    assert!(!glob_paths.contains(&".git"));

    // Grep at `c0` with case-insensitive + fixed strings (including literal `.` and leading `-`).
    let grep_ci = worktrees
        .grep_at(
            &wt,
            &c0.commit,
            &CommitGrepOptions {
                pattern: "beta.value".into(),
                path: Some("src".into()),
                include: Some("*.rs".into()),
                exclude: None,
                case_insensitive: true,
                fixed_strings: true,
                limit: 50,
                cursor: None,
            },
        )
        .unwrap();
    assert_eq!(grep_ci.items.len(), 1);
    assert_eq!(grep_ci.items[0].path, "src/lib.rs");
    assert_eq!(grep_ci.items[0].line, 2);
    assert!(grep_ci.items[0].text.contains("Beta.Value"));

    let grep_dash = worktrees
        .grep_at(
            &wt,
            &c0.commit,
            &CommitGrepOptions {
                pattern: "-flag-literal".into(),
                path: None,
                include: None,
                exclude: None,
                case_insensitive: false,
                fixed_strings: true,
                limit: 50,
                cursor: None,
            },
        )
        .unwrap();
    assert_eq!(grep_dash.items.len(), 1);
    assert_eq!(grep_dash.items[0].line, 3);

    // Security rejections: invalid commit, `..` traversal, `.git` access.
    assert!(worktrees.list_at(&wt, "--help00", "", 10, None).is_err());
    assert!(worktrees.list_at(&wt, "1234", "", 10, None).is_err());
    assert!(
        worktrees
            .list_at(&wt, &c0.commit, "../etc", 10, None)
            .is_err()
    );
    assert!(
        worktrees
            .list_at(&wt, &c0.commit, ".git", 10, None)
            .is_err()
    );
    assert!(
        worktrees
            .read_at(&wt, &c0.commit, ".git", None, None)
            .is_err()
    );
    assert!(
        worktrees
            .read_at(&wt, &c0.commit, "src/../../etc/passwd", None, None)
            .is_err()
    );

    // Verify zero-mount inspection works even when the workspace is UNMOUNTED!
    let src_dir = tmp.path().join("plain-inspect");
    fs::create_dir(&src_dir).unwrap();
    fs::write(src_dir.join("hello.txt"), "unmounted readable\n").unwrap();
    let dir_ws = tmp.path().join("dir-inspect");
    worktrees.add_directory(&src_dir, &dir_ws).unwrap();
    let dc0 = worktrees.checkpoint(&dir_ws).unwrap().unwrap();

    // Unmount the directory workspace directly through layerfs CLI to simulate an unmounted state.
    let dir_ws_list = Command::new(&program)
        .env("LAYERFS_ROOT", data_root.join("layerfs"))
        .env("LAYERFS_CALLER", "git_layerfs")
        .args(["workspace", "list", "--json"])
        .output()
        .unwrap();
    assert!(dir_ws_list.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&dir_ws_list.stdout).unwrap();
    let dir_branch = parsed["items"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|item| {
            let ws = item["workspace"].as_str()?;
            ws.starts_with("host:dw-").then_some(ws.to_owned())
        })
        .expect("mounted directory workspace handle");
    let unmount_status = Command::new(&program)
        .env("LAYERFS_ROOT", data_root.join("layerfs"))
        .env("LAYERFS_CALLER", "git_layerfs")
        .args(["workspace", "unmount", &dir_branch, "--discard", "--json"])
        .status()
        .unwrap();
    assert!(unmount_status.success());

    // Unmounted `dirty_snapshot` returns dirty == false, changes empty.
    let unmounted_dirty = worktrees.dirty_snapshot(&dir_ws, 10).unwrap().unwrap();
    assert!(!unmounted_dirty.dirty);
    assert!(unmounted_dirty.changes.is_empty());

    // Mountless `read_at` and `list_at` succeed directly from Store without mounting!
    let unmounted_read = worktrees
        .read_at(&dir_ws, &dc0.commit, "hello.txt", None, None)
        .unwrap();
    assert_eq!(unmounted_read.text.as_deref(), Some("unmounted readable\n"));
    let unmounted_list = worktrees
        .list_at(&dir_ws, &dc0.commit, "", 10, None)
        .unwrap();
    assert_eq!(unmounted_list.items.len(), 1);
    assert_eq!(unmounted_list.items[0].path, "hello.txt");

    assert!(worktrees.remove(Some(&repo), &wt, true).unwrap());
    assert!(worktrees.remove(None, &dir_ws, true).unwrap());
}
