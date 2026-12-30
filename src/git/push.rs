// What a push brings to its remote branch, and why the remote refuses one.

use std::path::Path;

use super::{
    git_command, git_output, git_output_bytes_until, task::connect_without_prompts, text_from_git,
    CommitHash,
};
use crate::background::Cancel;

// The branch a push takes to a remote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushTo {
    pub branch: String,
    pub remote: String,
    // the ref it is pushed to, in full
    pub target: String,
    pub force: bool,
}

impl PushTo {
    // A branch by its short name, any other ref in full.
    pub fn target_name(&self) -> &str {
        let target = &self.target;
        target.strip_prefix("refs/heads/").unwrap_or(target)
    }

    // "origin/main"
    pub fn label(&self) -> String {
        format!("{}/{}", self.remote, self.target_name())
    }

    pub fn refspec(&self) -> String {
        format!("refs/heads/{}:{}", self.branch, self.target)
    }

    // The commit the last fetch found the branch at on the remote.
    fn tip(&self, path: &Path) -> Option<CommitHash> {
        let branch = self.target.strip_prefix("refs/heads/")?;
        let tracked = format!("refs/remotes/{}/{branch}^{{commit}}", self.remote);
        let args = ["rev-parse", "--verify", "--quiet", &tracked];
        let out = git_output(path, &args).ok()?;
        Some(CommitHash::from(out.trim()))
    }

    // The commits between the branch and the remote one as last fetched; None when git can't tell
    // or `cancel` stopped it.
    pub fn commits(&self, path: &Path, cancel: &Cancel) -> Option<PushCommits> {
        let run = |args: &[&str]| {
            let out = git_output_bytes_until(path, args, cancel).ok()?;
            Some(text_from_git(&out))
        };
        let branch = format!("refs/heads/{}", self.branch);
        let count = |args: &[&str]| run(args)?.trim().parse::<usize>().ok();
        let remote_tip = self.tip(path);
        // to a branch it hasn't yet, those on none of its branches
        let known = match &remote_tip {
            Some(tip) => tip.as_str().to_string(),
            None => format!("--remotes={}", self.remote),
        };
        let ahead = count(&["rev-list", "--count", &branch, "--not", &known, "--"])?;
        let max = format!("--max-count={SHOWN_COMMITS}");
        let log = ["log", "-z", "--format=%h %s", &max, &branch, "--not"];
        let first = run(&[&log[..], &[&known, "--"]].concat())?;
        let lines = |out: &str| -> Vec<String> {
            let lines = out.split('\0').filter(|line| !line.is_empty());
            lines.map(String::from).collect()
        };
        let (mut behind, mut removed) = (0, vec![]);
        if let Some(tip) = &remote_tip {
            behind = count(&["rev-list", "--count", tip.as_str(), "--not", &branch, "--"])?;
            // without those the branch has rewritten, as a rebase leaves them
            let range = format!("{branch}...{}", tip.as_str());
            if behind > 0 {
                let log = ["log", "-z", "--format=%h %an: %s", "--cherry-pick"];
                removed = lines(&run(&[&log[..], &["--right-only", &range, "--"]].concat())?);
            }
        }
        Some(PushCommits {
            remote_tip,
            ahead,
            first: lines(&first),
            behind,
            removed,
        })
    }

    // Why the remote refused the push that failed, None when it didn't, like offline or by a hook.
    // Asked with dry runs, whose flags are meant for programs, unlike the words of the failure.
    pub fn refusal(&self, path: &Path) -> Option<PushRefusal> {
        let refused = |lease: &[&str]| {
            let mut cmd = git_command();
            cmd.args(["push", "--dry-run", "--porcelain", "--no-verify"])
                .args(lease)
                .args([&self.remote, &self.refspec()])
                .current_dir(path)
                .stdin(std::process::Stdio::null());
            connect_without_prompts(&mut cmd, path);
            let out = cmd.output().ok()?;
            let rejected = |line: &[u8]| line.starts_with(b"!\t");
            Some(out.stdout.split(|b| *b == b'\n').any(rejected))
        };
        if !self.force {
            return refused(&[])?.then_some(PushRefusal::Behind);
        }
        if refused(&[FORCE[0]])? {
            return Some(PushRefusal::Moved);
        }
        refused(&FORCE)?
            .then(|| self.commits(path, &Cancel::default()))
            .flatten()
            .map(PushRefusal::NeverHad)
    }
}

// Forced only when the remote branch is where the last fetch left it, and what it has there was
// once in the branch: a fetch in the background brings commits nobody looked at.
pub const FORCE: [&str; 2] = ["--force-with-lease", "--force-if-includes"];

// The commits to push listed, the rest counted.
pub const SHOWN_COMMITS: usize = 5;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushCommits {
    // where the last fetch left the remote branch, None when it isn't there
    pub remote_tip: Option<CommitHash>,
    // how many commits the push brings, and the newest: "a1b2c3d subject"
    pub ahead: usize,
    pub first: Vec<String>,
    // how many the remote branch has that the branch hasn't
    pub behind: usize,
    // those of them whose changes the branch hasn't under another hash: "a1b2c3d Ann: subject"
    pub removed: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PushRefusal {
    // the remote branch has commits the branch hasn't
    Behind,
    // the remote branch isn't where the last fetch left it
    Moved,
    // forced over commits fetched that were never in the branch
    NeverHad(PushCommits),
}

impl PushRefusal {
    pub fn message(&self, to: &PushTo) -> String {
        let (branch, remote) = (&to.branch, to.label());
        match self {
            PushRefusal::Behind => {
                format!("{remote} has commits {branch} hasn't, {branch} wasn't pushed: pull first")
            }
            PushRefusal::Moved => format!(
                "{remote} isn't where the last fetch left it, {branch} wasn't pushed: fetch first"
            ),
            PushRefusal::NeverHad(_) => {
                format!("{remote} has commits {branch} never had, {branch} wasn't pushed")
            }
        }
    }
}
