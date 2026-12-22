//! `cc-bridge __worker <job_id> <run_id>`: runs Claude once and records how it ended.
//!
//! The worker is a session leader of its own, so it outlives the MCP server that launched it.

use std::fs::File;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use crate::claude::{self, ClaudeResult, Session};
use crate::config::Config;
use crate::error::{Error, Result};
use crate::git;
use crate::jobs::{Exit, Job, Run, Status};
use crate::process::ProcessIdentity;
use crate::state::{self, Store};

const MAX_OUTPUT_BYTES: u64 = 16 * 1024 * 1024;

/// Starts the detached worker. `worker_lock` becomes its stdin, so the lock passes from us to the
/// worker with no gap and is released exactly when the worker dies.
pub fn spawn(store: &Store, job: &Job, run: &Run, worker_lock: File) -> Result<ProcessIdentity> {
    let log = state::private_file(&run.stderr_path.with_file_name("worker.log"))?;
    let mut child = Command::new(std::env::current_exe()?)
        .args(["__worker", &job.job_id, &run.run_id])
        .env("CC_BRIDGE_STATE_DIR", &store.root)
        .current_dir(&store.root)
        .stdin(Stdio::from(worker_lock))
        .stdout(Stdio::null())
        .stderr(Stdio::from(log))
        .spawn()
        .map_err(|e| Error::new("spawn_failed", format!("cannot start the worker: {e}")))?;
    let identity = ProcessIdentity::of(child.id());
    // Reap it if this process lives long enough; nobody depends on the exit status.
    std::thread::spawn(move || child.wait());
    Ok(identity)
}

pub fn run(config: &Config, job_id: &str, run_id: &str) -> Result<()> {
    // Leave the caller's session, so closing its terminal or killing its group does not reach us.
    let _ = nix::unistd::setsid();
    let store = Store::open(&config.state_dir)?;
    let mut child;
    let _session_lock;
    {
        let _guard = store.lock_job(job_id)?;
        let mut job = store.load(job_id)?;
        let Some(run) = job.active_run().filter(|r| r.run_id == run_id).cloned() else {
            return Err(Error::new("stale_run", format!("{run_id} is not the active run")));
        };
        if job.status == Status::Cancelling {
            job.finish_run(run_id, Exit::default(), Err("cancelled before the start".into()));
            return store.save(&job);
        }
        match start_claude(config, &store, &job, &run) {
            Ok(started) => (child, _session_lock) = started,
            Err(e) => {
                let exit = Exit { problem: Some(e.message), ..Exit::default() };
                job.finish_run(run_id, exit, Err(String::new()));
                return store.save(&job);
            }
        }
        if let Some(run) = job.active_run_mut() {
            run.claude = Some(ProcessIdentity::of(child.id()));
        }
        let saved = job.set_status(Status::Running).and_then(|()| store.save(&job));
        if let Err(e) = saved {
            // Nobody could find or cancel a process that is not on record.
            let _ = child.kill();
            let _ = child.wait();
            return Err(e);
        }
    }
    let status = child.wait()?;
    let _guard = store.lock_job(job_id)?;
    let mut job = store.load(job_id)?;
    let Some(run) = job.run(run_id) else {
        return Ok(());
    };
    let output = read_output(&run.stdout_path);
    let exit = Exit { code: status.code(), signal: status.signal(), problem: None };
    if job.finish_run(run_id, exit, output) {
        store.save(&job)?;
    }
    Ok(())
}

fn start_claude(config: &Config, store: &Store, job: &Job, run: &Run) -> Result<(Child, File)> {
    if !job.worktree_path.is_dir() {
        let message = format!("{} does not exist any more", job.worktree_path.display());
        return Err(Error::new("directory_missing", message));
    }
    let Some(session_id) = &job.session_id else {
        return Err(Error::new("no_session", "the job has no session id"));
    };
    let session_lock = state::lock(&store.session_lock(session_id)?, Duration::from_secs(2))?;
    let stdout = state::private_file(&run.stdout_path)?;
    // Claude inherits this lock with its stdout: it proves that Claude lives, worker or not.
    stdout.lock()?;
    let stderr = state::private_file(&run.stderr_path)?;
    let session = match &run.resumed_session_id {
        Some(id) => Session::Resume(id),
        None => Session::New(session_id),
    };
    let mut command = Command::new(&config.claude_bin);
    for name in git::HOOK_VARIABLES {
        command.env_remove(name);
    }
    let child = command
        .args(claude::args(&job.runtime, session, run.max_turns, &run.prompt))
        .current_dir(&job.worktree_path)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr))
        .process_group(0)
        .spawn()
        .map_err(|e| {
            let bin = config.claude_bin.to_string_lossy();
            Error::new(
                "claude_not_started",
                format!("cannot start `{bin}`: {e}; set CLAUDE_BIN to the full path of claude"),
            )
        })?;
    Ok((child, session_lock))
}

pub fn read_output(path: &Path) -> std::result::Result<ClaudeResult, String> {
    match state::read_range(path, 0, MAX_OUTPUT_BYTES) {
        Ok((bytes, size)) if size <= MAX_OUTPUT_BYTES => {
            claude::parse(&String::from_utf8_lossy(&bytes))
        }
        Ok((_, size)) => Err(format!("claude printed {size} bytes, too much to parse")),
        Err(e) => Err(format!("cannot read claude's output: {}", e.message)),
    }
}
