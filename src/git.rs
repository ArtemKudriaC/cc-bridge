//! Git operations, always through argument arrays and never through a shell.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde::Serialize;

use crate::claude::truncate;
use crate::error::{Error, Result, invalid};
use crate::process;

/// Set by git for its hooks. A caller that runs inside one would point us, or Claude, at the wrong
/// repository.
pub const HOOK_VARIABLES: [&str; 8] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
    "GIT_PREFIX",
];

fn command(dir: &Path, args: &[&str]) -> Command {
    let mut c = Command::new("git");
    c.current_dir(dir).args(args);
    for name in HOOK_VARIABLES {
        c.env_remove(name);
    }
    // Without this, even `git status` rewrites the index.
    c.env("GIT_OPTIONAL_LOCKS", "0").env("GIT_TERMINAL_PROMPT", "0").env("LC_ALL", "C");
    c
}

fn run(mut c: Command) -> Result<process::Output> {
    let out = process::run(&mut c, Duration::from_secs(300))?;
    if out.success {
        return Ok(out);
    }
    let what = c.get_args().next().unwrap_or_default().to_string_lossy();
    let why = truncate(out.stderr.trim(), 1000).0;
    Err(Error::new("git_failed", format!("git {what}: {why}")))
}

fn output(c: Command) -> Result<String> {
    let out = run(c)?;
    match out.truncated {
        true => Err(Error::new("git_failed", "git printed too much to handle")),
        false => Ok(out.stdout),
    }
}

fn git(dir: &Path, args: &[&str]) -> Result<String> {
    output(command(dir, args)).map(|s| s.trim_end().to_owned())
}

/// The root of the work tree that contains `path`.
pub fn toplevel(path: &Path) -> Result<PathBuf> {
    let not_a_repo = |why: String| {
        Error::new("not_a_repository", format!("{} is not a git work tree: {why}", path.display()))
    };
    let path = path.canonicalize().map_err(|e| not_a_repo(e.to_string()))?;
    let top = git(&path, &["rev-parse", "--show-toplevel"]).map_err(|e| not_a_repo(e.message))?;
    Ok(PathBuf::from(top).canonicalize()?)
}

/// The same for every worktree of one repository.
pub fn common_dir(path: &Path) -> Result<PathBuf> {
    let dir = git(path, &["rev-parse", "--path-format=absolute", "--git-common-dir"])?;
    Ok(PathBuf::from(dir).canonicalize()?)
}

pub fn resolve_commit(repo: &Path, reference: &str) -> Result<String> {
    let spec = format!("{reference}^{{commit}}");
    git(repo, &["rev-parse", "--verify", "--quiet", "--end-of-options", &spec])
        .map_err(|_| invalid(format!("base_ref {reference:?} does not name a commit")))
}

pub fn check_new_branch(repo: &Path, name: &str) -> Result<()> {
    // `--branch` expands forms like `@{-1}`, so the answer has to equal the question.
    let valid = !name.starts_with('-')
        && git(repo, &["check-ref-format", "--branch", name]).is_ok_and(|out| out == name);
    if !valid {
        return Err(invalid(format!("not a valid branch name: {name:?}")));
    }
    if branch_exists(repo, name) {
        return Err(Error::new("branch_exists", format!("branch {name} already exists")));
    }
    Ok(())
}

pub fn branch_tip(repo: &Path, name: &str) -> Option<String> {
    resolve_commit(repo, &format!("refs/heads/{name}")).ok()
}

fn branch_exists(repo: &Path, name: &str) -> bool {
    git(repo, &["show-ref", "--verify", "--quiet", &format!("refs/heads/{name}")]).is_ok()
}

pub fn current_branch(dir: &Path) -> Option<String> {
    git(dir, &["symbolic-ref", "--short", "--quiet", "HEAD"]).ok()
}

fn path_str(path: &Path) -> Result<&str> {
    path.to_str().ok_or_else(|| invalid(format!("path is not UTF-8: {}", path.display())))
}

pub fn add_worktree(repo: &Path, path: &Path, branch: &str, commit: &str) -> Result<()> {
    git(repo, &["worktree", "add", "--quiet", "-b", branch, path_str(path)?, commit]).map(drop)
}

pub fn remove_worktree(repo: &Path, path: &Path, force: bool) -> Result<()> {
    let path = path_str(path)?;
    let args: &[&str] = match force {
        true => &["worktree", "remove", "--force", path],
        false => &["worktree", "remove", path],
    };
    git(repo, args).map(drop)
}

pub fn delete_branch(repo: &Path, name: &str) -> Result<()> {
    match branch_exists(repo, name) {
        true => git(repo, &["branch", "--quiet", "-D", "--", name]).map(drop),
        false => Ok(()),
    }
}

/// Uncommitted work, untracked files included.
pub fn status(dir: &Path) -> Result<String> {
    git(dir, &["status", "--porcelain", "--untracked-files=normal"])
}

/// Commits that no other branch, remote or tag would keep if `branch` were deleted.
/// `--exclude` before `--branches` takes the short name; with `refs/heads/` it silently excludes nothing.
pub fn commits_only_on(repo: &Path, branch: &str) -> Result<u64> {
    if !branch_exists(repo, branch) {
        return Ok(0);
    }
    count(
        repo,
        &[
            "rev-list",
            "--count",
            &format!("refs/heads/{branch}"),
            "--not",
            &format!("--exclude={branch}"),
            "--branches",
            "--remotes",
            "--tags",
        ],
    )
}

/// Commits on a detached HEAD that would be lost with the worktree.
pub fn unreferenced_commits(dir: &Path) -> Result<u64> {
    count(dir, &["rev-list", "--count", "HEAD", "--not", "--branches", "--remotes", "--tags"])
}

fn count(dir: &Path, args: &[&str]) -> Result<u64> {
    let text = git(dir, args)?;
    text.parse().map_err(|_| Error::new("git_failed", format!("unexpected count {text:?}")))
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub status: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub commits: String,
    pub diff_stat: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff_truncated: Option<bool>,
}

/// Everything that changed since `base`: commits, staged, unstaged and untracked files.
///
/// Untracked files only show up in a diff once the index knows them, so that is done in a copy of
/// the index at `scratch`. The real index is never written.
pub fn report(
    dir: &Path,
    base: &str,
    max_diff_chars: Option<usize>,
    scratch: &Path,
) -> Result<Report> {
    let index = git(dir, &["rev-parse", "--path-format=absolute", "--git-path", "index"])?;
    let result = (|| {
        // An empty repository checkout may have no index file yet.
        if Path::new(&index).exists() {
            std::fs::copy(&index, scratch)?;
        }
        let with_scratch = |args: &[&str]| {
            let mut c = command(dir, args);
            c.env("GIT_INDEX_FILE", scratch);
            c
        };
        let untracked =
            output(with_scratch(&["ls-files", "--others", "--exclude-standard", "-z"]))?;
        // A nested repository is listed as `dir/`; it has no content of its own to diff.
        let is_file = |f: &&str| !f.is_empty() && !f.ends_with('/');
        let files: Vec<&str> = untracked.split('\0').filter(is_file).collect();
        // Chunks keep the argument list far below the system limit.
        for chunk in files.chunks(200) {
            let mut args = vec!["--literal-pathspecs", "add", "--intent-to-add", "--"];
            args.extend(chunk);
            output(with_scratch(&args))?;
        }
        let diff = |extra: &[&str]| {
            let mut args = vec!["diff", "--no-color", "--no-ext-diff", "--no-textconv"];
            args.extend(extra);
            args.extend([base, "--"]);
            run(with_scratch(&args))
        };
        let diff_stat = diff(&["--stat=120"])?.stdout;
        let full = max_diff_chars.map(|max| {
            diff(&[]).map(|out| {
                let (text, cut) = share(&out.stdout, max);
                (text, cut || out.truncated)
            })
        });
        let (diff, diff_truncated) = full.transpose()?.unzip();
        let range = format!("{base}..HEAD");
        Ok(Report {
            status: truncate(&status(dir)?, 4000).0,
            commits: git(dir, &["log", "--oneline", "--no-color", "--max-count=20", &range])?,
            diff_stat: truncate(diff_stat.trim_end(), 4000).0,
            diff,
            diff_truncated,
        })
    })();
    let _ = std::fs::remove_file(scratch);
    result
}

/// Cuts a diff to about `max` characters by giving every file an equal share and passing on what
/// short files do not need. One generated file must not push the real change out of view.
fn share(diff: &str, max: usize) -> (String, bool) {
    if diff.chars().count() <= max {
        return (diff.to_owned(), false);
    }
    // Inside a file's diff every line starts with a marker, so this only matches headers.
    let mut starts: Vec<usize> = diff.match_indices("\ndiff --git ").map(|(i, _)| i + 1).collect();
    starts.insert(0, 0);
    let ends = starts.iter().skip(1).copied().chain([diff.len()]);
    let files: Vec<&str> = starts.iter().zip(ends).map(|(start, end)| &diff[*start..end]).collect();

    let mut lengths: Vec<usize> = files.iter().map(|f| f.chars().count()).collect();
    lengths.sort_unstable();
    let (mut left, mut limit) = (max, 0);
    for (i, length) in lengths.iter().enumerate() {
        limit = left / (lengths.len() - i);
        if *length > limit {
            break;
        }
        left -= length;
    }
    let mut out = String::new();
    for file in files {
        let (part, cut) = truncate(file, limit);
        out.push_str(&part);
        if cut {
            let rest = file[part.len()..].chars().count();
            out.push_str(&format!("\n[... {rest} more characters of this file]\n"));
        }
    }
    (out, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_large_file_does_not_hide_a_small_one() {
        let noise = format!("diff --git a/a.yml b/a.yml\n{}", "+x\n".repeat(5000));
        let real = "diff --git a/z.py b/z.py\n+def add(): ...\n";
        let all = format!("{noise}{real}");
        let (cut, truncated) = share(&all, 1000);
        assert!(truncated && cut.contains(real) && cut.contains("a/a.yml"));
        assert!(cut.contains("more characters of this file"));
        assert!(cut.chars().count() < 1100);
        assert_eq!(share(&all, all.len()), (all.clone(), false));
        assert_eq!(share(real, 0).0.lines().next(), Some(""));
    }
}
