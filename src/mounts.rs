//! What is mounted at a worktree's path, read from the kernel's own table.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::Result;

/// `ENOTCONN`: the FUSE server behind a mount is gone.
const NOT_CONNECTED: i32 = 107;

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

/// The state of `path`, whose parent folders are resolved.
pub fn state(path: &Path) -> Result<State> {
    // The last mount at a path hides the ones before it.
    let Some(entry) = table()?.into_iter().rfind(|entry| entry.path == path) else {
        return Ok(State::Unmounted);
    };
    if !entry.layerfs {
        return Ok(State::Foreign);
    }
    // Opening the folder asks the daemon. The kernel can answer a `stat` from its cache, also
    // for a daemon that has just ended.
    match std::fs::read_dir(path) {
        Ok(_) => Ok(State::Live),
        Err(error) if error.raw_os_error() == Some(NOT_CONNECTED) => Ok(State::Dead),
        Err(error) => Err(format!("{}: {error}", path.display())),
    }
}

/// Whether anything is mounted at `path` or below it.
pub fn any_within(path: &Path) -> Result<bool> {
    Ok(table()?.iter().any(|entry| entry.path.starts_with(path)))
}

/// The kernel's number for the LayerFS mount at `path`, with the name of this boot. A mount keeps
/// it when a parent folder is renamed; after an unmount another mount can get it.
pub fn device(path: &Path) -> Result<Option<String>> {
    let entry = table()?.into_iter().rfind(|entry| entry.path == path);
    Ok(entry
        .filter(|entry| entry.layerfs)
        .map(|entry| in_this_boot(&entry.device)))
}

fn in_this_boot(device: &str) -> String {
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap_or_default();
    format!("{} {device}", boot.trim())
}

/// The path of the LayerFS mount `device`.
pub fn with_device(device: &str) -> Result<Option<PathBuf>> {
    Ok(table()?
        .into_iter()
        .find(|entry| entry.layerfs && in_this_boot(&entry.device) == device)
        .map(|entry| entry.path))
}

/// Detach the mount of a daemon that has ended. Never call it on a live one: the daemon would
/// keep the Workspace and refuse to end it.
pub fn detach_dead(path: &Path) -> Result<()> {
    let output = Command::new("fusermount3")
        .args(["-u", "-z", "--"])
        .arg(path)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("cannot run fusermount3: {error}"))?;
    if output.status.success() {
        return Ok(());
    }
    let cause = String::from_utf8_lossy(&output.stderr);
    Err(format!("detaching {}: {}", path.display(), cause.trim()))
}

struct Entry {
    device: String,
    path: PathBuf,
    layerfs: bool,
}

fn table() -> Result<Vec<Entry>> {
    let text = std::fs::read("/proc/self/mountinfo")
        .map_err(|error| format!("reading the mount table: {error}"))?;
    Ok(text
        .split(|byte| *byte == b'\n')
        .filter_map(parse)
        .collect())
}

/// One line: `id parent dev root path options [tags] - type source super-options`.
fn parse(line: &[u8]) -> Option<Entry> {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_layerfs_mount_is_told_from_others_and_its_path_is_decoded() {
        let line = br"55 95 0:56 / /a\040b\134c rw,noatime shared:170 - fuse layerfs rw";
        let entry = parse(line).unwrap();
        assert_eq!(entry.path, Path::new(r"/a b\c"));
        assert!(entry.layerfs);
        assert_eq!(entry.device, "0:56");
        // Lines without optional tags have the dash one word earlier.
        let other = parse(b"25 1 0:22 / /sys rw - sysfs layerfs rw").unwrap();
        assert!(!other.layerfs);
        assert!(parse(b"").is_none());
    }
}
