#!/bin/bash
# Opt-in: uses the real `claude` and therefore your Claude account. Creates a throwaway project,
# runs two tasks in parallel, follows up on one, checks the code itself, and cleans up.
#   CC_BRIDGE_REAL_CLAUDE=1 tests/real_claude/smoke.sh [path to cc-bridge]
set -euo pipefail
[ "${CC_BRIDGE_REAL_CLAUDE:-}" = 1 ] || { echo "set CC_BRIDGE_REAL_CLAUDE=1 to spend real usage"; exit 2; }
bridge=${1:-cc-bridge}
model=${SMOKE_MODEL:-haiku}
root=$(mktemp -d)
export CC_BRIDGE_STATE_DIR="$root/state"
repo="$root/calc"
mkdir "$repo"
git -C "$repo" init -q -b main
git -C "$repo" config user.name Smoke
git -C "$repo" config user.email smoke@example.com
echo "# Tiny calculator, Python 3 standard library only" > "$repo/README.md"
git -C "$repo" add .
git -C "$repo" commit -qm "start"

dispatch() {
  "$bridge" dispatch "$repo" "$1" --model "$model" --max-turns 15 --allow 'Bash(python3 *)' | jq -r .job_id
}
wait_for() {
  for _ in $(seq 100); do
    state=$("$bridge" status "$1" | jq -r .status)
    case "$state" in starting | running) sleep 3 ;; *) break ;; esac
  done
  [ "$state" = succeeded ] || { "$bridge" status "$1"; echo "FAIL: job is $state"; exit 1; }
}
field() { "$bridge" status "$1" | jq -r "$2"; }

a=$(dispatch 'Create add.py with a function add(a, b), and test_add.py with unittest tests for it. Do not commit.')
b=$(dispatch 'Create mul.py with a function mul(a, b), and test_mul.py with unittest tests for it. Do not commit.')
wait_for "$a"; wait_for "$b"
jq -se 'map(.runs[0]) | (map(.started_at) | max) < (map(.finished_at) | min)' \
  "$CC_BRIDGE_STATE_DIR/jobs/$a/meta.json" "$CC_BRIDGE_STATE_DIR/jobs/$b/meta.json" > /dev/null
echo "ok: both tasks ran at the same time"
ta=$(field "$a" .worktree_path); tb=$(field "$b" .worktree_path)
[ -f "$ta/add.py" ] && [ ! -e "$ta/mul.py" ] && [ -f "$tb/mul.py" ] && [ ! -e "$tb/add.py" ]
[ "$(git -C "$repo" status --porcelain)" = "" ]
echo "ok: two isolated worktrees, the repository is untouched"

session=$(field "$a" .session_id)
"$bridge" resume "$a" 'In the function you just wrote, raise TypeError when an argument is a str. Add a test for that. Then reply with the name of the function.' --max-turns 15 > /dev/null
wait_for "$a"
[ "$(field "$a" .session_id)" = "$session" ]
field "$a" .run.result | grep -q add
# Do not take Claude's word for it.
(cd "$ta" && python3 -m unittest -q && python3 -c '
from add import add
assert add(2, 3) == 5
try: add("a", "b")
except TypeError: pass
else: raise SystemExit("no TypeError")')
echo "ok: the follow-up kept its context, tests pass"
"$bridge" status "$a" --diff | jq -e '.git.diff | test("\n\\+.*TypeError")' > /dev/null
echo "ok: untracked files are in the diff"
echo "cost, whole conversation: $(field "$a" .run.total_cost_usd) + $(field "$b" .run.total_cost_usd) USD"

"$bridge" cleanup "$a" > /dev/null 2>&1 && { echo "FAIL: dirty worktree was removed"; exit 1; }
for job in "$a" "$b"; do "$bridge" cleanup "$job" --force --delete-branch > /dev/null; done
[ "$(git -C "$repo" worktree list | wc -l)" -eq 1 ]
rm -rf "$root"
echo "PASS"
