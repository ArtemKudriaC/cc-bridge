//! Command line: the same operations as the MCP tools, printed as JSON.

use std::io::Read;
use std::path::PathBuf;

use clap::{Parser, Subcommand};
use serde_json::Value;

use crate::claude::{MAX_PROMPT_BYTES, PERMISSION_MODES};
use crate::config::Config;
use crate::error::Result;
use crate::jobs::{Source, Status};
use crate::service::{
    Adopt, Cancel, Cleanup, DeliveryMode, Discover, Dispatch, GetStatus, List, Logs, Resume, Send,
    Service, SessionStatus, Stream, default_timeout,
};
use crate::{mcp, relay, worker};

#[derive(Parser)]
#[command(version, about = "Runs headless Claude Code sessions for MCP orchestrators")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the MCP server on stdin and stdout
    Serve,
    #[command(name = "__worker", hide = true)]
    Worker { job_id: String, run_id: String },
    #[command(name = "__relay", hide = true)]
    Relay { dir: PathBuf },
    #[command(name = "__relay-guard", hide = true)]
    RelayGuard { dir: PathBuf },
    /// Start a task in the background
    Dispatch {
        repo_path: PathBuf,
        /// The task, or - to read it from stdin
        prompt: String,
        #[arg(long, default_value = "HEAD")]
        base_ref: String,
        #[arg(long)]
        branch: Option<String>,
        /// Run in the repository itself instead of a new worktree
        #[arg(long)]
        no_worktree: bool,
        #[arg(long, default_value = "acceptEdits", value_parser = PERMISSION_MODES)]
        permission_mode: String,
        #[arg(long)]
        max_turns: Option<u32>,
        #[arg(long)]
        model: Option<String>,
        /// May be repeated
        #[arg(long = "allow", value_name = "TOOL")]
        allowed_tools: Vec<String>,
        /// May be repeated
        #[arg(long = "deny", value_name = "TOOL")]
        disallowed_tools: Vec<String>,
        #[arg(long)]
        idempotency_key: Option<String>,
    },
    /// Show a job, its result and what changed
    Status {
        job_id: String,
        #[arg(long)]
        diff: bool,
        #[arg(long, default_value_t = 8000)]
        max_diff_chars: usize,
        /// Wait up to this many seconds for the run to end
        #[arg(long, default_value_t = 0)]
        wait: u64,
    },
    /// Send a follow-up to a finished job
    Resume {
        /// A job id, or a session id with --session
        id: String,
        /// The follow-up, or - to read it from stdin
        prompt: String,
        #[arg(long)]
        session: bool,
        #[arg(long)]
        max_turns: Option<u32>,
        #[arg(long)]
        idempotency_key: Option<String>,
    },
    /// List jobs
    List {
        #[arg(long)]
        status: Option<Status>,
        #[arg(long)]
        repo: Option<PathBuf>,
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Stop a running job
    Cancel { job_id: String },
    /// Remove a finished job's worktree
    Cleanup {
        job_id: String,
        #[arg(long)]
        delete_branch: bool,
        #[arg(long)]
        force: bool,
    },
    /// Print part of a run's raw output
    Logs {
        job_id: String,
        #[arg(long)]
        run_id: Option<String>,
        #[arg(long, value_enum, default_value = "stdout")]
        stream: Stream,
        #[arg(long)]
        offset: Option<u64>,
        #[arg(long, default_value_t = 8000)]
        max_chars: usize,
    },
    /// Find Claude Code sessions on this machine
    Discover {
        #[arg(long)]
        repo: Option<PathBuf>,
        #[arg(long)]
        source: Option<Source>,
        /// Include saved sessions without a live process
        #[arg(long)]
        all: bool,
        /// Ask a relay which sessions it can message; costs one small model call
        #[arg(long)]
        verify: bool,
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Look at one session without touching it
    Session {
        session_id: String,
        /// Wait up to this many seconds for the answer to the latest message
        #[arg(long, default_value_t = 0)]
        wait: u64,
    },
    /// Take over a session that was started elsewhere
    Adopt {
        session_id: String,
        repo_path: PathBuf,
        #[arg(long)]
        working_directory: Option<PathBuf>,
    },
    /// Send a message to an open or finished session, or queue it
    Send {
        session_id: String,
        /// The message, or - to read it from stdin
        message: String,
        /// Keep the message until the session is free
        #[arg(long)]
        after_handoff: bool,
        /// How long to wait for the answer, in seconds; 0 returns once the message is accepted
        #[arg(long, default_value_t = default_timeout())]
        timeout: u64,
        #[arg(long)]
        idempotency_key: Option<String>,
    },
    /// Check the installation
    Doctor,
}

/// `-` takes the text from stdin, so that no shell ever interprets it.
fn text(argument: String) -> Result<String> {
    if argument != "-" {
        return Ok(argument);
    }
    let mut text = String::new();
    // One byte more than allowed, so that a longer text is refused and not cut.
    std::io::stdin().take(MAX_PROMPT_BYTES as u64 + 1).read_to_string(&mut text)?;
    // Trimmed first, a cut text could look like one that just fits.
    if text.len() <= MAX_PROMPT_BYTES {
        text.truncate(text.trim_end().len());
    }
    Ok(text)
}

/// Runs the command. `None` means there is nothing to print.
pub fn run() -> Result<Option<Value>> {
    let command = Cli::parse().command;
    if let Command::RelayGuard { dir } = &command {
        // Claude Code reads the answer from stdout, on one line.
        println!("{}", relay::guard(dir)?);
        return Ok(None);
    }
    let config = Config::from_env()?;
    if let Command::Worker { job_id, run_id } = &command {
        return worker::run(&config, job_id, run_id).map(|()| None);
    }
    if let Command::Relay { dir } = &command {
        return relay::supervise(&config, dir).map(|()| None);
    }
    let service = Service::new(config)?;
    let value = match command {
        Command::Worker { .. } | Command::Relay { .. } | Command::RelayGuard { .. } => {
            return Ok(None);
        }
        Command::Serve => return mcp::serve(service).map(|()| None),
        Command::Dispatch {
            repo_path,
            prompt,
            base_ref,
            branch,
            no_worktree,
            permission_mode,
            max_turns,
            model,
            allowed_tools,
            disallowed_tools,
            idempotency_key,
        } => service.dispatch(Dispatch {
            repo_path,
            prompt: text(prompt)?,
            base_ref,
            branch_name: branch,
            use_worktree: !no_worktree,
            permission_mode,
            max_turns,
            model,
            allowed_tools,
            disallowed_tools,
            idempotency_key,
        }),
        Command::Status { job_id, diff, max_diff_chars, wait } => {
            let wait_seconds = wait;
            service.status(GetStatus { job_id, wait_seconds, include_diff: diff, max_diff_chars })
        }
        Command::Resume { id, prompt, session, max_turns, idempotency_key } => {
            let (job_id, session_id) = if session { (None, Some(id)) } else { (Some(id), None) };
            let prompt = text(prompt)?;
            service.resume(Resume { job_id, session_id, prompt, max_turns, idempotency_key })
        }
        Command::List { status, repo, limit } => {
            service.list(List { status_filter: status, repo_filter: repo, limit })
        }
        Command::Cancel { job_id } => service.cancel(Cancel { job_id }),
        Command::Cleanup { job_id, delete_branch, force } => {
            service.cleanup(Cleanup { job_id, delete_branch, force })
        }
        Command::Logs { job_id, run_id, stream, offset, max_chars } => {
            service.logs(Logs { job_id, run_id, stream, offset, max_chars })
        }
        Command::Discover { repo, source, all, verify, limit } => service.discover(Discover {
            repo_path: repo,
            source_filter: source,
            include_inactive: all,
            verify_reachable: verify,
            limit,
        }),
        Command::Session { session_id, wait } => {
            let wait_seconds = wait;
            service.session_status(SessionStatus {
                session_id,
                wait_seconds,
                include_summary: true,
            })
        }
        Command::Adopt { session_id, repo_path, working_directory } => {
            service.adopt(Adopt { session_id, repo_path, working_directory })
        }
        Command::Send { session_id, message, after_handoff, timeout, idempotency_key } => {
            let delivery_mode = match after_handoff {
                true => DeliveryMode::AfterHandoff,
                false => DeliveryMode::Immediate,
            };
            service.send(Send {
                session_id,
                message: text(message)?,
                delivery_mode,
                timeout_seconds: timeout,
                idempotency_key,
            })
        }
        Command::Doctor => service.doctor(),
    }?;
    Ok(Some(value))
}
