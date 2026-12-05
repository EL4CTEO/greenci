//! Running a child process: one merged output stream read line by line,
//! with a deadline and a way to cancel that takes the whole tree down.

use std::io::{self, BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

/// A flag several owners can raise. A job is cancelled when the run is
/// (Ctrl-C) or when its matrix asks for it (fail-fast).
#[derive(Debug, Clone)]
pub struct Cancel {
    flags: Vec<Arc<AtomicBool>>,
}

impl Default for Cancel {
    fn default() -> Self {
        Self::new()
    }
}

impl Cancel {
    pub fn new() -> Self {
        Self { flags: vec![Arc::new(AtomicBool::new(false))] }
    }

    /// A token that is cancelled when `self` is, and can also be
    /// cancelled on its own without touching `self`.
    pub fn child(&self) -> Self {
        let mut flags = self.flags.clone();
        flags.push(Arc::new(AtomicBool::new(false)));
        Self { flags }
    }

    pub fn cancel(&self) {
        if let Some(flag) = self.flags.last() {
            flag.store(true, Ordering::SeqCst);
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.flags.iter().any(|flag| flag.load(Ordering::SeqCst))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    Code(i32),
    /// Killed by a signal, or the code could not be read.
    Killed,
    TimedOut,
    Cancelled,
}

impl Exit {
    pub fn success(self) -> bool {
        self == Exit::Code(0)
    }

    pub fn code(self) -> Option<i32> {
        match self {
            Exit::Code(code) => Some(code),
            _ => None,
        }
    }
}

/// How long to keep reading after the process exits. A step that leaves a
/// background process holding the pipe must not hang the job.
const DRAIN: Duration = Duration::from_millis(1500);

/// Every process a command started, including the ones that outlive it.
///
/// Killing by parent and child links is not enough: Git Bash on Windows
/// leaves processes whose parent is already gone. A Windows job object
/// (or a Unix process group) keeps hold of all of them.
#[derive(Default)]
pub struct Group {
    #[cfg(windows)]
    job: Option<win32job::Job>,
    #[cfg(unix)]
    pgid: Option<u32>,
}

impl Group {
    #[cfg(windows)]
    fn attach(child: &Child) -> Self {
        use std::os::windows::io::AsRawHandle;
        let job = win32job::Job::create()
            .ok()
            .filter(|job| job.assign_process(child.as_raw_handle() as isize).is_ok());
        Self { job }
    }

    #[cfg(unix)]
    fn attach(child: &Child) -> Self {
        Self { pgid: Some(child.id()) }
    }

    /// Terminates every process still in the group.
    #[cfg(windows)]
    pub fn kill(self) {
        if let Some(job) = self.job
            && let Ok(mut info) = job.query_extended_limit_info()
        {
            info.limit_kill_on_job_close();
            // The processes die when the last handle to the job closes,
            // which is the drop at the end of this block.
            let _ = job.set_extended_limit_info(&info);
        }
    }

    #[cfg(unix)]
    pub fn kill(self) {
        if let Some(pgid) = self.pgid {
            let _ = Command::new("kill")
                .args(["-KILL", "--", &format!("-{pgid}")])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }

    /// Called when the job that owns the group is over. Background
    /// processes a step left running are stopped, as GitHub's runner
    /// does. On Unix the group id may have been reused by then, so the
    /// cleanup is done by [`kill_tracked`] instead.
    pub fn finish(self) {
        #[cfg(windows)]
        self.kill();
    }
}

/// The variable that marks every process of a job, as on GitHub's runner.
pub const TRACKING_VARIABLE: &str = "RUNNER_TRACKING_ID";

/// Kills the processes still carrying a job's tracking id. Linux only;
/// elsewhere it does nothing.
pub fn kill_tracked(id: &str) {
    #[cfg(target_os = "linux")]
    {
        let needle = format!("{TRACKING_VARIABLE}={id}");
        let own = std::process::id();
        for entry in std::fs::read_dir("/proc").into_iter().flatten().filter_map(Result::ok) {
            let Some(pid) = entry.file_name().to_str().and_then(|name| name.parse::<u32>().ok()) else {
                continue;
            };
            if pid == own {
                continue;
            }
            let Ok(environ) = std::fs::read(entry.path().join("environ")) else { continue };
            if environ.split(|byte| *byte == 0).any(|var| var == needle.as_bytes()) {
                let _ = Command::new("kill")
                    .args(["-KILL", &pid.to_string()])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = id;
}

/// Runs `command` to the end, calling `on_line` for each line of its
/// stdout and stderr in the order they were written. The returned group
/// holds whatever the command left running.
pub fn run(
    mut command: Command,
    deadline: Option<Instant>,
    cancel: &Cancel,
    on_line: &mut dyn FnMut(&str),
) -> io::Result<(Exit, Group)> {
    if cancel.is_cancelled() {
        return Ok((Exit::Cancelled, Group::default()));
    }
    if deadline.is_some_and(|at| Instant::now() >= at) {
        return Ok((Exit::TimedOut, Group::default()));
    }
    let (reader, writer) = io::pipe()?;
    command.stdin(Stdio::null()).stdout(writer.try_clone()?).stderr(writer);
    new_process_group(&mut command);
    let mut child = command.spawn()?;
    let mut group = Some(Group::attach(&child));
    // The command holds the write ends; dropping it lets the reader see
    // end-of-file when the child closes its own.
    drop(command);

    let (tx, rx) = mpsc::sync_channel::<String>(256);
    let pump = thread::spawn(move || {
        let mut reader = BufReader::new(reader);
        let mut buffer = Vec::new();
        loop {
            buffer.clear();
            match reader.read_until(b'\n', &mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    while matches!(buffer.last(), Some(b'\n' | b'\r')) {
                        buffer.pop();
                    }
                    if tx.send(String::from_utf8_lossy(&buffer).into_owned()).is_err() {
                        break;
                    }
                }
            }
        }
    });

    let stop = |child: &mut Child, group: &mut Option<Group>| {
        if let Some(group) = group.take() {
            group.kill();
        }
        let _ = child.kill();
        let _ = child.wait();
    };
    const POLL: Duration = Duration::from_millis(50);
    let mut exit = None;
    let mut output_open = true;
    let exit = loop {
        if output_open {
            match rx.recv_timeout(POLL) {
                Ok(line) => on_line(&line),
                Err(RecvTimeoutError::Disconnected) => output_open = false,
                Err(RecvTimeoutError::Timeout) => {}
            }
        } else {
            thread::sleep(POLL);
        }
        if exit.is_none() {
            let result = if let Some(status) = child.try_wait()? {
                Some(status.code().map_or(Exit::Killed, Exit::Code))
            } else if cancel.is_cancelled() {
                stop(&mut child, &mut group);
                Some(Exit::Cancelled)
            } else if deadline.is_some_and(|d| Instant::now() >= d) {
                stop(&mut child, &mut group);
                Some(Exit::TimedOut)
            } else {
                None
            };
            exit = result.map(|result| (result, Instant::now()));
        }
        if let Some((result, at)) = exit
            && (!output_open || at.elapsed() >= DRAIN)
        {
            break result;
        }
    };
    drop(rx);
    if pump.is_finished() {
        let _ = pump.join();
    }
    Ok((exit, group.unwrap_or_default()))
}

/// Runs a short helper command and returns its trimmed stdout when it
/// succeeds.
pub fn capture(command: &mut Command) -> Option<String> {
    let output = command.stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
    output.status.success().then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

#[cfg(unix)]
fn new_process_group(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    command.process_group(0);
}

#[cfg(windows)]
fn new_process_group(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    // CREATE_NEW_PROCESS_GROUP: our Ctrl-C does not reach the child
    // directly, so cancelling is always our decision.
    command.creation_flags(0x0000_0200);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shell(script: &str) -> Command {
        if cfg!(windows) {
            let mut command = Command::new("cmd");
            command.args(["/D", "/C", script]);
            command
        } else {
            let mut command = Command::new("sh");
            command.args(["-c", script]);
            command
        }
    }

    #[test]
    fn lines_arrive_in_order_from_both_streams() {
        let mut lines = Vec::new();
        let (exit, _) = run(shell("echo one&& echo two 1>&2&& echo three"), None, &Cancel::new(), &mut |l| {
            lines.push(l.trim().to_string());
        })
        .unwrap();
        assert_eq!(exit, Exit::Code(0));
        assert_eq!(lines, ["one", "two", "three"]);
    }

    #[test]
    fn exit_code_is_reported() {
        let (exit, _) = run(shell("exit 7"), None, &Cancel::new(), &mut |_| {}).unwrap();
        assert_eq!(exit, Exit::Code(7));
        assert!(!exit.success());
    }

    fn sleeper() -> Command {
        if cfg!(windows) { shell("ping -n 30 127.0.0.1 >NUL") } else { shell("sleep 30") }
    }

    #[test]
    fn deadline_kills_the_process() {
        let started = Instant::now();
        let deadline = Instant::now() + Duration::from_millis(300);
        let (exit, _) = run(sleeper(), Some(deadline), &Cancel::new(), &mut |_| {}).unwrap();
        assert_eq!(exit, Exit::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    /// A grandchild whose parent has already exited must die too. This
    /// is what a plain "kill the process tree" misses.
    #[test]
    fn the_whole_group_is_killed_even_orphans() {
        use crate::backend::{Backend, Host};

        let host = Host::new();
        let Some(bash) = host.find_program("bash", host.base_env()) else { return };
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("alive");
        let marker_text = marker.to_string_lossy().replace('\\', "/");
        let script = "(sleep 2; echo late > \"$1\") & sleep 30";
        let mut command = Command::new(bash);
        command.args(["-c", script, "greenci-test", &marker_text]);
        let deadline = Instant::now() + Duration::from_millis(500);
        let (exit, _) = run(command, Some(deadline), &Cancel::new(), &mut |_| {}).unwrap();
        assert_eq!(exit, Exit::TimedOut);
        thread::sleep(Duration::from_millis(3000));
        assert!(!marker.exists(), "a background process survived the kill");
    }

    #[cfg(unix)]
    #[test]
    fn deadline_is_enforced_after_the_output_pipe_closes() {
        let deadline = Instant::now() + Duration::from_millis(150);
        let (exit, _) =
            run(shell("exec 1>&- 2>&-; sleep 2"), Some(deadline), &Cancel::new(), &mut |_| {}).unwrap();
        assert_eq!(exit, Exit::TimedOut);
    }

    #[test]
    fn cancel_reaches_children_only() {
        let parent = Cancel::default();
        let child = parent.child();
        child.cancel();
        assert!(child.is_cancelled());
        assert!(!parent.is_cancelled());
        let (exit, _) = run(sleeper(), None, &child, &mut |_| {}).unwrap();
        assert_eq!(exit, Exit::Cancelled);

        parent.cancel();
        assert!(parent.child().is_cancelled());
    }
}
