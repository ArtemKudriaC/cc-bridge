# cc-bridge

A small local MCP server that lets an orchestrator (OpenAI Codex, Antigravity or Gemini CLI) run
headless Claude Code sessions in the background, each in its own git worktree, then review the diff and
send follow-ups. It can also find sessions that are open in Claude Desktop or a terminal, and pass them an
instruction while they work.

It only executes. It has no model of its own, no daemon, no network port, no terminal scraping. State is
plain files in `~/.local/state/cc-bridge`.

## Install

Needs Rust 1.89 or newer, git, and [Claude Code](https://code.claude.com/docs) signed in.

```bash
cargo install --locked --git https://github.com/ArtemKudriaC/cc-bridge
```

```bash
cc-bridge doctor
```

## Connect

Use absolute paths: desktop apps do not read your shell's `PATH`. `CLAUDE_BIN` is the path printed by
`command -v claude`.

### OpenAI Codex

`~/.codex/config.toml`, shared by the CLI and the ChatGPT desktop app:

```toml
[mcp_servers.cc-bridge]
command = "/Users/you/.cargo/bin/cc-bridge"
args = ["serve"]

[mcp_servers.cc-bridge.env]
CLAUDE_BIN = "/Users/you/.local/bin/claude"
```

Or: `codex mcp add cc-bridge --env CLAUDE_BIN=/path/to/claude -- /path/to/cc-bridge serve`

`cleanup_task` is marked destructive, so Codex asks before it runs, and `codex exec` refuses it because
nobody can answer. To allow it without asking:

```toml
[mcp_servers.cc-bridge.tools.cleanup_task]
approval_mode = "approve"
```

### Antigravity CLI

Google [replaced Gemini CLI with Antigravity CLI](https://developers.googleblog.com/an-important-update-transitioning-gemini-cli-to-antigravity-cli/)
in 2026. Add the server with:

```bash
agy mcp add --env CLAUDE_BIN=/path/to/claude cc-bridge /path/to/cc-bridge serve
```

### Gemini CLI

If you still use it, `~/.gemini/settings.json`:

```json
{
  "mcpServers": {
    "cc-bridge": {
      "command": "/Users/you/.cargo/bin/cc-bridge",
      "args": ["serve"],
      "env": { "CLAUDE_BIN": "/Users/you/.local/bin/claude" }
    }
  }
}
```

### Instructions for the orchestrator

Copy [templates/ORCHESTRATOR.md](templates/ORCHESTRATOR.md) into the project's `AGENTS.md` (Codex,
Antigravity) or `GEMINI.md` (Gemini CLI). It makes the model plan, delegate and review instead of editing
code itself. For the way from an iPhone, the short way without a
nested Codex run, and measured times see [docs/chief.md](docs/chief.md).

## Tools

| Tool | What it does |
|---|---|
| `dispatch_task` | Creates a worktree and a branch `cc/<job_id>`, starts Claude Code, returns at once |
| `get_task_status` | Status, Claude's report, cost, and everything changed in git since the start |
| `resume_task` | Follow-up in the same session and directory |
| `list_tasks` | Jobs, newest first |
| `cancel_task` | SIGTERM to the job's process group, SIGKILL after 3 s |
| `cleanup_task` | Removes the worktree, optionally the branch |
| `get_task_logs` | Part of a run's raw output |
| `discover_sessions` | Claude Code sessions on this machine, whoever started them |
| `get_session_status` | One session, read-only |
| `adopt_session` | Takes over a session that is closed elsewhere, with its history |
| `send_to_session` | Passes a message to a session, also to one that is open and working, and waits for the answer |

The same operations exist as commands (`cc-bridge --help`) and print JSON.

## Sessions started elsewhere

cc-bridge can watch an open session and send it messages. It takes a session over only after it is closed,
because two processes on one session would mix their writes in one transcript.

| Session | Watch | Adopt | Resume | Message while running | Checked with the real Claude Code 2.1.354 |
|---|---|---|---|---|---|
| Started by cc-bridge | yes | not needed | yes | queued for the next run | full cycle, also through Codex; resume after a cancel |
| Terminal, open | yes | after closing it | after adoption | yes | message idle and busy; adoption refused while open; closed with `/exit`, adopted and resumed with its context |
| Claude Desktop, open | yes | after closing it | after adoption | yes | message idle, busy, to three sessions at once, and from Chief on an iPhone |
| Background (`claude --bg`) | yes | after `claude stop <id>` | after adoption | yes, not tried | adoption refused while open; stopped, adopted and resumed with its context |
| Saved, closed (tested with `claude -p`) | yes | yes | yes | not applicable | refused while it ran, then adopted and resumed with its context |
| Cloud | no local list | no | no | not by cc-bridge; Claude Code has `claude -p --cloud <id>` | no |

An open session gives `handoff_required` with the steps to close it. cc-bridge never closes it for you.
It calls a session ended only if Claude Code lists no process for it, other processes are visible at all,
and the transcript was quiet for 30 seconds. Any doubt is reported as `external_unknown` and blocks
adoption. If you reopen a session after adoption, `resume_task` refuses until it is closed again.

### Messages to an open session

Claude Code can message another open session only from inside a session, with its `SendMessage` tool; there
is no command for it. So for each message cc-bridge starts one short `claude -p` run with that single tool
and a small model, which costs about 0.1 US cents and a few seconds. The model only triggers the tool: a
hook fills in the recipient and the exact text, and lets it run once. The open session is not restarted,
resumed or forked, and its transcript is only read.

| `status` | What was observed |
|---|---|
| `accepted` | The message is on record and on its way. Only with a wait of 0, or if the wait was too short |
| `queued` | It is in the session's inbox and has not been read |
| `delivered` | It is part of the session's conversation; no answer yet |
| `completed` | The session ended that turn. `response` is its answer, `acknowledged` whether it names this message |
| `held` | The session wants its user's approval first. Claude Desktop cannot ask, so there the message expires |
| `refused` | The session accepts no messages from other sessions |
| `timed_out` | Unknown, see `reason`. It may have been sent, so cc-bridge never sends it again |
| `unsupported` | Nothing was sent; see `reason` |

- An idle session answers at once. A busy one reads the message between two steps of its work.
- **The session decides whether it follows a message.** It sees that the text comes from another program, not
  from you, and may decline or ignore it. Every message asks it to say so; read `response`.
- Repeating a call with the same `idempotency_key` waits further and never sends twice. The default wait is
  45 s, because Codex gives up on a tool call after 60 s.
- Claude Code delivers by session name. If two open sessions on this computer share one, nothing is sent:
  rename one. A session of the same name on another computer is only noticed by `verify_reachable`.
- `verify_reachable` in `discover_sessions` asks Claude Code which sessions can be reached at this moment.
- The relay does not load your user settings. A `deny` or `ask` rule for `SendMessage` in them still stops
  cc-bridge, and managed policy always applies.

## Safety

- Permission mode defaults to `acceptEdits`: files may be edited, other commands are refused unless you
  pass `allowed_tools`. `bypassPermissions` is used only when passed explicitly. Your hooks, settings,
  plugins, `CLAUDE.md` and managed policy apply as usual.
- A worktree is separation, not a sandbox. Claude runs as you and can reach what you can reach.
- `claude -p` does not ask whether you trust a folder. Dispatch only into repositories you trust.
- Programs are started with argument arrays, never through a shell, and a prompt cannot turn into a flag.
- Only worktrees and branches created by cc-bridge can be deleted. `force` skips the checks for
  uncommitted and unmerged work, not the ownership check.
- State is readable by you only. It holds your prompts and Claude's output in plain text, but no
  credentials of its own. Previews of other sessions mask common credential formats; do not rely on it.
- cc-bridge sends nothing anywhere. Claude Code itself uses your Claude account and its limits.

## How it works

`dispatch_task` starts `cc-bridge __worker`, a detached process that runs `claude -p`, waits, and writes
the exit code and the parsed result to `meta.json`. It does not need the MCP server, so a job survives a
restart of the client.

```
~/.local/state/cc-bridge/
  jobs/<job_id>/meta.json                 the record: written to a temporary file, synced, renamed
  jobs/<job_id>/runs/<run_id>/*.log       raw output of every run, never overwritten
  sends/<send_id>/                        one message to an open session and the output of its relay
  worktrees/<job_id>/
```

The worker and Claude each hold a file lock while they live. The kernel releases it when they die, so a
crash is noticed without a daemon. Before the first signal, PID and start time must both match the record.

```
starting -> running -> succeeded | failed
starting | running -> cancelling -> cancelled
succeeded | failed | cancelled -> starting (resume) | cleaned (cleanup)
```

| Variable | Meaning |
|---|---|
| `CLAUDE_BIN` | Claude Code binary, default `claude` |
| `CC_BRIDGE_STATE_DIR` | State directory; otherwise `$XDG_STATE_HOME/cc-bridge` or `~/.local/state/cc-bridge` |
| `CLAUDE_CONFIG_DIR` | Claude Code's own data directory, default `~/.claude` |

Set them for the server and for your shell alike, or the two will see different jobs.

## Limits

- Cancelling reaches the job's process group. A program that moved to a group of its own survives.
- If the worker itself is killed, Claude finishes and its output is kept, but the job counts as failed
  because the exit code is unknown.
- A job cancelled before Claude saved anything has no session to resume.
- `total_cost_usd` is Claude Code's estimate and covers the whole conversation after a resume.
- A new worktree has no ignored files such as `.env` or `node_modules`. Ignored files created there later
  are deleted by `cleanup_task` without a warning.
- The transcript format of Claude Code is internal. If it changes, titles and previews may go missing, and
  messages stay `queued` although they arrived. The decision whether a session is free, and whether a
  message was sent, does not depend on it.
- Built and used on macOS on Apple silicon. On Linux only the automated tests run.

## Troubleshooting

| Symptom | Reason and fix |
|---|---|
| `cannot start claude` | Set `CLAUDE_BIN` to an absolute path in the MCP configuration |
| Claude reports refused tools | See `permission_denials` and pass them in `allowed_tools` |
| Every session is `external_unknown` | cc-bridge runs in a sandbox that hides processes, see `cc-bridge doctor` |
| `ambiguous_session` | Two open sessions have the same name: rename one in its title |
| A prompt hook dropped a message | A `UserPromptSubmit` hook in that session failed; it can drop your own prompts too |
| `job_busy` | A run is in progress: wait or `cancel_task` |
| `dirty_worktree`, `unmerged_commits` | Commit or merge the work, or pass `force` to drop it |
| Claude says you are not signed in | Run `claude` once in a terminal. If you use an API key, add it to the server's `env` |

## Remove

```bash
cc-bridge list
```

Clean up jobs you no longer need with `cc-bridge cleanup <job_id>`, then:

```bash
codex mcp remove cc-bridge
```

```bash
cargo uninstall cc-bridge
```

Delete `~/.local/state/cc-bridge` last: it holds the worktrees with any work you have not merged.

## Develop

```bash
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test --all-targets
```

The tests use a fake `claude` and need no account. `CC_BRIDGE_REAL_CLAUDE=1 tests/real_claude/smoke.sh`
runs the real one in a throwaway project and uses a little of your quota.
