//! The Claude Code command line: building arguments and reading the JSON result.

use std::ffi::OsString;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{Result, invalid};

pub const PERMISSION_MODES: [&str; 7] =
    ["acceptEdits", "auto", "default", "manual", "dontAsk", "plan", "bypassPermissions"];
/// Linux limits a single argument to 128 KiB.
pub const MAX_PROMPT_BYTES: usize = 100_000;
const MAX_RESULT_CHARS: usize = 100_000;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Runtime {
    pub permission_mode: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub allowed_tools: Vec<String>,
    #[serde(default)]
    pub disallowed_tools: Vec<String>,
}

impl Default for Runtime {
    fn default() -> Self {
        Self {
            permission_mode: "acceptEdits".into(),
            model: None,
            allowed_tools: vec![],
            disallowed_tools: vec![],
        }
    }
}

impl Runtime {
    pub fn validate(&self) -> Result<()> {
        if !PERMISSION_MODES.contains(&self.permission_mode.as_str()) {
            return Err(invalid(format!(
                "permission_mode must be one of {}",
                PERMISSION_MODES.join(", ")
            )));
        }
        let tools = self.allowed_tools.iter().chain(&self.disallowed_tools);
        for value in tools.chain(&self.model) {
            // A leading dash would be read by claude as another flag.
            if value.trim().is_empty() || value.starts_with('-') || value.contains('\0') {
                return Err(invalid(format!("not a valid tool or model name: {value:?}")));
            }
        }
        Ok(())
    }
}

pub fn validate_prompt(prompt: &str) -> Result<()> {
    if prompt.trim().is_empty() {
        return Err(invalid("prompt must not be empty"));
    }
    if prompt.len() > MAX_PROMPT_BYTES {
        return Err(invalid(format!(
            "prompt is {} bytes, the limit is {MAX_PROMPT_BYTES}; put long material in a file",
            prompt.len()
        )));
    }
    if prompt.contains('\0') {
        return Err(invalid("prompt must not contain NUL"));
    }
    Ok(())
}

pub enum Session<'a> {
    /// We choose the id, so the session is known before Claude reports anything.
    New(&'a str),
    Resume(&'a str),
}

/// The prompt goes last, after `--`, so a prompt that starts with a dash cannot become a flag.
pub fn args(
    runtime: &Runtime,
    session: Session,
    max_turns: Option<u32>,
    prompt: &str,
) -> Vec<OsString> {
    let mut args: Vec<OsString> = match session {
        Session::New(id) => vec!["--session-id".into(), id.into()],
        Session::Resume(id) => vec!["--resume".into(), id.into()],
    };
    args.extend(["-p", "--output-format", "json", "--permission-mode"].map(Into::into));
    args.push(runtime.permission_mode.as_str().into());
    if let Some(n) = max_turns {
        args.extend(["--max-turns".into(), n.to_string().into()]);
    }
    if let Some(model) = &runtime.model {
        args.extend(["--model".into(), model.into()]);
    }
    for (flag, tools) in [
        ("--allowedTools", &runtime.allowed_tools),
        ("--disallowedTools", &runtime.disallowed_tools),
    ] {
        if !tools.is_empty() {
            args.push(flag.into());
            args.extend(tools.iter().map(Into::into));
        }
    }
    args.extend(["--".into(), prompt.into()]);
    args
}

/// The parts of Claude Code's result object an orchestrator needs.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ClaudeResult {
    pub session_id: Option<String>,
    pub subtype: Option<String>,
    pub result: Option<String>,
    pub is_error: bool,
    pub duration_ms: Option<u64>,
    pub num_turns: Option<u64>,
    pub total_cost_usd: Option<f64>,
    /// Names of tools that were refused, which usually explains an unfinished task.
    #[serde(default)]
    pub permission_denials: Vec<String>,
    #[serde(default)]
    pub errors: Vec<String>,
}

/// Reads the result object, tolerating stray lines around it and the array form. The error is a
/// diagnostic for the orchestrator; the raw output stays on disk.
pub fn parse(stdout: &str) -> std::result::Result<ClaudeResult, String> {
    let text = stdout.trim();
    if text.is_empty() {
        return Err("claude printed nothing on stdout".into());
    }
    let is_result = |v: &Value| v["type"] == "result";
    let found = match serde_json::from_str::<Value>(text) {
        Ok(Value::Array(items)) => items.into_iter().rfind(is_result),
        Ok(value) => is_result(&value).then_some(value),
        Err(whole) => {
            let line = text
                .lines()
                .rev()
                .filter_map(|l| serde_json::from_str::<Value>(l.trim()).ok())
                .find(is_result);
            if line.is_none() {
                return Err(format!(
                    "claude did not print valid JSON ({whole}); output starts with: {}",
                    truncate(text, 300).0
                ));
            }
            line
        }
    };
    let value = found.ok_or("claude printed JSON without a result object")?;
    let string = |key: &str| value[key].as_str().map(str::to_owned);
    let strings = |key: &str, field: Option<&str>| -> Vec<String> {
        let items = value[key].as_array().into_iter().flatten();
        items
            .filter_map(|v| field.map_or(v, |f| &v[f]).as_str())
            .take(20)
            .map(|s| truncate(s, 1000).0)
            .collect()
    };
    let subtype = string("subtype");
    let mut permission_denials = strings("permission_denials", Some("tool_name"));
    permission_denials.dedup();
    Ok(ClaudeResult {
        session_id: string("session_id"),
        is_error: value["is_error"]
            .as_bool()
            .unwrap_or_else(|| subtype.as_deref().is_some_and(|s| s.starts_with("error"))),
        subtype,
        // The log keeps the whole text; the record is read often and should stay small.
        result: string("result").map(|r| truncate(&r, MAX_RESULT_CHARS).0),
        duration_ms: value["duration_ms"].as_u64(),
        num_turns: value["num_turns"].as_u64(),
        total_cost_usd: value["total_cost_usd"].as_f64(),
        permission_denials,
        errors: strings("errors", None),
    })
}

/// Cuts to at most `max` characters, never inside one. The flag says whether anything was cut.
pub fn truncate(text: &str, max: usize) -> (String, bool) {
    match text.char_indices().nth(max) {
        Some((end, _)) => (text[..end].to_owned(), true),
        None => (text.to_owned(), false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OK: &str = r#"{"type":"result","subtype":"success","is_error":false,"duration_ms":1200,
        "num_turns":3,"result":"Done","session_id":"abc","total_cost_usd":0.05,
        "permission_denials":[{"tool_name":"Bash"},{"tool_name":"Bash"}],"usage":{}}"#;

    #[test]
    fn parses_a_success() {
        let r = parse(OK).unwrap();
        assert_eq!(r.session_id.as_deref(), Some("abc"));
        assert_eq!(r.result.as_deref(), Some("Done"));
        assert_eq!((r.duration_ms, r.num_turns), (Some(1200), Some(3)));
        assert_eq!(r.total_cost_usd, Some(0.05));
        assert_eq!(r.permission_denials, ["Bash"]);
        assert!(!r.is_error);
    }

    #[test]
    fn parses_an_error_without_a_result_field() {
        let r = parse(
            r#"{"type":"result","subtype":"error_max_turns","session_id":"s","errors":["limit"]}"#,
        )
        .unwrap();
        assert!(r.is_error);
        assert_eq!(r.result, None);
        assert_eq!(r.errors, ["limit"]);
    }

    #[test]
    fn finds_the_result_in_an_array_or_between_other_lines() {
        let array = format!(r#"[{{"type":"system"}},{OK}]"#);
        let one_line = OK.replace('\n', " ");
        let noisy = format!("warning: slow\n{one_line}\nbye");
        for text in [array, noisy] {
            assert_eq!(parse(&text).unwrap().session_id.as_deref(), Some("abc"));
        }
    }

    #[test]
    fn broken_output_gives_a_diagnostic() {
        assert!(parse("  \n").unwrap_err().contains("nothing"));
        assert!(parse("Segmentation fault").unwrap_err().contains("Segmentation fault"));
        assert!(parse(&OK[..80]).unwrap_err().contains("valid JSON"));
        assert!(parse(r#"{"hello":1}"#).unwrap_err().contains("result object"));
        assert!(parse("[]").is_err());
        assert!(parse("null").is_err());
        // Wrong types must not panic.
        assert!(parse(r#"{"type":"result","errors":5,"result":{},"duration_ms":"x"}"#).is_ok());
    }

    #[test]
    fn a_prompt_cannot_become_a_flag() {
        let list = args(
            &Runtime {
                allowed_tools: vec!["Bash(git *)".into(), "Edit".into()],
                ..Runtime::default()
            },
            Session::Resume("sid"),
            Some(4),
            "--dangerously-skip-permissions",
        );
        let list: Vec<_> = list.iter().map(|a| a.to_str().unwrap()).collect();
        assert_eq!(
            list,
            [
                "--resume",
                "sid",
                "-p",
                "--output-format",
                "json",
                "--permission-mode",
                "acceptEdits",
                "--max-turns",
                "4",
                "--allowedTools",
                "Bash(git *)",
                "Edit",
                "--",
                "--dangerously-skip-permissions"
            ]
        );
    }

    #[test]
    fn tool_model_and_mode_values_are_checked() {
        let ok = Runtime::default();
        assert!(ok.validate().is_ok());
        assert_ne!(ok.permission_mode, "bypassPermissions");
        for bad in [
            Runtime { permission_mode: "yolo".into(), ..ok.clone() },
            Runtime { model: Some("--dangerously-skip-permissions".into()), ..ok.clone() },
            Runtime { allowed_tools: vec!["-x".into()], ..ok.clone() },
            Runtime { disallowed_tools: vec![" ".into()], ..ok },
        ] {
            assert_eq!(bad.validate().unwrap_err().code, "invalid_argument");
        }
        assert!(validate_prompt(" ").is_err());
        assert!(validate_prompt(&"x".repeat(MAX_PROMPT_BYTES + 1)).is_err());
    }

    #[test]
    fn truncation_respects_characters() {
        assert_eq!(truncate("привет", 3), ("при".into(), true));
        assert_eq!(truncate("при", 3), ("при".into(), false));
    }
}
