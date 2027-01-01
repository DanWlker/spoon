// The repository: its commits and refs, and how they relate; what git does with them is in the
// modules below.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use jiff::ZonedDateTime;
use rustc_hash::{FxHashMap, FxHashSet};

mod conflict;
mod diff;
mod encoding;
mod history;
mod load;
mod local_changes;
mod push;
mod staged;
mod submodule;
mod task;

pub use conflict::{
    conflict_marker_size, conflict_side, is_conflict_marker, resolved_by_hand, Conflict,
    ConflictSide, ConflictWork, SideContent, MAX_CONFLICT_STEPS,
};
pub use diff::{
    ChangedGitlinks, CommitChanges, ConvertedPaths, DiffOf, DiffOptions, DiffWork, FileChange,
    LineCount, PatchDirection, Whitespace,
};
pub use history::{Blame, CommitTree, FileBlameResult, FileHistoryResult, FileRevision};
use load::parse_iso_date;
pub use load::{read_head_commit, refs_snapshot, GitFile, GitFiles, LoadOptions, Loaded};
use local_changes::LoadedFiles;
use local_changes::{load_local_changes, parse_name_status};
pub use local_changes::{
    Entry, FilesSnapshot, LocalChangeFile, LocalChangeStatus, LocalChanges, Seen,
};
pub use push::{PushCommits, PushRefusal, PushTo, FORCE, SHOWN_COMMITS};
pub use staged::StagedRisks;
use submodule::{load_submodules, SubmoduleRepositories};
pub use submodule::{submodule_gitlink_at, submodule_info};
use task::{
    check_attr, command_line_parts, git_output, git_output_bytes, git_output_bytes_until,
    git_output_with_status, git_run_until, index_entries, lock, output_result, run_logged,
    tree_entries, untracked_at, GITLINK,
};
pub use task::{
    command_log, fits_a_command_line, git_arg, git_bytes, git_command, is_binary, is_kept_byte,
    pathspec_parts, pathspecs, run_task, stash_args, text_from_git, todo_action, work_path,
    AfterTask, BranchStatus, CommitTemplate, GitArgs, GitCommand, GitTask, LoggedCommand,
    RunningTask, RunningTasks, WorkTree,
};

thread_local! {
    static SHORT_HASH_LEN: std::cell::Cell<usize> = const { std::cell::Cell::new(7) };
}

// How many characters of a hash are shown, for the repository the app shows, see
// `set_short_hash_len`; 7 on the other threads, whose errors only name a commit.
pub fn short_hash_len() -> usize {
    SHORT_HASH_LEN.get()
}

// Shows the hashes as long as git shows those of `repository`: by `core.abbrev`, else by how many
// objects it has.
pub fn set_short_hash_len(repository: &Repository) {
    SHORT_HASH_LEN.set(repository.short_hash_len);
}

// One allocation for all the copies of a hash, which the maps of parents, children and the graph's
// layout hold for each commit: a `String` each took about 80 bytes a copy.
#[derive(Debug, Default, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CommitHash(std::sync::Arc<str>);

impl CommitHash {
    // Its first characters, as many as git shows (`short_hash_len`), all of a shorter one.
    pub fn as_short_hash(&self) -> &str {
        self.0.get(..short_hash_len()).unwrap_or(&self.0)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<&str> for CommitHash {
    fn from(s: &str) -> Self {
        Self(s.into())
    }
}

#[derive(Debug, Default, Clone)]
pub struct Commit {
    pub commit_hash: CommitHash,
    pub author_name: String,
    pub author_email: String,
    pub author_date: ZonedDateTime,
    pub committer_name: String,
    pub committer_email: String,
    pub committer_date: ZonedDateTime,
    pub subject: String,
    pub body: String,
    pub parent_commit_hashes: Vec<CommitHash>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Ref {
    Tag {
        name: String,
        target: CommitHash,
    },
    Branch {
        name: String,
        target: CommitHash,
    },
    RemoteBranch {
        name: String,
        target: CommitHash,
    },
    Stash {
        name: String,
        message: String,
        target: CommitHash,
    },
}

impl Ref {
    pub fn name(&self) -> &str {
        match self {
            Ref::Tag { name, .. }
            | Ref::Branch { name, .. }
            | Ref::RemoteBranch { name, .. }
            | Ref::Stash { name, .. } => name,
        }
    }

    pub fn target(&self) -> &CommitHash {
        match self {
            Ref::Tag { target, .. }
            | Ref::Branch { target, .. }
            | Ref::RemoteBranch { target, .. }
            | Ref::Stash { target, .. } => target,
        }
    }

    // The name git takes for it alone, as a tag may have a branch's name: refs/heads/x,
    // refs/tags/x, or stash@{0}.
    pub fn git_name(&self) -> String {
        self.named()
            .map_or_else(|| self.name().to_string(), |n| n.full_name())
    }

    // Whether it is `named`, without making a `NamedRef` of it.
    pub fn is(&self, named: &NamedRef) -> bool {
        match (self, named) {
            (Ref::Branch { name, .. }, NamedRef::Branch(n))
            | (Ref::RemoteBranch { name, .. }, NamedRef::RemoteBranch(n))
            | (Ref::Tag { name, .. }, NamedRef::Tag(n)) => name == n,
            _ => false,
        }
    }

    // A branch, remote branch or tag; None for a stash.
    pub fn named(&self) -> Option<NamedRef> {
        match self {
            Ref::Branch { name, .. } => Some(NamedRef::Branch(name.clone())),
            Ref::RemoteBranch { name, .. } => Some(NamedRef::RemoteBranch(name.clone())),
            Ref::Tag { name, .. } => Some(NamedRef::Tag(name.clone())),
            Ref::Stash { .. } => None,
        }
    }
}

// A branch, remote branch or tag by its name: a ref to work on, unlike a stash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NamedRef {
    Branch(String),
    RemoteBranch(String),
    Tag(String),
}

impl NamedRef {
    pub fn name(&self) -> &str {
        match self {
            NamedRef::Branch(name) | NamedRef::RemoteBranch(name) | NamedRef::Tag(name) => name,
        }
    }

    // The name git can't take for another ref, as a branch and a tag may share a name.
    pub fn full_name(&self) -> String {
        match self {
            NamedRef::Branch(name) => format!("refs/heads/{name}"),
            NamedRef::RemoteBranch(name) => format!("refs/remotes/{name}"),
            NamedRef::Tag(name) => format!("refs/tags/{name}"),
        }
    }
}

// A revision to compare: HEAD, a commit, or a branch, remote branch or tag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rev {
    Head,
    Commit(CommitHash),
    Ref(NamedRef),
}

impl Rev {
    // The name git takes for it alone, a ref in full, see `NamedRef::full_name`.
    pub fn git_name(&self) -> String {
        match self {
            Rev::Head => "HEAD".into(),
            Rev::Commit(hash) => hash.as_str().into(),
            Rev::Ref(named) => named.full_name(),
        }
    }

    // As the graph and the sidebar show it.
    pub fn shown(&self) -> String {
        match self {
            Rev::Head => "HEAD".into(),
            Rev::Commit(hash) => hash.as_short_hash().into(),
            Rev::Ref(named) => named.name().into(),
        }
    }
}

// A stash, like "stash@{0}", what it says, and its commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stash {
    pub name: String,
    pub message: String,
    pub target: CommitHash,
}

impl Stash {
    // The number in its name, 2 for "stash@{2}"; None for a name that isn't one.
    pub fn index(&self) -> Option<usize> {
        let index = self.name.strip_prefix("stash@{")?.strip_suffix('}')?;
        index.parse().ok()
    }
}

// A branch on a remote: "origin" and "main" for origin/main.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RemoteBranch {
    pub remote: String,
    pub branch: String,
}

impl RemoteBranch {
    // The remote and the branch on it of a remote branch like "origin/main", one of `remotes`;
    // remote names may contain slashes, the longest matching one owns the branch.
    pub fn parse(remotes: &[String], name: &str) -> Option<RemoteBranch> {
        let remote = remotes
            .iter()
            .filter(|remote| name.starts_with(&format!("{remote}/")))
            .max_by_key(|remote| remote.len())?;
        Some(RemoteBranch {
            remote: remote.clone(),
            branch: name[remote.len() + 1..].to_string(),
        })
    }
}

impl std::fmt::Display for RemoteBranch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.remote, self.branch)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Head {
    // `target` is the commit checked out
    Branch { name: String, target: CommitHash },
    Detached { target: CommitHash },
    // a branch with no commits yet, as in a new repository
    Unborn { name: String },
    None,
}

// Named in the config and on the command line as chrono and topo.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, clap::ValueEnum, serde::Deserialize)]
pub enum SortCommit {
    #[default]
    #[value(name = "chrono")]
    #[serde(rename = "chrono")]
    Chronological,
    #[value(name = "topo")]
    #[serde(rename = "topo")]
    Topological,
}

pub(super) type ChildrenMap = FxHashMap<CommitHash, Vec<CommitHash>>;

pub(super) type RefMap = FxHashMap<CommitHash, Vec<Ref>>;

#[derive(Debug)]
pub struct Repository {
    // the top directory of the working tree (the repository itself when bare), which git
    // commands run in, since the paths they take and give are relative to it
    path: PathBuf,
    // where git keeps the files spoon reads, see `GitFiles`
    files: GitFiles,
    // the local changes last loaded, for the page bar to count and the local changes page to open
    // with, see `take_loaded_local_changes`
    loaded_local_changes: Mutex<LoadedFiles>,
    // why `git status` failed when loaded in a working tree, like a required filter failing, see
    // `local_changes_error`
    local_changes_error: Option<String>,
    // the fingerprint of the refs when loaded, see `refs_snapshot`
    refs_snapshot: Option<String>,
    // the operation stopped and waiting when loaded, see `operation_in_progress`
    operation: Option<Operation>,
    rebase_progress: Option<Progress>,
    // of the local branches when loaded, see `branch_tracking` and `branches_elsewhere`
    branches: LocalBranches,
    // the paths of the submodules tracked in the index when loaded (mode 160000)
    submodules: FxHashSet<String>,
    // the submodules' own repositories, loaded for the pages that show their commits
    submodule_repositories: SubmoduleRepositories,
    // in the order `git log` gave them, which the graph lays out; by hash in `commit_indices`
    // shared with the one replacing it on a reload, see `load_all_commits`
    commits: Vec<Arc<Commit>>,
    commit_indices: FxHashMap<CommitHash, usize>,
    // see `is_newest_only`
    newest_only: bool,

    children_map: ChildrenMap,

    ref_map: RefMap,
    head: Head,
    // the names of the remotes, sorted, as loaded
    remotes: Vec<String>,
    // the diff drivers converting files to text to diff them (`diff.<driver>.textconv`)
    textconv_drivers: Vec<String>,
    // the loaded commits on the history of HEAD, walked once asked for, see `head_history`
    head_history: std::sync::OnceLock<FxHashSet<CommitHash>>,
    // the order of the config when loaded, see `RefOrder`
    ref_order: RefOrder,
    // how many characters of a hash git shows, see `short_hash_len`
    short_hash_len: usize,
    // the names mapped by `.mailmap` when loaded, see `load_mailmap`
    mailmap: Option<Vec<u8>>,
    // see `Repository::read_commit_template`
    commit_template: Option<CommitTemplate>,
    // what a root commit is compared to, found when loaded, see `commit_base`; None for a
    // repository loaded for its graph only, see `load_graph`
    empty_tree: Option<String>,
}

impl Repository {
    // The hashes of `commits` as git shortens each, longer where another object starts alike; cut to
    // the same length when it can't, like for the commits of a submodule.
    pub fn short_hashes(&self, commits: &[CommitHash]) -> Vec<String> {
        let mut args = vec!["log", "--no-walk=unsorted", "--format=%h"];
        args.extend(commits.iter().map(CommitHash::as_str));
        let short = match fits_a_command_line(&args) {
            true => git_output(&self.path, &args).unwrap_or_default(),
            false => String::new(),
        };
        let short: Vec<String> = short.lines().map(String::from).collect();
        match short.len() == commits.len() {
            true => short,
            false => commits.iter().map(|c| c.as_short_hash().into()).collect(),
        }
    }

    // The names of the remotes when the repository was loaded, without running git, see
    // `remote_info` for those of now.
    pub fn remotes(&self) -> &[String] {
        &self.remotes
    }

    pub fn commit(&self, commit_hash: &CommitHash) -> Option<&Commit> {
        self.shared_commit(commit_hash).map(Arc::as_ref)
    }

    fn shared_commit(&self, commit_hash: &CommitHash) -> Option<&Arc<Commit>> {
        self.commit_indices
            .get(commit_hash)
            .map(|&index| &self.commits[index])
    }

    // Whether only its newest commits are loaded, for the app to start with while the others load,
    // see `LoadOptions::load_newest`. The children of a commit loaded are loaded too, as git lists
    // them before it, and so is whether HEAD has it; its parents may not be.
    pub fn is_newest_only(&self) -> bool {
        self.newest_only
    }

    // In the order `git log` gave them.
    pub fn all_commits(&self) -> &[Arc<Commit>] {
        &self.commits
    }

    // As loaded, borrowed: the graph's layout asks for each commit, several times.
    pub fn parents_hash(&self, commit_hash: &CommitHash) -> &[CommitHash] {
        self.commit(commit_hash)
            .map_or(&[], |commit| &commit.parent_commit_hashes)
    }

    pub fn children_hash(&self, commit_hash: &CommitHash) -> &[CommitHash] {
        self.children_map
            .get(commit_hash)
            .map_or(&[], Vec::as_slice)
    }

    // Borrowed: a search asks for those of each commit.
    pub fn refs(&self, commit_hash: &CommitHash) -> &[Ref] {
        self.ref_map.get(commit_hash).map_or(&[], Vec::as_slice)
    }

    // The message and commit of the stash `named`, as loaded.
    pub fn stash(&self, named: &str) -> Option<(&str, &CommitHash)> {
        self.ref_map.values().flatten().find_map(|r| match r {
            Ref::Stash {
                name,
                message,
                target,
            } if name == named => Some((message.as_str(), target)),
            _ => None,
        })
    }

    // The commit of the ref `named`, looked for in place: the sidebar asks on each key, with
    // tens of thousands of tags.
    pub fn ref_target(&self, named: &NamedRef) -> Option<&CommitHash> {
        self.ref_map
            .values()
            .flatten()
            .find(|r| r.is(named))
            .map(Ref::target)
    }

    pub fn all_refs(&self) -> Vec<&Ref> {
        self.ref_map.values().flatten().collect()
    }

    pub fn head(&self) -> &Head {
        &self.head
    }

    // The loaded commits on the history of HEAD, walked once.
    pub fn head_history(&self) -> &FxHashSet<CommitHash> {
        self.head_history.get_or_init(|| {
            let tip = self.head_commit();
            let mut history = FxHashSet::default();
            let mut pending: Vec<&CommitHash> = tip.iter().collect();
            while let Some(hash) = pending.pop() {
                if self.commit_indices.contains_key(hash) && history.insert(hash.clone()) {
                    pending.extend(self.parents_hash(hash));
                }
            }
            history
        })
    }

    pub fn remote_url(&self, remote: &str) -> Option<String> {
        git_output(&self.path, &["remote", "get-url", remote])
            .ok()
            .map(|url| url.trim().to_string())
    }

    // The branch checked out, None when HEAD is detached.
    pub fn current_branch(&self) -> Option<String> {
        match &self.head {
            Head::Branch { name, .. } | Head::Unborn { name } => Some(name.clone()),
            _ => None,
        }
    }

    // Where git keeps the files spoon reads, see `GitFiles`.
    pub fn git_files(&self) -> &GitFiles {
        &self.files
    }

    // The commit checked out, as loaded; None in a repository without commits.
    pub fn head_commit(&self) -> Option<CommitHash> {
        match &self.head {
            Head::Branch { target, .. } | Head::Detached { target } => Some(target.clone()),
            Head::Unborn { .. } | Head::None => None,
        }
    }

    // Orders commits as in the commit list, newest first, in one pass over the list;
    // commits not in it go last.
    pub fn sort_newest_first(&self, hashes: &mut [CommitHash]) {
        let position = |h: &CommitHash| self.commit_indices.get(h).copied().unwrap_or(usize::MAX);
        hashes.sort_by_cached_key(position);
    }

    // The parents of a commit, asked of git as they may not be loaded (with `--max-count`).
    pub fn parents_of(&self, commit: &str) -> std::result::Result<Vec<CommitHash>, String> {
        let out = git_output(
            &self.path,
            &["rev-list", "--parents", "-n", "1", commit, "--"],
        )?;
        Ok(out
            .split_whitespace()
            .skip(1)
            .map(CommitHash::from)
            .collect())
    }

    // How many commits HEAD is after `commit`, on the history of HEAD.
    pub fn count_after(&self, commit: &CommitHash) -> std::result::Result<usize, String> {
        // up to HEAD, which git takes when the end is left out
        let range = format!("{}..", commit.as_str());
        let out = git_output(&self.path, &["rev-list", "--count", &range, "--"])?;
        out.trim().parse().map_err(|e| format!("{e}"))
    }

    // The upstream of the current branch, like "origin/main", when it has the commit: rewriting
    // the commit then needs a force push.
    pub fn upstream_containing(&self, commit: &str) -> Option<String> {
        let upstream = git_output(
            &self.path,
            &["rev-parse", "--symbolic-full-name", "@{upstream}"],
        )
        .ok()?;
        let contains = format!("--contains={commit}");
        let args = [
            "for-each-ref",
            &contains,
            "--format=%(refname:short)",
            upstream.trim(),
        ];
        let found = git_output(&self.path, &args).ok()?;
        Some(found.trim().to_string()).filter(|b| !b.is_empty())
    }

    // The local branches of `names` whose last commit is neither in HEAD nor on another branch,
    // local or remote, but those of `names` and `upstreams`, which are deleted with them: their
    // commits are lost.
    // Two git commands whatever the number of branches: their tips, then the commits only they
    // have; a tip among them is lost. All of them when git fails, to warn rather than not.
    pub fn unmerged_branches(&self, names: &[String], upstreams: &[RemoteBranch]) -> Vec<String> {
        if names.is_empty() {
            return vec![];
        }
        // the full names, a tag may have the same short one
        let full: Vec<String> = names.iter().map(|n| format!("refs/heads/{n}")).collect();
        let mut args = vec!["rev-parse".to_string()];
        args.extend(full.iter().cloned());
        let tips = self.git_lines(&args);
        let mut args = vec!["rev-list".to_string()];
        args.extend(full);
        args.push("--not".into());
        // an unborn HEAD has no commits to keep
        if !matches!(self.head, Head::Unborn { .. } | Head::None) {
            args.push("HEAD".into());
        }
        // the other branches; a ref name can't hold a glob character, see git-check-ref-format
        args.extend(names.iter().map(|n| format!("--exclude={n}")));
        args.push("--branches".into());
        for upstream in upstreams {
            args.push(format!("--exclude={upstream}"));
            // it names a branch of the remote, maybe this one
            args.push(format!("--exclude={}/HEAD", upstream.remote));
        }
        args.extend(["--remotes".into(), "--".into()]);
        let (Some(tips), Some(only)) = (tips, self.git_lines(&args)) else {
            return names.to_vec();
        };
        let only: FxHashSet<&str> = only.iter().map(String::as_str).collect();
        names
            .iter()
            .zip(&tips)
            .filter(|(_, tip)| only.contains(tip.as_str()))
            .map(|(name, _)| name.clone())
            .collect()
    }

    // The lines git prints for `args`; None when it fails.
    fn git_lines(&self, args: &[String]) -> Option<Vec<String>> {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = git_output(&self.path, &args).ok()?;
        Some(out.lines().map(String::from).collect())
    }

    // The commit a revision like "HEAD~2" names.
    pub fn resolve(&self, revision: &str) -> Option<CommitHash> {
        let revision = format!("{revision}^{{commit}}");
        git_output(&self.path, &["rev-parse", "--verify", "--quiet", &revision])
            .ok()
            .map(|hash| CommitHash::from(hash.trim()))
    }

    // The commits after `base` (all of them when None) up to HEAD, with their parents.
    pub fn commits_after(
        &self,
        base: Option<&CommitHash>,
    ) -> std::result::Result<FxHashMap<CommitHash, Vec<CommitHash>>, String> {
        let exclude = base.map(|base| format!("^{}", base.as_str()));
        let mut args = vec!["rev-list", "--parents", "HEAD"];
        args.extend(exclude.as_deref());
        args.push("--");
        let out = git_output(&self.path, &args)?;
        Ok(out
            .lines()
            .filter_map(|line| {
                let mut hashes = line.split_whitespace().map(CommitHash::from);
                Some((hashes.next()?, hashes.collect()))
            })
            .collect())
    }

    // The operation stopped (on a conflict, or to edit a commit) and waiting to be finished, if
    // any, as loaded.
    pub fn operation_in_progress(&self) -> Option<Operation> {
        self.operation
    }

    // The step the rebase waiting is at; None without one, or stopped before its first.
    pub fn rebase_progress(&self) -> Option<Progress> {
        self.rebase_progress
    }

    pub fn local_branches(&self) -> &LocalBranches {
        &self.branches
    }

    pub fn ref_order(&self) -> &RefOrder {
        &self.ref_order
    }

    // The commits each local branch with an upstream has that it lacks (ahead, to push) and the
    // other way round (behind, to pull), by branch name.
    pub fn branch_tracking(&self) -> &FxHashMap<String, Tracking> {
        &self.branches.tracking
    }

    // The local branches checked out in another worktree, which git neither checks out here nor
    // moves.
    pub fn branches_elsewhere(&self) -> &FxHashSet<String> {
        &self.branches.elsewhere
    }

    // The local branches a rebase of the one checked out onto `onto` goes past, which it leaves at
    // the commits it replaces unless it updates them too (`--update-refs`), like those of a stack.
    pub fn branches_between(&self, onto: &str) -> Vec<String> {
        let args = [
            "for-each-ref",
            "--format=%(refname)",
            "--merged=HEAD",
            &format!("--no-merged={onto}"),
            "refs/heads",
        ];
        // none when git fails: the rebase is offered as without them
        let refs = git_output(&self.path, &args).unwrap_or_default();
        let current = self.current_branch();
        refs.lines()
            .filter_map(|name| name.strip_prefix("refs/heads/"))
            .filter(|name| Some(*name) != current.as_deref())
            .filter(|name| !self.branches_elsewhere().contains(*name))
            .map(String::from)
            .collect()
    }

    // The fingerprint of the refs as loaded, see `refs_snapshot`.
    pub fn refs_snapshot(&self) -> Option<&str> {
        self.refs_snapshot.as_deref()
    }

    // The remotes, local branches and their upstreams, to fetch, pull and push with.
    pub fn remote_info(&self) -> RemoteInfo {
        // the remotes and the settings of pulling, in one call, the booleans as git reads them
        let pattern = concat!(
            r"^(remote\..*\.(url|prune)|fetch\.prune|(pull|merge)\.ff|push\.default|",
            r"remote\.pushdefault|branch\..*\.(pushremote|mergeoptions)|rebase\.rebasemerges|",
            r"(pull|branch\..*)\.rebase|(rebase|merge|pull)\.autostash)$"
        );
        let args = [
            "config",
            "-z",
            "--type=bool-or-str",
            "--get-regexp",
            pattern,
        ];
        let config = git_output(&self.path, &args).unwrap_or_default();
        let mut remotes = vec![];
        let mut settings = FxHashMap::default();
        for entry in config.split('\0').filter(|e| !e.is_empty()) {
            // a key, then its value on the next line (none for a boolean set by its name alone)
            let (key, value) = entry.split_once('\n').unwrap_or((entry, "true"));
            match key
                .strip_prefix("remote.")
                .and_then(|k| k.strip_suffix(".url"))
            {
                Some(remote) if !remotes.iter().any(|r| r == remote) => {
                    remotes.push(remote.to_string())
                }
                Some(_) => {}
                // the last value wins, like `git config --get`
                None => {
                    settings.insert(key.to_string(), value.to_string());
                }
            }
        }
        remotes.sort();
        let setting = |key: &str| settings.get(key).map(String::as_str);

        // the branch's own setting comes before the one for all
        let current_branch = self.current_branch();
        let of_branch = |name: &str| {
            let branch = current_branch.as_ref()?;
            setting(&format!("branch.{branch}.{name}"))
        };
        // "merges" and "interactive" rebase too, the latter as git rebases without an editor
        let rebase = of_branch("rebase")
            .or(setting("pull.rebase"))
            .filter(|v| parse_git_bool(v) != Some(false));
        // it may say how as text, like "rebase-cousins"
        let keeps_merges =
            setting("rebase.rebasemerges").is_some_and(|v| parse_git_bool(v) != Some(false));
        let options = MergeConfig::of(of_branch("mergeoptions"), setting("merge.ff"));
        let pull_type = match (setting("pull.ff").and_then(FastForward::of_config), rebase) {
            // before pull.rebase, for git too
            (Some(FastForward::Only), _) => PullType::FastForwardOnly,
            (_, Some("merges" | "m")) => PullType::RebaseMerges,
            (_, Some(_)) if keeps_merges => PullType::RebaseMerges,
            (_, Some(_)) => PullType::Rebase,
            (ff, None) => match ff.unwrap_or(options.fast_forward) {
                FastForward::Allowed => PullType::FastForward,
                FastForward::Never => PullType::MergeCommit,
                FastForward::Only => PullType::FastForwardOnly,
            },
        };
        let push_remotes = settings
            .iter()
            .filter_map(|(key, remote)| {
                let branch = key.strip_prefix("branch.")?.strip_suffix(".pushremote")?;
                Some((branch.to_string(), remote.clone()))
            })
            .collect();

        // the branches of the remotes and the local ones with their upstreams, in one call
        let format = "--format=%(refname)%00%(upstream:remotename)%00%(upstream:remoteref)";
        let refs = git_output(
            &self.path,
            &["for-each-ref", format, "refs/heads", "refs/remotes"],
        )
        .unwrap_or_default();
        let mut remote_branches: FxHashMap<String, Vec<String>> = FxHashMap::default();
        let mut branches = vec![];
        let mut upstreams = FxHashMap::default();
        for line in refs.lines() {
            let parts: Vec<&str> = line.split('\0').collect();
            let [refname, remote, remote_ref] = parts[..] else {
                continue;
            };
            if let Some(name) = refname.strip_prefix("refs/heads/") {
                branches.push(name.to_string());
                if let Some(branch) = remote_ref.strip_prefix("refs/heads/") {
                    if !remote.is_empty() {
                        let upstream = RemoteBranch {
                            remote: remote.to_string(),
                            branch: branch.to_string(),
                        };
                        upstreams.insert(name.to_string(), upstream);
                    }
                }
            } else if let Some(name) = refname.strip_prefix("refs/remotes/") {
                if let Some(RemoteBranch { remote, branch }) = RemoteBranch::parse(&remotes, name) {
                    if branch != "HEAD" {
                        remote_branches.entry(remote).or_default().push(branch);
                    }
                }
            }
        }

        // the remote's own setting comes before the one for all
        let prunes = |remote: &&String| {
            setting(&format!("remote.{remote}.prune"))
                .or(setting("fetch.prune"))
                .and_then(parse_git_bool)
                == Some(true)
        };
        RemoteInfo {
            current_branch,
            pruned: remotes.iter().filter(prunes).cloned().collect(),
            remotes,
            remote_branches,
            branches,
            upstreams,
            push_remotes,
            push_default_remote: setting("remote.pushdefault").map(String::from),
            pushes_same_name: setting("push.default") == Some("current"),
            pull_type,
            keeps_merges,
            pull_auto_stash: setting("pull.autostash").and_then(parse_git_bool),
            // rebasing stashes unless told not to, like lazygit, which always does
            rebase_auto_stash: setting("rebase.autostash").and_then(parse_git_bool) != Some(false),
            merge_auto_stash: setting("merge.autostash").and_then(parse_git_bool) == Some(true),
        }
    }

    // The editor git opens, which the shell runs: `$GIT_EDITOR`, `core.editor`, `$VISUAL`,
    // `$EDITOR`, else the one git was built with, vi.
    pub fn editor(&self) -> String {
        git_output(&self.path, &["var", "GIT_EDITOR"])
            .map_or_else(|_| "vi".into(), |editor| editor.trim().to_string())
    }

    // How merging into the branch checked out merges by the config, see `MergeConfig`.
    pub fn merge_config(&self) -> MergeConfig {
        let options = self
            .current_branch()
            .and_then(|branch| self.config(&format!("branch.{branch}.mergeOptions")));
        MergeConfig::of(options.as_deref(), self.config("merge.ff").as_deref())
    }

    // Whether git can merge `source` into HEAD without a merge commit: one is in the history of
    // the other.
    pub fn can_fast_forward(&self, source: &str) -> bool {
        let is_ancestor = |of: &str, by: &str| {
            git_output(&self.path, &["merge-base", "--is-ancestor", of, by]).is_ok()
        };
        is_ancestor("HEAD", source) || is_ancestor(source, "HEAD")
    }

    // A git config value of the repository, None when it is not set; a boolean as git reads it,
    // "true" or "false", see `parse_git_bool`.
    pub fn config(&self, key: &str) -> Option<String> {
        git_output(&self.path, &["config", "--type=bool-or-str", "--get", key])
            .ok()
            .map(|v| v.trim().to_string())
    }

    // A number of the git config, None when it is not set (or not a number).
    pub fn config_number(&self, key: &str) -> Option<usize> {
        let value = git_output(&self.path, &["config", "--type=int", "--get", key]).ok()?;
        value.trim().parse().ok()
    }

    // Whether git signs the commits or tags it makes, which may ask for a passphrase in the
    // terminal (a pinentry like pinentry-curses).
    pub fn signs(&self) -> bool {
        self.config_bool("commit.gpgSign") == Some(true)
            || self.config_bool("tag.gpgSign") == Some(true)
    }

    // A boolean git config value, None when it is not set (or not a boolean).
    pub fn config_bool(&self, key: &str) -> Option<bool> {
        self.config(key).as_deref().and_then(parse_git_bool)
    }

    // The top directory of the working tree, which file paths of local changes are relative to.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

// A boolean of git's config as git gave it (`--type=bool-or-str`), None for another value: git
// reads them, "yes", "on", any number or a key alone, see the project's rule on git's files.
pub fn parse_git_bool(value: &str) -> Option<bool> {
    match value {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

// The step a rebase is at, from 1, of how many: its commits, and the commands between them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    pub step: usize,
    pub steps: usize,
}

// An operation that can stop on conflicts, leaving the repository in the middle of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    Rebase,
    Merge,
    CherryPick,
    Revert,
}

impl Operation {
    pub fn name(self) -> &'static str {
        match self {
            Operation::Rebase => "rebase",
            Operation::Merge => "merge",
            Operation::CherryPick => "cherry-pick",
            Operation::Revert => "revert",
        }
    }

    // A rebase goes on with its own commits, the others are finished by committing.
    pub fn continues_without_commit(self) -> bool {
        self == Operation::Rebase
    }
}

#[derive(Debug, Default, Clone)]
pub struct RemoteInfo {
    pub current_branch: Option<String>,
    pub remotes: Vec<String>,
    // those whose branches gone from them a fetch removes here, by the config
    pub pruned: Vec<String>,
    // the branches of each remote, without the remote name
    pub remote_branches: FxHashMap<String, Vec<String>>,
    pub branches: Vec<String>,
    // local branch -> (remote, branch on the remote)
    pub upstreams: FxHashMap<String, RemoteBranch>,
    // where branches are pushed by the config, when not to their upstream's remote
    // (`branch.<name>.pushRemote`), and those without one of their own (`remote.pushDefault`)
    pub push_remotes: FxHashMap<String, String>,
    pub push_default_remote: Option<String>,
    // whether they are pushed to a branch of their own name, not to their upstream (`push.default`)
    pub pushes_same_name: bool,
    // how pulling the branch checked out goes by the config
    pub pull_type: PullType,
    // whether every rebase keeps the merge commits (`rebase.rebaseMerges`)
    pub keeps_merges: bool,
    // whether pulling stashes local changes, else when rebasing and when merging
    pub pull_auto_stash: Option<bool>,
    pub rebase_auto_stash: bool,
    pub merge_auto_stash: bool,
}

impl RemoteInfo {
    // The upstream remote of `branch`, else origin, else the first one; None without remotes.
    pub fn default_remote(&self, branch: Option<&str>) -> Option<&String> {
        branch
            .and_then(|branch| self.upstreams.get(branch))
            .map(|upstream| &upstream.remote)
            .filter(|remote| self.remotes.contains(remote))
            .or_else(|| self.remotes.iter().find(|r| *r == "origin"))
            .or_else(|| self.remotes.first())
    }

    // Where `branch` is pushed by the config, else its `default_remote`.
    pub fn push_remote(&self, branch: &str) -> Option<&String> {
        self.push_setting(branch)
            .map(|(_, remote)| remote)
            .filter(|remote| self.remotes.contains(remote))
            .or_else(|| self.default_remote(Some(branch)))
    }

    // The setting saying where `branch` is pushed, when it isn't one of the remotes: a URL, or the
    // name of one removed.
    pub fn push_elsewhere(&self, branch: &str) -> Option<String> {
        self.push_setting(branch)
            .filter(|(_, remote)| !self.remotes.contains(remote))
            .map(|(key, _)| key)
    }

    fn push_setting(&self, branch: &str) -> Option<(String, &String)> {
        let own = self.push_remotes.get(branch);
        own.map(|remote| (format!("branch.{branch}.pushRemote"), remote))
            .or_else(|| {
                let remote = self.push_default_remote.as_ref()?;
                Some(("remote.pushDefault".into(), remote))
            })
    }

    // Whether pulling stashes local changes by default, by the config of how it pulls.
    pub fn auto_stash(&self, pull: PullType) -> bool {
        self.pull_auto_stash.unwrap_or(match pull.rebases() {
            true => self.rebase_auto_stash,
            false => self.merge_auto_stash,
        })
    }
}

// How a pull brings the commits of the remote branch in.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum PullType {
    #[default]
    FastForward,
    MergeCommit,
    FastForwardOnly,
    Rebase,
    RebaseMerges,
}

impl PullType {
    pub fn rebases(self) -> bool {
        matches!(self, PullType::Rebase | PullType::RebaseMerges)
    }
}

// Whether a merge that needs no merge commit makes one.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum FastForward {
    #[default]
    Allowed,
    Never,
    // only merges needing none
    Only,
}

impl FastForward {
    // Of a value of `merge.ff` or `pull.ff`.
    fn of_config(value: &str) -> Option<Self> {
        match value {
            "only" => Some(FastForward::Only),
            value => parse_git_bool(value).map(|allowed| match allowed {
                true => FastForward::Allowed,
                false => FastForward::Never,
            }),
        }
    }
}

// How merging into a branch goes by `branch.<name>.mergeOptions`, and `merge.ff` where they don't
// say.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct MergeConfig {
    pub fast_forward: FastForward,
    pub squash: bool,
    pub no_commit: bool,
}

impl MergeConfig {
    fn of(options: Option<&str>, merge_ff: Option<&str>) -> Self {
        let mut config = MergeConfig {
            fast_forward: merge_ff
                .and_then(FastForward::of_config)
                .unwrap_or_default(),
            ..Default::default()
        };
        // the last of several wins
        for option in options.unwrap_or_default().split_whitespace() {
            match option {
                "--ff" => config.fast_forward = FastForward::Allowed,
                "--no-ff" => config.fast_forward = FastForward::Never,
                "--ff-only" => config.fast_forward = FastForward::Only,
                "--squash" | "--no-squash" => config.squash = option == "--squash",
                "--no-commit" | "--commit" => config.no_commit = option == "--no-commit",
                _ => {}
            }
        }
        config
    }
}

// The place of each ref, by its full name, in the order `branch.sort` and `tag.sort` give the
// branches, the remote ones too, and the tags; None where it isn't set (or git refuses it).
#[derive(Debug, Default, Clone)]
pub struct RefOrder {
    pub branches: Option<FxHashMap<String, usize>>,
    pub tags: Option<FxHashMap<String, usize>>,
}

// What the sidebar shows of the local branches beside their names.
#[derive(Debug, Default, Clone)]
pub struct LocalBranches {
    // the upstream of each one having one
    pub tracking: FxHashMap<String, Tracking>,
    // those checked out in another worktree
    pub elsewhere: FxHashSet<String>,
}

// A local branch's upstream, like "origin/main", and how many commits the branch is ahead of it
// and behind it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tracking {
    pub upstream: String,
    pub state: TrackState,
}

// How a branch stands against its upstream: how far ahead and behind, or its upstream gone from
// the remote, as git says after a fetch pruned it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackState {
    Counts { ahead: usize, behind: usize },
    Gone,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::load::load_branches;

    #[test]
    fn test_unmerged_branches() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let git = crate::test_support::git::GitRepository::new(path);
        git.init();
        git.commit("init", "2024-01-01");
        // behind HEAD, ahead of it, and ahead of it but also on another branch
        git_output(path, &["branch", "behind"]).unwrap();
        git.commit("second", "2024-01-02");
        git.checkout_b("ahead");
        git.commit("third", "2024-01-03");
        git_output(path, &["branch", "copy"]).unwrap();
        // and ahead of it, only pushed, with no upstream set
        git.checkout_b("pushed");
        git.commit("fourth", "2024-01-04");
        git_output(path, &["update-ref", "refs/remotes/origin/pushed", "HEAD"]).unwrap();
        git.checkout("master");
        let repository = Repository::load(path, SortCommit::Chronological, None).unwrap();

        let names = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        let unmerged = |n: &[&str]| repository.unmerged_branches(&names(n), &[]);
        assert_eq!(
            unmerged(&["behind", "ahead", "pushed"]),
            Vec::<String>::new()
        );
        git_output(path, &["update-ref", "-d", "refs/remotes/origin/pushed"]).unwrap();
        assert_eq!(unmerged(&["pushed"]), ["pushed"]);
        // deleted together, the other branches having them go too
        let all = ["ahead", "copy", "pushed"];
        assert_eq!(unmerged(&all), all);

        // at a detached HEAD, which has its commits: `--merged` took the format for its commit,
        // so failed, and no branch was ever merged into HEAD
        git_output(path, &["checkout", "-q", "--detach"]).unwrap();
        git.commit("fifth", "2024-01-05");
        git_output(path, &["branch", "topic"]).unwrap();
        assert_eq!(unmerged(&["topic"]), Vec::<String>::new());
    }

    // The settings are read as git reads them, asked of it: a boolean may be any number, and a
    // key alone true; `merge.autostash = 2` read as unset didn't offer to stash.
    #[test]
    fn test_settings_read_as_git_reads_them() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let git = crate::test_support::git::GitRepository::new(path);
        git.init();
        git.commit("init", "2024-01-01");
        let config = |args: &[&str]| git_output(path, &[&["config"], args].concat()).unwrap();
        config(&["merge.autostash", "2"]);
        config(&["rebase.autostash", "off"]);
        config(&["pull.rebase", "merges"]);
        config(&["merge.ff", "only"]);
        config(&["commit.gpgSign", "yes"]);
        let repository = Repository::load(path, SortCommit::Chronological, None).unwrap();
        let info = repository.remote_info();
        assert!(info.merge_auto_stash && !info.rebase_auto_stash && info.pull_type.rebases());
        assert_eq!(repository.config("merge.ff").as_deref(), Some("only"));
        assert_eq!(repository.config_bool("commit.gpgSign"), Some(true));
        config(&["merge.ff", "No"]);
        assert_eq!(repository.config("merge.ff").as_deref(), Some("false"));
    }

    // How pulling, pushing and merging go by the config, as git picks among its settings.
    #[test]
    fn test_defaults_of_the_config() {
        use FastForward::*;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let git = crate::test_support::git::GitRepository::new(path);
        git.init();
        git.commit("init", "2024-01-01");
        git_output(path, &["checkout", "-q", "-B", "main"]).unwrap();
        for remote in ["origin", "fork"] {
            git_output(path, &["remote", "add", remote, "/nowhere"]).unwrap();
        }
        let repository = Repository::load(path, SortCommit::Chronological, None).unwrap();
        // the settings, on top of git's own, each time
        let with = |settings: &[(&str, &str)]| {
            for (key, value) in settings {
                git_output(path, &["config", key, value]).unwrap();
            }
            let found = (repository.remote_info(), repository.merge_config());
            for (key, _) in settings {
                git_output(path, &["config", "--unset", key]).unwrap();
            }
            found
        };
        let pulls = |settings: &[(&str, &str)]| with(settings).0.pull_type;
        assert_eq!(pulls(&[]), PullType::FastForward);
        assert_eq!(pulls(&[("pull.ff", "only")]), PullType::FastForwardOnly);
        assert_eq!(pulls(&[("pull.ff", "false")]), PullType::MergeCommit);
        assert_eq!(pulls(&[("merge.ff", "false")]), PullType::MergeCommit);
        let both = [("merge.ff", "false"), ("pull.ff", "true")];
        assert_eq!(pulls(&both), PullType::FastForward);
        assert_eq!(pulls(&[("pull.rebase", "true")]), PullType::Rebase);
        assert_eq!(pulls(&[("pull.rebase", "interactive")]), PullType::Rebase);
        assert_eq!(pulls(&[("pull.rebase", "merges")]), PullType::RebaseMerges);
        let own = [("pull.rebase", "merges"), ("branch.main.rebase", "false")];
        assert_eq!(pulls(&own), PullType::FastForward);
        let both = [("pull.rebase", "true"), ("pull.ff", "only")];
        assert_eq!(pulls(&both), PullType::FastForwardOnly);
        let both = [("pull.rebase", "true"), ("rebase.rebaseMerges", "true")];
        assert_eq!(pulls(&both), PullType::RebaseMerges);

        let stashes = |settings: &[(&str, &str)]| {
            let info = with(settings).0;
            [PullType::Rebase, PullType::FastForward].map(|how| info.auto_stash(how))
        };
        assert_eq!(stashes(&[]), [true, false]);
        assert_eq!(stashes(&[("pull.autoStash", "true")]), [true, true]);
        let both = [("pull.autoStash", "false"), ("rebase.autoStash", "true")];
        assert_eq!(stashes(&both), [false, false]);

        let pushes = |settings: &[(&str, &str)]| {
            let info = with(settings).0;
            (info.push_remote("main").cloned(), info.pushes_same_name)
        };
        assert_eq!(pushes(&[]), (Some("origin".into()), false));
        let fork = [("remote.pushDefault", "fork"), ("push.default", "current")];
        assert_eq!(pushes(&fork), (Some("fork".into()), true));
        let own = [
            ("remote.pushDefault", "fork"),
            ("branch.main.pushRemote", "origin"),
        ];
        assert_eq!(pushes(&own), (Some("origin".into()), false));

        let merges = |settings: &[(&str, &str)]| with(settings).1;
        assert_eq!(merges(&[]), MergeConfig::default());
        assert_eq!(merges(&[("merge.ff", "only")]).fast_forward, Only);
        let own = [
            ("merge.ff", "only"),
            ("branch.main.mergeOptions", "--log --no-ff --no-commit"),
        ];
        let expected = MergeConfig {
            fast_forward: Never,
            squash: false,
            no_commit: true,
        };
        assert_eq!(merges(&own), expected);
    }

    // The short hashes are as long as git's, longer where git makes them so when copied.
    #[test]
    fn test_short_hashes_as_git_shortens_them() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let git = crate::test_support::git::GitRepository::new(path);
        git.init();
        git.commit("one", "2024-01-01");
        git.commit("two", "2024-01-02");
        git_output(path, &["config", "core.abbrev", "12"]).unwrap();
        let repository = Repository::load(path, SortCommit::Chronological, None).unwrap();
        assert_eq!(repository.short_hash_len, 12);
        let commits = repository.all_commits().iter();
        let hashes: Vec<CommitHash> = commits.map(|c| c.commit_hash.clone()).collect();
        // asked of git now
        git_output(path, &["config", "core.abbrev", "9"]).unwrap();
        let short: Vec<String> = hashes.iter().map(|h| h.as_str()[..9].into()).collect();
        assert_eq!(repository.short_hashes(&hashes), short);
        // one git doesn't have, like a submodule's
        let missing = CommitHash::from("1234567890123456789012345678901234567890");
        assert_eq!(repository.short_hashes(&[missing]), ["1234567"]);
    }

    #[test]
    fn test_editor_as_git_picks_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        crate::test_support::git::GitRepository::new(path).init();
        let repository = Repository::load(path, SortCommit::Chronological, None).unwrap();
        git_output(path, &["config", "core.editor", "ed --wait"]).unwrap();
        assert_eq!(repository.editor(), "ed --wait");
    }

    #[test]
    fn test_push_fetch_and_remote_info() {
        use crate::test_support::git::GitRepository;

        let dir = tempfile::tempdir().unwrap();
        let remote = dir.path().join("remote.git");
        let work = dir.path().join("work");
        std::fs::create_dir(&work).unwrap();
        git_output(dir.path(), &["init", "-q", "--bare", "remote.git"]).unwrap();
        let repo = GitRepository::new(&work);
        repo.init();
        repo.commit("first", "2024-01-01");
        git_output(
            &work,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        )
        .unwrap();

        let run = |command, args: &[&str]| {
            run_task(
                &work,
                &GitTask::new(command, args, String::new(), String::new()),
            )
        };
        let push = [
            "--set-upstream",
            "origin",
            "refs/heads/master:refs/heads/main",
        ];
        run(GitCommand::Push, &push).unwrap();
        run(GitCommand::Fetch, &["--all"]).unwrap();

        let repository = Repository::load(&work, SortCommit::Chronological, None).unwrap();
        let info = repository.remote_info();
        assert_eq!(info.current_branch.as_deref(), Some("master"));
        assert_eq!(info.remotes, vec!["origin"]);
        assert_eq!(info.branches, vec!["master"]);
        assert_eq!(info.remote_branches["origin"], vec!["main"]);
        assert_eq!(info.upstreams["master"].to_string(), "origin/main");
        // unset, rebasing stashes and merging doesn't; set, they follow it
        assert!(info.rebase_auto_stash && !info.merge_auto_stash);
        git_output(&work, &["config", "rebase.autoStash", "false"]).unwrap();
        assert!(!repository.remote_info().rebase_auto_stash);

        // the reason is reported, not the hints after it
        let err = run(GitCommand::Fetch, &["nowhere"]).unwrap_err();
        assert!(err.starts_with("git fetch failed: fatal:"), "{err}");

        // in sync, then two commits to push and, once they are pushed and one undone, one to pull
        let tracking = || {
            let tracking = &load_branches(&work).tracking["master"];
            assert_eq!(tracking.upstream, "origin/main");
            match tracking.state {
                TrackState::Counts { ahead, behind } => (ahead, behind),
                TrackState::Gone => panic!("gone"),
            }
        };
        assert_eq!(tracking(), (0, 0));
        repo.commit("second", "2024-01-02");
        repo.commit("third", "2024-01-03");
        assert_eq!(tracking(), (2, 0));
        run(GitCommand::Push, &["origin", "master:main"]).unwrap();
        git_output(&work, &["reset", "-q", "--hard", "HEAD~1"]).unwrap();
        assert_eq!(tracking(), (0, 1));
        // also with a tag of the same name
        git_output(&work, &["tag", "master"]).unwrap();
        assert_eq!(tracking(), (0, 1));
    }
}
