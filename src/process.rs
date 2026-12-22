//! Process identity, process-group signals and bounded external commands.

use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

/// A PID alone can be reused by an unrelated process, so it is always stored with its start time.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessIdentity {
    pub pid: i32,
    /// Opaque start time; only ever compared for equality.
    pub start_time: Option<u64>,
}

impl ProcessIdentity {
    pub fn of(pid: u32) -> Self {
        let pid = pid as i32;
        Self { pid, start_time: start_time(pid) }
    }

    /// True while the group led by this process still has members and is provably ours.
    ///
    /// If the PID now belongs to a process with another start time, the original group is gone.
    /// If the leader is gone but the group exists, it is still ours: the kernel does not hand out
    /// a PID that is in use as a process-group id.
    pub fn group_is_ours(&self) -> bool {
        if self.pid <= 1 || self.start_time.is_none() {
            return false;
        }
        match start_time(self.pid) {
            Some(now) => Some(now) == self.start_time,
            None => killpg(Pid::from_raw(self.pid), None).is_ok(),
        }
    }

    /// Signals the group, or does nothing and returns false when it is not ours any more.
    pub fn signal_group(&self, signal: Signal) -> Result<bool> {
        if !self.group_is_ours() {
            return Ok(false);
        }
        match killpg(Pid::from_raw(self.pid), signal) {
            Ok(()) => Ok(true),
            Err(nix::errno::Errno::ESRCH) => Ok(false),
            Err(e) => Err(Error::new(
                "signal_failed",
                format!("cannot send {signal} to process group {}: {e}", self.pid),
            )),
        }
    }
}

#[cfg(target_os = "macos")]
pub fn start_time(pid: i32) -> Option<u64> {
    let size = size_of::<libc::proc_bsdinfo>() as i32;
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    // SAFETY: the buffer is a writable proc_bsdinfo of exactly `size` bytes, and zeroes are a
    // valid value for it.
    let info = unsafe {
        let n = libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, info.as_mut_ptr().cast(), size);
        if n != size {
            return None;
        }
        info.assume_init()
    };
    (info.pbi_status != libc::SZOMB)
        .then(|| info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec)
}

#[cfg(target_os = "linux")]
pub fn start_time(pid: i32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The command name may contain spaces and parentheses, so count fields after the last ')'.
    let mut fields = stat[stat.rfind(')')? + 1..].split_whitespace();
    let state = fields.next()?;
    if matches!(state, "Z" | "X") {
        return None;
    }
    fields.nth(18)?.parse().ok()
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
compile_error!("cc-bridge supports macOS and Linux only");

/// Inside a sandbox or container other processes look dead. Then "not listed as running" proves
/// nothing, and session activity has to be reported as unknown.
pub fn others_visible() -> bool {
    if cfg!(target_os = "macos") {
        // `ps` is setuid, so a sandboxed process cannot even start it.
        run(Command::new("/bin/ps").args(["-o", "pid=", "-p", "1"]), Duration::from_secs(5))
            .is_ok_and(|o| o.success && o.stdout.trim() == "1")
    } else {
        std::fs::read_to_string("/proc/1/comm")
            .is_ok_and(|c| matches!(c.trim(), "systemd" | "init"))
    }
}

pub struct Output {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Runs a command with no stdin and a deadline, and captures its output.
pub fn run(command: &mut Command, timeout: Duration) -> Result<Output> {
    let name = command.get_program().to_string_lossy().into_owned();
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| Error::new("spawn_failed", format!("cannot run `{name}`: {e}")))?;
    let read = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut bytes);
            }
            String::from_utf8_lossy(&bytes).into_owned()
        })
    };
    let stdout = read(child.stdout.take().map(|p| Box::new(p) as _));
    let stderr = read(child.stderr.take().map(|p| Box::new(p) as _));
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if started.elapsed() > timeout {
            let _ = child.kill();
            let _ = child.wait();
            return Err(Error::new(
                "timeout",
                format!("`{name}` did not finish in {} s", timeout.as_secs()),
            ));
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    Ok(Output {
        success: status.success(),
        stdout: stdout.join().unwrap_or_default(),
        stderr: stderr.join().unwrap_or_default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt;

    #[test]
    fn a_reused_pid_is_never_signalled() {
        let mut child = Command::new("sleep").arg("30").process_group(0).spawn().unwrap();
        let real = ProcessIdentity::of(child.id());
        assert!(real.start_time.is_some());
        assert!(real.group_is_ours());

        // Same PID, other start time: what a reused PID looks like.
        let stale = ProcessIdentity { start_time: real.start_time.map(|t| t - 1), ..real.clone() };
        assert!(!stale.group_is_ours());
        assert!(!stale.signal_group(Signal::SIGKILL).unwrap());
        assert!(child.try_wait().unwrap().is_none(), "must still be running");

        assert!(real.signal_group(Signal::SIGKILL).unwrap());
        child.wait().unwrap();
        assert!(!real.group_is_ours());
    }

    #[test]
    fn dangerous_or_unidentified_pids_are_refused() {
        for (pid, start_time) in [(0, Some(1)), (1, Some(1)), (-1, Some(1)), (99_999_999, None)] {
            assert!(!ProcessIdentity { pid, start_time }.group_is_ours());
        }
    }

    #[test]
    fn slow_commands_time_out() {
        let error = run(Command::new("sleep").arg("30"), Duration::from_millis(100)).err().unwrap();
        assert_eq!(error.code, "timeout");
    }
}
