//! Every operation, shared by the MCP tools and the command line.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::Utc;
use nix::sys::signal::Signal;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::claude::{self, Runtime, truncate};
use crate::config::Config;
use crate::error::{Error, Result, invalid};
use crate::jobs::{
    Delivery, Exit, Idempotency, Job, Message, Ownership, Run, SCHEMA_VERSION, Source, Status,
};
use crate::relay::{self, Sent, State};
use crate::sessions::{self, Observation, Snapshot, redact};
use crate::state::{self, Store};
use crate::{git, process, worker};

const MAX_TEXT_CHARS: usize = 200_000;
/// Between two looks at a job while a call waits for it.
const POLL: Duration = Duration::from_millis(200);
const RESULT_CHARS: usize = 8_000;
const CANCEL_GRACE: Duration = Duration::from_secs(3);

fn yes() -> bool {
    true
}
fn head() -> String {
    "HEAD".into()
}
fn default_mode() -> String {
    Runtime::default().permission_mode
}
fn default_chars() -> usize {
    8000
}
/// Below the 60 s after which Codex gives up on a tool call by default.
pub fn default_timeout() -> u64 {
    45
}
fn default_limit() -> usize {
    20
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Dispatch {
    pub repo_path: PathBuf,
    pub prompt: String,
    #[serde(default = "head")]
    pub base_ref: String,
    pub branch_name: Option<String>,
    #[serde(default = "yes")]
    pub use_worktree: bool,
    #[serde(default = "default_mode")]
    pub permission_mode: String,
    pub max_turns: Option<u32>,
    pub model: Option<String>,
    #[serde(default)]
    pub allowed_tools: Vec<String>,
    #[serde(default)]
    pub disallowed_tools: Vec<String>,
    pub idempotency_key: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GetStatus {
    pub job_id: String,
    /// Answer as soon as the run has ended, or after this time.
    #[serde(default)]
    pub wait_seconds: u64,
    #[serde(default)]
    pub include_diff: bool,
    #[serde(default = "default_chars")]
    pub max_diff_chars: usize,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Resume {
    pub job_id: Option<String>,
    pub session_id: Option<String>,
    pub prompt: String,
    pub max_turns: Option<u32>,
    pub idempotency_key: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct List {
    pub status_filter: Option<Status>,
    pub repo_filter: Option<PathBuf>,
    #[serde(default = "default_limit")]
    pub limit: usize,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Cancel {
    pub job_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Cleanup {
    pub job_id: String,
    #[serde(default)]
    pub delete_branch: bool,
    #[serde(default)]
    pub force: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum Stream {
    Stdout,
    Stderr,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Logs {
    pub job_id: String,
    pub run_id: Option<String>,
    pub stream: Stream,
    pub offset: Option<u64>,
    #[serde(default = "default_chars")]
    pub max_chars: usize,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Discover {
    pub repo_path: Option<PathBuf>,
    pub source_filter: Option<Source>,
    #[serde(default)]
    pub include_inactive: bool,
    #[serde(default)]
    pub verify_reachable: bool,
    #[serde(default = "default_limit")]
    pub limit: usize,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionStatus {
    pub session_id: String,
    /// Answer as soon as the latest message is settled, or after this time.
    #[serde(default)]
    pub wait_seconds: u64,
    #[serde(default = "yes")]
    pub include_summary: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Adopt {
    pub session_id: String,
    pub repo_path: PathBuf,
    pub working_directory: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryMode {
    #[default]
    Immediate,
    AfterHandoff,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Send {
    pub session_id: String,
    /// `prompt` was its name before 0.2.
    #[serde(alias = "prompt")]
    pub message: String,
    #[serde(default)]
    pub delivery_mode: DeliveryMode,
    #[serde(default = "default_timeout")]
    pub timeout_seconds: u64,
    pub idempotency_key: Option<String>,
}

pub struct Service {
    config: Config,
    store: Store,
}

/// Drops nulls and empty lists: the reader pays for every token.
fn compact(mut value: Value) -> Value {
    if let Value::Object(map) = &mut value {
        map.retain(|_, v| !(v.is_null() || v.as_array().is_some_and(Vec::is_empty)));
        for v in map.values_mut() {
            *v = compact(v.take());
        }
    }
    value
}

fn check_key(key: Option<&String>) -> Result<()> {
    match key {
        Some(k) if k.trim().is_empty() || k.len() > 200 => {
            Err(invalid("idempotency_key must have 1 to 200 characters"))
        }
        _ => Ok(()),
    }
}

/// How long one call may wait. A client gives up earlier, but its call must not hang for ever.
fn patience(seconds: u64) -> Duration {
    Duration::from_secs(seconds.min(600))
}

fn check_turns(max_turns: Option<u32>) -> Result<()> {
    match max_turns {
        Some(0) => Err(invalid("max_turns must be at least 1")),
        _ => Ok(()),
    }
}

fn conflict(key: &str, job_id: &str) -> Error {
    let message = format!("idempotency_key {key:?} was already used with other parameters");
    Error::new("idempotency_conflict", message).with(json!({"job_id": job_id}))
}

impl Service {
    pub fn new(config: Config) -> Result<Self> {
        let store = Store::open(&config.state_dir)?;
        Ok(Self { config, store })
    }

    // ---- lifecycle ----

    /// Whether anything of the active run is alive: its worker, or Claude without its worker.
    ///
    /// Something Claude left behind may hold its stdout for ever, so without the worker the lock
    /// only counts while Claude itself lives, or while nobody recorded which process Claude is.
    fn is_alive(&self, job: &Job) -> Result<bool> {
        let claude_lives = |r: &Run| {
            state::is_locked(&r.stdout_path) && r.claude.as_ref().is_none_or(|c| c.is_alive())
        };
        Ok(state::is_locked(&self.store.worker_lock(&job.job_id)?)
            || job.active_run().is_some_and(claude_lives))
    }

    /// Loads a job and, if its processes died without a word, records that.
    fn refresh(&self, job_id: &str) -> Result<Job> {
        let job = self.store.load(job_id)?;
        if !job.status.is_active() || self.is_alive(&job)? {
            return Ok(job);
        }
        let _guard = self.store.lock_job(job_id)?;
        let mut job = self.store.load(job_id)?;
        if job.status.is_active() && !self.is_alive(&job)? {
            self.record_crash(&mut job)?;
        }
        Ok(job)
    }

    fn record_crash(&self, job: &mut Job) -> Result<()> {
        let Some(run) = job.active_run().cloned() else {
            return Err(Error::new("corrupt_state", "an active job has no active run"));
        };
        let mut problem =
            "the worker process died before it recorded a result, so the exit code is unknown"
                .to_owned();
        let log = state::tail(&run.stderr_path.with_file_name("worker.log"), 500);
        if !log.is_empty() {
            problem = format!("{problem}; worker log: {log}");
        }
        let exit = Exit { problem: Some(problem), ..Exit::default() };
        job.finish_run(&run.run_id, exit, worker::read_output(&run.stdout_path));
        self.store.save(job)
    }

    /// Adds a run and starts its worker. With `deliver`, the run carries all waiting messages.
    /// The caller holds the index lock and the job lock.
    fn launch(
        &self,
        job: &mut Job,
        prompt: String,
        max_turns: Option<u32>,
        idempotency_key: Option<String>,
        deliver: bool,
    ) -> Result<String> {
        if job.status.is_external() {
            // The recorded state can be older than the check the caller has just made.
            job.set_status(Status::ExternalEnded)?;
        }
        // The previous worker may still be on its last lines after it saved the result.
        let lock_path = self.store.worker_lock(&job.job_id)?;
        let worker_lock = state::lock(&lock_path, Duration::from_secs(3))?;
        let run_id = format!("{:03}-{}", job.runs.len() + 1, state::new_id());
        let dir = self.store.job_dir(&job.job_id)?.join("runs").join(&run_id);
        state::private_dir(&dir)?;
        let run = Run {
            run_id: run_id.clone(),
            prompt,
            max_turns,
            idempotency_key,
            // A session exists from the first run on, and in an adopted job from the start.
            resumed_session_id: job
                .session_id
                .clone()
                .filter(|_| !job.runs.is_empty() || job.ownership != Ownership::Managed),
            started_at: Utc::now(),
            finished_at: None,
            outcome: None,
            worker: None,
            claude: None,
            exit_code: None,
            signal: None,
            claude_result: Default::default(),
            diagnostic: None,
            stdout_path: dir.join("stdout.log"),
            stderr_path: dir.join("stderr.log"),
        };
        job.start_run(run.clone())?;
        for message in job.messages.iter_mut().filter(|m| deliver && m.run_id.is_none()) {
            message.run_id = Some(run_id.clone());
        }
        // Saved before the start: a crash in between must not deliver a message twice.
        self.store.save(job)?;
        match worker::spawn(&self.store, job, &run, worker_lock) {
            Ok(identity) => {
                if let Some(run) = job.active_run_mut() {
                    run.worker = Some(identity);
                }
                self.store.save(job)?;
                Ok(run_id)
            }
            Err(e) => {
                let exit = Exit { problem: Some(e.message.clone()), ..Exit::default() };
                job.finish_run(&run_id, exit, Err(String::new()));
                self.store.save(job)?;
                Err(e)
            }
        }
    }

    fn launched(&self, job: &Job, run_id: &str, replay: bool) -> Value {
        let run = job.run(run_id);
        compact(json!({
            "job_id": job.job_id,
            "run_id": run_id,
            "status": job.status,
            "pid": run.and_then(|r| r.worker.as_ref()).map(|w| w.pid),
            "session_id": job.session_id,
            "worktree_path": job.worktree_path,
            "branch": job.branch_name,
            "base_commit": job.base_commit,
            "idempotent_replay": replay.then_some(true),
        }))
    }

    // ---- managed tasks ----

    pub fn dispatch(&self, req: Dispatch) -> Result<Value> {
        self.check_mode(&req.permission_mode)?;
        claude::validate_prompt(&req.prompt)?;
        check_turns(req.max_turns)?;
        check_key(req.idempotency_key.as_ref())?;
        let runtime = Runtime {
            permission_mode: req.permission_mode,
            model: req.model,
            allowed_tools: req.allowed_tools,
            disallowed_tools: req.disallowed_tools,
        };
        runtime.validate()?;
        if !req.use_worktree && (req.branch_name.is_some() || req.base_ref != "HEAD") {
            return Err(invalid("branch_name and base_ref need use_worktree=true"));
        }
        let repo = git::toplevel(&req.repo_path)?;

        let idempotency = req.idempotency_key.map(|key| Idempotency {
            key,
            request: json!({
                "repo_path": repo, "prompt": req.prompt, "base_ref": req.base_ref,
                "branch_name": req.branch_name, "use_worktree": req.use_worktree,
                "max_turns": req.max_turns, "runtime": runtime,
            }),
        });
        // Taken by everything that starts Claude and by cleanup, so that two equal requests cannot
        // both miss each other and no worktree is removed under a job that is about to start in it.
        let _index = self.store.lock_index()?;
        if let Some(wanted) = &idempotency {
            let same_key = |j: &&Job| j.idempotency.as_ref().is_some_and(|i| i.key == wanted.key);
            if let Some(job) = self.store.all()?.iter().find(same_key) {
                if job.idempotency.as_ref().map(|i| &i.request) != Some(&wanted.request) {
                    return Err(conflict(&wanted.key, &job.job_id));
                }
                let job = self.refresh(&job.job_id)?;
                let first = job.runs.first().map_or("", |r| &r.run_id);
                return Ok(self.launched(&job, first, true));
            }
        }

        let base_commit = git::resolve_commit(&repo, &req.base_ref)?;
        if let Some(name) = &req.branch_name {
            git::check_new_branch(&repo, name)?;
        }
        let job_id = self.store.create_job_dir()?;
        let _guard = self.store.lock_job(&job_id)?;
        let (worktree_path, branch_name) = match req.use_worktree {
            true => {
                let branch = req.branch_name.unwrap_or_else(|| format!("cc/{job_id}"));
                (self.store.worktree_dir(&job_id)?, Some(branch))
            }
            false => (repo.clone(), git::current_branch(&repo)),
        };
        let now = Utc::now();
        let mut job = Job {
            schema_version: SCHEMA_VERSION,
            job_id: job_id.clone(),
            ownership: Ownership::Managed,
            source: Source::Headless,
            repo_path: repo.clone(),
            worktree_path: worktree_path.clone(),
            owns_worktree: req.use_worktree,
            branch_name: branch_name.clone(),
            owns_branch: req.use_worktree,
            branch_tip: None,
            base_commit: Some(base_commit.clone()),
            session_id: Some(state::new_uuid()?),
            session_lineage: vec![],
            status: Status::Starting,
            created_at: now,
            updated_at: now,
            cleaned_at: None,
            active_run_id: None,
            runtime,
            idempotency,
            runs: vec![],
            messages: vec![],
        };
        let started = (|| {
            if let (true, Some(branch)) = (req.use_worktree, &branch_name) {
                git::add_worktree(&repo, &worktree_path, branch, &base_commit)?;
            }
            self.launch(&mut job, req.prompt, req.max_turns, None, false)
        })();
        match started {
            Ok(run_id) => Ok(self.launched(&job, &run_id, false)),
            Err(e) => {
                // Nothing has run yet. The branch is ours only if our worktree is on it; git may
                // have refused because somebody else had just created it.
                if req.use_worktree && worktree_path.is_dir() {
                    let ours = git::current_branch(&worktree_path) == branch_name;
                    let _ = git::remove_worktree(&repo, &worktree_path, true);
                    if let (true, Some(branch)) = (ours, &branch_name) {
                        let _ = git::delete_branch(&repo, branch);
                    }
                }
                let _ = fs::remove_dir_all(self.store.job_dir(&job_id)?);
                Err(e)
            }
        }
    }

    pub fn status(&self, req: GetStatus) -> Result<Value> {
        let (started, wait) = (Instant::now(), patience(req.wait_seconds));
        let mut job = self.refresh(&req.job_id)?;
        while job.status.is_active() && started.elapsed() < wait {
            std::thread::sleep(POLL);
            job = self.refresh(&req.job_id)?;
        }
        let mut observation = None;
        if job.status.is_external() {
            job = self.reobserve(&job.job_id, &mut observation)?;
        }
        let run = job.active_run().or(job.runs.last());
        let run_json = run.map(|r| {
            let end = r.finished_at.unwrap_or_else(Utc::now);
            let result = &r.claude_result;
            let (text, cut) = truncate(result.result.as_deref().unwrap_or(""), RESULT_CHARS);
            let failed = r.outcome == Some(Status::Failed);
            let orphan = r.outcome.is_none()
                && self.store.worker_lock(&job.job_id).is_ok_and(|p| !state::is_locked(&p));
            json!({
                "run_id": r.run_id,
                "elapsed_s": (end - r.started_at).num_seconds(),
                "worker_pid": r.outcome.is_none().then(|| r.worker.as_ref().map(|w| w.pid)),
                "exit_code": r.exit_code,
                "signal": r.signal,
                "error": r.diagnostic,
                "warning": orphan.then_some("the worker died, Claude still runs; cancel_task works"),
                "stderr_tail": failed.then(|| state::tail(&r.stderr_path, 1000)).filter(|s| !s.is_empty()),
                "result": (!text.is_empty()).then_some(text),
                "result_truncated": cut.then_some(true),
                "is_error": r.outcome.map(|_| result.is_error),
                "duration_ms": result.duration_ms,
                "num_turns": result.num_turns,
                "total_cost_usd": result.total_cost_usd,
                "permission_denials": result.permission_denials,
                "stdout_path": r.stdout_path,
                "stderr_path": r.stderr_path,
            })
        });
        let git = match (&job.base_commit, job.status) {
            (Some(base), status) if !status.is_active() && status != Status::Cleaned => {
                let scratch = self.store.job_dir(&job.job_id)?;
                let scratch = scratch.join(format!("diff-{}.index", state::new_id()));
                let max = req.include_diff.then(|| req.max_diff_chars.min(MAX_TEXT_CHARS));
                Some(match git::report(&job.worktree_path, base, max, &scratch) {
                    Ok(report) => json!(report),
                    Err(e) => e.to_json(),
                })
            }
            _ => None,
        };
        let waiting = job.messages.iter().filter(|m| m.run_id.is_none()).count();
        Ok(compact(json!({
            "job_id": job.job_id,
            "status": job.status,
            "active_run_id": job.active_run_id,
            "ownership": job.ownership,
            "session_id": job.session_id,
            "session_lineage": job.session_lineage,
            "worktree_path": job.worktree_path,
            "branch": job.branch_name,
            "base_commit": job.base_commit,
            "runs": job.runs.len(),
            "run": run_json,
            "queued_messages": (waiting > 0).then_some(waiting),
            "observed": observation.map(|o| o.reason),
            "git": git,
        })))
    }

    /// Updates the observed status of a session that is not ours to run.
    fn reobserve(&self, job_id: &str, seen: &mut Option<Observation>) -> Result<Job> {
        let session_id = self.store.load(job_id)?.session_id.unwrap_or_default();
        let snapshot = Snapshot::take(&self.config);
        let observed = sessions::observe(&self.config, &snapshot, &session_id, None);
        let _guard = self.store.lock_job(job_id)?;
        let mut job = self.store.load(job_id)?;
        if let (true, Ok(o)) = (job.status.is_external(), observed) {
            if job.status != o.observed_status {
                job.set_status(o.observed_status)?;
                self.store.save(&job)?;
            }
            *seen = Some(o);
        }
        Ok(job)
    }

    fn job_for_session(&self, session_id: &str) -> Result<Option<Job>> {
        state::check_id("session_id", session_id)?;
        let mut jobs = self.store.all()?;
        jobs.retain(|j| j.session_id.as_deref() == Some(session_id) && j.status != Status::Cleaned);
        match jobs.len() {
            0 | 1 => Ok(jobs.pop()),
            _ => Err(Error::new(
                "ambiguous_session",
                format!("several jobs use session {session_id}, pass a job_id"),
            )),
        }
    }

    pub fn resume(&self, req: Resume) -> Result<Value> {
        claude::validate_prompt(&req.prompt)?;
        check_turns(req.max_turns)?;
        check_key(req.idempotency_key.as_ref())?;
        let _index = self.store.lock_index()?;
        let job_id = match (req.job_id, req.session_id) {
            (Some(job_id), None) => job_id,
            (None, Some(session_id)) => match self.job_for_session(&session_id)? {
                Some(job) => job.job_id,
                None => {
                    let message = format!(
                        "session {session_id} is not under cc-bridge; call adopt_session first"
                    );
                    return Err(Error::new("job_not_found", message));
                }
            },
            _ => return Err(invalid("pass exactly one of job_id and session_id")),
        };
        self.refresh(&job_id)?;
        let _guard = self.store.lock_job(&job_id)?;
        let mut job = self.store.load(&job_id)?;
        if let Some(key) = &req.idempotency_key {
            let known = job.runs.iter().find(|r| r.idempotency_key.as_ref() == Some(key));
            if let Some(run) = known {
                if run.prompt != req.prompt || run.max_turns != req.max_turns {
                    return Err(conflict(key, &job_id));
                }
                return Ok(self.launched(&job, &run.run_id, true));
            }
        }
        self.check_resumable(&job)?;
        let run_id =
            self.launch(&mut job, req.prompt, req.max_turns, req.idempotency_key, false)?;
        Ok(self.launched(&job, &run_id, false))
    }

    fn check_mode(&self, mode: &str) -> Result<()> {
        if self.config.refuse_bypass && mode == "bypassPermissions" {
            let message = "this caller may not start a run with bypassPermissions";
            return Err(Error::new("not_allowed", message));
        }
        Ok(())
    }

    /// Two processes on one session would mix their writes in one transcript, so every doubt
    /// about a session that is not ours from the start blocks the run.
    fn check_resumable(&self, job: &Job) -> Result<()> {
        self.check_mode(&job.runtime.permission_mode)?;
        if job.status.is_active() {
            let message =
                format!("job {} is {:?}; wait or cancel it first", job.job_id, job.status);
            return Err(Error::new("job_busy", message));
        }
        if job.status == Status::Cleaned {
            return Err(Error::new("invalid_state", "the job was cleaned up, dispatch a new one"));
        }
        let no_session = || {
            let message = "Claude never saved a session for this job, dispatch a new one";
            Error::new("no_session", message)
        };
        let session_id = job.session_id.as_ref().ok_or_else(no_session)?;
        if !job.worktree_path.is_dir() {
            let message = format!("{} does not exist any more", job.worktree_path.display());
            return Err(Error::new("directory_missing", message));
        }
        let ours_until = job.runs.last().and_then(|r| r.finished_at);
        let snapshot = Snapshot::take(&self.config);
        let observed = sessions::observe(&self.config, &snapshot, session_id, ours_until);
        let blocked = match (job.ownership, &observed) {
            (Ownership::Managed, Ok(o)) => {
                matches!(o.observed_status, Status::ExternalActive | Status::ExternalIdle)
            }
            (Ownership::Managed, Err(e)) => {
                // We chose the id. Without an answer or a transcript Claude never used it.
                let answered = job.runs.iter().any(|r| r.claude_result.session_id.is_some());
                if e.code == "session_not_found" && !answered {
                    return Err(no_session());
                }
                false
            }
            (Ownership::Adopted, Ok(o)) => !o.ended(),
            (Ownership::External, _) | (Ownership::Adopted, Err(_)) => true,
        };
        if !blocked {
            return Ok(());
        }
        let o = observed?;
        let message = match job.ownership {
            Ownership::External => format!("session {session_id} is not adopted yet"),
            _ => format!("session {session_id} may be open elsewhere: {}", o.reason),
        };
        Err(Error::new("handoff_required", message).with(o.handoff()))
    }

    pub fn list(&self, req: List) -> Result<Value> {
        let repo = req.repo_filter.map(|p| git::toplevel(&p)).transpose()?;
        let mut jobs = vec![];
        for job in self.store.all()? {
            let job = self.refresh(&job.job_id)?;
            if req.status_filter.is_none_or(|s| s == job.status)
                && repo.as_ref().is_none_or(|r| *r == job.repo_path)
            {
                jobs.push(job);
            }
        }
        let total = jobs.len();
        let rows: Vec<_> = jobs
            .iter()
            .take(req.limit.clamp(1, 200))
            .map(|job| {
                let prompt = job.runs.last().map(|r| r.prompt.as_str()).unwrap_or_default();
                compact(json!({
                    "job_id": job.job_id,
                    "session_id": job.session_id,
                    "source": job.source,
                    "ownership": job.ownership,
                    "repo": job.repo_path,
                    "branch": job.branch_name,
                    "status": job.status,
                    "updated_at": job.updated_at,
                    "prompt": redact(prompt, 100),
                }))
            })
            .collect();
        Ok(json!({"jobs": rows, "total": total}))
    }

    pub fn cancel(&self, req: Cancel) -> Result<Value> {
        let job = self.refresh(&req.job_id)?;
        if job.ownership == Ownership::External {
            let message = "cc-bridge does not own this session's process and will not signal it";
            return Err(Error::new("not_owned", message));
        }
        let run_id = {
            let _guard = self.store.lock_job(&req.job_id)?;
            let mut job = self.store.load(&req.job_id)?;
            if !job.status.is_active() {
                let message = format!("job {} is not running, it is {:?}", job.job_id, job.status);
                return Err(Error::new("not_running", message));
            }
            // From here on no result of this run can end in anything but `cancelled`.
            job.set_status(Status::Cancelling)?;
            self.store.save(&job)?;
            job.active_run_id.unwrap_or_default()
        };
        // Settled now: a worker that has not started Claude yet sees `cancelling` and never will.
        // Without its living leader nothing proves that a group is still ours, so it is left alone.
        let job = self.store.load(&req.job_id)?;
        let claude = job.run(&run_id).and_then(|r| r.claude.clone()).filter(|c| c.is_alive());
        let stopped = || -> Result<bool> {
            let job = self.refresh(&req.job_id)?;
            let done = job.run(&run_id).is_none_or(|r| r.outcome.is_some());
            Ok(done && !claude.as_ref().is_some_and(|c| c.group_exists()))
        };
        let wait = |limit: Duration| -> Result<bool> {
            let started = Instant::now();
            while started.elapsed() < limit {
                if stopped()? {
                    return Ok(true);
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            stopped()
        };
        if let Some(c) = &claude {
            c.signal_group(Signal::SIGTERM)?;
        }
        let mut forced = false;
        if !wait(CANCEL_GRACE)? {
            forced = true;
            if let Some(c) = claude.as_ref().filter(|c| c.group_exists()) {
                c.signal_group(Signal::SIGKILL)?;
            }
            if !wait(CANCEL_GRACE)? {
                let message = "the processes did not stop after SIGKILL; check get_task_status";
                return Err(Error::new("cancel_incomplete", message));
            }
        }
        let job = self.store.load(&req.job_id)?;
        Ok(compact(json!({
            "job_id": job.job_id,
            "run_id": run_id,
            "status": job.run(&run_id).and_then(|r| r.outcome),
            "killed": forced.then_some(true),
            "session_id": job.session_id,
            "worktree_path": job.worktree_path,
        })))
    }

    pub fn cleanup(&self, req: Cleanup) -> Result<Value> {
        let _index = self.store.lock_index()?;
        self.refresh(&req.job_id)?;
        let _guard = self.store.lock_job(&req.job_id)?;
        let mut job = self.store.load(&req.job_id)?;
        if job.status.is_active() {
            let message = format!("job {} is {:?}; cancel it first", job.job_id, job.status);
            return Err(Error::new("job_busy", message));
        }
        let branch = job.branch_name.clone().filter(|_| job.owns_branch);
        if req.delete_branch && branch.is_none() {
            let message = "cc-bridge did not create this job's branch and will not delete it";
            return Err(Error::new("not_owned", message));
        }
        let worktree = self.owned_worktree(&job)?;
        let tip = branch.as_ref().and_then(|b| git::branch_tip(&job.repo_path, b));
        if job.status == Status::Cleaned
            && req.delete_branch
            && tip.is_some()
            && tip != job.branch_tip
        {
            let message = "the branch changed after the job was cleaned up, so it is not deleted";
            return Err(Error::new("not_owned", message));
        }
        if let Some(path) = &worktree {
            self.check_unused(&job.job_id, path)?;
        }
        // All checks come before the first deletion.
        if !req.force {
            if let Some(path) = &worktree {
                let changes = git::status(path)?;
                if !changes.is_empty() {
                    let message = "the worktree has uncommitted changes; commit them or pass force";
                    let details = json!({"changes": truncate(&changes, 2000).0});
                    return Err(Error::new("dirty_worktree", message).with(details));
                }
                if git::unreferenced_commits(path)? > 0 {
                    let message =
                        "the worktree has commits that are on no branch; pass force to drop them";
                    return Err(Error::new("unmerged_commits", message));
                }
            }
            if let (true, Some(branch)) = (req.delete_branch, &branch) {
                let lost = git::commits_only_on(&job.repo_path, branch)?;
                if lost > 0 {
                    let message = format!(
                        "{lost} commit(s) exist only on {branch}; merge them, keep the branch, or pass force"
                    );
                    return Err(Error::new("unmerged_commits", message));
                }
            }
        }
        if let Some(path) = &worktree {
            git::remove_worktree(&job.repo_path, path, req.force)?;
        } else if job.owns_worktree && job.status != Status::Cleaned {
            // Removed by hand: git still lists it and would refuse to delete the branch.
            let path = self.store.worktree_dir(&job.job_id)?;
            let _ = git::remove_worktree(&job.repo_path, &path, true);
        }
        if let (true, Some(branch)) = (req.delete_branch, &branch) {
            git::delete_branch(&job.repo_path, branch)?;
            job.owns_branch = false;
        } else if job.status != Status::Cleaned {
            job.branch_tip = tip;
        }
        if job.status != Status::Cleaned {
            job.set_status(Status::Cleaned)?;
            job.cleaned_at = Some(Utc::now());
        }
        self.store.save(&job)?;
        Ok(compact(json!({
            "job_id": job.job_id,
            "status": job.status,
            "removed_worktree": worktree,
            "deleted_branch": branch.clone().filter(|_| req.delete_branch),
            "kept_branch": branch.filter(|_| !req.delete_branch),
        })))
    }

    /// Refuses while anybody else works inside the worktree: another job or an open session.
    fn check_unused(&self, job_id: &str, worktree: &Path) -> Result<()> {
        let in_use = |who: String| {
            let message = format!("{who} is using this worktree; stop it first");
            Err(Error::new("worktree_in_use", message))
        };
        for job in self.store.all()? {
            if job.job_id != job_id && job.worktree_path.starts_with(worktree) {
                let job = self.refresh(&job.job_id)?;
                if job.status.is_active() {
                    return in_use(format!("job {}", job.job_id));
                }
            }
        }
        let snapshot = Snapshot::take(&self.config);
        let inside = |s: &&sessions::Live| {
            s.is_live() && s.cwd.as_ref().is_some_and(|cwd| cwd.starts_with(worktree))
        };
        match snapshot.sessions.iter().find(inside) {
            Some(s) => in_use(format!("session {}", s.session_id.as_deref().unwrap_or("(no id)"))),
            None => Ok(()),
        }
    }

    /// The worktree this job may delete, if it is still there. The path is derived from the job id
    /// again instead of trusted, and a symlink in its place is refused.
    fn owned_worktree(&self, job: &Job) -> Result<Option<PathBuf>> {
        if !job.owns_worktree {
            return Ok(None);
        }
        let expected = self.store.worktree_dir(&job.job_id)?;
        let refuse = |why: &str| {
            let message = format!("will not delete {}: {why}", job.worktree_path.display());
            Err(Error::new("not_owned", message))
        };
        if job.worktree_path != expected {
            return refuse("it is not the directory cc-bridge created for this job");
        }
        match fs::symlink_metadata(&expected) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
            Ok(m) if !m.is_dir() => refuse("it is not a directory any more"),
            Ok(_) if expected.canonicalize()? != expected => refuse("its path leads elsewhere"),
            Ok(_)
                if git::toplevel(&expected)? != expected
                    || git::common_dir(&expected)? != git::common_dir(&job.repo_path)? =>
            {
                refuse("it is not a worktree of the job's repository")
            }
            Ok(_) => Ok(Some(expected)),
        }
    }

    pub fn logs(&self, req: Logs) -> Result<Value> {
        let job = self.refresh(&req.job_id)?;
        let run = match &req.run_id {
            Some(id) => job.run(id),
            None => job.runs.last(),
        };
        let run = run.ok_or_else(|| Error::new("run_not_found", "the job has no such run"))?;
        let path = match req.stream {
            Stream::Stdout => &run.stdout_path,
            Stream::Stderr => &run.stderr_path,
        };
        let size = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        let max = req.max_chars.clamp(1, MAX_TEXT_CHARS);
        // Without an offset the end of the log is the useful part.
        let offset = req.offset.unwrap_or(size.saturating_sub(max as u64)).min(size);
        let (mut bytes, size) = match size {
            0 => (vec![], 0),
            _ => state::read_range(path, offset, max as u64)?,
        };
        // Leave a character that is cut in half for the next call.
        if let Err(e) = std::str::from_utf8(&bytes)
            && e.error_len().is_none()
            && e.valid_up_to() > 0
        {
            bytes.truncate(e.valid_up_to());
        }
        let text = String::from_utf8_lossy(&bytes);
        let next = offset + bytes.len() as u64;
        Ok(json!({
            "run_id": run.run_id, "path": path, "offset": offset, "next_offset": next,
            "size": size, "eof": next >= size, "text": text,
        }))
    }

    // ---- sessions started elsewhere ----

    fn describe(&self, o: &Observation, job: Option<&Job>, snapshot: &Snapshot) -> Value {
        let mut limitations: Vec<&str> = vec![];
        let ours = job.filter(|j| j.ownership != Ownership::External);
        let running = ours.is_some_and(|j| j.status.is_active());
        if running || !o.ended() {
            limitations.push(match running {
                true => "a running task of cc-bridge takes messages after its current run",
                false => "the open session decides itself whether it follows a message",
            });
        }
        if ours.is_none() && !o.ended() {
            limitations.push("must be closed where it is open before adopt_session");
        }
        let mut capabilities = vec!["monitor"];
        let live = snapshot.find(&o.session_id).filter(|s| s.is_live() && !running);
        let address = live.map(|live| relay::address(live, &snapshot.sessions));
        let mut problem = None;
        match &address {
            Some(Ok(_)) => capabilities.push("message"),
            Some(Err(e)) => problem = Some(e.message.clone()),
            None => {}
        }
        let mut found_in = vec![];
        if live.is_some() || running {
            found_in.push("claude_agents");
        }
        if o.transcript.is_some() {
            found_in.push("transcript");
        }
        if ours.is_none() && o.ended() {
            capabilities.push("adopt");
        }
        if ours.is_some()
            && !running
            && (o.ended() || ours.is_some_and(|j| j.ownership == Ownership::Managed))
        {
            capabilities.push("resume");
        }
        let repo = job.map(|j| j.repo_path.clone());
        let repo = repo.or_else(|| git::toplevel(o.working_directory.as_deref()?).ok());
        let mut value = json!(o);
        value["repo_path"] = json!(repo);
        value["managed_by_bridge"] = json!(ours.is_some());
        value["job_id"] = json!(job.map(|j| &j.job_id));
        value["job_status"] = json!(job.map(|j| j.status));
        value["capabilities"] = json!(capabilities);
        value["limitations"] = json!(limitations);
        // Only a relay can prove it; discover_sessions does that on request.
        value["reachable"] = match (&address, &problem) {
            (_, Some(_)) | (None, _) => json!(false),
            _ => json!("not_verified"),
        };
        value["unreachable_because"] = json!(problem);
        value["discovery_source"] = json!(found_in);
        compact(value)
    }

    pub fn discover(&self, req: Discover) -> Result<Value> {
        let repo = req.repo_path.map(|p| git::toplevel(&p)).transpose()?;
        let limit = req.limit.clamp(1, 100);
        let snapshot = Snapshot::take(&self.config);
        let mut jobs = vec![];
        for job in self.store.all()? {
            jobs.push(self.refresh(&job.job_id)?);
        }
        let mut rows = vec![];
        let mut seen: Vec<String> = vec![];
        let mut more = false;

        let mut add = |id: &str, observation: Observation| {
            let mine =
                |j: &&Job| j.session_id.as_deref() == Some(id) && j.status != Status::Cleaned;
            let job = jobs.iter().find(mine);
            let dir = observation.working_directory.as_deref();
            let in_repo = repo.as_ref().is_none_or(|r| {
                job.is_some_and(|j| j.repo_path == *r) || dir.is_some_and(|d| d.starts_with(r))
            });
            if in_repo && req.source_filter.is_none_or(|s| s == observation.source) {
                match rows.len() < limit {
                    true => rows.push(self.describe(&observation, job, &snapshot)),
                    false => more = true,
                }
            }
            !more
        };

        for live in snapshot.sessions.iter().filter(|s| req.include_inactive || s.is_live()) {
            let Some(id) = live.session_id.as_deref().filter(|id| !seen.iter().any(|s| s == id))
            else {
                continue;
            };
            seen.push(id.to_owned());
            // One unreadable transcript must not hide the other sessions.
            if let Ok(observation) = sessions::observe(&self.config, &snapshot, id, None) {
                add(id, observation);
            }
        }
        // Our own worktrees lie outside the repository, so the search by folder below misses them.
        let ours = jobs.iter().filter(|j| req.include_inactive && j.status != Status::Cleaned);
        for (id, job) in ours.filter_map(|j| Some((j.session_id.as_deref()?, j))) {
            let until = job.runs.last().and_then(|r| r.finished_at);
            if !seen.iter().any(|s| s == id)
                && let Ok(observation) = sessions::observe(&self.config, &snapshot, id, until)
            {
                seen.push(id.to_owned());
                add(id, observation);
            }
        }
        if req.include_inactive {
            for (id, path, _) in sessions::transcripts(&self.config, repo.as_deref()) {
                if seen.contains(&id) {
                    continue;
                }
                let Ok(transcript) = sessions::Transcript::read(&path) else {
                    continue;
                };
                let o = sessions::combine(&snapshot, &id, None, Some(transcript), None);
                if !add(&id, o) {
                    break;
                }
            }
        }
        let relay_problem = match req.verify_reachable {
            true => self.verify(&mut rows, &snapshot).err().map(|e| e.message),
            false => None,
        };
        let running: Vec<_> = jobs
            .iter()
            .filter(|j| j.status.is_active() && repo.as_ref().is_none_or(|r| *r == j.repo_path))
            .map(|j| {
                compact(json!({"job_id": j.job_id, "session_id": j.session_id, "status": j.status}))
            })
            .collect();
        let mut value = compact(json!({
            "running_jobs": running,
            "more_available": more.then_some(true),
            "blind_spot": snapshot.blind,
            "relay_problem": relay_problem,
            "not_covered": "cloud sessions, other users and other machines",
        }));
        value["sessions"] = json!(rows);
        Ok(value)
    }

    /// Asks a relay which of the open sessions it can message, and marks the rows.
    fn verify(&self, rows: &mut [Value], snapshot: &Snapshot) -> Result<()> {
        if rows.iter().all(|r| r["reachable"] != "not_verified") {
            return Ok(());
        }
        let names = relay::reachable_names(&self.config, &self.store)?;
        for row in rows.iter_mut().filter(|r| r["reachable"] == "not_verified") {
            let live = row["session_id"].as_str().and_then(|id| snapshot.find(id));
            let Some(name) = live.and_then(|s| s.name.as_deref()) else { continue };
            // The relay may also see sessions of other machines, with the same name.
            let count = names.iter().filter(|n| relay::same_name(n, name)).count();
            row["reachable"] = json!(count == 1);
            if count == 0 {
                row["unreachable_because"] = json!("the relay does not see this session");
                continue;
            }
            if count > 1 {
                row["unreachable_because"] = json!("the relay sees several sessions of this name");
            }
            if let Some(found_in) = row["discovery_source"].as_array_mut() {
                found_in.push(json!("relay"));
            }
        }
        Ok(())
    }

    pub fn session_status(&self, req: SessionStatus) -> Result<Value> {
        state::check_id("session_id", &req.session_id)?;
        if req.wait_seconds > 0
            // A broken record is reported below, next to what is known about the session.
            && let Ok(sent) = self.store.sent_to(&req.session_id)
            && let Some(latest) = sent.first()
        {
            latest.wait(&self.store, patience(req.wait_seconds))?;
        }
        let job = self.job_for_session(&req.session_id)?;
        let job = job.map(|j| self.refresh(&j.job_id)).transpose()?;
        let until = job.as_ref().and_then(|j| j.runs.last()?.finished_at);
        let snapshot = Snapshot::take(&self.config);
        let o = sessions::observe(&self.config, &snapshot, &req.session_id, until)?;
        let mut value = self.describe(&o, job.as_ref(), &snapshot);
        let mut messages = vec![];
        match self.store.sent_to(&req.session_id) {
            Ok(sent) => {
                for sent in sent.iter().take(5) {
                    messages.push(live_receipt(sent.look(&self.store)?));
                }
            }
            Err(e) => value["messages_problem"] = json!(e.message),
        }
        if !messages.is_empty() {
            value["messages"] = json!(messages);
        }
        if req.include_summary {
            value["summary"] = compact(o.summary());
        }
        Ok(value)
    }

    pub fn adopt(&self, req: Adopt) -> Result<Value> {
        state::check_id("session_id", &req.session_id)?;
        let repo = git::toplevel(&req.repo_path)?;
        // One job per session: held until the new record is on disk.
        let _index = self.store.lock_index()?;
        let existing = self.job_for_session(&req.session_id)?;
        if let Some(job) = existing.as_ref().filter(|j| j.ownership != Ownership::External) {
            return Ok(json!({
                "outcome": "already_managed", "job_id": job.job_id, "status": job.status,
                "next_step": "resume_task",
            }));
        }
        let snapshot = Snapshot::take(&self.config);
        let o = sessions::observe(&self.config, &snapshot, &req.session_id, None)?;
        let dir = session_directory(&o, &repo, req.working_directory.as_deref())?;
        if !o.ended() {
            let mut value = o.handoff();
            value["outcome"] = json!("handoff_required");
            value["session_id"] = json!(req.session_id);
            return Ok(value);
        }
        let (mut job, _guard) = match existing {
            Some(job) => {
                let guard = self.store.lock_job(&job.job_id)?;
                (self.store.load(&job.job_id)?, guard)
            }
            None => self.external_job(&o, &repo, &dir)?,
        };
        job.set_status(Status::ExternalEnded)?;
        job.ownership = Ownership::Adopted;
        job.repo_path = repo;
        job.branch_name = git::current_branch(&dir);
        job.base_commit = git::resolve_commit(&dir, "HEAD").ok();
        job.worktree_path = dir;
        self.store.save(&job)?;
        let waiting = job.messages.iter().filter(|m| m.run_id.is_none()).count();
        Ok(compact(json!({
            "outcome": "adopted",
            "job_id": job.job_id,
            "session_id": job.session_id,
            "status": job.status,
            "working_directory": job.worktree_path,
            "branch": job.branch_name,
            "base_commit": job.base_commit,
            "permission_mode": job.runtime.permission_mode,
            "queued_messages": (waiting > 0).then_some(waiting),
            "next_step": match waiting {
                0 => "resume_task",
                _ => "repeat send_to_session to deliver the queued messages, or resume_task",
            },
        })))
    }

    /// A record for a session we only watch. Nothing in it is ours to delete or signal.
    fn external_job(&self, o: &Observation, repo: &Path, dir: &Path) -> Result<(Job, File)> {
        let job_id = self.store.create_job_dir()?;
        let guard = self.store.lock_job(&job_id)?;
        let now = Utc::now();
        let job = Job {
            schema_version: SCHEMA_VERSION,
            job_id,
            ownership: Ownership::External,
            source: o.source,
            repo_path: repo.to_owned(),
            worktree_path: dir.to_owned(),
            owns_worktree: false,
            branch_name: o.branch.clone().filter(|b| !b.starts_with('-')),
            owns_branch: false,
            branch_tip: None,
            base_commit: None,
            session_id: Some(o.session_id.clone()),
            session_lineage: vec![],
            status: o.observed_status,
            created_at: now,
            updated_at: now,
            cleaned_at: None,
            active_run_id: None,
            runtime: Runtime::default(),
            idempotency: None,
            runs: vec![],
            messages: vec![],
        };
        Ok((job, guard))
    }

    pub fn send(&self, req: Send) -> Result<Value> {
        claude::validate_prompt(&req.message)?;
        check_key(req.idempotency_key.as_ref())?;
        if req.session_id.starts_with("session_") || req.session_id.starts_with("cse_") {
            return Ok(json!({
                "status": "unsupported",
                "code": "unsupported_capability",
                "reason": "cc-bridge does not handle cloud sessions; Claude Code documents `claude -p \"<message>\" --cloud <session-id>` for them",
            }));
        }
        state::check_id("session_id", &req.session_id)?;
        // Kept until the message is in the queue, so that a parallel call cannot send it live.
        let _sends = match self.send_live(&req)? {
            Route::Answered(answer) => return Ok(answer),
            Route::Queue(guard) => guard,
        };
        let _index = self.store.lock_index()?;
        let existing = self.job_for_session(&req.session_id)?;
        if let Some(job) = &existing {
            self.refresh(&job.job_id)?;
        }
        let ours = existing.as_ref().is_some_and(|j| j.ownership != Ownership::External);
        let observation = match ours {
            true => None,
            false => {
                let snapshot = Snapshot::take(&self.config);
                Some(sessions::observe(&self.config, &snapshot, &req.session_id, None)?)
            }
        };
        let (mut job, _guard) = match (existing, &observation) {
            (Some(job), _) => {
                let guard = self.store.lock_job(&job.job_id)?;
                (self.store.load(&job.job_id)?, guard)
            }
            (None, Some(o)) if req.delivery_mode == DeliveryMode::AfterHandoff => {
                let dir = o.working_directory.clone().unwrap_or_default();
                let repo = git::toplevel(&dir)?;
                self.external_job(o, &repo, &dir)?
            }
            (None, o) => return Ok(cannot_deliver_now(o.as_ref())),
        };

        let same = |m: &Message| match &req.idempotency_key {
            Some(_) => m.idempotency_key == req.idempotency_key,
            None => m.run_id.is_none() && m.prompt == req.message,
        };
        let known = job.messages.iter().find(|m| same(m)).cloned();
        if let Some(m) = &known {
            if m.prompt != req.message {
                let key = m.idempotency_key.as_deref().unwrap_or_default();
                return Err(conflict(key, &job.job_id));
            }
            if m.run_id.is_some() {
                return Ok(receipt(&job, m, None));
            }
        }
        let can_run = ours && !job.status.is_active();
        if !can_run && req.delivery_mode == DeliveryMode::Immediate {
            return Ok(cannot_deliver_now(observation.as_ref()));
        }
        if can_run {
            self.check_resumable(&job)?;
        }
        let waiting = job.messages.iter().filter(|m| m.run_id.is_none());
        let queued: usize = waiting.map(|m| m.prompt.len() + 2).sum();
        if known.is_none() && queued + req.message.len() > claude::MAX_PROMPT_BYTES {
            let message = "the waiting messages would together be too long for one prompt";
            return Err(Error::new("queue_full", message));
        }
        let message_id = match known {
            Some(m) => m.message_id,
            None => {
                let message = Message {
                    message_id: state::new_id(),
                    idempotency_key: req.idempotency_key,
                    prompt: req.message,
                    created_at: Utc::now(),
                    run_id: None,
                };
                let id = message.message_id.clone();
                job.messages.push(message);
                id
            }
        };
        self.store.save(&job)?;
        if can_run {
            // Older waiting messages go first, in the same run.
            let waiting = job.messages.iter().filter(|m| m.run_id.is_none());
            let prompts: Vec<_> = waiting.map(|m| m.prompt.as_str()).collect();
            let prompt = prompts.join("\n\n");
            self.launch(&mut job, prompt, None, None, true)?;
        }
        let message = job.messages.iter().find(|m| m.message_id == message_id);
        let message = message.ok_or_else(|| Error::new("corrupt_state", "the message is gone"))?;
        Ok(receipt(&job, message, observation.as_ref()))
    }

    /// Delivers to a session that is open elsewhere.
    fn send_live(&self, req: &Send) -> Result<Route> {
        let timeout = patience(req.timeout_seconds);
        let later = req.delivery_mode == DeliveryMode::AfterHandoff;
        let guard = self.store.lock_sends()?;
        let sent = self.store.all_sent()?;
        let known = match &req.idempotency_key {
            Some(key) => sent.iter().find(|s| s.idempotency_key.as_ref() == Some(key)),
            // Without a key, the same text is a repetition for as long as its fate is open.
            None => sent
                .iter()
                .find(|s| s.session_id == req.session_id && s.message == req.message)
                .filter(|s| s.look(&self.store).is_ok_and(|(state, _)| state != State::Completed)),
        };
        if let Some(known) = known {
            if known.session_id != req.session_id || known.message != req.message {
                let key = known.idempotency_key.as_deref().unwrap_or_default();
                let message =
                    format!("idempotency_key {key:?} was already used for another message");
                let details = json!({"send_id": known.send_id});
                return Err(Error::new("idempotency_conflict", message).with(details));
            }
            // Only a message that certainly did not arrive may be tried again.
            let again = match known.look(&self.store)?.0 {
                State::NotSent => true,
                State::Refused => req.idempotency_key.is_none() || later,
                _ => false,
            };
            if !again {
                drop(guard);
                return known
                    .wait(&self.store, timeout)
                    .map(|seen| Route::Answered(live_receipt(seen)));
            }
        }
        let job = self.job_for_session(&req.session_id)?;
        let waiting = |j: &Job| {
            let mut keys = j.messages.iter().map(|m| &m.idempotency_key);
            req.idempotency_key.is_some() && keys.any(|k| *k == req.idempotency_key)
        };
        if later || job.as_ref().is_some_and(waiting) {
            return Ok(Route::Queue(guard));
        }
        if job.is_some_and(|j| self.refresh(&j.job_id).is_ok_and(|j| j.status.is_active())) {
            return Ok(Route::Queue(guard));
        }
        let snapshot = Snapshot::take(&self.config);
        let Some(live) = snapshot.find(&req.session_id).filter(|s| s.is_live()) else {
            return Ok(Route::Queue(guard));
        };
        let target_name = match relay::address(live, &snapshot.sessions) {
            Ok(name) => name.to_owned(),
            Err(e) if e.code == "unreachable" => return Ok(Route::Queue(guard)),
            Err(e) => return Err(e),
        };
        let Some(transcript) = sessions::find_transcript(&self.config, &req.session_id)? else {
            let message = "the session has saved nothing yet, so a delivery could not be confirmed";
            return Err(Error::new("unreachable", message));
        };
        relay::check_allowed(&self.config)?;
        let sent = Sent {
            send_id: state::new_id(),
            idempotency_key: req.idempotency_key.clone(),
            session_id: req.session_id.clone(),
            target_name,
            message: req.message.clone(),
            created_at: Utc::now(),
            offset: fs::metadata(&transcript)?.len(),
            transcript,
        };
        self.store.save_sent(&sent)?;
        sent.launch(&self.store)?;
        drop(guard);
        sent.wait(&self.store, timeout).map(|seen| Route::Answered(live_receipt(seen)))
    }

    // ---- diagnosis ----

    pub fn doctor(&self) -> Result<Value> {
        let version = |program: &std::ffi::OsStr| {
            let mut command = std::process::Command::new(program);
            match process::run(command.arg("--version"), Duration::from_secs(20)) {
                Ok(o) if o.success => json!({"ok": true, "version": o.stdout.trim()}),
                Ok(o) => json!({"ok": false, "problem": truncate(o.stderr.trim(), 300).0}),
                Err(e) => json!({"ok": false, "problem": e.message}),
            }
        };
        let snapshot = Snapshot::take(&self.config);
        let live = snapshot.sessions.iter().filter(|s| s.is_live()).count();
        let mut orphans = vec![];
        for entry in fs::read_dir(self.store.root.join("worktrees"))? {
            let path = entry?.path();
            let id = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            if self.store.load(id).is_err_and(|e| e.code == "job_not_found") {
                orphans.push(path);
            }
        }
        let claude = version(&self.config.claude_bin);
        let git = version("git".as_ref());
        Ok(json!({
            "ok": claude["ok"] == true && git["ok"] == true,
            "cc_bridge": env!("CARGO_PKG_VERSION"),
            "claude_bin": self.config.claude_bin.to_string_lossy(),
            "claude": claude,
            "git": git,
            "state_dir": self.store.root,
            "jobs": self.store.all()?.len(),
            "worktrees_without_a_job": orphans,
            "live_sessions": live,
            "session_detection": snapshot.blind.unwrap_or_else(|| "ok".into()),
        }))
    }
}

/// Where an adopted session keeps running: exactly where it ran before.
fn session_directory(o: &Observation, repo: &Path, wanted: Option<&Path>) -> Result<PathBuf> {
    let incompatible = |why: String| Err(Error::new("incompatible_directory", why));
    let Some(recorded) = &o.working_directory else {
        return incompatible("the session does not say where it ran".into());
    };
    let Ok(dir) = recorded.canonicalize() else {
        return incompatible(format!("the session ran in {}, which is gone", recorded.display()));
    };
    if let Some(wanted) = wanted
        && !wanted.canonicalize().is_ok_and(|w| w == dir)
    {
        return incompatible(format!("the session ran in {}, not there", dir.display()));
    }
    if !git::common_dir(&dir).is_ok_and(|d| git::common_dir(repo).is_ok_and(|r| r == d)) {
        return incompatible(format!(
            "the session ran in {}, which is not part of {}",
            dir.display(),
            repo.display()
        ));
    }
    Ok(dir)
}

enum Route {
    Answered(Value),
    /// The message is a matter for the queue of a job; the lock on sending goes with it.
    Queue(File),
}

/// `status` says only what was observed. `accepted` means that the message is on record and its relay
/// runs, `timed_out` that nothing is known.
fn live_receipt((state, mut details): (State, Value)) -> Value {
    let (status, next_step) = match state {
        State::Sending => (
            "accepted",
            Some(
                "it is being delivered; get_session_status with wait_seconds waits for the answer",
            ),
        ),
        State::Uncertain => (
            "timed_out",
            Some("look at get_session_status later; cc-bridge never sends this message again"),
        ),
        State::NotSent => ("unsupported", Some("nothing was sent; the same call may be repeated")),
        State::Queued | State::Delivered => (
            if state == State::Queued { "queued" } else { "delivered" },
            Some("repeat the same call to wait for the answer; the message is never sent twice"),
        ),
        State::Completed => ("completed", None),
        State::Held => ("held", Some("ask the user to allow the message in that session")),
        State::Refused => ("refused", None),
        State::Blocked => (
            "timed_out",
            Some("look at get_session_status later; if it never arrives, let the user decide"),
        ),
    };
    details["status"] = json!(status);
    details["next_step"] = json!(next_step);
    compact(details)
}

fn cannot_deliver_now(o: Option<&Observation>) -> Value {
    match o {
        Some(o) if o.ended() => json!({
            "status": "rejected",
            "code": "handoff_required",
            "reason": "the session has ended and is not under cc-bridge",
            "handoff_steps": ["Call adopt_session.", "Then call send_to_session or resume_task."],
        }),
        o => json!({
            "status": "unsupported",
            "code": "unsupported_capability",
            "reason": "the session is busy with a task of cc-bridge, or Claude Code lists no name to deliver to",
            "observed_status": o.map(|o| o.observed_status),
            "alternative": "delivery_mode=after_handoff keeps the message until the session is free",
        }),
    }
}

fn receipt(job: &Job, message: &Message, o: Option<&Observation>) -> Value {
    let status = job.delivery(message);
    let next_step = match (status, &message.run_id, job.ownership) {
        (Delivery::Queued, None, Ownership::External) => {
            Some("finish the handoff, call adopt_session, then repeat this call to deliver")
        }
        (Delivery::Queued, None, _) => Some("repeat this call when the current run has ended"),
        (Delivery::Queued, Some(_), _) => Some("poll get_task_status"),
        _ => None,
    };
    compact(json!({
        "message_id": message.message_id,
        "status": status,
        "job_id": job.job_id,
        "run_id": message.run_id,
        "next_step": next_step,
        "handoff": o.filter(|o| !o.ended()).map(Observation::handoff),
    }))
}
