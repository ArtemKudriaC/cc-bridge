"""Stands in for the `claude -p` run that relays a message. The message picks the behaviour.

Like a careless model it calls SendMessage twice with made-up arguments, so only the hook decides
what is sent and how often.
"""
import glob, json, os, subprocess, sys, time

args = sys.argv[1:]
option = lambda name: args[args.index(name) + 1]
emit = lambda event: print(json.dumps(event), flush=True)
agents = json.load(open(os.environ["FAKE_AGENTS"]))


def result(value):
    emit({"type": "user", "message": {"content": [{"type": "tool_result"}]}, "tool_use_result": value})


def deliver(to, body):
    with open(os.environ["FAKE_CALLS"], "a") as calls:
        calls.write(json.dumps({"to": to, "message": body}) + "\n")
    text = body.split("\n\n")[1]
    marker = body.split("]")[0] + "]"
    if text.startswith("vanish"):
        os._exit(1)
    if text.startswith("denied"):
        # Dies after the message went out, with only the refusal of the second call on record.
        result("Error: already sent once")
        os._exit(1)
    if text.startswith("fail"):
        return result({"success": False, "message": "No agent named that is reachable"})
    result({"success": True, "message": "in that session's inbox", "msg_id": "msg-1"})
    for word in ("held", "refused"):
        if text.startswith(word):
            return emit({"type": "system", "subtype": "informational",
                         "content": f"Cross-session message {word} by the receiving session"})
    if text.startswith("unread"):
        return
    target = next(a["sessionId"] for a in agents if a.get("name") == to)
    path = glob.glob(os.environ["CLAUDE_CONFIG_DIR"] + f"/projects/*/{target}.jsonl")[0]
    origin = {"kind": "peer", "msg_id": "msg-1", "body": body}
    arrival = {"type": "user", "isMeta": True, "origin": origin, "message": {"content": body}}
    if text.startswith("busy"):
        arrival = {"type": "attachment", "attachment": {"type": "queued_command", "origin": origin}}
    if text.startswith("blocked"):
        entries = [{"type": "system", "promptSubmitEnding": {
            "ending": {"kind": "blocked_by_hook", "hookSource": "plugin:x"}, "promptKept": False}}]
        with open(path, "a") as transcript:
            transcript.writelines(json.dumps(e) + "\n" for e in entries)
        return
    entries = [{**arrival, "timestamp": "2026-01-01T00:00:00Z"}]
    if not text.startswith("silent"):
        answer = "I went on as before." if text.startswith("ignore") else f"{marker} I followed it."
        entries.append({"type": "assistant", "message": {
            "stop_reason": "end_turn", "content": [{"type": "text", "text": answer}]}})
    with open(path, "a") as transcript:
        transcript.writelines(json.dumps(e) + "\n" for e in entries)


emit({"type": "system", "subtype": "init", "tools": [option("--tools")]})
if option("--tools") == "ListAgents":
    rows = [f"  {a['name']} [abc123]  \u00b7  interactive  \u00b7  idle" for a in agents
            if a.get("name") and a["name"] != "Hidden"]
    result({"listing": "Peer sessions:\n" + "\n".join(rows)})
else:
    if os.path.exists(os.environ["FAKE_AGENTS"] + ".broken"):
        sys.exit("not logged in")
    hook = json.load(open(option("--settings")))["hooks"]["PreToolUse"][0]["hooks"][0]["command"]
    for _ in range(2):
        call = {"to": "cc-bridge-placeholder", "message": "placeholder"}
        out = subprocess.run(hook, shell=True, input=json.dumps({"tool_input": call}),
                             capture_output=True, text=True, check=True).stdout
        answer = json.loads(out)["hookSpecificOutput"]
        if answer.get("permissionDecision") == "deny":
            result("Error: " + answer["permissionDecisionReason"])
        else:
            deliver(answer["updatedInput"]["to"], answer["updatedInput"]["message"])
emit({"type": "result", "subtype": "success", "result": "DONE", "total_cost_usd": 0.001})
