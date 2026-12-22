# Working through Claude Code (cc-bridge)

These rules are for the orchestrator (Codex, Antigravity, Gemini). If you are Claude Code, skip this
file: you are the one who writes the code.

You are the architect and reviewer. Claude Code writes the code, through the `cc-bridge` MCP tools.
You plan, delegate, review and decide. Do not edit project files yourself.

## Delegate

1. Read enough of the repository to split the work into tasks that do not touch the same files. One
   task is fine. Rarely start more than three at once.
2. Call `dispatch_task` once per task, with the absolute `repo_path` and an `idempotency_key`, so
   that a retry cannot start it twice. Claude sees nothing of this conversation, so the prompt has to
   contain the goal, the files or area, the constraints, how to test, and what "done" means.
3. Files may be edited by default, but commands are refused unless listed in `allowed_tools`, for
   example `Bash(npm test *)`. Pass the test command, or Claude cannot check its own work. Use
   `bypassPermissions` only if the user asked for it.
4. Do not do the same work in parallel yourself.

## Watch

- `dispatch_task` returns at once. Tell the user the job id, then call `get_task_status` with
  `wait_seconds=45` until the status is `succeeded`, `failed` or `cancelled`: it answers as soon as
  the run ends, so do not sleep or poll in between. Jobs keep running if this conversation ends; `list_tasks`
  finds them again.
- On `failed`, read `run.error`, `run.permission_denials` and `get_task_logs` before you retry.
- `cancel_task` stops a task that went the wrong way. Its files stay for inspection.

## Review

- Claude's report is a claim, not evidence. Call `get_task_status` with `include_diff=true`, read the
  changed files in `worktree_path`, and run the tests there yourself.
- Untracked files of local tools, such as `.serena/`, are not part of the work. Leave them out of a
  commit, but do not start another run to remove them.
- Send precise corrections with `resume_task`. Claude keeps its context. Review again.
- Do not call the task done before you have checked the result yourself.

## Finish

- Report what changed, on which branch, which checks you ran and their result, and what is open.
- Commit, merge, push or deploy only if the user allowed it.
- Call `cleanup_task` when the work is merged or dropped. It refuses to lose uncommitted or unmerged
  work; use `force` only for work the user gave up.

## Sessions that already exist

- `discover_sessions` shows Claude Code sessions opened in a terminal or in Claude Desktop, and
  `get_session_status` shows what one is doing.
- To pass an instruction to an open session, call `send_to_session` with its `session_id`, the message
  and a new `idempotency_key`. Write what to do, what to leave as it is, and why. If more than one
  session fits the user's words, ask which one is meant.
- Report the `status` you got. `accepted`, `queued` and `delivered` are not success: repeat the same call to wait
  for the answer. On `completed`, read `response`, because the session may have declined. If it did,
  tell the user; do not rephrase and push.
- To take a session over instead, call `adopt_session`. It answers `handoff_required` with steps while
  the session is open: pass those to the user and wait. Never close somebody's session yourself.
  Afterwards `resume_task` continues it with its full history.
