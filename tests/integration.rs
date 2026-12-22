//! Drives the real binary over MCP, with a temporary git repository and a fake `claude`.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Value, json};

struct World {
    dir: tempfile::TempDir,
    repo: PathBuf,
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git").current_dir(dir).args(args).output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap().trim_end().to_owned()
}

fn new_repo(path: &Path) {
    fs::create_dir(path).unwrap();
    git(path, &["init", "-q", "-b", "main"]);
    git(path, &["config", "user.name", "Test"]);
    git(path, &["config", "user.email", "test@example.com"]);
    fs::write(path.join("README.md"), "hello\n").unwrap();
    git(path, &["add", "."]);
    git(path, &["commit", "-qm", "first"]);
}

impl World {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().canonicalize().unwrap().join("repo");
        new_repo(&repo);
        Self { dir, repo }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().canonicalize().unwrap().join(name)
    }

    fn command(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_cc-bridge"));
        let fake = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/fake-claude");
        c.env("CC_BRIDGE_STATE_DIR", self.path("state"))
            .env("CLAUDE_CONFIG_DIR", self.path("claude"))
            .env("CLAUDE_BIN", fake)
            .env("FAKE_AGENTS", self.path("agents.json"))
            .env("FAKE_CALLS", self.path("calls"))
            .env("CC_BRIDGE_TEST_ASSUME_VISIBLE", "1");
        c
    }

    fn server(&self) -> Server {
        Server::start(self.command())
    }

    /// A saved session of another program, last used an hour ago.
    fn session(&self, id: &str, cwd: &Path, entrypoint: &str) {
        let name: String = cwd
            .to_str()
            .unwrap()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let folder = self.path("claude/projects").join(name);
        fs::create_dir_all(&folder).unwrap();
        let path = folder.join(format!("{id}.jsonl"));
        let user = json!({"type": "user", "cwd": cwd, "gitBranch": "main", "entrypoint": entrypoint,
            "message": {"content": "build it with token=abc123"}});
        let reply = json!({"type": "assistant", "message": {"content": [{"type": "text", "text": "Half done"}]}});
        fs::write(&path, format!("{user}\n{reply}\n")).unwrap();
        let old = SystemTime::now() - Duration::from_secs(3600);
        fs::File::options().write(true).open(&path).unwrap().set_modified(old).unwrap();
    }

    /// Sessions that are open in Claude Desktop, given as id and name.
    fn open_sessions(&self, sessions: &[(&str, &str)]) {
        let row = |(id, name): &(&str, &str)| {
            self.session(id, &self.repo, "claude-desktop");
            json!({"sessionId": id, "name": name, "kind": "interactive", "pid": 1, "status": "idle"})
        };
        self.agents(sessions.iter().map(row).collect());
    }

    /// What really went out, as recipient and text.
    fn relayed(&self) -> Vec<Value> {
        let calls = fs::read_to_string(self.path("calls")).unwrap_or_default();
        // The other lines are runs of a job.
        let relayed = calls.lines().filter(|l| l.starts_with('{'));
        relayed.map(|l| serde_json::from_str(l).unwrap()).collect()
    }

    fn agents(&self, list: Value) {
        fs::write(self.path("agents.json"), list.to_string()).unwrap();
    }
}

struct Server {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl Server {
    fn start(mut command: Command) -> Self {
        let mut child =
            command.arg("serve").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let stdin = child.stdin.take();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut server = Self { child, stdin, stdout, next_id: 0 };
        let r = server.request(
            "initialize",
            json!({"protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "test", "version": "1"}}),
        );
        assert_eq!(r["result"]["protocolVersion"], "2025-06-18");
        server.write(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        server
    }

    fn write(&mut self, message: &Value) {
        writeln!(self.stdin.as_mut().unwrap(), "{message}").unwrap();
    }

    fn send(&mut self, method: &str, params: Value) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        self.write(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        id
    }

    /// Every line on stdout has to be a JSON-RPC message, or this panics.
    fn read(&mut self) -> Value {
        let mut line = String::new();
        assert!(self.stdout.read_line(&mut line).unwrap() > 0, "server closed stdout");
        let message: Value = serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}: {line}"));
        assert_eq!(message["jsonrpc"], "2.0");
        message
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.send(method, params);
        let r = self.read();
        assert_eq!(r["id"], id);
        r
    }

    fn unpack(r: &Value) -> Result<Value, Value> {
        let value =
            serde_json::from_str(r["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        if r["result"]["isError"] == true { Err(value) } else { Ok(value) }
    }

    fn try_call(&mut self, tool: &str, arguments: Value) -> Result<Value, Value> {
        Self::unpack(&self.request("tools/call", json!({"name": tool, "arguments": arguments})))
    }

    fn call(&mut self, tool: &str, arguments: Value) -> Value {
        self.try_call(tool, arguments).unwrap_or_else(|e| panic!("{tool}: {e}"))
    }

    fn error(&mut self, tool: &str, arguments: Value) -> String {
        match self.try_call(tool, arguments) {
            Ok(v) => panic!("{tool} should fail, got {v}"),
            Err(e) => e["error"]["code"].as_str().unwrap().to_owned(),
        }
    }

    fn dispatch(&mut self, repo: &Path, prompt: &str) -> Value {
        self.call("dispatch_task", json!({"repo_path": repo, "prompt": prompt}))
    }

    fn wait(&mut self, job: &str, wanted: &str) -> Value {
        let started = Instant::now();
        loop {
            let s = self.call("get_task_status", json!({"job_id": job}));
            if s["status"] == wanted {
                return s;
            }
            assert!(started.elapsed() < Duration::from_secs(30), "waiting for {wanted}, have {s}");
            std::thread::sleep(Duration::from_millis(30));
        }
    }

    /// Closes stdin like an MCP client does and checks for a clean exit.
    fn stop(mut self) {
        self.stdin.take();
        assert!(self.child.wait().unwrap().success());
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn str_of<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or_else(|| panic!("no {key} in {v}"))
}

fn kill(pid: &str) {
    assert!(Command::new("kill").args(["-9", pid]).status().unwrap().success());
}

fn is_running(pid: &str) -> bool {
    Command::new("kill").args(["-0", pid]).stderr(Stdio::null()).status().unwrap().success()
}

fn wait_for(what: &str, mut ready: impl FnMut() -> bool) {
    let started = Instant::now();
    while !ready() {
        assert!(started.elapsed() < Duration::from_secs(20), "timed out: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn full_cycle() {
    let w = World::new();
    let mut s = w.server();
    let job = s.dispatch(&w.repo, "commit things");
    let id = str_of(&job, "job_id");
    assert_eq!(job["branch"], format!("cc/{id}"));
    assert!(job["pid"].is_number() && job["run_id"].is_string() && job["base_commit"].is_string());
    let worktree = PathBuf::from(str_of(&job, "worktree_path"));
    assert!(worktree.starts_with(w.path("state/worktrees")));

    s.wait(id, "succeeded");
    let done = s.call("get_task_status", json!({"job_id": id, "include_diff": true}));
    let session = str_of(&done, "session_id").to_owned();
    assert_eq!(done["run"]["result"], "made changes");
    assert_eq!(done["run"]["exit_code"], 0);
    assert_eq!(done["run"]["total_cost_usd"], 0.01);
    // Commits, staged, unstaged and untracked changes all count.
    let diff = str_of(&done["git"], "diff");
    for name in ["committed.txt", "staged.txt", "README.md", "new file.txt"] {
        assert!(diff.contains(name) && str_of(&done["git"], "diff_stat").contains(name), "{name}");
    }
    assert!(diff.contains("+untracked"));
    assert!(str_of(&done["git"], "commits").contains("add committed.txt"));
    let short = s
        .call("get_task_status", json!({"job_id": id, "include_diff": true, "max_diff_chars": 10}));
    assert!(!str_of(&short["git"], "diff").contains("+untracked"));
    assert_eq!(short["git"]["diff_truncated"], true);

    let resumed =
        s.call("resume_task", json!({"job_id": id, "prompt": "and more", "max_turns": 3}));
    assert_eq!(resumed["session_id"], session.as_str());
    assert_ne!(resumed["run_id"], job["run_id"]);
    let done = s.wait(id, "succeeded");
    assert_eq!((&done["runs"], &done["run"]["result"]), (&json!(2), &json!("done: and more")));
    // Same directory, exact session id, same permissions as the first run.
    let calls = fs::read_to_string(w.path("calls")).unwrap();
    let last = calls.lines().last().unwrap();
    assert!(last.starts_with(&format!("{}|--resume|{session}|-p|", worktree.display())), "{last}");
    assert!(last.contains("|acceptEdits|--max-turns|3|--|and more|"), "{last}");
    assert!(!calls.contains("dangerously") && !calls.contains("bypass"));
    // The first run's log is still there.
    let first =
        s.call("get_task_logs", json!({"job_id": id, "run_id": job["run_id"], "stream": "stdout"}));
    assert!(str_of(&first, "text").contains("made changes"));

    assert_eq!(s.error("cleanup_task", json!({"job_id": id})), "dirty_worktree");
    assert!(worktree.exists());
    s.call("cleanup_task", json!({"job_id": id, "force": true}));
    assert!(!worktree.exists());
    assert!(git(&w.repo, &["branch"]).contains(id), "the branch stays by default");
    // The commit exists nowhere else, so the branch is protected too.
    assert_eq!(
        s.error("cleanup_task", json!({"job_id": id, "delete_branch": true})),
        "unmerged_commits"
    );
    s.call("cleanup_task", json!({"job_id": id, "delete_branch": true, "force": true}));
    assert!(!git(&w.repo, &["branch"]).contains(id));
    let kept = s.call("get_task_status", json!({"job_id": id}));
    assert_eq!((&kept["status"], &kept["runs"]), (&json!("cleaned"), &json!(2)));
    assert_eq!(s.error("resume_task", json!({"job_id": id, "prompt": "x"})), "invalid_state");
    s.stop();
}

#[test]
fn building_a_diff_leaves_the_index_alone() {
    let w = World::new();
    let mut s = w.server();
    let job = s.dispatch(&w.repo, "commit things");
    s.wait(str_of(&job, "job_id"), "succeeded");
    let worktree = Path::new(str_of(&job, "worktree_path"));
    let index = PathBuf::from(git(
        worktree,
        &["rev-parse", "--path-format=absolute", "--git-path", "index"],
    ));
    let before = fs::read(&index).unwrap();
    // A changed mtime tempts git to rewrite the index.
    fs::write(worktree.join("committed.txt"), "committed\n").unwrap();
    s.call("get_task_status", json!({"job_id": job["job_id"], "include_diff": true}));
    assert_eq!(fs::read(&index).unwrap(), before);
}

#[test]
fn independent_jobs_run_at_the_same_time() {
    let w = World::new();
    let mut s = w.server();
    let jobs: Vec<Value> = (0..4).map(|i| s.dispatch(&w.repo, &format!("short {i}"))).collect();
    for job in &jobs {
        s.wait(str_of(job, "job_id"), "running");
    }
    let running = s.call("list_tasks", json!({"status_filter": "running"}));
    assert_eq!(running["total"], 4);
    let mut trees: Vec<_> = jobs.iter().map(|j| str_of(j, "worktree_path")).collect();
    trees.sort_unstable();
    trees.dedup();
    assert_eq!(trees.len(), 4);
    for job in &jobs {
        s.wait(str_of(job, "job_id"), "succeeded");
    }
}

#[test]
fn a_job_survives_the_death_of_the_server() {
    let w = World::new();
    let mut s = w.server();
    let job = s.dispatch(&w.repo, "short task");
    s.wait(str_of(&job, "job_id"), "running");
    drop(s); // SIGKILL
    let done = w.server().wait(str_of(&job, "job_id"), "succeeded");
    assert_eq!(done["run"]["result"], "finished late");
    assert_eq!(done["run"]["exit_code"], 0);
}

#[test]
fn bad_endings_are_failures_with_a_reason() {
    let w = World::new();
    let mut s = w.server();
    for (prompt, expected) in
        [("crash now", "signal 9"), ("garbage", "valid JSON"), ("fail", "code 3")]
    {
        let job = s.dispatch(&w.repo, prompt);
        let failed = s.wait(str_of(&job, "job_id"), "failed");
        assert!(str_of(&failed["run"], "error").contains(expected), "{failed}");
        if prompt == "fail" {
            assert_eq!(failed["run"]["exit_code"], 3);
            assert_eq!(failed["run"]["stderr_tail"], "boom on stderr");
        }
        assert_eq!(
            s.error("resume_task", json!({"job_id": job["job_id"], "prompt": "x"})),
            "no_session"
        );
    }
    let mut command = w.command();
    command.env("CLAUDE_BIN", "/no/such/claude");
    let mut s = Server::start(command);
    let job = s.dispatch(&w.repo, "x");
    let failed = s.wait(str_of(&job, "job_id"), "failed");
    assert!(str_of(&failed["run"], "error").contains("CLAUDE_BIN"), "{failed}");
}

#[test]
fn a_dead_worker_is_noticed() {
    let w = World::new();
    let mut s = w.server();
    let job = s.dispatch(&w.repo, "short task");
    let id = str_of(&job, "job_id");
    s.wait(id, "running");
    kill(&job["pid"].to_string());
    // Claude is still at work, so the job must not look finished or be resumable.
    wait_for("the warning", || {
        let now = s.call("get_task_status", json!({"job_id": id}));
        assert_eq!(now["status"], "running");
        now["run"]["warning"].is_string()
    });
    assert_eq!(s.error("resume_task", json!({"job_id": id, "prompt": "x"})), "job_busy");
    let failed = s.wait(id, "failed");
    assert!(str_of(&failed["run"], "error").contains("worker process died"));
    // What Claude printed is not lost, so the session can go on.
    assert_eq!(failed["run"]["result"], "finished late");
    s.call("resume_task", json!({"job_id": id, "prompt": "go on"}));
    s.wait(id, "succeeded");

    // The same with Claude left alone and then cancelled.
    let job = s.dispatch(&w.repo, "sleep");
    let id = str_of(&job, "job_id");
    s.wait(id, "running");
    kill(&job["pid"].to_string());
    assert_eq!(s.call("cancel_task", json!({"job_id": id}))["status"], "cancelled");
}

#[test]
fn cancel_stops_the_whole_process_group() {
    let w = World::new();
    let mut s = w.server();

    let polite = s.dispatch(&w.repo, "sleep");
    s.wait(str_of(&polite, "job_id"), "running");
    let started = Instant::now();
    let r = s.call("cancel_task", json!({"job_id": polite["job_id"]}));
    assert_eq!((&r["status"], &r["killed"]), (&json!("cancelled"), &Value::Null));
    assert!(started.elapsed() < Duration::from_secs(2));

    for prompt in ["stubborn", "child"] {
        let job = s.dispatch(&w.repo, prompt);
        let id = str_of(&job, "job_id");
        let file = Path::new(str_of(&job, "worktree_path")).join("child.pid");
        let ready = file.with_file_name("child.ready");
        wait_for("child", || {
            fs::read_to_string(&file).is_ok_and(|t| t.ends_with('\n'))
                && (prompt != "child" || ready.exists())
        });
        let child = fs::read_to_string(&file).unwrap();
        assert!(is_running(child.trim()));
        let r = s.call("cancel_task", json!({"job_id": id}));
        assert_eq!((&r["status"], &r["killed"]), (&json!("cancelled"), &json!(true)), "{prompt}");
        wait_for("child is gone", || !is_running(child.trim()));
        assert_eq!(s.call("get_task_status", json!({"job_id": id}))["status"], "cancelled");
        assert_eq!(s.error("cancel_task", json!({"job_id": id})), "not_running");
    }
}

#[test]
fn concurrent_resumes_and_cancels_leave_one_winner() {
    let w = World::new();
    let mut s = w.server();
    let job = s.dispatch(&w.repo, "hello");
    let id = str_of(&job, "job_id");
    s.wait(id, "succeeded");

    let mut other = w.server();
    for server in [&mut s, &mut other] {
        for _ in 0..3 {
            server.send(
                "tools/call",
                json!({"name": "resume_task", "arguments": {"job_id": id, "prompt": "sleep"}}),
            );
        }
    }
    let mut results = vec![];
    for server in [&mut s, &mut other] {
        for _ in 0..3 {
            results.push(Server::unpack(&server.read()));
        }
    }
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1, "{results:?}");
    for e in results.iter().filter_map(|r| r.as_ref().err()) {
        assert_eq!(e["error"]["code"], "job_busy");
    }

    for server in [&mut s, &mut other] {
        server.send("tools/call", json!({"name": "cancel_task", "arguments": {"job_id": id}}));
    }
    for server in [&mut s, &mut other] {
        match Server::unpack(&server.read()) {
            Ok(v) => assert_eq!(v["status"], "cancelled"),
            Err(e) => assert_eq!(e["error"]["code"], "not_running"),
        }
    }
    let end = s.call("get_task_status", json!({"job_id": id}));
    assert_eq!((&end["status"], &end["runs"]), (&json!("cancelled"), &json!(2)));
}

#[test]
fn idempotency_keys_prevent_duplicates() {
    let w = World::new();
    let (mut a, mut b) = (w.server(), w.server());
    let args = json!({"repo_path": w.repo, "prompt": "once", "idempotency_key": "k1"});
    for server in [&mut a, &mut b] {
        for _ in 0..2 {
            server.send("tools/call", json!({"name": "dispatch_task", "arguments": args}));
        }
    }
    let mut ids = vec![];
    for server in [&mut a, &mut b] {
        for _ in 0..2 {
            ids.push(Server::unpack(&server.read()).unwrap()["job_id"].to_string());
        }
    }
    ids.dedup();
    assert_eq!(ids.len(), 1);
    let other = json!({"repo_path": w.repo, "prompt": "twice", "idempotency_key": "k1"});
    assert_eq!(a.error("dispatch_task", other), "idempotency_conflict");

    let id = a.call("list_tasks", json!({}))["jobs"][0]["job_id"].as_str().unwrap().to_owned();
    a.wait(&id, "succeeded");
    let args = json!({"job_id": id, "prompt": "again", "idempotency_key": "r1"});
    let first = a.call("resume_task", args.clone());
    a.wait(&id, "succeeded");
    let second = a.call("resume_task", args);
    assert_eq!((&first["run_id"], &second["idempotent_replay"]), (&second["run_id"], &json!(true)));
    let other = json!({"job_id": id, "prompt": "else", "idempotency_key": "r1"});
    assert_eq!(a.error("resume_task", other), "idempotency_conflict");
}

#[test]
fn bad_input_is_refused_and_leaves_nothing_behind() {
    let w = World::new();
    fs::create_dir(w.path("plain")).unwrap();
    let mut s = w.server();
    for (change, code) in [
        (json!({"repo_path": w.path("plain")}), "not_a_repository"),
        (json!({"repo_path": w.path("missing")}), "not_a_repository"),
        (json!({"prompt": "  "}), "invalid_argument"),
        (json!({"base_ref": "--all"}), "invalid_argument"),
        (json!({"base_ref": "nope"}), "invalid_argument"),
        (json!({"branch_name": "-D"}), "invalid_argument"),
        (json!({"branch_name": "a..b"}), "invalid_argument"),
        (json!({"branch_name": "@{-1}"}), "invalid_argument"),
        (json!({"branch_name": "main"}), "branch_exists"),
        (json!({"permission_mode": "yolo"}), "invalid_argument"),
        (json!({"max_turns": 0}), "invalid_argument"),
        (json!({"model": "--dangerously-skip-permissions"}), "invalid_argument"),
        (json!({"surprise": 1}), "invalid_argument"),
        (json!({"use_worktree": false, "branch_name": "x"}), "invalid_argument"),
    ] {
        let mut args = json!({"repo_path": w.repo, "prompt": "p"});
        args.as_object_mut().unwrap().extend(change.as_object().unwrap().clone());
        assert_eq!(s.error("dispatch_task", args), code, "{change}");
    }
    for id in ["../../etc", "", "nope"] {
        s.error("get_task_status", json!({"job_id": id}));
        s.error("cleanup_task", json!({"job_id": id, "force": true}));
    }
    assert_eq!(s.call("list_tasks", json!({}))["total"], 0);
    assert_eq!(fs::read_dir(w.path("state/jobs")).unwrap().count(), 0);
    assert_eq!(git(&w.repo, &["worktree", "list"]).lines().count(), 1);

    // A dash at the start of a prompt is text, not a flag.
    let job = s.dispatch(&w.repo, "--dangerously-skip-permissions");
    let done = s.wait(str_of(&job, "job_id"), "succeeded");
    assert_eq!(done["run"]["result"], "done: --dangerously-skip-permissions");
}

#[test]
fn a_job_in_the_repository_itself_owns_nothing() {
    let w = World::new();
    let mut s = w.server();
    let job = s
        .call("dispatch_task", json!({"repo_path": w.repo, "prompt": "hi", "use_worktree": false}));
    let id = str_of(&job, "job_id");
    s.wait(id, "succeeded");
    assert_eq!(
        s.error("cleanup_task", json!({"job_id": id, "delete_branch": true, "force": true})),
        "not_owned"
    );
    let r = s.call("cleanup_task", json!({"job_id": id, "force": true}));
    assert_eq!((&r["status"], &r["removed_worktree"]), (&json!("cleaned"), &Value::Null));
    assert!(w.repo.join("README.md").exists());
}

#[test]
fn cleanup_does_not_follow_a_swapped_worktree() {
    let w = World::new();
    let mut s = w.server();
    let job = s.dispatch(&w.repo, "hi");
    let id = str_of(&job, "job_id");
    s.wait(id, "succeeded");
    let worktree = Path::new(str_of(&job, "worktree_path"));
    let victim = w.path("victim");
    git(&w.repo, &["worktree", "add", "-q", "-b", "mine", victim.to_str().unwrap()]);
    fs::rename(worktree, w.path("moved")).unwrap();
    std::os::unix::fs::symlink(&victim, worktree).unwrap();
    assert_eq!(s.error("cleanup_task", json!({"job_id": id, "force": true})), "not_owned");
    assert!(victim.join("README.md").exists());

    // Neither does it trust a path written into the record.
    fs::remove_file(worktree).unwrap();
    let meta = w.path("state/jobs").join(id).join("meta.json");
    let mut record: Value = serde_json::from_str(&fs::read_to_string(&meta).unwrap()).unwrap();
    record["worktree_path"] = json!(victim);
    fs::write(&meta, record.to_string()).unwrap();
    assert_eq!(s.error("cleanup_task", json!({"job_id": id, "force": true})), "not_owned");
    assert!(victim.join("README.md").exists());
}

#[test]
fn a_finished_session_is_adopted_with_its_history() {
    let w = World::new();
    // A worktree and branch of the user's own.
    let mine = w.path("mine");
    git(&w.repo, &["worktree", "add", "-q", "-b", "feature", mine.to_str().unwrap()]);
    w.session("saved-session", &mine, "cli");
    let mut s = w.server();

    let found = s.call("discover_sessions", json!({"include_inactive": true}));
    let row = &found["sessions"][0];
    assert_eq!(
        (&row["source"], &row["observed_status"]),
        (&json!("cli"), &json!("external_ended"))
    );
    assert_eq!(row["capabilities"], json!(["monitor", "adopt"]));
    let seen = s.call("get_session_status", json!({"session_id": "saved-session"}));
    assert_eq!(seen["summary"]["last_reply"], "Half done");
    assert!(!seen.to_string().contains("abc123"), "credentials are masked");

    let before = (git(&mine, &["status", "--porcelain"]), git(&w.repo, &["branch", "-a"]));
    assert_eq!(
        s.error("resume_task", json!({"session_id": "saved-session", "prompt": "x"})),
        "job_not_found"
    );
    let args = json!({"session_id": "saved-session", "repo_path": w.repo});
    let adopted = s.call("adopt_session", args.clone());
    assert_eq!((&adopted["outcome"], &adopted["branch"]), (&json!("adopted"), &json!("feature")));
    assert_eq!(adopted["permission_mode"], "acceptEdits");
    assert_eq!(s.call("adopt_session", args)["outcome"], "already_managed");
    assert_eq!((git(&mine, &["status", "--porcelain"]), git(&w.repo, &["branch", "-a"])), before);

    s.call("resume_task", json!({"session_id": "saved-session", "prompt": "go on"}));
    let id = str_of(&adopted, "job_id");
    s.wait(id, "succeeded");
    let calls = fs::read_to_string(w.path("calls")).unwrap();
    assert!(calls.starts_with(&format!("{}|--resume|saved-session|", mine.display())), "{calls}");

    // The user's worktree and branch cannot be deleted, not even by force.
    assert_eq!(
        s.error("cleanup_task", json!({"job_id": id, "delete_branch": true, "force": true})),
        "not_owned"
    );
    s.call("cleanup_task", json!({"job_id": id, "force": true}));
    assert!(mine.join("README.md").exists());
    assert!(git(&w.repo, &["branch"]).contains("feature"));
}

#[test]
fn open_or_doubtful_sessions_are_not_taken() {
    let w = World::new();
    w.session("open-session", &w.repo, "claude-desktop");
    let mut s = w.server();
    let args = json!({"session_id": "open-session", "repo_path": w.repo});
    for (list, status) in [
        (
            json!([{"sessionId": "open-session", "kind": "interactive", "pid": 1, "status": "busy"}]),
            "external_active",
        ),
        (
            json!([{"sessionId": "open-session", "kind": "interactive", "pid": 1, "status": "idle"}]),
            "external_idle",
        ),
        (
            json!([{"sessionId": "open-session", "kind": "background", "id": "ab12", "state": "working"}]),
            "external_active",
        ),
        (json!({"unexpected": true}), "external_unknown"),
    ] {
        w.agents(list);
        let r = s.call("adopt_session", args.clone());
        assert_eq!(
            (&r["outcome"], &r["observed_status"]),
            (&json!("handoff_required"), &json!(status))
        );
        assert!(r["handoff_steps"].as_array().unwrap().len() > 1);
    }
    assert_eq!(s.call("list_tasks", json!({}))["total"], 0);

    // Hidden processes make every state unknown.
    w.agents(json!([]));
    let mut command = w.command();
    command.env("CC_BRIDGE_TEST_ASSUME_VISIBLE", "").env("CLAUDE_BIN", "/no/such/claude");
    let r = Server::start(command).call("adopt_session", args.clone());
    assert_eq!(r["observed_status"], "external_unknown");

    // Adopted while closed, then reopened by the user: still no second process.
    let adopted = s.call("adopt_session", args);
    w.agents(
        json!([{"sessionId": "open-session", "kind": "interactive", "pid": 1, "status": "idle"}]),
    );
    let id = &adopted["job_id"];
    assert_eq!(s.error("resume_task", json!({"job_id": id, "prompt": "x"})), "handoff_required");
    assert_eq!(s.error("cancel_task", json!({"job_id": id})), "not_running");
    assert!(!w.path("calls").exists(), "claude was never started");
}

#[test]
fn adoption_checks_the_directory() {
    let w = World::new();
    new_repo(&w.path("other"));
    w.session("other-session", &w.path("other"), "cli");
    w.session("gone-session", &w.path("gone"), "cli");
    let mut s = w.server();
    for args in [
        json!({"session_id": "other-session", "repo_path": w.repo}),
        json!({"session_id": "gone-session", "repo_path": w.repo}),
        json!({"session_id": "other-session", "repo_path": w.path("other"), "working_directory": w.repo}),
    ] {
        assert_eq!(s.error("adopt_session", args), "incompatible_directory");
    }
    let args = json!({"session_id": "no-such-session", "repo_path": w.repo});
    assert_eq!(s.error("adopt_session", args), "session_not_found");
}

#[test]
fn messages_wait_for_the_handoff() {
    let w = World::new();
    w.session("live-session", &w.repo, "cli");
    w.agents(
        json!([{"sessionId": "live-session", "kind": "interactive", "pid": 1, "status": "busy"}]),
    );
    let mut s = w.server();
    let send = |mode: &str| json!({"session_id": "live-session", "prompt": "also add docs", "delivery_mode": mode, "idempotency_key": "m1"});
    let now = s.call("send_to_session", send("immediate"));
    assert_eq!(
        (&now["status"], &now["code"]),
        (&json!("unsupported"), &json!("unsupported_capability"))
    );
    assert_eq!(s.call("list_tasks", json!({}))["total"], 0);

    let queued = s.call("send_to_session", send("after_handoff"));
    assert_eq!((&queued["status"], &queued["run_id"]), (&json!("queued"), &Value::Null));
    assert_eq!(queued["handoff"]["code"], "handoff_required");
    assert_eq!(
        s.call("send_to_session", send("after_handoff"))["message_id"],
        queued["message_id"]
    );
    let id = str_of(&queued, "job_id");
    assert_eq!(s.error("cancel_task", json!({"job_id": id})), "not_owned");
    assert_eq!(s.error("resume_task", json!({"job_id": id, "prompt": "x"})), "handoff_required");
    assert!(!w.path("calls").exists());

    w.agents(json!([]));
    let adopted =
        s.call("adopt_session", json!({"session_id": "live-session", "repo_path": w.repo}));
    assert_eq!((&adopted["job_id"], &adopted["queued_messages"]), (&json!(id), &json!(1)));
    let sent = s.call("send_to_session", send("after_handoff"));
    assert_eq!(sent["message_id"], queued["message_id"]);
    assert!(sent["run_id"].is_string());
    s.wait(id, "succeeded");
    assert_eq!(s.call("send_to_session", send("after_handoff"))["status"], "completed");
    assert_eq!(fs::read_to_string(w.path("calls")).unwrap().lines().count(), 1, "sent once");
}

#[test]
fn a_changed_session_id_is_reported() {
    let w = World::new();
    let mut s = w.server();
    let job = s.dispatch(&w.repo, "hello");
    let id = str_of(&job, "job_id");
    let first = s.wait(id, "succeeded");
    s.call("resume_task", json!({"job_id": id, "prompt": "fork"}));
    let second = s.wait(id, "succeeded");
    assert_eq!(second["session_id"], "forked-session");
    assert_eq!(second["session_lineage"], json!([first["session_id"]]));
}

#[test]
fn the_command_line_shares_state_with_the_server() {
    let w = World::new();
    let run = |args: &[&str]| {
        let out = w.command().args(args).output().unwrap();
        let text = if out.status.success() { out.stdout } else { out.stderr };
        (out.status.success(), serde_json::from_slice::<Value>(&text).unwrap())
    };
    let (ok, job) = run(&["dispatch", w.repo.to_str().unwrap(), "hello", "--allow", "Bash(ls *)"]);
    assert!(ok, "{job}");
    let id = str_of(&job, "job_id");
    w.server().wait(id, "succeeded");
    assert_eq!(run(&["status", id]).1["run"]["result"], "done: hello");
    assert_eq!(run(&["list", "--status", "succeeded"]).1["total"], 1);
    assert_eq!(run(&["doctor"]).1["ok"], true);
    assert_eq!(
        run(&["cancel", id]),
        (
            false,
            json!({"error": {"code": "not_running",
        "message": format!("job {id} is not running, it is Succeeded")}})
        )
    );
    assert!(run(&["cleanup", id, "--delete-branch"]).0);
    assert!(
        fs::read_to_string(w.path("calls"))
            .unwrap()
            .contains("|--allowedTools|Bash(ls *)|--|hello|")
    );
}

#[test]
fn discovery_includes_our_own_sessions() {
    let w = World::new();
    let mut s = w.server();
    let job = s.dispatch(&w.repo, "sleep");
    let id = str_of(&job, "job_id");
    s.wait(id, "running");
    let session = str_of(&job, "session_id");
    w.session(session, Path::new(str_of(&job, "worktree_path")), "sdk-cli");
    w.agents(json!([{"sessionId": session, "kind": "interactive", "pid": 1, "status": "busy"}]));
    let found = s.call("discover_sessions", json!({"repo_path": w.repo}));
    let row = &found["sessions"][0];
    assert_eq!((&row["job_id"], &row["managed_by_bridge"]), (&json!(id), &json!(true)), "{found}");
    assert_eq!(row["capabilities"], json!(["monitor"]));
    s.call("cancel_task", json!({"job_id": id}));
    w.agents(json!([]));
    assert_eq!(s.call("discover_sessions", json!({"repo_path": w.repo}))["sessions"], json!([]));

    let job = s.dispatch(&w.repo, "hello");
    let done = s.wait(str_of(&job, "job_id"), "succeeded");
    w.session(str_of(&done, "session_id"), Path::new(str_of(&job, "worktree_path")), "sdk-cli");
    let found = s.call("discover_sessions", json!({"repo_path": w.repo, "include_inactive": true}));
    // The cancelled job left a session as well, and both can be continued.
    let rows = found["sessions"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "{found}");
    assert_eq!(rows[0]["job_id"], job["job_id"]);
    assert!(rows.iter().all(|r| r["capabilities"] == json!(["monitor", "resume"])), "{found}");
}

#[test]
fn a_later_branch_of_the_same_name_is_not_deleted() {
    let w = World::new();
    let mut s = w.server();
    let args = json!({"repo_path": w.repo, "prompt": "hi", "branch_name": "feature"});
    // Once the job deleted its branch, a new one of that name is not its business.
    let job = s.call("dispatch_task", args.clone());
    let id = str_of(&job, "job_id");
    s.wait(id, "succeeded");
    s.call("cleanup_task", json!({"job_id": id, "delete_branch": true}));
    git(&w.repo, &["branch", "feature"]);
    let again = json!({"job_id": id, "delete_branch": true, "force": true});
    assert_eq!(s.error("cleanup_task", again), "not_owned");
    git(&w.repo, &["branch", "-D", "feature"]);

    // The job kept its branch, and the user went on with it.
    let job = s.call("dispatch_task", args);
    let id = str_of(&job, "job_id");
    s.wait(id, "succeeded");
    s.call("cleanup_task", json!({"job_id": id}));
    git(&w.repo, &["checkout", "-q", "feature"]);
    git(&w.repo, &["commit", "-q", "--allow-empty", "-m", "user work"]);
    git(&w.repo, &["checkout", "-q", "main"]);
    let again = json!({"job_id": id, "delete_branch": true, "force": true});
    assert_eq!(s.error("cleanup_task", again), "not_owned");
    assert!(git(&w.repo, &["branch"]).contains("feature"));
}

#[test]
fn a_failed_start_is_rolled_back() {
    let w = World::new();
    let hook = w.repo.join(".git/hooks/post-checkout");
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
    fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let mut s = w.server();
    assert_eq!(
        s.error("dispatch_task", json!({"repo_path": w.repo, "prompt": "hi"})),
        "git_failed"
    );
    assert_eq!(git(&w.repo, &["branch", "--format=%(refname:short)"]), "main");
    assert_eq!(git(&w.repo, &["worktree", "list"]).lines().count(), 1);
    assert_eq!(fs::read_dir(w.path("state/jobs")).unwrap().count(), 0);
}

#[test]
fn a_worktree_in_use_is_not_removed() {
    let w = World::new();
    let mut s = w.server();
    let first = s.dispatch(&w.repo, "hi");
    let id = str_of(&first, "job_id");
    s.wait(id, "succeeded");
    let tree = Path::new(str_of(&first, "worktree_path"));
    let cleanup = json!({"job_id": id, "force": true});

    let second = s.call(
        "dispatch_task",
        json!({"repo_path": tree, "prompt": "sleep", "use_worktree": false}),
    );
    assert_eq!(s.error("cleanup_task", cleanup.clone()), "worktree_in_use");
    s.wait(str_of(&second, "job_id"), "running");
    s.call("cancel_task", json!({"job_id": second["job_id"]}));

    // Somebody opened a terminal session there.
    w.agents(json!([{"sessionId": "someone-else", "kind": "interactive", "pid": 1, "status": "idle", "cwd": tree}]));
    assert_eq!(s.error("cleanup_task", cleanup.clone()), "worktree_in_use");
    assert!(tree.exists());
    w.agents(json!([]));
    s.call("cleanup_task", cleanup);
    assert!(!tree.exists());
}

#[test]
fn a_worktree_removed_by_hand_can_still_be_cleaned_up() {
    let w = World::new();
    let mut s = w.server();
    let job = s.dispatch(&w.repo, "hi");
    let id = str_of(&job, "job_id");
    s.wait(id, "succeeded");
    fs::remove_dir_all(str_of(&job, "worktree_path")).unwrap();
    s.call("cleanup_task", json!({"job_id": id, "delete_branch": true}));
    assert_eq!(git(&w.repo, &["branch", "--format=%(refname:short)"]), "main");
    assert_eq!(git(&w.repo, &["worktree", "list"]).lines().count(), 1);
}

#[test]
fn a_running_job_owns_its_session_from_the_start() {
    let w = World::new();
    let mut s = w.server();
    let job = s.dispatch(&w.repo, "short");
    let id = str_of(&job, "job_id");
    let session = str_of(&job, "session_id");
    w.session(session, Path::new(str_of(&job, "worktree_path")), "sdk-cli");
    let args = json!({"session_id": session, "repo_path": w.repo});
    assert_eq!(s.call("adopt_session", args)["outcome"], "already_managed");
    let message =
        json!({"session_id": session, "prompt": "and this", "delivery_mode": "after_handoff"});
    let queued = s.call("send_to_session", message.clone());
    assert_eq!((&queued["status"], &queued["job_id"]), (&json!("queued"), &json!(id)));
    let now = json!({"session_id": session, "prompt": "now", "delivery_mode": "immediate"});
    assert_eq!(s.call("send_to_session", now)["status"], "unsupported");
    assert_eq!(s.call("list_tasks", json!({}))["total"], 1);
    s.wait(id, "succeeded");
    assert!(s.call("send_to_session", message)["run_id"].is_string());
    assert_eq!(s.wait(id, "succeeded")["run"]["result"], "done: and this");
}

#[test]
fn a_cancelled_first_run_can_be_continued() {
    let w = World::new();
    let mut s = w.server();
    let job = s.dispatch(&w.repo, "sleep");
    let id = str_of(&job, "job_id");
    s.wait(id, "running");
    s.call("cancel_task", json!({"job_id": id}));
    // Claude saved nothing: there is no session to go on with.
    assert_eq!(s.error("resume_task", json!({"job_id": id, "prompt": "x"})), "no_session");
    w.session(str_of(&job, "session_id"), Path::new(str_of(&job, "worktree_path")), "sdk-cli");
    let resumed = s.call("resume_task", json!({"job_id": id, "prompt": "go on"}));
    assert_eq!(resumed["session_id"], job["session_id"]);
    assert_eq!(s.wait(id, "succeeded")["run"]["result"], "done: go on");
}

#[test]
fn an_adopted_session_that_was_reopened_and_closed_resumes() {
    let w = World::new();
    w.session("reopened-session", &w.repo, "cli");
    let mut s = w.server();
    let job =
        s.call("adopt_session", json!({"session_id": "reopened-session", "repo_path": w.repo}));
    let id = str_of(&job, "job_id");
    w.agents(json!([{"sessionId": "reopened-session", "kind": "interactive", "pid": 1, "status": "busy"}]));
    assert_eq!(s.call("get_task_status", json!({"job_id": id}))["status"], "external_active");
    assert_eq!(s.error("resume_task", json!({"job_id": id, "prompt": "x"})), "handoff_required");
    w.agents(json!([]));
    s.call("resume_task", json!({"job_id": id, "prompt": "go on"}));
    s.wait(id, "succeeded");
}

#[test]
fn too_many_waiting_messages_are_refused_before_they_are_stored() {
    let w = World::new();
    w.session("busy-session", &w.repo, "cli");
    w.agents(
        json!([{"sessionId": "busy-session", "kind": "interactive", "pid": 1, "status": "busy"}]),
    );
    let mut s = w.server();
    let send = |c: &str| json!({"session_id": "busy-session", "prompt": c.repeat(60_000), "delivery_mode": "after_handoff"});
    s.call("send_to_session", send("a"));
    assert_eq!(s.error("send_to_session", send("b")), "queue_full");
    w.agents(json!([]));
    let job = s.call("adopt_session", json!({"session_id": "busy-session", "repo_path": w.repo}));
    assert_eq!(job["queued_messages"], 1);
    s.call("send_to_session", send("a"));
    s.wait(str_of(&job, "job_id"), "succeeded");
}

#[test]
fn claude_does_not_inherit_a_callers_git_directory() {
    let w = World::new();
    new_repo(&w.path("caller"));
    let mut command = w.command();
    command.env("GIT_DIR", w.path("caller/.git"));
    let mut s = Server::start(command);
    let job = s.dispatch(&w.repo, "env");
    assert_eq!(s.wait(str_of(&job, "job_id"), "succeeded")["run"]["result"], "GIT_DIR=");
}

#[test]
fn cancel_always_hits_the_run_it_marked() {
    let w = World::new();
    let mut s = w.server();
    let mut other = w.server();
    let job = s.dispatch(&w.repo, "hello");
    let id = str_of(&job, "job_id");
    s.wait(id, "succeeded");
    for _ in 0..8 {
        // The cancel meets the new run at an arbitrary point of its start.
        s.send(
            "tools/call",
            json!({"name": "resume_task", "arguments": {"job_id": id, "prompt": "sleep"}}),
        );
        let cancelled = loop {
            match other.try_call("cancel_task", json!({"job_id": id})) {
                Ok(v) => break v,
                Err(e) => assert_eq!(e["error"]["code"], "not_running"),
            }
        };
        assert_eq!(cancelled["status"], "cancelled");
        let started = Server::unpack(&s.read()).unwrap();
        assert_eq!(started["run_id"], cancelled["run_id"]);
        assert_eq!(s.call("get_task_status", json!({"job_id": id}))["status"], "cancelled");
    }
}

#[test]
fn a_message_reaches_an_open_session_once_and_unchanged() {
    let w = World::new();
    w.open_sessions(&[("one", "First task"), ("two", "Second task"), ("three", "Third task")]);
    let mut s = w.server();
    let text = "Use \"quotes\", $HOME, `ticks`, 'single' and \u{44f}.\nSecond line.";
    let send = json!({"session_id": "two", "message": text, "idempotency_key": "k"});
    let r = s.call("send_to_session", send.clone());
    assert_eq!((&r["status"], &r["acknowledged"]), (&json!("completed"), &json!(true)), "{r}");
    assert_eq!((&r["message_id"], &r["session_id"]), (&json!("msg-1"), &json!("two")));
    assert!(str_of(&r, "response").ends_with("I followed it."));
    let again = s.call("send_to_session", send.clone());
    assert_eq!((&again["send_id"], &again["status"]), (&r["send_id"], &json!("completed")));
    // Even with the other delivery mode, and after a restart of the server.
    s.stop();
    let mut s = w.server();
    let mut later = send;
    later["delivery_mode"] = json!("after_handoff");
    assert_eq!(s.call("send_to_session", later)["send_id"], r["send_id"]);

    let calls = w.relayed();
    assert_eq!(calls.len(), 1, "sent once although the relay tried twice: {calls:?}");
    assert_eq!(calls[0]["to"], "Second task");
    assert!(str_of(&calls[0], "message").contains(&format!("\n\n{text}\n\n")));
    let status = s.call("get_session_status", json!({"session_id": "two"}));
    assert_eq!(status["messages"][0]["status"], "completed");
    let other = s.call("get_session_status", json!({"session_id": "one"}));
    assert_eq!(other["messages"], Value::Null);
    assert_eq!(s.call("list_tasks", json!({}))["total"], 0, "watching creates no job");

    let reused = json!({"session_id": "one", "message": text, "idempotency_key": "k"});
    assert_eq!(s.error("send_to_session", reused), "idempotency_conflict");
}

#[test]
fn every_outcome_of_a_message_is_told_apart() {
    let w = World::new();
    w.open_sessions(&[("one", "Task")]);
    let mut s = w.server();
    for (message, status, sent_again) in [
        ("busy: stop at five", "completed", 1),
        ("ignore this", "completed", 1),
        ("silent", "delivered", 0),
        ("unread", "queued", 0),
        ("held", "held", 0),
        ("vanish", "timed_out", 0),
        ("denied", "timed_out", 0),
        ("blocked by a hook", "timed_out", 0),
        ("refused", "refused", 1),
        ("fail", "unsupported", 1),
    ] {
        let args = json!({"session_id": "one", "message": message, "timeout_seconds": 3});
        let before = w.relayed().len();
        let r = s.call("send_to_session", args.clone());
        assert_eq!(r["status"], status, "{r}");
        assert_eq!(r["delivered_at"].is_string(), matches!(status, "completed" | "delivered"));
        if message.starts_with("ignore") {
            assert_eq!(r["acknowledged"], false);
        }
        s.call("send_to_session", args);
        // Without a key a repetition is new only when the first one is over and done with.
        assert_eq!(w.relayed().len() - before, 1 + sent_again, "{message}");
    }
}

#[test]
fn a_message_is_accepted_first_and_answered_later() {
    let w = World::new();
    w.open_sessions(&[("one", "Task")]);
    let mut s = w.server();
    let send = json!({"session_id": "one", "message": "hello", "timeout_seconds": 0, "idempotency_key": "k"});
    let r = s.call("send_to_session", send.clone());
    assert_eq!(r["status"], "accepted", "{r}");
    assert!(w.path("state/sends").join(str_of(&r, "send_id")).join("send.json").exists());
    // The acceptance outlives the server, and asking again is not sending again.
    s.stop();
    let mut s = w.server();
    s.call("send_to_session", send);
    let done = s.call("get_session_status", json!({"session_id": "one", "wait_seconds": 20}));
    assert_eq!(done["messages"][0]["status"], "completed", "{done}");
    assert_eq!(done["messages"][0]["send_id"], r["send_id"]);
    assert_eq!(done["messages"].as_array().unwrap().len(), 1);
    assert_eq!(w.relayed().len(), 1);
}

#[test]
fn the_short_way_for_chief_keeps_the_rules() {
    let w = World::new();
    w.open_sessions(&[("one", "Task")]);
    let bin = w.path("home/.cargo/bin");
    fs::create_dir_all(&bin).unwrap();
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_cc-bridge"), bin.join("cc-bridge")).unwrap();
    let run = |args: &[&str], input: &str| {
        let plain = w.command();
        let mut c = Command::new(concat!(env!("CARGO_MANIFEST_DIR"), "/templates/chief-bridge"));
        c.args(args).envs(plain.get_envs().filter_map(|(k, v)| Some((k, v?))));
        // As Chief did once: a state directory of its own.
        c.env("CC_BRIDGE_STATE_DIR", w.path("elsewhere")).env("HOME", w.path("home"));
        c.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = c.spawn().unwrap();
        // A refusal does not read its input.
        let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
        child.wait_with_output().unwrap()
    };
    let repo = w.repo.to_str().unwrap();
    for refused in [
        &["cleanup", "x"][..],
        &["adopt", "one", repo],
        &["send", "one", "hi"],
        &["send", "one", "say --idempotency-key k"],
        &["send", "one", "--", "--idempotency-key"],
        &["dispatch", repo, "--", "--idempotency-key=k"],
        &["dispatch", repo, "x", "--idempotency-key", "k", "--allow", "Bash"],
        &["dispatch", repo, "x", "--idempotency-key", "k", "--no-worktree"],
        &[],
    ] {
        assert_eq!(run(refused, "").status.code(), Some(64), "{refused:?}");
    }
    // Neither directly nor through a job that somebody else started this way.
    let bypass = ["dispatch", repo, "x", "--permission-mode", "bypassPermissions"];
    let direct = [&bypass[..], &["--idempotency-key", "k"]].concat();
    assert!(!run(&direct, "").status.success());
    let mut other = w.command();
    let state = w.path("home/.local/state/cc-bridge");
    let out = other.args(bypass).env("CC_BRIDGE_STATE_DIR", &state).output().unwrap();
    let job: Value = serde_json::from_slice(&out.stdout).unwrap();
    let job = str_of(&job, "job_id");
    let done = run(&["status", job, "--wait", "20"], "");
    let done: Value = serde_json::from_slice(&done.stdout).unwrap();
    assert_eq!(done["status"], "succeeded", "{done}");
    let session = str_of(&done, "session_id");
    for again in [["resume", job], ["send", session]] {
        let out = run(&[&again[..], &["more", "--idempotency-key", "k2"]].concat(), "");
        let all = format!("{out:?}");
        assert!(!out.status.success() && all.contains("not_allowed"), "{all}");
    }
    // Too long is refused, also when the cut falls on a space.
    let long = format!("{} tail", "x".repeat(100_000));
    let out = run(&["dispatch", repo, "-", "--idempotency-key", "long"], &long);
    assert!(!out.status.success(), "{out:?}");

    let text = "It's \"quoted\" $(touch pwned) `id`\nand has two lines";
    // The key alone finds the state again, so it has to be the default directory.
    let out = run(&["send", "one", "-", "--idempotency-key", "k"], &format!("{text}\n"));
    assert!(out.status.success(), "{out:?}");
    assert!(!w.path("elsewhere").exists());
    let sends = w.path("home/.local/state/cc-bridge/sends");
    assert_eq!(fs::read_dir(sends).unwrap().count(), 1);
    // The fake relay finds no open session, because the wrapper hides the test's override.
    let answer: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(answer["send_id"].is_string(), "{answer}");
    assert!(str_of(&w.relayed()[0], "message").contains(&format!("\n\n{text}\n\n")));
}

#[test]
fn one_status_call_can_wait_for_the_end() {
    let w = World::new();
    let mut s = w.server();
    let job = s.dispatch(&w.repo, "short");
    let id = str_of(&job, "job_id");
    let started = Instant::now();
    let early = s.call("get_task_status", json!({"job_id": id, "wait_seconds": 1}));
    assert_eq!(early["status"], "running");
    // Other calls are answered while one waits.
    let waiting = s.send(
        "tools/call",
        json!({"name": "get_task_status",
        "arguments": {"job_id": id, "wait_seconds": 30}}),
    );
    let other = s.send("tools/call", json!({"name": "list_tasks", "arguments": {}}));
    assert_eq!(s.read()["id"], other);
    let done = s.read();
    assert_eq!(done["id"], waiting);
    assert_eq!(Server::unpack(&done).unwrap()["status"], "succeeded");
    assert!(started.elapsed() < Duration::from_secs(15), "it did not wait for the whole time");
}

#[test]
fn simultaneous_calls_send_one_message() {
    let w = World::new();
    w.open_sessions(&[("one", "Task")]);
    let mut s = w.server();
    let args = json!({"name": "send_to_session", "arguments":
        {"session_id": "one", "message": "hello", "idempotency_key": "same"}});
    for _ in 0..4 {
        s.send("tools/call", args.clone());
    }
    let answers: Vec<_> = (0..4).map(|_| Server::unpack(&s.read()).unwrap()).collect();
    assert!(answers.iter().all(|a| a["send_id"] == answers[0]["send_id"]), "{answers:?}");
    assert_eq!(w.relayed().len(), 1);
}

#[test]
fn a_queued_message_is_not_also_sent_live() {
    let w = World::new();
    w.open_sessions(&[("one", "Task")]);
    let mut s = w.server();
    let call = |mode: &str| {
        json!({"name": "send_to_session", "arguments": {"session_id": "one", "message": "hello",
            "delivery_mode": mode, "idempotency_key": "same"}})
    };
    for _ in 0..3 {
        s.send("tools/call", call("after_handoff"));
        s.send("tools/call", call("immediate"));
    }
    let answers: Vec<_> = (0..6).map(|_| Server::unpack(&s.read()).unwrap()).collect();
    let queued = s.call("list_tasks", json!({}))["total"].as_u64().unwrap();
    assert_eq!(queued + w.relayed().len() as u64, 1, "one way only: {answers:?}");
}

#[test]
fn a_broken_record_stops_sending() {
    let w = World::new();
    w.open_sessions(&[("one", "Task")]);
    let mut s = w.server();
    let args = json!({"session_id": "one", "message": "hello", "idempotency_key": "k"});
    let sent = s.call("send_to_session", args.clone());
    let record = w.path("state/sends").join(str_of(&sent, "send_id")).join("send.json");
    fs::write(record, "{").unwrap();
    assert_eq!(s.error("send_to_session", args), "corrupt_state");
    assert_eq!(w.relayed().len(), 1);
    let status = s.call("get_session_status", json!({"session_id": "one"}));
    assert!(status["messages_problem"].is_string());
}

#[test]
fn a_failing_hook_blocks_the_tool() {
    let w = World::new();
    w.open_sessions(&[("one", "Task")]);
    let mut s = w.server();
    let sent = s.call("send_to_session", json!({"session_id": "one", "message": "hello"}));
    let dir = w.path("state/sends").join(str_of(&sent, "send_id"));
    let settings: Value =
        serde_json::from_slice(&fs::read(dir.join("settings.json")).unwrap()).unwrap();
    let hook = str_of(&settings["hooks"]["PreToolUse"][0]["hooks"][0], "command").to_owned();
    let run =
        |hook: &str| Command::new("sh").args(["-c", hook]).stdin(Stdio::null()).output().unwrap();
    let again = String::from_utf8(run(&hook).stdout).unwrap();
    assert!(again.contains("deny"), "{again}");
    // The binary is gone: Claude Code blocks the tool on exit code 2 only.
    let gone = hook.replacen(env!("CARGO_BIN_EXE_cc-bridge"), "/gone", 1);
    assert_ne!(gone, hook);
    assert_eq!(run(&gone).status.code(), Some(2));
}

#[test]
fn an_unclear_or_closed_target_gets_nothing() {
    let w = World::new();
    w.open_sessions(&[("one", "Same name"), ("two", "same NAME"), ("three", "Other")]);
    w.session("closed", &w.repo, "claude-desktop");
    let mut s = w.server();
    let send = |id: &str| json!({"session_id": id, "message": "hello"});
    assert_eq!(s.error("send_to_session", send("one")), "ambiguous_session");
    assert_eq!(s.error("send_to_session", send("../one")), "invalid_argument");
    assert_eq!(s.error("send_to_session", send("nobody")), "session_not_found");
    assert_eq!(s.call("send_to_session", send("closed"))["code"], "handoff_required");
    assert!(w.relayed().is_empty());

    let rule = json!({"permissions": {"deny": ["SendMessage"]}});
    fs::write(w.path("claude/settings.json"), rule.to_string()).unwrap();
    assert_eq!(s.error("send_to_session", send("three")), "not_allowed");
    fs::remove_file(w.path("claude/settings.json")).unwrap();
    assert!(w.relayed().is_empty());

    // A relay that cannot start its work sent nothing, so the call may be repeated.
    fs::write(w.path("agents.json.broken"), "").unwrap();
    let r = s.call("send_to_session", send("three"));
    assert_eq!(r["status"], "unsupported");
    assert!(str_of(&r, "reason").contains("not logged in"), "{r}");
    fs::remove_file(w.path("agents.json.broken")).unwrap();
    assert_eq!(s.call("send_to_session", send("three"))["status"], "completed");
}

#[test]
fn discovery_shows_whom_a_message_can_reach() {
    let w = World::new();
    w.open_sessions(&[("one", "Task"), ("two", "Twin"), ("three", "Twin"), ("four", "Hidden")]);
    let mut s = w.server();
    let mut reachable = |verify: bool| {
        let found = s.call("discover_sessions", json!({"verify_reachable": verify}));
        assert_eq!(found["sessions"].as_array().unwrap().len(), 4, "no duplicates");
        ["one", "two", "three", "four"].map(|id| {
            let rows = found["sessions"].as_array().unwrap();
            rows.iter().find(|r| r["session_id"] == id).unwrap().clone()
        })
    };
    let [one, two, ..] = reachable(false);
    assert_eq!((&one["reachable"], &two["reachable"]), (&json!("not_verified"), &json!(false)));
    let [one, two, _, four] = reachable(true);
    assert_eq!(one["reachable"], true);
    assert_eq!(one["discovery_source"], json!(["claude_agents", "transcript", "relay"]));
    assert!(one["capabilities"].as_array().unwrap().contains(&json!("message")));
    assert!(str_of(&two, "unreachable_because").contains("rename"));
    assert_eq!(four["reachable"], false);
}
