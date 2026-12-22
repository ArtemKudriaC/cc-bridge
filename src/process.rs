//! Process identity, process-group signals and bounded external commands.

use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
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

    /// The very process that was recorded, not a later one with the same PID.
    pub fn is_alive(&self) -> bool {
        self.pid > 1 && self.start_time.is_some() && start_time(self.pid) == self.start_time
    }

    /// Whether the group outlived its leader. Only meaningful for a caller that has just seen
    /// `is_alive`: while a group exists, the kernel does not hand out its id again.
    pub fn group_exists(&self) -> bool {
        self.is_alive()
            || (self.pid > 1
                && start_time(self.pid).is_none()
                && killpg(Pid::from_raw(self.pid), None).is_ok())
    }

    /// The caller must have seen `is_alive` in the same operation.
    pub fn signal_group(&self, signal: Signal) -> Result<()> {
        match killpg(Pid::from_raw(self.pid), signal) {
            Ok(()) | Err(nix::errno::Errno::ESRCH) => Ok(()),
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

/// More output than this is dropped while the command runs on.
const MAX_OUTPUT_BYTES: usize = 32 * 1024 * 1024;

pub struct Output {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
    pub truncated: bool,
}

/// Collects a pipe in the background, up to the limit.
struct Collector {
    bytes: Arc<Mutex<(Vec<u8>, bool)>>,
    done: mpsc::Receiver<()>,
}

impl Collector {
    fn start(pipe: Option<impl Read + Send + 'static>) -> Self {
        let bytes = Arc::new(Mutex::new((vec![], false)));
        let (finished, done) = mpsc::channel();
        let shared = bytes.clone();
        std::thread::spawn(move || {
            let mut buffer = vec![0; 64 * 1024];
            let mut pipe = pipe;
            while let Some(n) = pipe.as_mut().and_then(|p| p.read(&mut buffer).ok()) {
                if n == 0 {
                    break;
                }
                let mut held = shared.lock().unwrap_or_else(|e| e.into_inner());
                let room = MAX_OUTPUT_BYTES - held.0.len();
                held.1 |= n > room;
                held.0.extend(&buffer[..n.min(room)]);
            }
            let _ = finished.send(());
        });
        Self { bytes, done }
    }

    /// A background process started by the command may keep the pipe open for ever, so this only
    /// waits a moment after the command itself has ended.
    fn finish(self) -> (String, bool) {
        let _ = self.done.recv_timeout(Duration::from_secs(2));
        let mut held = self.bytes.lock().unwrap_or_else(|e| e.into_inner());
        let bytes = std::mem::take(&mut held.0);
        (String::from_utf8_lossy(&bytes).into_owned(), held.1)
    }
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
    let stdout = Collector::start(child.stdout.take());
    let stderr = Collector::start(child.stderr.take());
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
    let (stdout, truncated) = stdout.finish();
    Ok(Output { success: status.success(), stdout, stderr: stderr.finish().0, truncated })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt;

    #[test]
    fn a_reused_pid_is_not_mistaken_for_ours() {
        let mut child = Command::new("sleep").arg("30").process_group(0).spawn().unwrap();
        let real = ProcessIdentity::of(child.id());
        assert!(real.is_alive() && real.group_exists());

        // Same PID, other start time: what a reused PID looks like.
        let stale = ProcessIdentity { start_time: real.start_time.map(|t| t - 1), ..real.clone() };
        assert!(!stale.is_alive() && !stale.group_exists());

        real.signal_group(Signal::SIGKILL).unwrap();
        child.wait().unwrap();
        assert!(!real.is_alive() && !real.group_exists());
    }

    #[test]
    fn a_group_without_its_leader_is_not_proof_of_life() {
        // The shell exits at once and leaves a child in its group.
        let mut child = Command::new("sh")
            .args(["-c", "sleep 30 & sleep 0.3"])
            .process_group(0)
            .spawn()
            .unwrap();
        let leader = ProcessIdentity::of(child.id());
        child.wait().unwrap();
        assert!(leader.group_exists());
        assert!(!leader.is_alive());
        leader.signal_group(Signal::SIGKILL).unwrap();
    }

    #[test]
    fn dangerous_or_unidentified_pids_are_refused() {
        for (pid, start_time) in [(0, Some(1)), (1, Some(1)), (-1, Some(1)), (99_999_999, None)] {
            let identity = ProcessIdentity { pid, start_time };
            assert!(!identity.is_alive() && !identity.group_exists());
        }
    }

    #[test]
    fn output_is_bounded_and_a_background_child_does_not_block() {
        let started = Instant::now();
        let script = "head -c 40000000 /dev/zero; sleep 30 &";
        let out = run(Command::new("sh").args(["-c", script]), Duration::from_secs(20)).unwrap();
        assert!(out.success && out.truncated);
        assert_eq!(out.stdout.len(), MAX_OUTPUT_BYTES);
        assert!(started.elapsed() < Duration::from_secs(15));
    }

    #[test]
    fn slow_commands_time_out() {
        let error = run(Command::new("sleep").arg("30"), Duration::from_millis(100)).err().unwrap();
        assert_eq!(error.code, "timeout");
    }
}
