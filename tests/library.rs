//! The library against a program that stands in for `layerfs`. It mounts nothing, so to the
//! library every worktree looks unmounted; `tests/all.sh` uses a real LayerFS.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use git_layerfs::{Settings, Worktrees};

const LAYERFS: &str = r#"#!/bin/sh
here=$(dirname "$0"); known="$LAYERFS_ROOT/known"; mkdir -p "$known"
echo "$*" >> "$here/log"
refuse() { echo "{\"error\":\"$1\",\"message\":\"$1\"}" >&2; exit 1; }
case "$1 $2" in
  "workspace mount") [ -e "$here/no-mount" ] && refuse Failed
    while [ "$1" != --name ]; do shift; done; touch "$known/$2"; echo '{}' ;;
  "workspace unmount") [ -e "$here/busy" ] && refuse Busy
    rm -f "$known/${3#host:}"; echo '{}' ;;
  "branch remove") [ -e "$here/held" ] && refuse Busy
    echo '{}' ;;
  "workspace list") printf '{"items":['; comma=
    for it in $(ls "$known"); do printf '%s{"workspace":"host:%s"}' "$comma" "$it"; comma=,; done; echo ']}' ;;
  *) echo '{}' ;;
esac
"#;

/// A program that has its LayerFS data in `data` below `folder`.
fn program_with(folder: &Path, data: &str) -> Worktrees {
    Worktrees::new(Settings {
        program: folder.join("layerfs"),
        wait: Duration::from_millis(200),
        ..Settings::new(folder.join(data))
    })
}

struct Fixture {
    folder: tempfile::TempDir,
    worktrees: Worktrees,
}

impl Fixture {
    fn new() -> Self {
        let folder = tempfile::tempdir().unwrap();
        let program = folder.path().join("layerfs");
        // Written by another process: one that this starts meanwhile, in another test, would
        // have the file open for writing, and then it cannot be run.
        let written = Command::new("sh")
            .args(["-c", "printf %s \"$2\" > \"$1\"; chmod +x \"$1\"", "sh"])
            .args([program.as_os_str(), LAYERFS.as_ref()])
            .status();
        assert!(written.unwrap().success());
        let worktrees = program_with(folder.path(), "data");
        let fixture = Self { folder, worktrees };
        fs::create_dir(fixture.repository()).unwrap();
        fixture.git(&["init", "-q", "-b", "main"]);
        fs::write(fixture.repository().join("file"), "text\n").unwrap();
        fixture.git(&["add", "."]);
        fixture.git(&["commit", "-qm", "first"]);
        fixture
    }

    fn path(&self, name: &str) -> PathBuf {
        self.folder.path().join(name)
    }

    fn repository(&self) -> PathBuf {
        self.path("repository")
    }

    fn git(&self, arguments: &[&str]) -> String {
        let output = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(arguments)
            .current_dir(self.repository())
            .output()
            .unwrap();
        assert!(output.status.success(), "{arguments:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    fn add(&self, name: &str) -> PathBuf {
        self.add_with(&self.worktrees, name)
    }

    fn add_with(&self, worktrees: &Worktrees, name: &str) -> PathBuf {
        let path = self.path(name);
        worktrees
            .add(
                &self.repository(),
                &path,
                &["-b", name, "--no-track", "main"],
            )
            .unwrap();
        path
    }

    fn is_registered(&self, path: &Path) -> bool {
        // Git resolves links in it, and the folder itself can be gone.
        let parent = path.parent().unwrap().canonicalize().unwrap();
        let resolved = parent.join(path.file_name().unwrap());
        let line = format!("worktree {}", resolved.display());
        let listed = self.git(&["worktree", "list", "--porcelain"]);
        listed.lines().any(|listed| listed == line)
    }

    fn record(&self, name: &str) -> PathBuf {
        let git_dir = self.repository().join(".git/worktrees").join(name);
        git_dir.join("layerfs.json")
    }

    fn edit_record(&self, name: &str, key: &str, value: serde_json::Value) {
        let bytes = fs::read(self.record(name)).unwrap();
        let mut record: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        record[key] = value;
        fs::write(self.record(name), record.to_string()).unwrap();
    }

    /// As when another call has the repository, until the file is dropped.
    fn lock(&self) -> File {
        let lock = File::open(self.repository().join(".git/layerfs/lock")).unwrap();
        lock.lock().unwrap();
        lock
    }

    /// As after a reboot: nothing is mounted, and LayerFS knows no Workspace.
    fn reboot(&self, path: &Path) {
        fs::remove_dir_all(path).unwrap();
        fs::create_dir(path).unwrap();
        fs::remove_dir_all(self.path("data/layerfs/known")).unwrap();
    }

    fn calls(&self) -> String {
        fs::read_to_string(self.path("log")).unwrap()
    }
}

#[test]
fn worktrees_are_added_and_removed_and_their_space_is_given_back() {
    let test = Fixture::new();
    assert!(!test.worktrees.is_used());
    let (first, second) = (test.add("first"), test.add("second"));
    assert!(test.worktrees.is_used());
    assert_eq!(fs::read_to_string(second.join("file")).unwrap(), "text\n");
    let base = |line: &str| line.starts_with("branch fork") && line.contains(" base-");
    assert!(test.calls().lines().any(base), "{}", test.calls());

    for repository in [Some(test.repository()), None] {
        assert!(test.worktrees.has(repository.as_deref(), &first).unwrap());
    }
    fs::write(test.path("busy"), "").unwrap();
    let busy = test.worktrees.remove(None, &first, true).unwrap_err();
    assert!(busy.to_string().contains("Busy"), "{busy}");
    assert!(first.join("file").exists() && test.is_registered(&first));
    fs::remove_file(test.path("busy")).unwrap();

    assert!(test.worktrees.remove(None, &first, true).unwrap());
    assert!(
        test.worktrees
            .remove(Some(&test.repository()), &second, true)
            .unwrap()
    );
    assert!(!first.exists() && !second.exists() && !test.is_registered(&first));
    assert!(!test.calls().contains("store compact"));
    test.worktrees.maintain().unwrap();
    assert!(test.calls().contains("store compact"));
}

#[test]
fn an_add_that_fails_leaves_nothing() {
    let test = Fixture::new();
    fs::write(test.path("no-mount"), "").unwrap();
    let path = test.path("new");
    let added = test
        .worktrees
        .add(&test.repository(), &path, &["-b", "new"]);
    assert!(added.unwrap_err().to_string().contains("Failed"));
    assert!(!path.exists() && !test.is_registered(&path));
    assert_eq!(test.git(&["branch", "--list", "new"]), "");
}

#[test]
fn an_ordinary_worktree_is_left_alone() {
    let test = Fixture::new();
    test.add("ours");
    let path = test.path("plain");
    test.git(&["worktree", "add", "-q", path.to_str().unwrap()]);
    for repository in [Some(test.repository()), None] {
        let repository = repository.as_deref();
        assert!(!test.worktrees.has(repository, &path).unwrap());
        assert!(!test.worktrees.remove(repository, &path, true).unwrap());
    }
    assert!(path.join("file").exists());
}

#[test]
fn only_the_removal_of_its_own_worktrees_waits_for_another_call() {
    let test = Fixture::new();
    let path = test.add("ours");
    let plain = test.path("plain");
    test.git(&["worktree", "add", "-q", plain.to_str().unwrap()]);
    let patient = Worktrees::new(Settings {
        program: test.path("layerfs"),
        wait: Duration::from_secs(600),
        ..Settings::new(test.path("data"))
    });
    let lock = test.lock();
    let start = Instant::now();
    for repository in [Some(test.repository()), None] {
        let repository = repository.as_deref();
        assert!(patient.has(repository, &path).unwrap());
        assert!(!patient.has(repository, &plain).unwrap());
        assert!(!patient.remove(repository, &plain, true).unwrap());
    }
    assert!(start.elapsed() < Duration::from_secs(300));

    let refused = test.worktrees.remove(None, &path, true).unwrap_err();
    assert!(refused.to_string().contains("try again"), "{refused}");
    assert!(path.join("file").exists() && test.is_registered(&path));
    drop(lock);
    assert!(test.worktrees.remove(None, &path, true).unwrap());
}

/// An answer of "not ours" would let the caller delete the folder.
#[test]
fn a_worktree_with_a_damaged_record_is_kept() {
    let test = Fixture::new();
    let path = test.add("ours");
    test.reboot(&path);
    fs::write(test.record("ours"), "damaged").unwrap();
    assert!(test.worktrees.has(None, &path).unwrap());
    assert!(test.worktrees.remove(None, &path, true).is_err());
    assert!(test.is_registered(&path));
}

#[test]
fn a_worktree_is_found_when_the_wrong_repository_is_given() {
    let test = Fixture::new();
    let path = test.add("ours");
    let wrong = test.path("wrong");
    let made = Command::new("git")
        .args(["init", "-q"])
        .arg(&wrong)
        .status();
    assert!(made.unwrap().success());
    for repository in [wrong, test.path("missing")] {
        assert!(test.worktrees.has(Some(&repository), &path).unwrap());
    }
    // Another program does not know the repository, but the folder does.
    let other = program_with(test.folder.path(), "other");
    assert!(other.has(None, &path).unwrap());
}

/// The folder of a worktree that was deleted by hand can be used for something else.
#[test]
fn files_of_others_at_the_same_path_are_left_alone() {
    let test = Fixture::new();
    let path = test.add("ours");
    test.reboot(&path);
    fs::remove_dir(&path).unwrap();
    let other = test.path("other-repository");
    let git = |arguments: &[&str]| {
        let done = Command::new("git").args(arguments).status().unwrap();
        assert!(done.success(), "{arguments:?}");
    };
    let (from, to, at) = (test.repository(), &other, path.to_str().unwrap());
    git(&["clone", "-q", from.to_str().unwrap(), to.to_str().unwrap()]);
    let is_left_alone = || {
        for repository in [Some(&other), None, Some(&from)] {
            let repository = repository.map(PathBuf::as_path);
            assert!(!test.worktrees.has(repository, &path).unwrap());
            assert!(!test.worktrees.remove(repository, &path, true).unwrap());
        }
        assert!(path.join("file").exists() && test.record("ours").exists());
    };
    git(&["-C", to.to_str().unwrap(), "worktree", "add", "-q", at]);
    is_left_alone();
    // Nor does it matter whether its repository is there.
    let pointer = fs::read(path.join(".git")).unwrap();
    fs::rename(&other, test.path("away")).unwrap();
    is_left_alone();
    fs::rename(test.path("away"), &other).unwrap();
    test.edit_record("ours", "files", "adding".into());
    test.worktrees.prune(&from).unwrap();
    assert_eq!(fs::read(path.join(".git")).unwrap(), pointer);
    test.edit_record("ours", "files", "kept".into());

    fs::remove_dir_all(&path).unwrap();
    git(&["clone", "-q", to.to_str().unwrap(), at]);
    is_left_alone();
    test.worktrees.mount_all().unwrap();
    test.worktrees.maintain().unwrap();
    is_left_alone();
}

/// "Not ours" would let the caller delete the folder, which can be a mount.
#[test]
fn a_moved_worktree_is_not_taken_for_an_ordinary_one() {
    let test = Fixture::new();
    fs::create_dir(test.path("before")).unwrap();
    test.add("before/ours");
    fs::rename(test.path("before"), test.path("after")).unwrap();
    let path = test.path("after/ours");
    test.git(&["worktree", "repair", path.to_str().unwrap()]);
    assert!(test.worktrees.has(None, &path).unwrap());
    let refused = test.worktrees.remove(None, &path, true).unwrap_err();
    assert!(refused.to_string().contains("move it back"), "{refused}");
    assert!(path.join("file").exists());
}

/// Git says which of two worktrees is at a path that both had.
#[test]
fn a_worktree_at_the_old_place_of_another_is_the_one_removed() {
    let test = Fixture::new();
    let (before, after) = (test.path("before"), test.path("after"));
    fs::create_dir(&before).unwrap();
    test.add("before/first");
    fs::rename(&before, &after).unwrap();
    let moved = after.join("first");
    test.git(&["worktree", "repair", moved.to_str().unwrap()]);
    fs::create_dir(&before).unwrap();
    let path = before.join("first");
    test.worktrees
        .add(&test.repository(), &path, &["-b", "second", "main"])
        .unwrap();
    for folder in [&moved, &path] {
        fs::remove_dir_all(folder).unwrap();
        fs::create_dir(folder).unwrap();
    }
    let first = fs::read(test.record("first")).unwrap();
    let first: serde_json::Value = serde_json::from_slice(&first).unwrap();

    assert!(test.worktrees.remove(None, &path, true).unwrap());
    assert!(!test.is_registered(&path) && test.is_registered(&moved));
    let branch = first["branch"].as_str().unwrap();
    let removed = |line: &str| line.starts_with("branch remove") && line.contains(branch);
    assert!(!test.calls().lines().any(removed), "{}", test.calls());
}

#[test]
fn a_record_that_does_not_say_where_its_data_was_is_kept() {
    let test = Fixture::new();
    let path = test.add("ours");
    test.reboot(&path);
    test.edit_record("ours", "home", "home-of-the-command".into());
    test.edit_record("ours", "root", serde_json::Value::Null);
    assert!(test.worktrees.remove(None, &path, true).is_err());
    assert!(test.is_registered(&path));
}

#[test]
fn programs_with_their_own_data_share_a_repository() {
    let test = Fixture::new();
    let other = program_with(test.folder.path(), "other");
    let first = test.add("first");
    let theirs = test.add_with(&other, "theirs");
    test.add("second");
    test.add_with(&other, "more");
    let count = |call: &str| {
        let calls = test.calls();
        calls.lines().filter(|line| line.starts_with(call)).count()
    };
    // Each has one Store and one starting point, however they take turns.
    assert_eq!(count("store create"), 2, "{}", test.calls());
    let bases = |line: &&str| line.starts_with("branch fork") && line.contains("--shallow");
    assert_eq!(test.calls().lines().filter(bases).count(), 2);

    // What one could not remove yet is still known to it after the other has cleaned up.
    fs::write(test.path("held"), "").unwrap();
    assert!(test.worktrees.remove(None, &first, true).unwrap());
    fs::remove_file(test.path("held")).unwrap();
    let before = count("branch remove");
    other.prune(&test.repository()).unwrap();
    assert_eq!(count("branch remove"), before);
    test.worktrees.prune(&test.repository()).unwrap();
    assert_eq!(count("branch remove"), before + 1);

    // Nobody else can end its mount, or knows whether its files are needed.
    let repository = test.repository();
    assert!(test.worktrees.has(Some(&repository), &theirs).unwrap());
    let refused = test.worktrees.remove(Some(&repository), &theirs, true);
    let root = test.path("other").canonicalize().unwrap();
    let refused = refused.unwrap_err().to_string();
    assert!(refused.contains(root.to_str().unwrap()), "{refused}");
    let is_refused = || {
        let removed = test.worktrees.remove(Some(&repository), &theirs, true);
        removed.is_err() && test.is_registered(&theirs)
    };
    fs::remove_dir_all(&theirs).unwrap();
    fs::create_dir(&theirs).unwrap();
    assert!(is_refused());
    // It is not gone when it cannot be read, or its disk is not there.
    let home = root.join("home-id");
    let name = fs::read(&home).unwrap();
    fs::write(&home, [0xff]).unwrap();
    assert!(is_refused());
    fs::write(&home, name).unwrap();
    fs::rename(&root, test.path("moved")).unwrap();
    assert!(is_refused());
    fs::rename(test.path("moved"), &root).unwrap();
    let mounts = count("workspace mount");
    test.reboot(&test.path("second"));
    test.worktrees.mount_all().unwrap();
    assert_eq!(count("workspace mount"), mounts + 1);
    fs::remove_dir(&theirs).unwrap();
    test.worktrees.prune(&repository).unwrap();
    assert!(test.is_registered(&theirs));

    // Once another home is in its place only the registration is left.
    fs::write(&home, "home-of-later").unwrap();
    assert!(
        test.worktrees
            .remove(Some(&repository), &theirs, true)
            .unwrap()
    );
    assert!(!test.is_registered(&theirs));
}

#[test]
fn an_unmounted_folder_in_another_repository_is_still_found() {
    let test = Fixture::new();
    let outer = test.path("outer");
    fs::create_dir(&outer).unwrap();
    let made = Command::new("git")
        .args(["init", "-q"])
        .arg(&outer)
        .status();
    assert!(made.unwrap().success());
    let path = test.add("outer/ours");
    test.reboot(&path);
    assert!(test.worktrees.has(None, &path).unwrap());
}

#[test]
fn an_unmounted_folder_is_read_only_until_it_is_mounted() {
    let test = Fixture::new();
    let path = test.add("ours");
    test.reboot(&path);
    let is_read_only = || fs::metadata(&path).unwrap().permissions().readonly();

    test.worktrees.protect_unmounted().unwrap();
    assert!(is_read_only());
    test.worktrees.mount_all().unwrap();
    assert!(!is_read_only());
    assert_eq!(fs::read_to_string(path.join("file")).unwrap(), "text\n");
}

#[test]
fn prune_keeps_what_only_layerfs_has() {
    let test = Fixture::new();
    let (saved, unsaved, others) = (test.add("saved"), test.add("unsaved"), test.add("others"));
    let time = serde_json::json!({"secs_since_epoch": 1, "nanos_since_epoch": 0});
    test.edit_record("saved", "stamp", time);
    test.edit_record("others", "home", "home-that-is-gone".into());
    for path in [&saved, &unsaved, &others] {
        fs::remove_dir_all(path).unwrap();
    }
    fs::remove_dir_all(test.path("data/layerfs/known")).unwrap();

    test.worktrees.prune(&test.repository()).unwrap();
    assert!(test.is_registered(&saved) && test.is_registered(&others));
    assert!(!test.is_registered(&unsaved));
}

#[test]
fn prune_does_the_work_of_git_when_layerfs_fails() {
    let test = Fixture::new();
    test.add("ours");
    let plain = test.path("plain");
    test.git(&["worktree", "add", "-q", plain.to_str().unwrap()]);
    fs::remove_dir_all(&plain).unwrap();
    // Reading this note fails.
    fs::create_dir(test.repository().join(".git/layerfs/removed/w-1")).unwrap();
    assert!(test.worktrees.prune(&test.repository()).is_err());
    assert!(!test.is_registered(&plain));
}

/// Deleting the folder as an ordinary one would delete the files in the mount.
#[test]
#[ignore = "tests/two-roots.sh runs this, with a mounted worktree whose parent folder was renamed"]
fn a_mount_that_no_registration_leads_to_is_not_taken_for_an_ordinary_folder() {
    let of_test = |name| PathBuf::from(std::env::var_os(name).unwrap());
    let worktrees = Worktrees::new(Settings::new(of_test("TEST_ROOT")));
    let path = of_test("TEST_MOUNT");
    assert!(worktrees.has(None, &path).is_err());
    assert!(worktrees.remove(None, &path, true).is_err());
    assert!(path.join("f1").exists());
}
