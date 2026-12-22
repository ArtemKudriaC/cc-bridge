//! Files on disk: atomic `meta.json` writes and advisory locks.
//!
//! Locks are `flock`s, which the kernel drops when the last holder dies. That makes a held lock
//! proof of life, with no daemon and no PID guessing:
//! - `job.lock`     held for a moment around every change of `meta.json`
//! - `worker.lock`  held by the worker for its whole life
//! - `stdout.log`   held by Claude for its whole life, because it is Claude's stdout
//! - `sessions/<id>.lock`  held by the worker that currently runs that Claude session

use std::fs::{self, DirBuilder, File, OpenOptions, TryLockError};
use std::hash::{BuildHasher, Hasher};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::Utc;

use crate::error::{Error, Result, invalid};
use crate::jobs::{Job, SCHEMA_VERSION};
use crate::relay::Sent;

#[derive(Clone, Debug)]
pub struct Store {
    pub root: PathBuf,
}

/// Sortable and unique enough for a directory name; `create_dir` settles the rest.
pub fn new_id() -> String {
    let random = std::hash::RandomState::new().build_hasher().finish();
    format!("{}-{:06x}", Utc::now().format("%Y%m%d-%H%M%S"), random & 0xff_ffff)
}

/// A random (version 4) UUID, the form Claude Code requires for a session id.
pub fn new_uuid() -> Result<String> {
    let mut b = [0u8; 16];
    File::open("/dev/urandom")?.read_exact(&mut b)?;
    b[6] = b[6] & 0x0f | 0x40;
    b[8] = b[8] & 0x3f | 0x80;
    let hex: String = b.iter().map(|b| format!("{b:02x}")).collect();
    Ok([&hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..]].join("-"))
}

/// IDs become path components and command arguments, so only a safe alphabet is accepted.
pub fn check_id(kind: &str, id: &str) -> Result<()> {
    let safe = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    if id.len() > 80
        || !id.starts_with(|c: char| c.is_ascii_alphanumeric())
        || !id.chars().all(safe)
    {
        return Err(invalid(format!("not a valid {kind}: {id:?}")));
    }
    Ok(())
}

pub fn private_dir(path: &Path) -> Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(path)?;
    Ok(())
}

pub fn private_file(path: &Path) -> Result<File> {
    Ok(OpenOptions::new().create(true).append(true).read(true).mode(0o600).open(path)?)
}

/// Waits for an exclusive lock, but not for ever. Even a free lock needs some patience: a process
/// that another thread is just forking keeps a copy of the descriptor until its exec.
pub fn lock(path: &Path, wait: Duration) -> Result<File> {
    let file = private_file(path)?;
    let started = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) if started.elapsed() < wait => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(TryLockError::WouldBlock) => {
                let message = format!("{} is locked by another process", path.display());
                return Err(Error::new("busy", message));
            }
            Err(TryLockError::Error(e)) => return Err(e.into()),
        }
    }
}

/// Whether some process holds the lock. Shared, so two observers do not see each other.
pub fn is_locked(path: &Path) -> bool {
    File::open(path).is_ok_and(|f| matches!(f.try_lock_shared(), Err(TryLockError::WouldBlock)))
}

impl Store {
    pub fn open(root: &Path) -> Result<Self> {
        for dir in ["jobs", "worktrees", "sessions", "sends"] {
            private_dir(&root.join(dir))?;
        }
        fs::set_permissions(root, fs::Permissions::from_mode(0o700))?;
        Ok(Self { root: root.canonicalize()? })
    }

    pub fn job_dir(&self, job_id: &str) -> Result<PathBuf> {
        check_id("job_id", job_id)?;
        Ok(self.root.join("jobs").join(job_id))
    }

    pub fn worktree_dir(&self, job_id: &str) -> Result<PathBuf> {
        check_id("job_id", job_id)?;
        Ok(self.root.join("worktrees").join(job_id))
    }

    pub fn worker_lock(&self, job_id: &str) -> Result<PathBuf> {
        Ok(self.job_dir(job_id)?.join("worker.lock"))
    }

    pub fn session_lock(&self, session_id: &str) -> Result<PathBuf> {
        check_id("session_id", session_id)?;
        let dir = self.root.join("sessions");
        Ok(dir.join(format!("{session_id}.lock")))
    }

    pub fn send_dir(&self, send_id: &str) -> Result<PathBuf> {
        check_id("send_id", send_id)?;
        Ok(self.root.join("sends").join(send_id))
    }

    /// Guards the decision whether a message still has to be sent.
    pub fn lock_sends(&self) -> Result<File> {
        lock(&self.root.join("sends.lock"), Duration::from_secs(60))
    }

    pub fn save_sent(&self, sent: &Sent) -> Result<()> {
        let dir = self.send_dir(&sent.send_id)?;
        DirBuilder::new().mode(0o700).create(&dir)?;
        write_atomic(&dir.join("send.json"), &serde_json::to_vec_pretty(sent)?)
    }

    /// The messages sent to a session, newest first. ponytail: reads every record; prune old ones
    /// when there are thousands.
    pub fn sent_to(&self, session_id: &str) -> Result<Vec<Sent>> {
        let mut found: Vec<Sent> = self.all_sent()?;
        found.retain(|s| s.session_id == session_id);
        Ok(found)
    }

    pub fn all_sent(&self) -> Result<Vec<Sent>> {
        let mut found = vec![];
        for entry in fs::read_dir(self.root.join("sends"))? {
            let entry = entry?;
            let path = entry.path().join("send.json");
            // Skipping a broken record could send its message a second time.
            let broken = |why: String| {
                let message = format!("{} cannot be read: {why}", path.display());
                Error::new("corrupt_state", message)
            };
            let bytes = match fs::read(&path) {
                Ok(bytes) => bytes,
                // A crash before the record was complete, and so before anything was sent.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(broken(e.to_string())),
            };
            let sent: Sent = serde_json::from_slice(&bytes).map_err(|e| broken(e.to_string()))?;
            if entry.file_name() != *sent.send_id {
                return Err(broken("it belongs to another message".into()));
            }
            found.push(sent);
        }
        found.sort_by_key(|s| std::cmp::Reverse(s.created_at));
        Ok(found)
    }

    pub fn create_job_dir(&self) -> Result<String> {
        loop {
            let id = new_id();
            let path = self.job_dir(&id)?;
            match DirBuilder::new().mode(0o700).create(path) {
                Ok(()) => return Ok(id),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Guards every read-modify-write of one job.
    pub fn lock_job(&self, job_id: &str) -> Result<File> {
        let dir = self.job_dir(job_id)?;
        if !dir.is_dir() {
            return Err(Error::new("job_not_found", format!("no job {job_id}")));
        }
        lock(&dir.join("job.lock"), Duration::from_secs(60))
    }

    /// Guards decisions that look at all jobs: idempotency keys and one job per session.
    pub fn lock_index(&self) -> Result<File> {
        lock(&self.root.join("index.lock"), Duration::from_secs(60))
    }

    pub fn load(&self, job_id: &str) -> Result<Job> {
        let path = self.job_dir(job_id)?.join("meta.json");
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(Error::new("job_not_found", format!("no job {job_id}")));
            }
            Err(e) => return Err(e.into()),
        };
        let corrupt = |why: String| {
            Error::new("corrupt_state", format!("cannot read {}: {why}", path.display()))
        };
        let value: serde_json::Value =
            serde_json::from_str(&text).map_err(|e| corrupt(e.to_string()))?;
        if value["schema_version"] != SCHEMA_VERSION {
            return Err(corrupt(format!(
                "schema_version is {}, this version reads {SCHEMA_VERSION}",
                value["schema_version"]
            )));
        }
        let job: Job = serde_json::from_value(value).map_err(|e| corrupt(e.to_string()))?;
        self.check(job_id, &job).map_err(|e| corrupt(e.message))?;
        Ok(job)
    }

    /// Values from the record become paths and command arguments, so a damaged, copied or edited
    /// record has to pass the same checks as a caller's input.
    fn check(&self, job_id: &str, job: &Job) -> Result<()> {
        if job.job_id != job_id {
            return Err(invalid(format!("it belongs to job {:?}", job.job_id)));
        }
        let hex = |c: &String| c.len() >= 40 && c.chars().all(|c| c.is_ascii_hexdigit());
        if !job.base_commit.iter().chain(&job.branch_tip).all(hex) {
            return Err(invalid("a commit id is not valid"));
        }
        if job.branch_name.as_ref().is_some_and(|b| b.starts_with('-')) {
            return Err(invalid("branch_name is not valid"));
        }
        job.runtime.validate()?;
        if let Some(id) = &job.session_id {
            check_id("session_id", id)?;
        }
        for run in &job.runs {
            check_id("run_id", &run.run_id)?;
            if let Some(id) = &run.resumed_session_id {
                check_id("session_id", id)?;
            }
            let dir = self.job_dir(job_id)?.join("runs").join(&run.run_id);
            if run.stdout_path != dir.join("stdout.log")
                || run.stderr_path != dir.join("stderr.log")
            {
                return Err(invalid("a log path leads elsewhere"));
            }
        }
        Ok(())
    }

    /// Atomic: readers see the old file or the new one, never a part. Callers hold `lock_job`.
    pub fn save(&self, job: &Job) -> Result<()> {
        let dir = self.job_dir(&job.job_id)?;
        write_atomic(&dir.join("meta.json"), &serde_json::to_vec_pretty(job)?)
    }

    /// Every readable job, newest first. Broken records are reported on stderr and skipped.
    pub fn all(&self) -> Result<Vec<Job>> {
        let mut jobs = vec![];
        for entry in fs::read_dir(self.root.join("jobs"))? {
            let name = entry?.file_name();
            let Some(id) = name.to_str().filter(|id| check_id("job_id", id).is_ok()) else {
                continue;
            };
            match self.load(id) {
                Ok(job) => jobs.push(job),
                // A job that is being created has no meta.json yet.
                Err(e) if e.code == "job_not_found" => {}
                Err(e) => eprintln!("cc-bridge: skipping job {id}: {e}"),
            }
        }
        jobs.sort_by_key(|j| std::cmp::Reverse(j.updated_at));
        Ok(jobs)
    }
}

/// Readers see the old file or the new one, never a part.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension("tmp");
    let mut file =
        OpenOptions::new().create(true).write(true).truncate(true).mode(0o600).open(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::rename(&tmp, path)?;
    Ok(())
}

/// Reads up to `max` bytes from `offset`. Returns the bytes and the file size.
pub fn read_range(path: &Path, offset: u64, max: u64) -> Result<(Vec<u8>, u64)> {
    let mut file = File::open(path)?;
    let size = file.metadata()?.len();
    file.seek(SeekFrom::Start(offset))?;
    let mut bytes = vec![];
    file.take(max).read_to_end(&mut bytes)?;
    Ok((bytes, size))
}

pub fn tail(path: &Path, max: u64) -> String {
    let size = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    read_range(path, size.saturating_sub(max), max)
        .map(|(bytes, _)| String::from_utf8_lossy(&bytes).trim().to_owned())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::{Status, tests as sample};

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("state")).unwrap();
        (dir, store)
    }

    #[test]
    fn ids_cannot_escape_the_state_directory() {
        let (_dir, store) = store();
        for id in ["", "..", "../x", "a/b", "/etc", "-rf", "a b", "a\0", &"x".repeat(81)] {
            assert_eq!(store.load(id).unwrap_err().code, "invalid_argument", "{id:?}");
            assert!(store.worktree_dir(id).is_err());
            assert!(store.session_lock(id).is_err());
        }
        assert!(check_id("job_id", &new_id()).is_ok());
    }

    #[test]
    fn readers_never_see_a_partial_record() {
        let (_dir, store) = store();
        let mut job = sample::job();
        job.job_id = store.create_job_dir().unwrap();
        store.save(&job).unwrap();
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    for _ in 0..25 {
                        let _guard = store.lock_job(&job.job_id).unwrap();
                        let mut j = store.load(&job.job_id).unwrap();
                        j.session_lineage.push("x".repeat(500));
                        store.save(&j).unwrap();
                    }
                });
            }
            s.spawn(|| {
                for _ in 0..300 {
                    store.load(&job.job_id).unwrap();
                }
            });
        });
        // Every locked update survived.
        assert_eq!(store.load(&job.job_id).unwrap().session_lineage.len(), 100);
        let mode = |p: &str| {
            let path = store.job_dir(&job.job_id).unwrap().join(p);
            fs::metadata(path).unwrap().permissions().mode() & 0o777
        };
        assert_eq!((mode("meta.json"), mode("job.lock"), mode("")), (0o600, 0o600, 0o700));
    }

    #[test]
    fn broken_records_are_reported_not_fatal() {
        let (_dir, store) = store();
        let mut good = sample::job();
        good.job_id = store.create_job_dir().unwrap();
        good.status = Status::Succeeded;
        store.save(&good).unwrap();
        for text in ["{\"schema_ver", "[]", "{\"schema_version\":99}", "{\"schema_version\":1}"] {
            let id = store.create_job_dir().unwrap();
            fs::write(store.job_dir(&id).unwrap().join("meta.json"), text).unwrap();
            assert_eq!(store.load(&id).unwrap_err().code, "corrupt_state");
        }
        assert_eq!(store.all().unwrap().len(), 1);
    }

    #[test]
    fn a_tampered_record_is_refused() {
        let (_dir, store) = store();
        let mut job = sample::job();
        job.job_id = store.create_job_dir().unwrap();
        store.save(&job).unwrap();
        store.load(&job.job_id).unwrap();
        let path = store.job_dir(&job.job_id).unwrap().join("meta.json");
        let good: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let run = serde_json::to_value(sample::run("r1")).unwrap();
        for (key, value) in [
            ("job_id", serde_json::json!("another-job")),
            ("base_commit", serde_json::json!("--output=/tmp/x")),
            ("branch_name", serde_json::json!("-D")),
            ("session_id", serde_json::json!("--fork-session")),
            ("runs", serde_json::json!([run])),
            ("runtime", serde_json::json!({"permission_mode": "plan", "model": "--x"})),
        ] {
            let mut bad = good.clone();
            bad[key] = value;
            fs::write(&path, bad.to_string()).unwrap();
            assert_eq!(store.load(&job.job_id).unwrap_err().code, "corrupt_state", "{key}");
        }
    }

    #[test]
    fn uuids_have_the_right_form() {
        let id = new_uuid().unwrap();
        assert_eq!(id.split('-').map(str::len).collect::<Vec<_>>(), [8, 4, 4, 4, 12]);
        assert_eq!(&id[14..15], "4");
        assert_ne!(id, new_uuid().unwrap());
    }

    #[test]
    fn a_lock_is_visible_until_its_holder_is_gone() {
        let (_dir, store) = store();
        let path = store.root.join("x.lock");
        assert!(!is_locked(&path));
        let held = lock(&path, Duration::ZERO).unwrap();
        assert!(is_locked(&path));
        assert_eq!(lock(&path, Duration::from_millis(30)).unwrap_err().code, "busy");
        drop(held);
        // A process that another test forks right now holds a copy until its exec.
        assert!(lock(&path, Duration::from_secs(5)).is_ok());
    }
}
