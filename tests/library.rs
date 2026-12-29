//! The library against a program that stands in for `layerfs`. It mounts nothing, so to the
//! library every worktree looks unmounted; `tests/all.sh` uses a real LayerFS.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::Command;

use git_layerfs::{Settings, Worktrees};

const LAYERFS: &str = r#"#!/bin/sh
here=$(dirname "$0"); known="$here/known"; mkdir -p "$known"
echo "$*" >> "$here/log"
refuse() { echo "{\"error\":\"$1\",\"message\":\"$1\"}" >&2; exit 1; }
case "$1 $2" in
  "workspace mount") [ -e "$here/no-mount" ] && refuse Failed
    while [ "$1" != --name ]; do shift; done; touch "$known/$2"; echo '{}' ;;
  "workspace unmount") [ -e "$here/busy" ] && refuse Busy
    rm -f "$known/${3#host:}"; echo '{}' ;;
  "workspace list") printf '{"items":['; comma=
    for it in $(ls "$known"); do printf '%s{"workspace":"host:%s"}' "$comma" "$it"; comma=,; done; echo ']}' ;;
  *) echo '{}' ;;
esac
"#;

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
        let worktrees = Worktrees::new(Settings {
            program,
            ..Settings::new(folder.path().join("data"))
        });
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
        let path = self.path(name);
        self.worktrees
            .add(
                &self.repository(),
                &path,
                &["-b", name, "--no-track", "main"],
            )
            .unwrap();
        path
    }

    fn is_registered(&self, path: &Path) -> bool {
        let line = format!(
            "worktree {}",
            path.canonicalize().as_deref().unwrap_or(path).display()
        );
        let listed = self.git(&["worktree", "list", "--porcelain"]);
        listed.lines().any(|listed| listed == line)
    }

    fn record(&self, name: &str) -> PathBuf {
        let git_dir = self.repository().join(".git/worktrees").join(name);
        git_dir.join("layerfs.json")
    }

    /// As after a reboot: nothing is mounted, and LayerFS knows no Workspace.
    fn reboot(&self, path: &Path) {
        fs::remove_dir_all(path).unwrap();
        fs::create_dir(path).unwrap();
        fs::remove_dir_all(self.path("known")).unwrap();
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

/// An answer of "not ours" would let the caller delete the folder.
#[test]
fn it_is_an_error_when_the_owner_is_unknown() {
    let test = Fixture::new();
    let path = test.add("ours");
    test.reboot(&path);
    let lock = File::open(test.repository().join(".git/layerfs/lock")).unwrap();
    lock.lock().unwrap();
    // Each call waits a few seconds for the lock.
    std::thread::scope(|scope| {
        for repository in [Some(test.repository()), None] {
            let (test, path) = (&test, &path);
            let same = repository.clone();
            scope.spawn(move || assert!(test.worktrees.has(same.as_deref(), path).is_err()));
            scope.spawn(move || {
                let removed = test.worktrees.remove(repository.as_deref(), path, true);
                assert!(removed.is_err());
            });
        }
    });
    drop(lock);

    fs::write(test.record("ours"), "damaged").unwrap();
    assert!(test.worktrees.has(None, &path).is_err());
    assert!(test.worktrees.remove(None, &path, true).is_err());
    assert!(test.is_registered(&path));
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
    let edit = |name: &str, key: &str, value: serde_json::Value| {
        let mut record: serde_json::Value =
            serde_json::from_slice(&fs::read(test.record(name)).unwrap()).unwrap();
        record[key] = value;
        fs::write(test.record(name), record.to_string()).unwrap();
    };
    let time = serde_json::json!({"secs_since_epoch": 1, "nanos_since_epoch": 0});
    edit("saved", "stamp", time);
    edit("others", "home", "home-of-another-program".into());
    for path in [&saved, &unsaved, &others] {
        fs::remove_dir_all(path).unwrap();
    }
    fs::remove_dir_all(test.path("known")).unwrap();

    test.worktrees.prune(&test.repository()).unwrap();
    assert!(test.is_registered(&saved) && test.is_registered(&others));
    assert!(!test.is_registered(&unsaved));
}
