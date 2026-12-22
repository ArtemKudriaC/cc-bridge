//! Claude Code sessions that cc-bridge did not start. Strictly read-only.
//!
//! Two sources: `claude agents --json --all`, the documented list of sessions with a live process,
//! and the transcripts under `~/.claude/projects`. The transcript format is internal to Claude
//! Code, so every field read from it is optional and never decides that a session is safe to take.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::claude::truncate;
use crate::config::Config;
use crate::error::{Error, Result};
use crate::jobs::{Source, Status};
use crate::process;
use crate::state;

/// A transcript written this recently may belong to a process that the list does not show.
const QUIET: Duration = Duration::from_secs(30);

/// One entry of `claude agents --json`.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Live {
    pub id: Option<String>,
    pub session_id: Option<String>,
    pub cwd: Option<PathBuf>,
    pub kind: Option<String>,
    pub name: Option<String>,
    pub pid: Option<i64>,
    pub status: Option<String>,
    pub state: Option<String>,
    pub waiting_for: Option<String>,
}

impl Live {
    fn observed(&self) -> Option<Status> {
        match (self.pid, self.status.as_deref(), self.state.as_deref()) {
            (Some(_), Some("busy" | "waiting"), _) => Some(Status::ExternalActive),
            (Some(_), Some("idle"), _) => Some(Status::ExternalIdle),
            (Some(_), _, _) => Some(Status::ExternalUnknown),
            // The supervisor restarts these by itself.
            (None, _, Some("working" | "blocked")) => Some(Status::ExternalActive),
            (None, _, Some("done" | "failed" | "stopped")) => None,
            // A state or format this version does not know.
            (None, _, _) => Some(Status::ExternalUnknown),
        }
    }

    pub fn is_live(&self) -> bool {
        self.observed().is_some()
    }
}

/// What the running system says about sessions, taken once per request.
pub struct Snapshot {
    pub sessions: Vec<Live>,
    /// Why absence from `sessions` does not prove that a session has ended.
    pub blind: Option<String>,
}

impl Snapshot {
    pub fn take(config: &Config) -> Self {
        let mut command = Command::new(&config.claude_bin);
        command.args(["agents", "--json", "--all"]);
        let listed = process::run(&mut command, Duration::from_secs(20)).and_then(|out| {
            if !out.success {
                let why = truncate(out.stderr.trim(), 300).0;
                return Err(Error::new("claude_failed", why));
            }
            Ok(serde_json::from_str::<Vec<Live>>(out.stdout.trim())?)
        });
        match listed {
            Err(e) => Self {
                sessions: vec![],
                blind: Some(format!("`claude agents --json` did not work: {e}")),
            },
            Ok(sessions) => Self {
                sessions,
                blind: (!config.assume_visible && !process::others_visible()).then(|| {
                    "cc-bridge runs in a sandbox that hides other processes, so live sessions \
                     cannot be told from ended ones"
                        .into()
                }),
            },
        }
    }

    pub fn find(&self, session_id: &str) -> Option<&Live> {
        let matches = |s: &&Live| s.session_id.as_deref() == Some(session_id);
        let mut found = self.sessions.iter().filter(matches);
        let first = found.next();
        // The same conversation can be listed twice, once finished and once live.
        found.find(|s| s.is_live()).or(first)
    }
}

/// What a transcript says about its session.
#[derive(Clone, Debug, Default)]
pub struct Transcript {
    pub cwd: Option<PathBuf>,
    pub branch: Option<String>,
    pub entrypoint: Option<String>,
    pub title: Option<String>,
    pub last_activity: Option<DateTime<Utc>>,
    pub last_prompt: Option<String>,
    pub last_text: Option<String>,
    pub last_tool: Option<String>,
}

fn text_of(content: &Value) -> Option<String> {
    let text = match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => {
            let texts = blocks.iter().filter(|b| b["type"] == "text");
            texts.filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n")
        }
        _ => return None,
    };
    (!text.trim().is_empty()).then(|| truncate(text.trim(), 4000).0)
}

impl Transcript {
    /// Reads only the start and the end of the file; transcripts can be very large.
    pub fn read(path: &Path) -> Result<Self> {
        const HEAD: u64 = 64 * 1024;
        const TAIL: u64 = 256 * 1024;
        let (head, size) = state::read_range(path, 0, HEAD)?;
        let tail_start = size.saturating_sub(TAIL).max(head.len() as u64);
        let (tail, _) = state::read_range(path, tail_start, TAIL)?;
        let mut t = Self::default();
        let folder = path.parent().and_then(Path::file_name).unwrap_or_default();
        // Cut lines at the seam are not valid JSON and drop out.
        for bytes in [head, tail] {
            for line in String::from_utf8_lossy(&bytes).lines() {
                if let Ok(entry) = serde_json::from_str::<Value>(line) {
                    t.add(&entry, &folder.to_string_lossy());
                }
            }
        }
        t.last_activity = fs::metadata(path)?.modified().ok().map(Into::into);
        Ok(t)
    }

    fn add(&mut self, entry: &Value, folder: &str) {
        let string = |key: &str| entry[key].as_str().map(str::to_owned);
        if let Some(cwd) = string("cwd") {
            // The session was launched where the folder name says; later entries follow `cd`.
            if self.cwd.is_none() || folder_name(Path::new(&cwd)) == folder {
                self.cwd = Some(cwd.into());
            }
        }
        self.branch = string("gitBranch").or(self.branch.take());
        self.entrypoint = self.entrypoint.take().or(string("entrypoint"));
        if entry["isSidechain"] == true || entry["isMeta"] == true {
            return;
        }
        let content = &entry["message"]["content"];
        match entry["type"].as_str() {
            Some("custom-title") => self.title = string("customTitle"),
            Some("ai-title") if self.title.is_none() => self.title = string("aiTitle"),
            Some("user") => {
                if let Some(text) = text_of(content) {
                    self.last_prompt = Some(text);
                }
            }
            Some("assistant") => {
                if let Some(text) = text_of(content) {
                    self.last_text = Some(text);
                    self.last_tool = None;
                }
                let mut blocks = content.as_array().into_iter().flatten();
                if let Some(tool) = blocks.rfind(|b| b["type"] == "tool_use") {
                    self.last_tool = tool["name"].as_str().map(str::to_owned);
                }
            }
            _ => {}
        }
    }

    pub fn source(&self) -> Source {
        match self.entrypoint.as_deref() {
            Some("cli") => Source::Cli,
            Some("claude-desktop") => Source::Desktop,
            Some(e) if e.starts_with("sdk") => Source::Headless,
            _ => Source::Unknown,
        }
    }
}

/// Claude Code names a project folder after its path, with other characters replaced by dashes.
fn folder_name(path: &Path) -> String {
    let dash = |c: char| if c.is_ascii_alphanumeric() { c } else { '-' };
    path.to_string_lossy().chars().map(dash).collect()
}

/// All transcripts, newest first. With `under`, only folders that may belong to that path.
pub fn transcripts(config: &Config, under: Option<&Path>) -> Vec<(String, PathBuf, SystemTime)> {
    // Long folder names are cut and hashed, so only a safe prefix is compared.
    let prefix = under.map(|p| folder_name(p).chars().take(150).collect::<String>());
    let folders = fs::read_dir(config.claude_dir.join("projects"));
    let mut found = vec![];
    for folder in folders.into_iter().flatten().flatten() {
        let name = folder.file_name();
        if prefix.as_ref().is_some_and(|p| !name.to_string_lossy().starts_with(p)) {
            continue;
        }
        for file in fs::read_dir(folder.path()).into_iter().flatten().flatten() {
            let path = file.path();
            let id = path.file_stem().and_then(|s| s.to_str()).unwrap_or_default();
            if path.extension().is_some_and(|e| e == "jsonl")
                && state::check_id("session_id", id).is_ok()
                && let Ok(modified) = file.metadata().and_then(|m| m.modified())
            {
                found.push((id.to_owned(), path.clone(), modified));
            }
        }
    }
    found.sort_by_key(|(_, _, modified)| std::cmp::Reverse(*modified));
    found
}

pub fn find_transcript(config: &Config, session_id: &str) -> Result<Option<PathBuf>> {
    state::check_id("session_id", session_id)?;
    let folders = fs::read_dir(config.claude_dir.join("projects"));
    let mut found: Vec<PathBuf> = folders
        .into_iter()
        .flatten()
        .flatten()
        .map(|folder| folder.path().join(format!("{session_id}.jsonl")))
        .filter(|path| path.is_file())
        .collect();
    match found.len() {
        0 | 1 => Ok(found.pop()),
        n => Err(Error::new(
            "ambiguous_session",
            format!("{n} projects hold a transcript of session {session_id}"),
        )),
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Observation {
    pub session_id: String,
    pub title: Option<String>,
    pub working_directory: Option<PathBuf>,
    pub branch: Option<String>,
    pub source: Source,
    pub observed_status: Status,
    pub reason: String,
    pub waiting_for: Option<String>,
    pub last_activity: Option<DateTime<Utc>>,
    #[serde(skip)]
    pub transcript: Option<Transcript>,
    #[serde(skip)]
    pub background_id: Option<String>,
}

/// Combines both sources. `ours_until` is when a run of our own last touched the transcript, so
/// that our own writes do not look like a stranger's.
pub fn observe(
    config: &Config,
    snapshot: &Snapshot,
    session_id: &str,
    ours_until: Option<DateTime<Utc>>,
) -> Result<Observation> {
    let live = snapshot.find(session_id);
    let transcript = match find_transcript(config, session_id)? {
        Some(path) => Some(Transcript::read(&path)?),
        None => None,
    };
    if live.is_none() && transcript.is_none() {
        return Err(Error::new(
            "session_not_found",
            format!(
                "no Claude Code session {session_id} on this machine; cloud sessions are not listed locally"
            ),
        ));
    }
    Ok(combine(snapshot, session_id, live, transcript, ours_until))
}

pub fn combine(
    snapshot: &Snapshot,
    session_id: &str,
    live: Option<&Live>,
    transcript: Option<Transcript>,
    ours_until: Option<DateTime<Utc>>,
) -> Observation {
    let t = transcript.clone().unwrap_or_default();
    let recent = t.last_activity.is_some_and(|at| {
        let ours = ours_until.is_some_and(|until| at <= until + Duration::from_secs(5));
        !ours && at + QUIET > Utc::now()
    });
    // A running session that hides its id could be this one.
    let anonymous = snapshot.sessions.iter().any(|s| {
        s.session_id.is_none()
            && s.is_live()
            && (s.cwd.is_none() || t.cwd.is_none() || s.cwd == t.cwd)
    });
    let (observed_status, reason) = match (live.and_then(Live::observed), &snapshot.blind) {
        (Some(status), _) => {
            let reason = match status {
                Status::ExternalActive => "Claude Code lists it as working or waiting",
                Status::ExternalIdle => "its process is still open, between turns",
                _ => "Claude Code lists it without a status that cc-bridge knows",
            };
            (status, reason.to_owned())
        }
        (None, Some(blind)) => (Status::ExternalUnknown, blind.clone()),
        (None, None) if anonymous => {
            let reason = "a session without an id runs in the same directory";
            (Status::ExternalUnknown, reason.to_owned())
        }
        (None, None) if transcript.is_none() => {
            let reason = "there is no saved transcript to continue from";
            (Status::ExternalUnknown, reason.to_owned())
        }
        (None, None) if recent => (
            Status::ExternalUnknown,
            format!(
                "no process is listed, but the transcript changed less than {} s ago",
                QUIET.as_secs()
            ),
        ),
        (None, None) => (Status::ExternalEnded, "no process has it open".to_owned()),
    };
    let background = live.is_some_and(|l| l.kind.as_deref() == Some("background"));
    Observation {
        session_id: session_id.to_owned(),
        title: t.title.clone().or(live.and_then(|l| l.name.clone())).map(|t| redact(&t, 120)),
        working_directory: t.cwd.clone().or(live.and_then(|l| l.cwd.clone())),
        branch: t.branch.clone().filter(|b| !b.is_empty()),
        source: if background { Source::Background } else { t.source() },
        observed_status,
        reason,
        waiting_for: live.and_then(|l| l.waiting_for.clone()),
        last_activity: t.last_activity,
        transcript,
        background_id: live.filter(|_| background).and_then(|l| l.id.clone()),
    }
}

impl Observation {
    pub fn ended(&self) -> bool {
        self.observed_status == Status::ExternalEnded
    }

    /// How a person ends the original session safely. cc-bridge never does this itself.
    pub fn handoff_steps(&self) -> Vec<String> {
        let mut steps = vec!["Let the current turn finish, or stop it there.".to_owned()];
        steps.push(match (self.source, &self.background_id) {
            (Source::Background, Some(id)) => {
                format!("Run `claude stop {id}`; the conversation is kept.")
            }
            (Source::Background, None) => {
                "Stop it from `claude agents`; the conversation is kept.".into()
            }
            (Source::Desktop, _) => {
                "Archive the session in Claude Desktop, or quit the app, so that its process exits."
                    .into()
            }
            (Source::Cli, _) => "Type /exit in the terminal where it is open.".into(),
            _ => "Close the program that has the session open.".into(),
        });
        if self.observed_status == Status::ExternalUnknown {
            steps.push(format!("Its state could not be confirmed: {}.", self.reason));
        }
        steps.push("Then call adopt_session again.".into());
        steps
    }

    pub fn handoff(&self) -> Value {
        json!({
            "code": "handoff_required",
            "observed_status": self.observed_status,
            "reason": self.reason,
            "handoff_steps": self.handoff_steps(),
        })
    }

    pub fn summary(&self) -> Value {
        let t = self.transcript.clone().unwrap_or_default();
        json!({
            "last_prompt": t.last_prompt.map(|s| redact(&s, 300)),
            "last_reply": t.last_text.map(|s| redact(&s, 1000)),
            "last_tool_after_reply": t.last_tool,
        })
    }
}

/// Cuts text for a preview and masks what looks like a credential. A safety net, not a guarantee.
pub fn redact(text: &str, max: usize) -> String {
    const PREFIXES: [&str; 13] = [
        "sk-",
        "pk_live",
        "sk_live",
        "ghp_",
        "gho_",
        "ghs_",
        "github_pat_",
        "glpat-",
        "xox",
        "AKIA",
        "eyJ",
        "AIza",
        "-----BEGIN",
    ];
    const NAMES: [&str; 6] = ["password", "passwd", "secret", "token", "api_key", "apikey"];
    let mut mask_next = false;
    let words = text.split_whitespace().map(|word| {
        let bare = word.trim_start_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-');
        let lower = word.to_ascii_lowercase();
        let named = NAMES.iter().any(|n| lower.contains(n));
        let value = lower.find(['=', ':']).map(|i| word[i + 1..].trim_matches(['"', '\'', ',']));
        let hidden = mask_next
            || PREFIXES.iter().any(|p| bare.starts_with(p))
            || value.is_some_and(|v| {
                (named && !v.is_empty()) || PREFIXES.iter().any(|p| v.starts_with(p))
            });
        // "password: hunter2" and "Bearer abc" put the value in the next word.
        mask_next = lower == "bearer" || (named && value == Some(""));
        if hidden { "[redacted]" } else { word }
    });
    let joined = words.collect::<Vec<_>>().join(" ");
    match truncate(&joined, max) {
        (cut, true) => cut + "...",
        (all, false) => all,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn live(json: Value) -> Live {
        serde_json::from_value(json).unwrap()
    }

    fn snapshot(blind: Option<&str>) -> Snapshot {
        Snapshot { sessions: vec![], blind: blind.map(Into::into) }
    }

    fn quiet_transcript(age_s: i64) -> Option<Transcript> {
        Some(Transcript {
            last_activity: Some(Utc::now() - chrono::Duration::seconds(age_s)),
            ..Default::default()
        })
    }

    #[test]
    fn listed_sessions_map_to_what_is_known() {
        for (entry, expected) in [
            (json!({"kind":"interactive","pid":5,"status":"busy"}), Status::ExternalActive),
            (json!({"kind":"interactive","pid":5,"status":"waiting"}), Status::ExternalActive),
            (json!({"kind":"interactive","pid":5,"status":"idle"}), Status::ExternalIdle),
            (json!({"kind":"interactive","pid":5}), Status::ExternalUnknown),
            (json!({"kind":"background","state":"blocked"}), Status::ExternalActive),
            (json!({"kind":"background","state":"stopped"}), Status::ExternalEnded),
            (json!({"kind":"background","state":"queued"}), Status::ExternalUnknown),
            (json!({"renamed":"everything"}), Status::ExternalUnknown),
        ] {
            let l = live(entry.clone());
            let o = combine(&snapshot(None), "s", Some(&l), quiet_transcript(3600), None);
            assert_eq!(o.observed_status, expected, "{entry}");
        }
    }

    #[test]
    fn ended_needs_proof() {
        let status = |snap: &Snapshot, t, ours| combine(snap, "s", None, t, ours).observed_status;
        assert_eq!(status(&snapshot(None), quiet_transcript(3600), None), Status::ExternalEnded);
        // An old transcript alone proves nothing when processes are hidden.
        let blind = snapshot(Some("sandbox"));
        assert_eq!(status(&blind, quiet_transcript(99_999), None), Status::ExternalUnknown);
        assert_eq!(status(&snapshot(None), quiet_transcript(1), None), Status::ExternalUnknown);
        assert_eq!(status(&snapshot(None), None, None), Status::ExternalUnknown);
        // Neither does a list whose entries we cannot match.
        let anonymous =
            Snapshot { sessions: vec![live(json!({"id_": "s", "pid": 4}))], blind: None };
        assert_eq!(status(&anonymous, quiet_transcript(3600), None), Status::ExternalUnknown);
        // Unless the recent write was our own.
        let ours = Some(Utc::now());
        assert_eq!(status(&snapshot(None), quiet_transcript(1), ours), Status::ExternalEnded);
    }

    #[test]
    fn a_live_entry_wins_over_a_finished_one() {
        let s = Snapshot {
            sessions: vec![
                live(json!({"sessionId":"s","state":"done"})),
                live(json!({"sessionId":"s","pid":1,"status":"busy"})),
            ],
            blind: None,
        };
        assert!(s.find("s").unwrap().is_live());
        assert!(s.find("other").is_none());
    }

    #[test]
    fn reads_a_transcript_and_survives_garbage() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("-w-repo");
        fs::create_dir(&folder).unwrap();
        let path = folder.join("s.jsonl");
        let lines = [
            r#"{"type":"user","cwd":"/w/repo","gitBranch":"main","entrypoint":"cli","message":{"content":"add a parser"}}"#,
            r#"{"type":"ai-title","aiTitle":"Parser work"}"#,
            "{broken",
            r#"{"type":"assistant","cwd":"/w/repo/sub","message":{"content":[{"type":"text","text":"On it"},{"type":"tool_use","name":"Edit"}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","content":"x"}]}}"#,
            "null",
        ];
        fs::write(&path, lines.join("\n")).unwrap();
        let t = Transcript::read(&path).unwrap();
        assert_eq!(t.cwd.as_deref(), Some(Path::new("/w/repo")));
        assert_eq!(t.title.as_deref(), Some("Parser work"));
        assert_eq!(t.last_prompt.as_deref(), Some("add a parser"));
        assert_eq!(t.last_text.as_deref(), Some("On it"));
        assert_eq!(t.last_tool.as_deref(), Some("Edit"));
        assert_eq!(t.source(), Source::Cli);
    }

    #[test]
    fn credentials_are_masked_in_previews() {
        let text = "use sk-ant-abc and password=hunter2 or token: xyz plus Bearer q1 \
                    \"ghp_1234\" then fix main.rs";
        let out = redact(text, 500);
        for secret in ["sk-ant", "hunter2", "xyz", "q1", "ghp_"] {
            assert!(!out.contains(secret), "{secret} in {out}");
        }
        assert!(out.ends_with("then fix main.rs"));
        assert_eq!(redact("abcdef", 3), "abc...");
    }
}
