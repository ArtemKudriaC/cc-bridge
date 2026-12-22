# Chief (a ChatGPT dot) on iPhone

```
ChatGPT on iPhone -> Chief -> Codex on this Mac -> cc-bridge -> Claude Code -> git worktree
```

The phone never talks to cc-bridge. Chief asks Codex on the Mac, and Codex starts cc-bridge as a
local MCP server. No tunnel and no open port is needed.

## Set up once

1. On the Mac, add cc-bridge to Codex as in the [README](../README.md#openai-codex) and restart the
   ChatGPT app, so that Codex reads the new configuration.
2. In the ChatGPT desktop app open Chief's profile. Under **Computers** choose **Allow**, then
   **Allow access**. This is separate from connecting the computer to Codex.
3. On the iPhone open the sidebar, **Customize**, **Behavior**, choose Chief, and paste the text below
   into **How Chief handles tasks**. Save.
4. Put [ORCHESTRATOR.md](../templates/ORCHESTRATOR.md) into the project's `AGENTS.md`, or into
   `~/.codex/AGENTS.md` for all projects.

Keep the Mac online with the ChatGPT app open while Chief uses it.

## Instructions for Chief

```text
For engineering work, start a task in local Codex on my Mac, in the project I name. Do not use a cloud
environment and do not write the code yourself. Tell Codex to work as the orchestrator: delegate the
implementation to Claude Code through the cc-bridge MCP tools, review the git diff, and run the tests
itself. If cc-bridge is not available there, stop and tell me.

Send me the Codex task name and the cc-bridge job ids when work starts. When I ask how it is going,
have Codex call get_task_status and give me the current state, not a guess. Pass my extra instructions
to the same Codex task.

For a session that is already open in Claude Desktop or a terminal, use discover_sessions,
get_session_status and send_to_session. Pass on my instruction itself, not a test message, and send me the
status and the session's answer. Keep the default cc-bridge state directory: with another one the
protection against sending twice is lost.

Ask me before anything is committed to a main branch, merged, pushed, deployed or deleted. Report as
done only what Codex has verified: what changed, the branch, which tests ran and their result, and what
is still open.
```

## Day to day

| You want | Say to Chief |
|---|---|
| Start | "In project X, add Y. Use Claude Code through cc-bridge." |
| Progress | "How is it going?" Codex asks `get_task_status`. |
| Change course | "Also handle Z." Codex uses `resume_task` when the current run ends. |
| Open session | "Find the open Claude Desktop session of project X, tell me its progress and ask it to also do Y." Codex uses `discover_sessions`, `get_session_status` and `send_to_session`. |
| Stop | "Cancel it." Codex uses `cancel_task`. |
| Approve | Codex asks before `cleanup_task`, because it can delete work. Answer in the task. |

Jobs do not depend on the phone, on Chief or on Codex: once dispatched they run to the end, and
`cc-bridge list` on the Mac shows them.

## What was checked

On 2026-12-22 a request to Chief from the ChatGPT app on an iPhone started a job on the Mac. Claude wrote the code in its own worktree and 16
tests passed. Chief then sent a follow-up to the same session, which still knew a marker given only in
conversation. Nothing was committed or merged.

The same day Chief, asked on the iPhone, passed an instruction to a session that was open in Claude Desktop. The
session created the requested file 4 s after the message was sent and Chief's call ended as `completed`. The
session kept its process and id. Before that, Chief had first sent a harmless test message of its own, with a
temporary state directory; the last paragraph of the instructions above is there to prevent that.

- The ChatGPT app's local executor was connected during the job, and Codex on the Mac recorded no thread of
  its own. So look for the work in `cc-bridge list`, not among your local Codex sessions.
- The logs on the Mac do not show which device a message was typed on. That it was the iPhone is the
  user's statement.
- They also do not show whether the agent used the MCP server or the `cc-bridge` command. Both write the
  same record.
