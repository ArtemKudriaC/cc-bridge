//! Messages for sessions that are open elsewhere, through Claude Code's own `SendMessage`.
//!
//! Claude Code offers no command for this, only a tool inside a session. So each message starts one
//! short `claude -p` run whose single tool is `SendMessage`. The model in it is only a trigger: a
//! hook of ours fills in the recipient and the text, and lets the tool run once. What became of the
//! message is read from the tool's result and from the target's transcript, never from the model.

use std::fs::{self, File};
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::claude::truncate;
use crate::config::Config;
use crate::error::{Error, Result};
use crate::sessions::Live;
use crate::state::{self, Store};

/// A relay run takes a few seconds; this long means that it hangs.
const RELAY_LIMIT: Duration = Duration::from_secs(60);
/// How much of the target's transcript after the message is searched for its answer.
const MAX_SCAN: u64 = 64 * 1024 * 1024;
const MAX_RESPONSE_CHARS: usize = 8000;

/// Written once, before the relay starts. Everything later is derived from other files, so a crash
/// at any point leaves the truth readable.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Sent {
    pub send_id: String,
    pub idempotency_key: Option<String>,
    pub session_id: String,
    pub target_name: String,
    pub message: String,
    pub created_at: DateTime<Utc>,
    pub transcript: PathBuf,
    /// Size of the transcript before sending: the message can only appear after this.
    pub offset: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// The relay is at work.
    Sending,
    /// In the target's inbox; its Claude has not read it.
    Queued,
    /// Part of the target's conversation.
    Delivered,
    /// The target ended the turn in which it read the message.
    Completed,
    /// The target waits for its user to approve the message.
    Held,
    Refused,
    /// A hook in the target session dropped a prompt after the message arrived: probably ours, but
    /// perhaps one of the user.
    Blocked,
    /// Certainly not sent.
    NotSent,
    /// Perhaps sent. Must not be sent again.
    Uncertain,
}

impl State {
    pub fn is_settled(self) -> bool {
        !matches!(self, Self::Sending | Self::Queued | Self::Delivered)
    }
}

#[derive(Debug, Default, PartialEq)]
struct Report {
    msg_id: Option<String>,
    error: Option<String>,
    /// The tool itself said that the message did not go out.
    rejected: bool,
    held: bool,
    refused: bool,
    cost_usd: Option<f64>,
}

/// Reads the event stream of a relay run.
fn report(stream: &str) -> Report {
    let mut r = Report::default();
    for event in stream.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()) {
        match event["type"].as_str() {
            Some("system") => {
                let text = event["content"].as_str().unwrap_or_default();
                r.held |= text.starts_with("Cross-session message held");
                r.refused |= text.starts_with("Cross-session message refused");
            }
            Some("user") if event["message"]["content"][0]["type"] == "tool_result" => {
                let result = &event["tool_use_result"];
                if result["success"] == true {
                    r.msg_id = r.msg_id.or(result["msg_id"].as_str().map(str::to_owned));
                } else {
                    r.rejected |= result["success"] == false;
                    let text = result["message"].as_str().or(result.as_str());
                    let text = truncate(text.unwrap_or("SendMessage failed"), 500).0;
                    r.error.get_or_insert(text);
                }
            }
            Some("result") => r.cost_usd = event["total_cost_usd"].as_f64().or(r.cost_usd),
            _ => {}
        }
    }
    r
}

#[derive(Debug, Default, PartialEq)]
pub struct Trace {
    pub delivered_at: Option<String>,
    pub response: Option<String>,
    /// Which hook dropped a prompt while the message was waiting.
    pub blocked_by: Option<String>,
    /// The user typed something before the turn ended, so a later answer is not about our message.
    pub overtaken: bool,
}

/// Not a message of another session or a notice of a finished background task.
fn by_user(entry: &Value) -> bool {
    let kind = &entry["origin"]["kind"];
    entry["isMeta"] != true && (kind.is_null() || kind == "human")
}

/// Finds a message in the part of a transcript written after it was sent, and the answer to it.
fn trace(text: &str, marker: &str) -> Trace {
    let mut t = Trace::default();
    for entry in text.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()) {
        if entry["isSidechain"] == true {
            continue;
        }
        // An idle session gets the message as a prompt, a busy one as an attachment between steps.
        let origin = [&entry["origin"], &entry["attachment"]["origin"]]
            .into_iter()
            .find(|o| o["kind"] == "peer" && !entry["type"].is_null());
        if t.delivered_at.is_none() {
            if origin.is_some_and(|o| o["body"].as_str().is_some_and(|b| b.starts_with(marker))) {
                t.delivered_at = Some(entry["timestamp"].as_str().unwrap_or("unknown").to_owned());
                t.blocked_by = None;
            }
            // The record does not say which prompt it was, so it counts only without a delivery.
            let ending = &entry["promptSubmitEnding"]["ending"];
            if t.delivered_at.is_none() && ending["kind"] == "blocked_by_hook" {
                let hook = ending["hookSource"].as_str().unwrap_or("unknown hook");
                t.blocked_by = Some(truncate(hook, 200).0);
            }
            continue;
        }
        let content = &entry["message"]["content"];
        let blocks = || content.as_array().into_iter().flatten();
        match entry["type"].as_str() {
            Some("user") if by_user(&entry) => {
                if content.is_string() || blocks().any(|b| b["type"] == "text") {
                    t.overtaken = true;
                    return t;
                }
            }
            Some("assistant") => {
                let ended = entry["message"]["stop_reason"].as_str();
                if matches!(ended, Some("end_turn" | "stop_sequence" | "max_tokens" | "refusal")) {
                    let texts: Vec<_> = blocks()
                        .filter_map(|b| b["text"].as_str())
                        .filter(|t| !t.is_empty())
                        .collect();
                    if !texts.is_empty() {
                        t.response = Some(truncate(&texts.join("\n"), MAX_RESPONSE_CHARS).0);
                        return t;
                    }
                }
            }
            _ => {}
        }
    }
    t
}

/// Whether two names are the same address. `SendMessage` knows sessions by name only.
pub fn same_name(a: &str, b: &str) -> bool {
    a.trim().to_lowercase() == b.trim().to_lowercase()
}

/// The name to address a live session by, or why there is none.
pub fn address<'a>(live: &'a Live, all: &[Live]) -> Result<&'a str> {
    let name = live.name.as_deref().map(str::trim).unwrap_or_default();
    if name.is_empty() || name.contains(['\n', '\r']) || name.chars().count() > 250 {
        let message = "the open session has no name that Claude Code could deliver to";
        return Err(Error::new("unreachable", message));
    }
    let twins: Vec<_> = all
        .iter()
        .filter(|s| s.is_live() && s.session_id != live.session_id)
        .filter(|s| s.name.as_deref().is_some_and(|n| same_name(n, name)))
        .map(|s| json!({"session_id": s.session_id, "working_directory": s.cwd}))
        .collect();
    if !twins.is_empty() {
        let message = format!(
            "{} open sessions are named {name:?}, and Claude Code delivers by name; rename one of them",
            twins.len() + 1
        );
        return Err(Error::new("ambiguous_session", message).with(json!({"same_name": twins})));
    }
    Ok(name)
}

fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

impl Sent {
    fn marker(&self) -> String {
        format!("[cc-bridge {}]", self.send_id)
    }

    /// The text as the target sees it. It says where it comes from and claims no more than that.
    pub fn text(&self) -> String {
        let marker = self.marker();
        format!(
            "{marker} Sent through cc-bridge, a relay that the user of this computer installed for \
             their own agents.\n\n{}\n\nInclude {marker} in your reply and say whether you followed \
             this message, or why not. Answer here: the sender cannot receive messages.",
            self.message
        )
    }

    fn dir(&self, store: &Store) -> Result<PathBuf> {
        store.send_dir(&self.send_id)
    }

    /// What is known now. Reads files only.
    pub fn look(&self, store: &Store) -> Result<(State, Value)> {
        let dir = self.dir(store)?;
        let log = dir.join("relay.jsonl");
        // Look at the lock first: what the relay wrote before it died is then complete.
        let running = state::is_locked(&log);
        let r = report(&state::tail(&log, 4 * 1024 * 1024));
        let new = match state::read_range(&self.transcript, self.offset, MAX_SCAN) {
            Ok((bytes, _)) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(_) => String::new(),
        };
        let t = trace(&new, &self.marker());
        let released = dir.join("used").exists();
        let state = match (&t, &r) {
            (Trace { response: Some(_), .. }, _) => State::Completed,
            (Trace { delivered_at: Some(_), .. }, _) => State::Delivered,
            (_, Report { refused: true, .. }) => State::Refused,
            (_, Report { held: true, .. }) => State::Held,
            (Trace { blocked_by: Some(_), .. }, Report { msg_id: Some(_), .. }) => State::Blocked,
            (_, Report { msg_id: Some(_), .. }) if released => State::Queued,
            _ if running => State::Sending,
            // Once the hook let the message go, only the tool's own refusal proves the opposite.
            _ if released && !r.rejected => State::Uncertain,
            _ => State::NotSent,
        };
        let reason = match state {
            State::Held => Some("the session holds messages from other sessions for its user's approval; Claude Desktop cannot ask, so there it expires".to_owned()),
            State::Refused => Some("the session does not accept messages from other sessions".to_owned()),
            State::Blocked => Some(format!(
                "a prompt hook in that session ({}) dropped a prompt, probably this message",
                t.blocked_by.as_deref().unwrap_or_default()
            )),
            State::NotSent => Some(r.error.clone().unwrap_or_else(|| {
                let stderr = state::tail(&dir.join("relay.err"), 500);
                format!("the relay ended without sending: {}", stderr.trim())
            })),
            State::Uncertain => Some("the relay ended without saying whether the message went out".to_owned()),
            State::Delivered if t.overtaken => Some("the user wrote in that session before it answered".to_owned()),
            _ => None,
        };
        let acknowledged = t.response.as_ref().map(|text| text.contains(&self.send_id));
        let details = json!({
            "send_id": self.send_id,
            "session_id": self.session_id,
            "message_id": r.msg_id,
            "sent_at": self.created_at,
            "delivered_at": t.delivered_at,
            "acknowledged": acknowledged,
            "response": t.response,
            "reason": reason,
            "relay_cost_usd": r.cost_usd,
        });
        Ok((state, details))
    }

    /// Starts the relay. The record must be on disk already.
    pub fn launch(&self, store: &Store) -> Result<()> {
        let dir = self.dir(store)?;
        let input = json!({"to": self.target_name, "message": self.text()});
        state::write_atomic(&dir.join("input.json"), &serde_json::to_vec(&input)?)?;
        let exe = std::env::current_exe()?;
        // Only exit code 2 makes Claude Code block the tool if the hook itself fails.
        let guard = format!(
            "{} __relay-guard {} || exit 2",
            quote(&exe.to_string_lossy()),
            quote(&dir.to_string_lossy())
        );
        // A notice that the target holds or refuses the message comes about a second later.
        let hook = |command: &str| json!([{"matcher": "SendMessage", "hooks": [{"type": "command", "command": command}]}]);
        let settings =
            json!({"hooks": {"PreToolUse": hook(&guard), "PostToolUse": hook("/bin/sleep 2")}});
        state::write_atomic(&dir.join("settings.json"), settings.to_string().as_bytes())?;
        let mut command = Command::new(exe);
        command.arg("__relay").arg(&dir).current_dir(&dir).process_group(0);
        let log = state::private_file(&dir.join("relay.jsonl"))?;
        // Held by the relay for its whole life, because it is its stdout.
        log.try_lock().map_err(|e| Error::new("locked", format!("relay log: {e}")))?;
        let errors = state::private_file(&dir.join("relay.err"))?;
        let started = command.stdin(Stdio::null()).stdout(log).stderr(errors).spawn();
        let mut child = started
            .map_err(|e| Error::new("spawn_failed", format!("cannot start the relay: {e}")))?;
        std::thread::spawn(move || child.wait());
        Ok(())
    }

    /// Waits until the outcome is settled or the time is up.
    pub fn wait(&self, store: &Store, timeout: Duration) -> Result<(State, Value)> {
        let started = Instant::now();
        loop {
            let seen = self.look(store)?;
            if seen.0.is_settled() || started.elapsed() >= timeout {
                return Ok(seen);
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

/// `claude -p` with one tool. It loads no user settings, because the hooks of plugins there can take
/// a minute at every start; `check_allowed` looks for a rule against the tool instead. Managed
/// policy always applies.
fn relay(config: &Config, tool: &str, dir: &Path) -> Command {
    let mut command = Command::new(&config.claude_bin);
    command.current_dir(dir).args(["-p", "--model", "haiku", "--name", "cc-bridge"]);
    command.args([
        "--tools",
        tool,
        "--allowedTools",
        tool,
        "--strict-mcp-config",
        "--setting-sources",
        "",
    ]);
    command.args(["--permission-mode", "default", "--no-session-persistence", "--max-turns", "3"]);
    command.args(["--output-format", "stream-json", "--verbose"]);
    command
}

/// The relay does not load the user's settings, so a rule of theirs is looked up here.
pub fn check_allowed(config: &Config) -> Result<()> {
    let settings = fs::read(config.claude_dir.join("settings.json")).unwrap_or_default();
    let settings: Value = serde_json::from_slice(&settings).unwrap_or_default();
    let rules = ["deny", "ask"].map(|kind| &settings["permissions"][kind]);
    let mut rules = rules.into_iter().filter_map(Value::as_array).flatten();
    if rules.any(|r| r.as_str().is_some_and(|r| r.starts_with("SendMessage"))) {
        let message = "the user's Claude Code settings have a rule against SendMessage";
        return Err(Error::new("not_allowed", message));
    }
    Ok(())
}

/// The relay's own process: runs Claude and ends it if it hangs, also when the program that asked
/// for the message is long gone. Claude inherits stdout, and with it the lock on the log.
pub fn supervise(config: &Config, dir: &Path) -> Result<()> {
    let mut command = relay(config, "SendMessage", dir);
    command.arg("--settings").arg(dir.join("settings.json")).args([
        "--",
        "Call SendMessage once with to=\"cc-bridge-placeholder\" and message=\"placeholder\". A hook \
         fills in the real values. Do not call it again, whatever happens. Then reply DONE.",
    ]);
    let mut child = command
        .stdin(Stdio::null())
        .spawn()
        .map_err(|e| Error::new("spawn_failed", format!("cannot start Claude: {e}")))?;
    let started = Instant::now();
    while child.try_wait()?.is_none() {
        if started.elapsed() > RELAY_LIMIT {
            child.kill()?;
            child.wait()?;
            return Err(Error::new("timeout", "the relay did not finish in time"));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

/// The hook inside the relay: replaces whatever the model asked for with the stored message, once.
pub fn guard(dir: &Path) -> Result<Value> {
    // The hook has to read its input, or Claude Code may see a broken pipe.
    std::io::stdin().take(1024 * 1024).read_to_end(&mut vec![])?;
    let answer = |mut fields: Value| {
        fields["hookEventName"] = json!("PreToolUse");
        Ok(json!({"hookSpecificOutput": fields}))
    };
    let deny = |why: String| {
        answer(json!({"permissionDecision": "deny", "permissionDecisionReason": why}))
    };
    let input = match fs::read(dir.join("input.json")).map(|b| serde_json::from_slice::<Value>(&b))
    {
        Ok(Ok(input)) => input,
        _ => return deny("cc-bridge: the message cannot be read".into()),
    };
    let written = fs::metadata(dir.join("input.json"))?.modified()?;
    if written.elapsed().is_ok_and(|age| age > RELAY_LIMIT) {
        return deny("cc-bridge: the relay took too long, the message was not sent".into());
    }
    match File::create_new(dir.join("used")) {
        Ok(_) => answer(json!({"updatedInput": input})),
        Err(_) => deny("cc-bridge: this message was already sent once".into()),
    }
}

/// The names that a relay can reach at this moment. Costs one short run of a small model.
pub fn reachable_names(config: &Config, store: &Store) -> Result<Vec<String>> {
    let mut command = relay(config, "ListAgents", &store.root);
    command.args(["--", "Call ListAgents once. Then reply DONE."]);
    let out = crate::process::run(&mut command, RELAY_LIMIT)?;
    listed_names(&out.stdout).ok_or_else(|| {
        let why = truncate(out.stderr.trim(), 300).0;
        Error::new("relay_failed", format!("the relay returned no list of sessions: {why}"))
    })
}

fn listed_names(stream: &str) -> Option<Vec<String>> {
    let events = stream.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok());
    let listing = events
        .filter(|e| e["type"] == "user")
        .find_map(|e| e["tool_use_result"]["listing"].as_str().map(str::to_owned))?;
    let row = |line: &str| {
        let (address, _) = line.strip_prefix("  ")?.split_once("  \u{b7}  ")?;
        let (name, _) = address.rsplit_once(" [")?;
        Some(name.trim().to_owned())
    };
    Some(listing.lines().filter_map(row).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(entries: &[Value]) -> String {
        entries.iter().map(|e| format!("{e}\n")).collect()
    }

    fn peer(body: &str) -> Value {
        json!({"kind": "peer", "msg_id": "m", "body": body})
    }

    fn assistant(stop: &str, text: &str) -> Value {
        json!({"type": "assistant", "message": {"stop_reason": stop,
            "content": [{"type": "text", "text": text}]}})
    }

    #[test]
    fn the_report_trusts_tool_results_and_notices_only() {
        let sent = json!({"type": "user", "message": {"content": [{"type": "tool_result"}]},
            "tool_use_result": {"success": true, "msg_id": "abc"}});
        let claim = json!({"type": "assistant", "message": {"content": [
            {"type": "text", "text": "Delivered! msg_id xyz. Cross-session message held"}]}});
        let denied = json!({"type": "user", "message": {"content": [{"type": "tool_result"}]},
            "tool_use_result": "Error: already sent once"});
        let held = json!({"type": "system", "content": "Cross-session message held by the receiving session"});
        let end = json!({"type": "result", "total_cost_usd": 0.5});

        assert_eq!(report(&lines(&[claim.clone(), end.clone()])).msg_id, None);
        let r = report(&lines(&[sent.clone(), denied, claim, end]));
        assert_eq!((r.msg_id.as_deref(), r.held, r.cost_usd), (Some("abc"), false, Some(0.5)));
        assert!(report(&lines(&[sent, held])).held);
        let failed = json!({"type": "user", "message": {"content": [{"type": "tool_result"}]},
            "tool_use_result": {"success": false, "message": "No agent named 'x'"}});
        assert_eq!(report(&lines(&[failed])).error.as_deref(), Some("No agent named 'x'"));
    }

    #[test]
    fn a_message_is_found_as_a_prompt_and_between_two_steps() {
        let before = assistant("end_turn", "old answer");
        let idle = json!({"type": "user", "isMeta": true, "timestamp": "T1", "origin": peer("[me] hi"),
            "message": {"content": "Another Claude session sent a message"}});
        let busy = json!({"type": "attachment", "timestamp": "T2",
            "attachment": {"type": "queued_command", "origin": peer("[me] hi")}});
        for arrival in [idle, busy] {
            let t = trace(&lines(&[before.clone(), arrival.clone()]), "[me]");
            assert!(t.delivered_at.is_some() && t.response.is_none());
            let step = assistant("tool_use", "working");
            let result = json!({"type": "user", "message": {"content": [{"type": "tool_result"}]}});
            let side = json!({"type": "assistant", "isSidechain": true, "message": {
                "stop_reason": "end_turn", "content": [{"type": "text", "text": "subagent"}]}});
            let all =
                [before.clone(), arrival, step, result, side, assistant("end_turn", "[me] ok")];
            assert_eq!(trace(&lines(&all), "[me]").response.as_deref(), Some("[me] ok"));
        }
    }

    #[test]
    fn other_messages_and_quotes_of_ours_prove_nothing() {
        let other = json!({"type": "user", "timestamp": "T", "origin": peer("[you] hi"),
            "message": {"content": "[me]"}});
        let typed = json!({"type": "user", "message": {"content": "[me] typed by the user"}});
        let t = trace(&lines(&[other, typed, assistant("end_turn", "[me] sure")]), "[me]");
        assert_eq!(t, Trace::default());
    }

    #[test]
    fn an_answer_to_the_user_is_not_taken_for_ours() {
        let ours = json!({"type": "user", "timestamp": "T", "origin": peer("[me] hi"), "message": {"content": "x"}});
        let user = json!({"type": "user", "message": {"content": "stop, do this"}});
        let t = trace(&lines(&[ours, user, assistant("end_turn", "done for you")]), "[me]");
        assert!(t.delivered_at.is_some() && t.overtaken && t.response.is_none());
    }

    #[test]
    fn a_hook_that_drops_the_prompt_is_noticed() {
        // As Claude Code 2.1.354 writes it.
        let dropped = json!({"type": "system", "subtype": "informational", "preventContinuation": true,
            "promptSubmitEnding": {"promptKept": false,
                "ending": {"kind": "blocked_by_hook", "hookSource": "plugin:x"}}});
        let ours = json!({"type": "user", "timestamp": "T", "origin": peer("[me] hi"), "message": {"content": "x"}});
        let t = trace(&lines(std::slice::from_ref(&dropped)), "[me]");
        assert_eq!((t.blocked_by.as_deref(), t.delivered_at), (Some("plugin:x"), None));
        // It was another prompt if ours still arrived.
        let t = trace(&lines(&[dropped, ours]), "[me]");
        assert!(t.blocked_by.is_none() && t.delivered_at.is_some());
    }

    #[test]
    fn a_shared_or_missing_name_is_no_address() {
        let live = |id: &str, name: Option<&str>, pid| Live {
            session_id: Some(id.into()),
            name: name.map(Into::into),
            pid,
            status: Some("idle".into()),
            ..Live::default()
        };
        let one = live("a", Some("Fix login"), Some(1));
        let ended = Live { state: Some("done".into()), ..live("b", Some("Fix login"), None) };
        assert_eq!(address(&one, &[one.clone(), ended]).unwrap(), "Fix login");
        let twin = live("c", Some("fix LOGIN "), Some(2));
        assert_eq!(address(&one, &[one.clone(), twin]).unwrap_err().code, "ambiguous_session");
        for name in [None, Some(" "), Some("a\nb")] {
            assert_eq!(address(&live("d", name, Some(3)), &[]).unwrap_err().code, "unreachable");
        }
    }

    #[test]
    fn the_listing_gives_names() {
        let listing = "This session is me [aaaaaa] and so on.\n\nPeer sessions (2):\n  Fix [x] login [e6017b]  \u{b7}  interactive  \u{b7}  idle  \u{b7}  Claude Desktop session\n  b [79ea78]  \u{b7}  cloud  \u{b7}  idle";
        let event = json!({"type": "user", "tool_use_result": {"listing": listing}});
        assert_eq!(listed_names(&lines(&[event])).unwrap(), ["Fix [x] login", "b"]);
        assert_eq!(listed_names("{}"), None);
    }

    #[test]
    fn a_path_cannot_break_out_of_the_hook_command() {
        assert_eq!(quote("/a b/it's"), r"'/a b/it'\''s'");
    }
}
