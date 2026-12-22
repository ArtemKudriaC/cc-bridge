//! The job record (`meta.json`) and its state machine. No I/O here.

use std::path::PathBuf;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::claude::{ClaudeResult, Runtime};
use crate::error::{Error, Result};
use crate::process::ProcessIdentity;

pub const SCHEMA_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
#[value(rename_all = "snake_case")]
pub enum Status {
    Starting,
    Running,
    Cancelling,
    Succeeded,
    Failed,
    Cancelled,
    Cleaned,
    ExternalActive,
    ExternalIdle,
    ExternalEnded,
    ExternalUnknown,
}

impl Status {
    /// A run of ours is in progress.
    pub fn is_active(self) -> bool {
        matches!(self, Self::Starting | Self::Running | Self::Cancelling)
    }

    /// Observed from outside; we have never run this session.
    pub fn is_external(self) -> bool {
        matches!(
            self,
            Self::ExternalActive | Self::ExternalIdle | Self::ExternalEnded | Self::ExternalUnknown
        )
    }

    pub fn can_become(self, next: Self) -> bool {
        use Status::*;
        match self {
            Starting => matches!(next, Running | Failed | Cancelling),
            Running => matches!(next, Succeeded | Failed | Cancelling),
            Cancelling => next == Cancelled,
            Succeeded | Failed | Cancelled => matches!(next, Starting | Cleaned),
            ExternalEnded => next.is_external() || matches!(next, Starting | Cleaned),
            ExternalActive | ExternalIdle | ExternalUnknown => {
                next.is_external() || next == Cleaned
            }
            Cleaned => false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ownership {
    /// Started by cc-bridge.
    Managed,
    /// Started elsewhere, handed over to cc-bridge.
    Adopted,
    /// Only watched; it may still belong to another process.
    External,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Headless,
    Cli,
    Desktop,
    Background,
    Unknown,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Run {
    pub run_id: String,
    pub prompt: String,
    pub max_turns: Option<u32>,
    pub idempotency_key: Option<String>,
    /// The session this run continues; `None` for a first run.
    pub resumed_session_id: Option<String>,
    pub started_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
    /// How the run ended; `None` while it is in progress.
    pub outcome: Option<Status>,
    pub worker: Option<ProcessIdentity>,
    /// Claude leads its own process group, so this PID is also the group id.
    pub claude: Option<ProcessIdentity>,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    #[serde(flatten)]
    pub claude_result: ClaudeResult,
    pub diagnostic: Option<String>,
    pub stdout_path: PathBuf,
    pub stderr_path: PathBuf,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Delivery {
    /// Stored, or handed to a run that has not reported back yet.
    Queued,
    /// Claude answered the run that carried it, but with an error.
    Delivered,
    Completed,
    /// The run that carried it ended without any answer from Claude.
    Rejected,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Message {
    pub message_id: String,
    pub idempotency_key: Option<String>,
    pub prompt: String,
    pub created_at: DateTime<Utc>,
    /// The run that carried the message; `None` while it waits for the handoff.
    pub run_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Idempotency {
    pub key: String,
    pub request: Value,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Job {
    pub schema_version: u32,
    pub job_id: String,
    pub ownership: Ownership,
    pub source: Source,
    pub repo_path: PathBuf,
    /// Where Claude runs: our worktree, the repository itself, or an adopted session's directory.
    pub worktree_path: PathBuf,
    pub owns_worktree: bool,
    pub branch_name: Option<String>,
    pub owns_branch: bool,
    /// Where our branch stood when the job was cleaned up. If it moved since, it is not ours.
    #[serde(default)]
    pub branch_tip: Option<String>,
    pub base_commit: Option<String>,
    pub session_id: Option<String>,
    /// Earlier session ids, oldest first, if Claude ever changed the id on resume.
    #[serde(default)]
    pub session_lineage: Vec<String>,
    pub status: Status,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub cleaned_at: Option<DateTime<Utc>>,
    pub active_run_id: Option<String>,
    pub runtime: Runtime,
    pub idempotency: Option<Idempotency>,
    #[serde(default)]
    pub runs: Vec<Run>,
    #[serde(default)]
    pub messages: Vec<Message>,
}

/// How a run's process ended.
#[derive(Debug, Default)]
pub struct Exit {
    pub code: Option<i32>,
    pub signal: Option<i32>,
    /// Set when the run failed for a reason outside Claude, such as a failed start.
    pub problem: Option<String>,
}

impl Job {
    pub fn set_status(&mut self, next: Status) -> Result<()> {
        if self.status == next {
            return Ok(());
        }
        if !self.status.can_become(next) {
            return Err(Error::new(
                "invalid_state",
                format!("job {} is {:?}, it cannot become {next:?}", self.job_id, self.status),
            ));
        }
        self.status = next;
        self.updated_at = Utc::now();
        Ok(())
    }

    pub fn start_run(&mut self, run: Run) -> Result<()> {
        // A job is created in `starting` with no runs yet.
        if !(self.status == Status::Starting && self.runs.is_empty()) {
            if self.status.is_active() {
                return Err(Error::new(
                    "job_busy",
                    format!("job {} already has a run in progress", self.job_id),
                ));
            }
            self.set_status(Status::Starting)?;
        }
        self.active_run_id = Some(run.run_id.clone());
        self.runs.push(run);
        self.updated_at = Utc::now();
        Ok(())
    }

    pub fn run(&self, run_id: &str) -> Option<&Run> {
        self.runs.iter().find(|r| r.run_id == run_id)
    }

    pub fn active_run(&self) -> Option<&Run> {
        self.run(self.active_run_id.as_deref()?)
    }

    pub fn active_run_mut(&mut self) -> Option<&mut Run> {
        let id = self.active_run_id.clone()?;
        self.runs.iter_mut().find(|r| r.run_id == id)
    }

    /// Records the end of a run. Returns false and changes nothing when `run_id` is not the run in
    /// progress, so a late worker can overwrite neither a newer run nor a finished one.
    ///
    /// `output` is what Claude printed, or why it could not be read.
    pub fn finish_run(
        &mut self,
        run_id: &str,
        exit: Exit,
        output: std::result::Result<ClaudeResult, String>,
    ) -> bool {
        if self.active_run_id.as_deref() != Some(run_id) || !self.status.is_active() {
            return false;
        }
        let cancelled = self.status == Status::Cancelling;
        let session_before = self.session_id.clone();
        let Some(run) = self.active_run_mut() else {
            return false;
        };
        let (result, parse_problem) = match output {
            Ok(result) => (result, None),
            Err(problem) => (ClaudeResult::default(), Some(problem)),
        };
        let exit_problem = match (exit.code, exit.signal) {
            (_, Some(signal)) => Some(format!("claude was killed by signal {signal}")),
            (Some(code), _) if code != 0 => Some(format!("claude exited with code {code}")),
            _ => None,
        };
        let claude_problem = result.is_error.then(|| {
            let subtype = result.subtype.as_deref().unwrap_or("unknown");
            let mut text = format!("claude reported an error ({subtype})");
            if !result.errors.is_empty() {
                text = format!("{text}: {}", result.errors.join("; "));
            }
            text
        });
        // After a failed start there is no output to complain about.
        let parse_problem = parse_problem.filter(|_| exit.problem.is_none());
        let problems: Vec<_> = [exit.problem, exit_problem, claude_problem, parse_problem]
            .into_iter()
            .flatten()
            .collect();
        let outcome = match (cancelled, problems.is_empty()) {
            (true, _) => Status::Cancelled,
            (false, true) => Status::Succeeded,
            (false, false) => Status::Failed,
        };
        let session_after = result.session_id.clone();
        run.finished_at = Some(Utc::now());
        run.outcome = Some(outcome);
        run.exit_code = exit.code;
        run.signal = exit.signal;
        run.claude_result = result;
        run.diagnostic = match cancelled {
            true => Some("cancelled on request".into()),
            false => (!problems.is_empty()).then(|| problems.join("; ")),
        };
        self.active_run_id = None;
        self.status = outcome;
        self.updated_at = Utc::now();
        if session_after.is_some() && session_after != session_before {
            self.session_lineage.extend(session_before);
            self.session_id = session_after;
        }
        true
    }

    pub fn delivery(&self, message: &Message) -> Delivery {
        let run = message.run_id.as_deref().and_then(|id| self.run(id));
        match run.map(|r| (r.outcome, r)) {
            None | Some((None, _)) => Delivery::Queued,
            Some((Some(Status::Succeeded), _)) => Delivery::Completed,
            // Claude only prints a session id after it took the prompt.
            Some((_, r)) if r.claude_result.session_id.is_some() => Delivery::Delivered,
            Some(_) => Delivery::Rejected,
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn job() -> Job {
        let now = Utc::now();
        Job {
            schema_version: SCHEMA_VERSION,
            job_id: "j1".into(),
            ownership: Ownership::Managed,
            source: Source::Headless,
            repo_path: "/repo".into(),
            worktree_path: "/wt".into(),
            owns_worktree: true,
            branch_name: Some("cc/j1".into()),
            owns_branch: true,
            branch_tip: None,
            base_commit: None,
            session_id: None,
            session_lineage: vec![],
            status: Status::Starting,
            created_at: now,
            updated_at: now,
            cleaned_at: None,
            active_run_id: None,
            runtime: Runtime::default(),
            idempotency: None,
            runs: vec![],
            messages: vec![],
        }
    }

    pub fn run(id: &str) -> Run {
        Run {
            run_id: id.into(),
            prompt: "p".into(),
            max_turns: None,
            idempotency_key: None,
            resumed_session_id: None,
            started_at: Utc::now(),
            finished_at: None,
            outcome: None,
            worker: None,
            claude: None,
            exit_code: None,
            signal: None,
            claude_result: ClaudeResult::default(),
            diagnostic: None,
            stdout_path: "/o".into(),
            stderr_path: "/e".into(),
        }
    }

    fn ok(session: &str) -> std::result::Result<ClaudeResult, String> {
        Ok(ClaudeResult { session_id: Some(session.into()), ..Default::default() })
    }

    fn exit(code: i32) -> Exit {
        Exit { code: Some(code), ..Default::default() }
    }

    fn running() -> Job {
        let mut j = job();
        j.start_run(run("r1")).unwrap();
        j.set_status(Status::Running).unwrap();
        j
    }

    #[test]
    fn allowed_and_forbidden_transitions() {
        use Status::*;
        for (from, to) in [
            (Starting, Running),
            (Starting, Failed),
            (Running, Succeeded),
            (Running, Failed),
            (Running, Cancelling),
            (Cancelling, Cancelled),
            (Succeeded, Starting),
            (Failed, Starting),
            (Cancelled, Starting),
            (Succeeded, Cleaned),
            (ExternalActive, ExternalEnded),
            (ExternalEnded, Starting),
        ] {
            assert!(from.can_become(to), "{from:?} -> {to:?}");
        }
        for (from, to) in [
            (Running, Cleaned),
            (Running, Starting),
            (Cancelling, Succeeded),
            (Cancelling, Failed),
            (Cancelled, Succeeded),
            (Cleaned, Starting),
            (ExternalActive, Starting),
            (ExternalIdle, Starting),
            (ExternalUnknown, Starting),
            (Succeeded, Running),
        ] {
            assert!(!from.can_become(to), "{from:?} -> {to:?}");
        }
    }

    #[test]
    fn success_then_resume_keeps_history() {
        let mut j = running();
        assert!(j.finish_run("r1", exit(0), ok("s1")));
        assert_eq!((j.status, j.session_id.as_deref()), (Status::Succeeded, Some("s1")));
        j.start_run(run("r2")).unwrap();
        assert_eq!(j.status, Status::Starting);
        assert_eq!(j.start_run(run("r3")).unwrap_err().code, "job_busy");
        assert_eq!(j.runs.len(), 2);
        assert_eq!(j.runs[0].outcome, Some(Status::Succeeded));
    }

    #[test]
    fn a_stale_worker_changes_nothing() {
        let mut j = running();
        j.finish_run("r1", exit(0), ok("s1"));
        j.start_run(run("r2")).unwrap();
        assert!(!j.finish_run("r1", exit(1), ok("other")));
        assert_eq!((j.status, j.session_id.as_deref()), (Status::Starting, Some("s1")));
        assert_eq!(j.runs[0].exit_code, Some(0));
    }

    #[test]
    fn a_late_success_cannot_replace_cancelled() {
        let mut j = running();
        j.set_status(Status::Cancelling).unwrap();
        assert!(j.finish_run("r1", exit(0), ok("s1")));
        assert_eq!(j.status, Status::Cancelled);
        assert!(!j.finish_run("r1", exit(0), ok("s1")));
        assert_eq!(j.status, Status::Cancelled);
    }

    #[test]
    fn every_kind_of_failure_is_explained() {
        let cases = [
            (exit(3), ok("s"), "code 3"),
            (exit(0), Err("not valid JSON".into()), "not valid JSON"),
            (Exit { signal: Some(9), ..Default::default() }, Err("nothing".into()), "signal 9"),
            (
                Exit { problem: Some("cannot start".into()), ..Default::default() },
                Err("nothing".into()),
                "cannot start",
            ),
        ];
        for (exit, output, expected) in cases {
            let mut j = running();
            j.finish_run("r1", exit, output);
            assert_eq!(j.status, Status::Failed);
            assert!(j.runs[0].diagnostic.as_ref().unwrap().contains(expected));
        }
    }

    #[test]
    fn a_changed_session_id_is_visible() {
        let mut j = running();
        j.finish_run("r1", exit(0), ok("s1"));
        j.start_run(run("r2")).unwrap();
        j.set_status(Status::Running).unwrap();
        j.finish_run("r2", exit(0), ok("s2"));
        assert_eq!(j.session_id.as_deref(), Some("s2"));
        assert_eq!(j.session_lineage, ["s1"]);
    }

    #[test]
    fn a_message_is_never_called_delivered_without_an_answer() {
        let mut j = running();
        let mut m = Message {
            message_id: "m".into(),
            idempotency_key: None,
            prompt: "p".into(),
            created_at: Utc::now(),
            run_id: None,
        };
        assert_eq!(j.delivery(&m), Delivery::Queued);
        m.run_id = Some("r1".into());
        assert_eq!(j.delivery(&m), Delivery::Queued);
        j.finish_run("r1", exit(1), Err("nothing".into()));
        assert_eq!(j.delivery(&m), Delivery::Rejected);
        j.runs[0].claude_result.session_id = Some("s".into());
        assert_eq!(j.delivery(&m), Delivery::Delivered);
        j.runs[0].outcome = Some(Status::Succeeded);
        assert_eq!(j.delivery(&m), Delivery::Completed);
    }

    #[test]
    fn the_record_survives_a_round_trip() {
        let mut j = running();
        j.finish_run("r1", exit(0), ok("s1"));
        let text = serde_json::to_string(&j).unwrap();
        let back: Job = serde_json::from_str(&text).unwrap();
        assert_eq!(serde_json::to_string(&back).unwrap(), text);
        assert!(text.contains(r#""session_id":"s1""#));
    }
}
