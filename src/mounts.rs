//! What is mounted at a worktree's path, read from the kernel's own table.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use crate::{Result, process};

/// Time limit of the system's small programs.
const LIMIT: Duration = Duration::from_secs(30);

#[cfg(target_os = "linux")]
use linux as system;
#[cfg(target_os = "macos")]
use macos as system;

/// How long a daemon has to answer. macOS itself takes 8 seconds for one that has ended.
const ANSWER_LIMIT: Duration = Duration::from_secs(20);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Unmounted,
    /// LayerFS serves it.
    Live,
    /// Its LayerFS daemon has ended; the mount only answers errors.
    Dead,
    /// Something other than LayerFS is mounted there.
    Foreign,
}

/// The state of `path`.
pub fn state(path: &Path) -> Result<State> {
    let Some(entry) = entry_at(table()?, path) else {
        return Ok(State::Unmounted);
    };
    if !entry.layerfs {
        return Ok(State::Foreign);
    }
    let state = |answers| if answers { State::Live } else { State::Dead };
    answers_in_time(entry.path).map(state)
}

/// Whether the daemon behind the mount at `path` runs. An error when that is not certain in time.
fn answers_in_time(path: PathBuf) -> Result<bool> {
    let shown = path.display().to_string();
    let (send, answer) = std::sync::mpsc::channel();
    // The system waits as long as a daemon hangs, and nothing can stop that but the end of it.
    std::thread::Builder::new()
        .spawn(move || send.send(system::answers(&path)))
        .map_err(|error| format!("{shown}: {error}"))?;
    answer.recv_timeout(ANSWER_LIMIT).unwrap_or_else(|_| {
        Err(format!(
            "{shown}: its LayerFS daemon runs but does not answer"
        ))
    })
}

/// Whether a LayerFS mount is at `path`, whatever its daemon does. This does not use the mount.
pub fn is_layerfs(path: &Path) -> Result<bool> {
    Ok(entry_at(table()?, path).is_some_and(|entry| entry.layerfs))
}

/// Whether anything is mounted at `path` or below it.
pub fn any_within(path: &Path) -> Result<bool> {
    Ok(is_any_within(path, &table()?))
}

fn is_any_within(path: &Path, entries: &[Entry]) -> bool {
    let within = |path: &Path| entries.iter().any(|entry| entry.path.starts_with(path));
    within(path) || path.canonicalize().is_ok_and(|path| within(&path))
}

/// The mount at `path`. The last one there hides the ones before it.
///
/// Links are only resolved when the table does not have `path` itself, because that uses the
/// folder, which is slow on macOS if its daemon has ended.
fn entry_at(mut entries: Vec<Entry>, path: &Path) -> Option<Entry> {
    let last = |path: &Path| entries.iter().rposition(|entry| entry.path == path);
    let at = last(path).or_else(|| last(&path.canonicalize().ok()?))?;
    Some(entries.swap_remove(at))
}

/// The system's number for the LayerFS mount at `path`, with the name of this boot. A mount keeps
/// it when a parent folder is renamed; after an unmount another mount can get it.
pub fn device(path: &Path) -> Result<Option<String>> {
    Ok(entry_at(table()?, path)
        .filter(|entry| entry.layerfs)
        .and_then(|entry| system::device(&entry))
        .map(|device| in_this_boot(&device)))
}

fn in_this_boot(device: &str) -> String {
    format!("{} {device}", system::boot().trim())
}

/// The path of the LayerFS mount `device`.
pub fn with_device(device: &str) -> Result<Option<PathBuf>> {
    let same = |entry: &Entry| {
        entry.layerfs && system::device(entry).is_some_and(|it| in_this_boot(&it) == device)
    };
    Ok(table()?.into_iter().find(same).map(|entry| entry.path))
}

/// Detach the mount of a daemon that has ended. Never call it on a live one: the daemon would
/// keep the Workspace and refuse to end it.
pub fn detach_dead(path: &Path) -> Result<()> {
    let (program, options) = system::DETACH;
    let mut command = Command::new(program);
    command.args(options).arg(path);
    let output = process::run(&mut command, &[], LIMIT)
        .map_err(|failure| format!("detaching {}: {program}: {failure}", path.display()))?;
    if output.status.success() {
        return Ok(());
    }
    let cause = String::from_utf8_lossy(&output.stderr);
    Err(format!("detaching {}: {}", path.display(), cause.trim()))
}

struct Entry {
    /// The kernel's number, where its table has one.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    device: String,
    path: PathBuf,
    layerfs: bool,
}

fn table() -> Result<Vec<Entry>> {
    let text = system::table().map_err(|error| format!("reading the mount table: {error}"))?;
    Ok(text
        .split(|byte| *byte == b'\n')
        .filter_map(system::parse)
        .collect())
}

/// LayerFS serves host mounts through FUSE.
#[cfg(any(target_os = "linux", test))]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod linux {
    use super::{Entry, Path, Result};

    /// `ENOTCONN`: the FUSE server behind a mount is gone.
    const NOT_CONNECTED: i32 = 107;

    pub const DETACH: (&str, &[&str]) = ("fusermount3", &["-u", "-z", "--"]);

    /// Whether the daemon behind the mount at `path` runs.
    pub fn answers(path: &Path) -> Result<bool> {
        // Opening the folder asks the daemon. The kernel can answer a `stat` from its cache, also
        // for a daemon that has just ended.
        match std::fs::read_dir(path) {
            Ok(_) => Ok(true),
            Err(error) if error.raw_os_error() == Some(NOT_CONNECTED) => Ok(false),
            Err(error) => Err(format!("{}: {error}", path.display())),
        }
    }

    pub fn boot() -> String {
        std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap_or_default()
    }

    pub fn device(entry: &Entry) -> Option<String> {
        Some(entry.device.clone())
    }

    pub fn table() -> std::io::Result<Vec<u8>> {
        std::fs::read("/proc/self/mountinfo")
    }

    /// One line: `id parent dev root path options [tags] - type source super-options`.
    pub fn parse(line: &[u8]) -> Option<Entry> {
        use std::os::unix::ffi::OsStringExt;
        let words = line.split(|byte| *byte == b' ').collect::<Vec<_>>();
        let path = std::ffi::OsString::from_vec(unescape(words.get(4)?));
        let dash = words.iter().position(|word| *word == b"-")?;
        let kind = *words.get(dash + 1)?;
        let source = *words.get(dash + 2)?;
        Some(Entry {
            device: String::from_utf8(words.get(2)?.to_vec()).ok()?,
            path: path.into(),
            layerfs: kind.starts_with(b"fuse") && source == b"layerfs",
        })
    }

    /// The kernel writes space, tab, newline and backslash as three octal digits.
    fn unescape(word: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(word.len());
        let mut rest = word;
        while let Some((first, tail)) = rest.split_first() {
            let code = (*first == b'\\')
                .then(|| tail.get(..3))
                .flatten()
                .and_then(|digits| std::str::from_utf8(digits).ok())
                .and_then(|digits| u8::from_str_radix(digits, 8).ok());
            match code {
                Some(byte) => {
                    out.push(byte);
                    rest = &tail[3..];
                }
                None => {
                    out.push(*first);
                    rest = tail;
                }
            }
        }
        out
    }
}

/// LayerFS serves host mounts as NFS exports on this computer.
#[cfg(any(target_os = "macos", test))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod macos {
    use std::io::ErrorKind;
    use std::net::{Ipv4Addr, TcpStream};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    use std::process::Command;

    use super::{Entry, LIMIT, Path, Result, process};

    pub const DETACH: (&str, &[&str]) = ("/sbin/umount", &["-f"]);
    /// What LayerFS exports.
    const SOURCE: &[u8] = b"127.0.0.1:/";

    /// Whether the daemon behind the mount at `path` runs. An error when that is not certain: to
    /// detach the mount of a daemon that is only slow would lose what the system has not written.
    pub fn answers(path: &Path) -> Result<bool> {
        let port = port(path);
        if port.is_some_and(is_refused) {
            return Ok(false);
        }
        // The system answers what it has seen from its cache for a minute, also when the daemon
        // has ended. It has to ask for a name nobody has used.
        let name = crate::layerfs::unique(".git-layerfs-probe");
        match path.join(name).symlink_metadata() {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(true),
            // The daemon can have ended meanwhile, and another program can have got its port.
            Err(_) if port.is_some_and(|port| is_refused(port) || is_of_others(port)) => Ok(false),
            Err(error) => Err(format!(
                "{}: its LayerFS daemon runs but does not answer: {error}",
                path.display()
            )),
        }
    }

    /// Whether nothing listens at `port`. Any use of the folder of a daemon that has ended takes
    /// 8 seconds; this does not touch it.
    fn is_refused(port: u16) -> bool {
        TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .is_err_and(|error| error.kind() == ErrorKind::ConnectionRefused)
    }

    /// Whether the program that listens at `port` is known, and not a LayerFS daemon.
    fn is_of_others(port: u16) -> bool {
        let address = format!("-iTCP@127.0.0.1:{port}");
        let listed = output(
            "/usr/sbin/lsof",
            &["-nP", "+c0", &address, "-sTCP:LISTEN", "-Fc"],
        );
        let is_command = |line: &&[u8]| line.first() == Some(&b'c');
        listed.is_ok_and(|text| {
            let mut commands = text.split(|byte| *byte == b'\n').filter(is_command);
            commands.clone().next().is_some()
                && commands.all(|command| !command.starts_with(b"clayerfs"))
        })
    }

    /// The port of the export that is mounted at `path`.
    fn port(path: &Path) -> Option<u16> {
        // With a path as its argument `nfsstat` would use the folder.
        let text = output("/usr/bin/nfsstat", &["-m"]).ok()?;
        port_of(path.as_os_str().as_bytes(), &text)
    }

    /// The port in the last part of `text` for the mount at `path`, which hides the ones before
    /// it. Each part has a first line `path from source`, and then lines that start with spaces.
    pub fn port_of(path: &[u8], text: &[u8]) -> Option<u16> {
        let first = [path, b" from ", SOURCE].concat();
        let lines = text.split(|byte| *byte == b'\n').collect::<Vec<_>>();
        let start = lines.iter().rposition(|line| *line == first)?;
        lines[start + 1..]
            .iter()
            .take_while(|line| line.first() == Some(&b' '))
            .flat_map(|line| line.split(|byte| matches!(*byte, b',' | b' ')))
            .find_map(|word| word.strip_prefix(b"port="))
            .and_then(|port| std::str::from_utf8(port).ok()?.parse().ok())
    }

    pub fn boot() -> String {
        output("/usr/sbin/sysctl", &["-n", "kern.bootsessionuuid"])
            .map(|text| String::from_utf8_lossy(&text).into_owned())
            .unwrap_or_default()
    }

    /// The table has no numbers, so this asks for the one of the folder.
    pub fn device(entry: &Entry) -> Option<String> {
        if port(&entry.path).is_some_and(is_refused) {
            return None;
        }
        let folder = entry.path.symlink_metadata().ok()?;
        Some(folder.dev().to_string())
    }

    pub fn table() -> std::io::Result<Vec<u8>> {
        output("/sbin/mount", &[])
    }

    fn output(program: &str, arguments: &[&str]) -> std::io::Result<Vec<u8>> {
        let mut command = Command::new(program);
        command.args(arguments).env("LC_ALL", "C");
        let output = process::run(&mut command, &[], LIMIT)
            .map_err(|failure| std::io::Error::other(format!("{program}: {failure}")))?;
        match output.status.success() {
            true => Ok(output.stdout),
            false => Err(std::io::Error::other(format!(
                "{program}: {}",
                output.status
            ))),
        }
    }

    /// One line: `source on path (type, options)`. LayerFS exports have the source
    /// [`SOURCE`].
    pub fn parse(line: &[u8]) -> Option<Entry> {
        use std::os::unix::ffi::OsStringExt;
        let find = |text: &[u8], part: &[u8]| text.windows(part.len()).position(|it| it == part);
        let at = find(line, b" on ")?;
        let (source, rest) = (&line[..at], &line[at + 4..]);
        // The path may have ` (` too, the options never do.
        let end = rest.windows(2).rposition(|it| it == b" (")?;
        let kind = &rest[end + 2..];
        Some(Entry {
            device: String::new(),
            path: std::ffi::OsString::from_vec(rest[..end].to_vec()).into(),
            layerfs: kind.starts_with(b"nfs") && source == SOURCE,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_layerfs_mount_is_told_from_others_and_its_path_is_decoded() {
        let line = br"55 95 0:56 / /a\040b\134c rw,noatime shared:170 - fuse layerfs rw";
        let entry = linux::parse(line).unwrap();
        assert_eq!(entry.path, Path::new(r"/a b\c"));
        assert!(entry.layerfs);
        assert_eq!(entry.device, "0:56");
        // Lines without optional tags have the dash one word earlier.
        let other = linux::parse(b"25 1 0:22 / /sys rw - sysfs layerfs rw").unwrap();
        assert!(!other.layerfs);
        assert!(linux::parse(b"").is_none());
    }

    #[test]
    fn a_layerfs_mount_is_told_from_others_on_macos() {
        let line = b"127.0.0.1:/ on /private/a on (b) c (nfs, nodev, nosuid, noatime, nobrowse)";
        let entry = macos::parse(line).unwrap();
        assert_eq!(entry.path, Path::new("/private/a on (b) c"));
        assert!(entry.layerfs);
        let other = macos::parse(b"/dev/disk3s1s1 on / (apfs, sealed, local, read-only)").unwrap();
        assert_eq!(other.path, Path::new("/"));
        assert!(!other.layerfs);
        assert!(macos::parse(b"").is_none());
        let text = b"/a from 127.0.0.1:/\n  -- Original mount options:\n     NFS parameters: \
            vers=3,port=1,mountport=2\n/a b from 127.0.0.1:/\n     mountport=4,port=3,soft\n\
            /c from 127.0.0.1:/\n     port=5\n/c from 127.0.0.1:/\n     port=6\n";
        assert_eq!(macos::port_of(b"/a", text), Some(1));
        assert_eq!(macos::port_of(b"/a b", text), Some(3));
        assert_eq!(macos::port_of(b"/b", text), None);
        assert_eq!(macos::port_of(b"/c", text), Some(6));
        for line in [
            "10.0.0.5:/export on /Volumes/nas (nfs, nodev, nosuid)",
            "127.0.0.1:/tunnel on /Volumes/other (nfs, nodev, nosuid)",
        ] {
            assert!(!macos::parse(line.as_bytes()).unwrap().layerfs, "{line}");
        }
    }

    #[test]
    fn a_mount_is_found_at_a_folder_and_below_it_but_not_beside_it() {
        let entries = || {
            let mount = |path: &str, layerfs| Entry {
                device: "0:1".to_owned(),
                path: path.into(),
                layerfs,
            };
            vec![mount("/w/super/a b", false), mount("/w/super/a b", true)]
        };
        assert!(is_any_within(Path::new("/w/super"), &entries()));
        assert!(is_any_within(Path::new("/w/super/a b"), &entries()));
        assert!(!is_any_within(Path::new("/w/sup"), &entries()));
        assert!(!is_any_within(Path::new("/w/super/a"), &entries()));
        assert!(
            entry_at(entries(), Path::new("/w/super/a b"))
                .unwrap()
                .layerfs
        );
        assert!(entry_at(entries(), Path::new("/w/super")).is_none());
    }
}
