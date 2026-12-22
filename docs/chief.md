# Chief (a ChatGPT dot) on iPhone

```
ChatGPT on iPhone -> Chief -> Codex on this Mac -> cc-bridge -> Claude Code -> git worktree
```

The phone never talks to cc-bridge. For work that needs a review Chief asks Codex on the Mac, and Codex
starts cc-bridge as a local MCP server. For everything else Chief runs `chief-bridge`, a short script
around the `cc-bridge` command, and no second model is involved. No tunnel and no open port is needed.

## Set up once

1. On the Mac, add cc-bridge to Codex as in the [README](../README.md#openai-codex) and restart the
   ChatGPT app, so that Codex reads the new configuration.
2. In the ChatGPT desktop app open Chief's profile. Under **Computers** choose **Allow**, then
   **Allow access**. This is separate from connecting the computer to Codex.
3. On the iPhone open the sidebar, **Customize**, **Behavior**, choose Chief, and paste the text below
   into **How Chief handles tasks**. Save.
4. Put [ORCHESTRATOR.md](../templates/ORCHESTRATOR.md) into the project's `AGENTS.md`, or into
   `~/.codex/AGENTS.md` for all projects.

5. Install the short way:

   ```bash
   install -m 755 templates/chief-bridge ~/.local/bin/chief-bridge
   ```

Keep the Mac online with the ChatGPT app open while Chief uses it.

## Instructions for Chief

```text
Work on my Mac, not in a cloud environment, and do not write code yourself. Claude Code writes it. Run
the command ~/.local/bin/chief-bridge directly, without starting Codex, for everything below except the
review. It prints JSON. Give a text of mine on stdin with a quoted delimiter, exactly like this, so that the
shell does not interpret it:

~/.local/bin/chief-bridge send SESSION - --timeout 0 --idempotency-key KEY <<'CHIEF_END'
the text
CHIEF_END

Use one new --idempotency-key per instruction of mine, and the same key if you repeat it.

Progress and open sessions: chief-bridge status JOB, list, discover --repo PATH, session SESSION.

A message to an open session: the command above. Tell me the returned status at once; accepted, queued and
delivered are not yet success, and any other status or an error means that you report it and its reason.
If the answer has a job_id, follow it with chief-bridge status JOB --wait 45. Otherwise repeat chief-bridge
session SESSION --wait 45 while the message with that send_id is accepted, queued or delivered, then send
me its status and response. Tell me if this takes more than a few minutes. Pass on my instruction itself,
not a test message.

Engineering work: chief-bridge dispatch PROJECT - --idempotency-key KEY, with the text on stdin as above. Send
me the job id at once. Then repeat chief-bridge status JOB --wait 45 until the status is succeeded, failed or
cancelled. After that start local Codex in that project and tell it to review this finished job through the
cc-bridge MCP tools: read the git diff, run the tests itself, and send corrections with resume_task. Tell it not
to dispatch the work again. Send me the job's result as "not reviewed yet" until Codex is done.

If chief-bridge or cc-bridge is not available, stop and tell me.

Ask me before anything is committed to a main branch, merged, pushed, deployed or deleted. Report as
done only what Codex has verified: what changed, the branch, which tests ran and their result, and what
is still open.
```

## Day to day

| You want | Say to Chief |
|---|---|
| Start | "In project X, add Y. Use Claude Code through cc-bridge." |
| Progress | "How is it going?" Chief runs `chief-bridge status`. |
| Change course | "Also handle Z." Codex uses `resume_task` when the current run ends. |
| Open session | "Find the open Claude Desktop session of project X, tell me its progress and ask it to also do Y." Chief runs `chief-bridge discover`, `session` and `send`. |
| Stop | "Cancel it." Chief runs `chief-bridge cancel`. |
| Approve | Codex asks before `cleanup_task`, because it can delete work. Answer in the task. |

Jobs do not depend on the phone, on Chief or on Codex: once dispatched they run to the end, and
`cc-bridge list` on the Mac shows them.

## How long it takes

Measured on 2026-12-22 on one busy Mac (load average 17 to 56), with synthetic projects and a small model as
the worker. Seconds, median and range. "Before" is a nested `codex exec` for everything, "after" the way
above. Chief's own thinking time and the phone are in neither number.

| Task | Before | After |
|---|---|---|
| State and last reply of an open session | 13.5 (12.9 to 15.2), n=3 | 0.65 (0.4 to 0.9), n=10 |
| Message to an open session: accepted | not reported apart | 0.4 (0.4 to 1.1), n=5 |
| Message to an open session: answered | 16.1 (15.8 to 18.9), n=3 | 2.8 (2.8 to 3.8), n=5 |
| Small job: job id known | 14.0 (11.9 to 15.0), n=3 | 0.06 (0.05 to 0.3), n=3 |
| Small job: finished, without a review | 57 with the review (55 to 60), n=3 | 8.3 (6.2 to 12.0), n=3 |
| Function with tests, reviewed: job id known | 15.5 (14.0 to 16.6), n=5 | 0.6 (0.4 to 0.7), n=3 |
| Function with tests, reviewed: all done | 102 (58 to 192), n=5 | 49 (48 to 53), n=3 |

- The time went into the model turns of Codex, 2 to 4 s each, and not into cc-bridge: its calls take 0.05 to
  0.3 s, and a delivery 2 to 3 s with the answer.
- Do not read the last row as a fixed factor. Three of the five runs before had one to three rounds of
  corrections (102 to 192 s), the three after had none. Without corrections it was 58 and 60 s before, so
  the gain that is not luck is about 10 s. Some rounds only removed files of local tools; ORCHESTRATOR.md
  now says to leave those alone.
- `chief-bridge` refuses `--allow`, so in the last two rows Claude could not run the tests itself and Codex
  did. With `Bash(python3 *)` allowed, the same tasks took 36 to 39 s.
- `wait_seconds` alone, with Codex still doing everything, gave 52 to 54 s in two runs. Codex used to sleep
  30 s between two looks at a job, even at one that needed 10 s.
- These are runs on the Mac. The new way has not been tried from an iPhone yet.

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
