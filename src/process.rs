//! Running other programs with a time limit.

use std::fs::File;
use std::io::{Read, Seek, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

/// The most a program may print. The longest answer is Git's list of every file; at about 100
/// bytes for each this allows ten million.
const PRINTED: u64 = 1 << 30;
/// How long a program may take to clean up, as Git does with its lock files, before it is killed.
const GRACE: Duration = Duration::from_millis(250);
const FIRST_WAIT: Duration = Duration::from_millis(2);
const LONGEST_WAIT: Duration = Duration::from_millis(50);

/// Why a program gave no answer.
#[derive(Debug)]
pub enum Failure {
    NotRun(std::io::Error),
    TimedOut(Duration),
    PrintedTooMuch,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, to: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotRun(error) => write!(to, "{error}"),
            Self::TimedOut(limit) => write!(to, "no answer within {} seconds", limit.as_secs()),
            Self::PrintedTooMuch => write!(to, "it printed too much"),
        }
    }
}

/// Run `command` with `input` as its standard input, and stop it, with every process it started,
/// after `limit`.
///
/// It prints to files, so a process that it leaves behind with its output open is not waited for.
pub fn run(command: &mut Command, input: &[u8], limit: Duration) -> Result<Output, Failure> {
    let mut start = || {
        let (mut stdin, stdout, stderr) = (
            tempfile::tempfile()?,
            tempfile::tempfile()?,
            tempfile::tempfile()?,
        );
        stdin.write_all(input)?;
        stdin.rewind()?;
        let child = command
            .stdin(stdin)
            .stdout(stdout.try_clone()?)
            .stderr(stderr.try_clone()?)
            .process_group(0)
            .spawn()?;
        Ok((child, stdout, stderr))
    };
    let (mut child, mut stdout, mut stderr) = start().map_err(Failure::NotRun)?;
    let end = Instant::now() + limit;
    let mut wait = FIRST_WAIT;
    let status = loop {
        let failure = match child.try_wait() {
            Ok(Some(status)) => break status,
            Err(error) => Failure::NotRun(error),
            Ok(None) if [&stdout, &stderr].into_iter().any(is_too_long) => Failure::PrintedTooMuch,
            Ok(None) if Instant::now() >= end => Failure::TimedOut(limit),
            Ok(None) => {
                std::thread::sleep(wait);
                wait = (wait * 2).min(LONGEST_WAIT);
                continue;
            }
        };
        stop(&mut child);
        return Err(failure);
    };
    if [&stdout, &stderr].into_iter().any(is_too_long) {
        return Err(Failure::PrintedTooMuch);
    }
    let read = |file: &mut File| {
        let mut bytes = Vec::new();
        file.rewind()?;
        file.read_to_end(&mut bytes).map(|_| bytes)
    };
    Ok(Output {
        status,
        stdout: read(&mut stdout).map_err(Failure::NotRun)?,
        stderr: read(&mut stderr).map_err(Failure::NotRun)?,
    })
}

fn is_too_long(file: &File) -> bool {
    file.metadata().is_ok_and(|file| file.len() > PRINTED)
}

/// End `child` and its process group.
fn stop(child: &mut Child) {
    let group = format!("-{}", child.id());
    let signal = |name| {
        let _ = Command::new("/bin/kill")
            .args([name, "--", &group])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    };
    signal("-TERM");
    let end = Instant::now() + GRACE;
    while matches!(child.try_wait(), Ok(None)) && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(10));
    }
    signal("-KILL");
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shell(script: &str) -> Command {
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        command
    }

    #[test]
    fn input_and_output_of_any_length_go_through() {
        let input = vec![b'x'; 300_000];
        let output = run(&mut shell("cat; echo no >&2; exit 3"), &input, GRACE * 40).unwrap();
        assert_eq!(output.stdout, input);
        assert_eq!(output.stderr, b"no\n");
        assert_eq!(output.status.code(), Some(3));
    }

    #[test]
    fn a_program_and_what_it_started_end_at_the_limit() {
        let folder = tempfile::tempdir().unwrap();
        let pipe = folder.path().join("pipe");
        assert!(
            Command::new("mkfifo")
                .arg(&pipe)
                .status()
                .unwrap()
                .success()
        );
        // The background process holds the pipe open. Reading it ends when that process has.
        let script = format!("(exec sleep 600 3>'{}') & sleep 600", pipe.display());
        let reader = std::thread::spawn(move || std::fs::read(pipe).unwrap());
        let ended = run(&mut shell(&script), &[], Duration::from_millis(300));
        assert!(matches!(ended, Err(Failure::TimedOut(_))), "{ended:?}");
        assert!(reader.join().unwrap().is_empty());
    }

    #[test]
    fn a_process_left_behind_is_not_waited_for() {
        let started = Instant::now();
        let output = run(&mut shell("sleep 5 & echo done"), &[], GRACE * 40).unwrap();
        assert_eq!(output.stdout, b"done\n");
        assert!(started.elapsed() < Duration::from_secs(4));
    }
}
