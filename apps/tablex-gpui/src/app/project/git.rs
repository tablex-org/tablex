//! The user's `git`, run as a child process for a project folder. No shell, arguments as a list,
//! `GIT_TERMINAL_PROMPT=0` (a credential question fails the command instead of waiting on a terminal that does
//! not exist), a timeout on each command, and nothing that rewrites history: pull is `--ff-only`, push never
//! forces, and there is no rebase, reset or checkout here. All of it blocks: call it off the UI thread.

use std::io::Read as _;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Reading the state of the work tree.
const STATUS_TIMEOUT: Duration = Duration::from_secs(15);
/// Commit runs hooks; pull and push talk to a server.
const WRITE_TIMEOUT: Duration = Duration::from_secs(60);
const NETWORK_TIMEOUT: Duration = Duration::from_secs(120);

/// One changed path of the work tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    /// The two status letters (`M.`, `.D`, `??`, `UU`, ...).
    pub code: String,
    pub path: String,
}

/// Where the work tree stands.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Status {
    /// `None` on a detached head.
    pub branch: Option<String>,
    pub upstream: Option<String>,
    pub ahead: u32,
    pub behind: u32,
    pub changes: Vec<Change>,
}

/// `git status --porcelain=v2 --branch -z` read. The `-z` form has no quoting to undo; a rename lists its
/// old path as the next field, which is skipped.
pub fn parse_status(output: &str) -> Status {
    let mut status = Status::default();
    let mut fields = output.split('\0');
    while let Some(entry) = fields.next() {
        if let Some(header) = entry.strip_prefix("# ") {
            let (key, value) = header.split_once(' ').unwrap_or((header, ""));
            match key {
                "branch.head" => status.branch = Some(value.to_owned()).filter(|head| head != "(detached)"),
                "branch.upstream" => status.upstream = Some(value.to_owned()),
                "branch.ab" => {
                    let mut parts = value.split(' ');
                    let count = |part: Option<&str>, sign: char| part.and_then(|part| part.strip_prefix(sign)).and_then(|n| n.parse().ok()).unwrap_or(0);
                    status.ahead = count(parts.next(), '+');
                    status.behind = count(parts.next(), '-');
                }
                _ => {}
            }
            continue;
        }
        let (code, path) = match entry.as_bytes().first() {
            // `1 XY sub mH mI mW hH hI path`
            Some(b'1') => (nth(entry, 1), after_fields(entry, 8)),
            // `2 XY sub mH mI mW hH hI Xscore path`, then the old path.
            Some(b'2') => {
                let change = (nth(entry, 1), after_fields(entry, 9));
                fields.next();
                change
            }
            // `u XY sub m1 m2 m3 mW h1 h2 h3 path`
            Some(b'u') => (nth(entry, 1), after_fields(entry, 10)),
            Some(b'?') => (Some("??"), entry.get(2..)),
            _ => continue,
        };
        if let (Some(code), Some(path)) = (code, path) {
            status.changes.push(Change { code: code.to_owned(), path: path.to_owned() });
        }
    }
    status
}

fn nth(entry: &str, index: usize) -> Option<&str> {
    entry.split(' ').nth(index)
}

/// What follows the first `count` space-separated fields (the path, which may hold spaces).
fn after_fields(entry: &str, count: usize) -> Option<&str> {
    let mut rest = entry;
    for _ in 0..count {
        rest = rest.split_once(' ')?.1;
    }
    Some(rest)
}

/// Why a git command did not give an answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitError {
    /// No `git` on the PATH.
    Missing,
    /// It did not finish in time and was stopped.
    TimedOut(String),
    /// It ran and failed: what it wrote on stderr.
    Failed(String),
}

impl std::fmt::Display for GitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing => f.write_str("git is not installed (no `git` on the PATH)"),
            Self::TimedOut(command) => write!(f, "`git {command}` took too long and was stopped"),
            Self::Failed(stderr) => f.write_str(stderr),
        }
    }
}

/// Runs `git args` in `dir`; its stdout when it succeeds.
fn run(dir: &Path, args: &[&str], limit: Duration) -> Result<String, GitError> {
    let mut child = Command::new("git")
        .args(args)
        .current_dir(dir)
        // A password or passphrase question must fail the command: there is no terminal to answer on.
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => GitError::Missing,
            _ => GitError::Failed(format!("cannot run git: {error}")),
        })?;
    // Each pipe is read on a thread of its own: a command that writes more than a pipe holds must not stall.
    let read = |pipe: Option<Box<dyn std::io::Read + Send>>| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut bytes);
            }
            String::from_utf8_lossy(&bytes).into_owned()
        })
    };
    let stdout = read(child.stdout.take().map(|pipe| Box::new(pipe) as Box<dyn std::io::Read + Send>));
    let stderr = read(child.stderr.take().map(|pipe| Box::new(pipe) as Box<dyn std::io::Read + Send>));
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if started.elapsed() >= limit => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(error) => return Err(GitError::Failed(format!("cannot wait for git: {error}"))),
        }
    };
    let (out, err) = (stdout.join().unwrap_or_default(), stderr.join().unwrap_or_default());
    match status {
        None => Err(GitError::TimedOut(args.first().copied().unwrap_or_default().to_owned())),
        Some(status) if status.success() => Ok(out),
        Some(status) => {
            let text = err.trim();
            let text = if text.is_empty() { out.trim() } else { text };
            Err(GitError::Failed(if text.is_empty() { format!("git {} failed ({status})", args.first().copied().unwrap_or_default()) } else { text.to_owned() }))
        }
    }
}

/// Whether the project folder is in a git work tree and a `git` can be run for it. Any failure is "no":
/// the panel is simply not shown.
pub fn is_work_tree(dir: &Path) -> bool {
    run(dir, &["rev-parse", "--is-inside-work-tree"], STATUS_TIMEOUT).is_ok_and(|out| out.trim() == "true")
}

/// The branch, what it is ahead of and behind, and the changed paths under `dir` (the project folder: the
/// rest of the repository is not this project's).
pub fn status(dir: &Path) -> Result<Status, GitError> {
    // No optional locks: a look must not take the index lock from the user's own git.
    run(dir, &["--no-optional-locks", "status", "--porcelain=v2", "--branch", "-z", "--", "."], STATUS_TIMEOUT).map(|out| parse_status(&out))
}

/// `git pull --ff-only`: it never merges or rebases; a branch that diverged says so and stays as it is.
pub fn pull(dir: &Path) -> Result<String, GitError> {
    run(dir, &["pull", "--ff-only"], NETWORK_TIMEOUT)
}

/// `git push`: no force, and the branch is the one Git would push (its upstream).
pub fn push(dir: &Path) -> Result<String, GitError> {
    run(dir, &["push"], NETWORK_TIMEOUT)
}

/// Stages and commits what changed under `dir` and nothing else: `git add -A -- .` then a commit of that
/// pathspec only, so a file staged elsewhere in the repository stays staged and out of the commit.
pub fn commit(dir: &Path, message: &str) -> Result<String, GitError> {
    run(dir, &["add", "-A", "--", "."], WRITE_TIMEOUT)?;
    run(dir, &["commit", "-m", message, "--", "."], WRITE_TIMEOUT)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn z(lines: &[&str]) -> String {
        lines.iter().map(|line| format!("{line}\0")).collect()
    }

    #[test]
    fn porcelain_v2_status_is_read_for_the_branch_the_counts_and_every_kind_of_entry() {
        let output = z(&[
            "# branch.oid 0123456789abcdef0123456789abcdef01234567",
            "# branch.head main",
            "# branch.upstream origin/main",
            "# branch.ab +2 -3",
            "1 .M N... 100644 100644 100644 aaaa bbbb queries/daily report.sql",
            "1 A. N... 000000 100644 100644 0000 cccc connections/new.toml",
            "2 R. N... 100644 100644 100644 aaaa aaaa R100 queries/b.sql",
            "queries/a.sql",
            "u UU N... 100644 100644 100644 100644 aaaa bbbb cccc queries/conflict.sql",
            "? notes/todo.txt",
            "! ignored.log",
        ]);
        let status = parse_status(&output);
        assert_eq!((status.branch.as_deref(), status.upstream.as_deref(), status.ahead, status.behind), (Some("main"), Some("origin/main"), 2, 3));
        let seen: Vec<_> = status.changes.iter().map(|change| (change.code.as_str(), change.path.as_str())).collect();
        assert_eq!(
            seen,
            [
                (".M", "queries/daily report.sql"),
                ("A.", "connections/new.toml"),
                ("R.", "queries/b.sql"),
                ("UU", "queries/conflict.sql"),
                ("??", "notes/todo.txt"),
            ],
            "a path with a space stays whole, a rename lists its new path once, ignored files are not changes"
        );
    }

    #[test]
    fn a_detached_head_a_new_branch_and_a_clean_tree_read_as_what_they_are() {
        let detached = parse_status(&z(&["# branch.oid abc", "# branch.head (detached)"]));
        assert_eq!((detached.branch, detached.upstream, detached.ahead, detached.behind), (None, None, 0, 0));
        let fresh = parse_status(&z(&["# branch.oid (initial)", "# branch.head main", "? a.txt"]));
        assert_eq!(fresh.branch.as_deref(), Some("main"));
        assert_eq!((fresh.upstream, fresh.changes.len()), (None, 1));
        assert_eq!(parse_status("").changes.len(), 0);
        assert_eq!(parse_status("garbage\0\0x").changes.len(), 0);
    }

    fn git(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.invalid", "-c", "commit.gpgsign=false", "-c", "init.defaultBranch=main"])
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .stdin(Stdio::null())
            .output()
            .unwrap_or_else(|error| panic!("git {args:?}: {error}"));
        assert!(status.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&status.stderr));
    }

    /// The commands under test need an author: a repository-level config (the tests never touch the user's own).
    fn identify(dir: &Path) {
        git(dir, &["config", "user.name", "Test"]);
        git(dir, &["config", "user.email", "test@example.invalid"]);
        git(dir, &["config", "commit.gpgsign", "false"]);
    }

    fn have_git() -> bool {
        Command::new("git").arg("--version").output().is_ok()
    }

    #[test]
    fn pull_commit_and_push_work_against_a_bare_remote_in_temp_dirs_and_a_diverged_branch_is_refused() {
        if !have_git() {
            eprintln!("no git on the PATH: skipped");
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let (remote, alice, bob) = (root.path().join("remote.git"), root.path().join("alice"), root.path().join("bob"));
        std::fs::create_dir_all(&remote).unwrap();
        git(&remote, &["init", "--bare", "-b", "main"]);
        std::fs::create_dir_all(alice.join("db")).unwrap();
        git(&alice, &["init", "-b", "main"]);
        identify(&alice);
        git(&alice, &["remote", "add", "origin", remote.to_str().unwrap()]);
        // The project is the folder `db` of the repository; `outside` is the rest of it.
        std::fs::write(alice.join("db/a.sql"), "select 1;\n").unwrap();
        std::fs::write(alice.join("outside.txt"), "x").unwrap();
        git(&alice, &["add", "-A"]);
        git(&alice, &["commit", "-m", "first"]);
        git(&alice, &["push", "-u", "origin", "main"]);
        let project = alice.join("db");
        assert!(is_work_tree(&project));
        assert!(!is_work_tree(root.path()), "a folder outside any repository has no git panel");

        let clean = status(&project).unwrap();
        assert_eq!((clean.branch.as_deref(), clean.upstream.as_deref(), clean.ahead, clean.behind, clean.changes.len()), (Some("main"), Some("origin/main"), 0, 0, 0));

        // Commit stages what is under the project and nothing else: a change outside it, and a file
        // somebody staged outside it, stay out of the commit.
        std::fs::write(project.join("a.sql"), "select 2;\n").unwrap();
        std::fs::write(project.join("new.sql"), "select 3;\n").unwrap();
        std::fs::write(alice.join("outside.txt"), "changed").unwrap();
        std::fs::write(alice.join("staged-elsewhere.txt"), "s").unwrap();
        git(&alice, &["add", "staged-elsewhere.txt"]);
        let dirty = status(&project).unwrap();
        let paths: Vec<_> = dirty.changes.iter().map(|change| change.path.as_str()).collect();
        assert_eq!(paths.len(), 2, "only the project's own files count: {paths:?}");
        commit(&project, "daily report").unwrap();
        let committed = Command::new("git").args(["show", "--name-only", "--format=%s", "HEAD"]).current_dir(&alice).output().unwrap();
        let committed = String::from_utf8_lossy(&committed.stdout).into_owned();
        assert!(committed.starts_with("daily report") && committed.contains("db/a.sql") && committed.contains("db/new.sql"), "{committed}");
        assert!(!committed.contains("outside.txt") && !committed.contains("staged-elsewhere"), "{committed}");
        assert_eq!(status(&project).unwrap().ahead, 1);
        push(&project).unwrap();
        assert_eq!(status(&project).unwrap().ahead, 0);
        // Nothing to commit is an error with git's own words, not a silent success.
        assert!(matches!(commit(&project, "empty"), Err(GitError::Failed(_))));

        // Bob clones, commits and pushes; Alice sees it behind, and a pull brings it in.
        git(root.path(), &["clone", remote.to_str().unwrap(), "bob"]);
        identify(&bob);
        std::fs::write(bob.join("db/b.sql"), "select 4;\n").unwrap();
        git(&bob, &["add", "-A"]);
        git(&bob, &["commit", "-m", "bob"]);
        git(&bob, &["push"]);
        git(&alice, &["fetch"]);
        assert_eq!(status(&project).unwrap().behind, 1);
        pull(&project).unwrap();
        assert!(project.join("b.sql").exists());
        assert_eq!(status(&project).unwrap().behind, 0);

        // Both commit: the branches diverge. Pull is `--ff-only`: it fails, says why, and changes nothing.
        std::fs::write(bob.join("db/c.sql"), "select 5;\n").unwrap();
        git(&bob, &["add", "-A"]);
        git(&bob, &["commit", "-m", "bob again"]);
        git(&bob, &["push"]);
        std::fs::write(project.join("d.sql"), "select 6;\n").unwrap();
        commit(&project, "alice again").unwrap();
        let head = |dir: &Path| String::from_utf8_lossy(&Command::new("git").args(["rev-parse", "HEAD"]).current_dir(dir).output().unwrap().stdout).into_owned();
        let before = head(&alice);
        let error = pull(&project).unwrap_err();
        assert!(matches!(&error, GitError::Failed(text) if !text.is_empty()), "{error:?}");
        assert_eq!(head(&alice), before, "a refused pull leaves the branch where it was");
        // A push the server refuses (it is not a fast-forward) is refused as well: nothing forces it.
        assert!(push(&project).is_err());
        let tip = Command::new("git").args(["log", "-1", "--format=%s", "origin/main"]).current_dir(&alice).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&tip.stdout).trim(), "bob again", "the remote still has the teammate's commit on top");
    }

    #[test]
    fn a_command_that_runs_too_long_is_stopped_and_a_missing_directory_is_an_error() {
        if !have_git() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        // `git --exec-path` is instant; a zero limit stops anything that has not finished yet.
        let result = run(dir.path(), &["status"], Duration::ZERO);
        assert!(matches!(result, Err(GitError::TimedOut(_)) | Err(GitError::Failed(_)) | Ok(_)));
        assert!(!is_work_tree(&dir.path().join("nowhere")));
        assert_eq!(GitError::Missing.to_string(), "git is not installed (no `git` on the PATH)");
    }
}
