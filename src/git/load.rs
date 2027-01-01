// Loading a repository: its commits, refs and stashes from git, parsed, with what loads
// alongside them.

use std::{
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    time::Instant,
};

use jiff::{fmt::temporal::Pieces, tz::TimeZone, ZonedDateTime};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::{
    background::{joined, Cancel},
    error::Result,
};

use super::{
    git_command, git_output, git_output_bytes, load_submodules, parse_git_bool, short_hash_len,
    work_path, ChildrenMap, Commit, CommitHash, Head, LocalBranches, Operation, Ref, RefMap,
    RefOrder, Repository, SortCommit, TrackState, Tracking, WorkTree,
};
use crate::git::{diff::empty_tree, text_from_git, FilesSnapshot, LoadedFiles, Progress, Seen};

// Run once the commits are listed while a repository loads on this thread, for a test to change
// the repository then.
#[cfg(test)]
thread_local! {
    static AFTER_LISTED: std::cell::Cell<Option<Box<dyn FnOnce()>>> = Default::default();
}

impl Repository {
    #[cfg(test)]
    pub fn load(path: &Path, sort: SortCommit, max_count: Option<usize>) -> Result<Self> {
        let cancel = Cancel::default();
        Self::load_scoped(path, sort, max_count, None, None, &cancel)
    }

    // `revisions` loads only their history, like ["HEAD"] for the current branch; else that of
    // every branch, tag and stash. `before` is the one it replaces on a reload, whose commits are
    // shared rather than read again. The commits stop loading once `cancel` says so, see
    // `load_all_commits`.
    pub fn load_scoped(
        path: &Path,
        sort: SortCommit,
        max_count: Option<usize>,
        revisions: Option<&[String]>,
        before: Option<&Repository>,
        cancel: &Cancel,
    ) -> Result<Self> {
        let (toplevel, files) = locate_repository(path)?;
        let path = toplevel.as_deref().unwrap_or(path);
        // the refs as of before they load, so the check after sees one changed meanwhile, see
        // `App::check_refs`
        let refs_snapshot = refs_snapshot(path, &files).ok();
        let mailmap = load_mailmap(path, toplevel.is_some());
        // what doesn't depend on the commits loads alongside them
        std::thread::scope(|scope| {
            let work_tree = WorkTree {
                path: path.to_path_buf(),
                files: files.clone(),
            };
            let local_changes = scope.spawn(move || work_tree.load_files());
            let remotes = scope.spawn(|| load_remotes(path));
            let textconv_drivers = scope.spawn(|| load_textconv_drivers(path));
            let operation = scope.spawn(|| (files.operation(), files.rebase_progress()));
            let branches = scope.spawn(|| load_branches(path));
            let ref_order = scope.spawn(|| load_ref_order(path));
            let submodules = scope.spawn(|| load_submodules(path));
            let empty_tree = scope.spawn(|| empty_tree(path).ok());
            let short_hash_len = scope.spawn(|| load_short_hash_len(path));
            let (commits, ref_map, head) = load_commits(
                path,
                sort,
                max_count,
                mailmap.as_deref(),
                revisions,
                before,
                cancel,
            )?;
            let mut repository =
                Self::new(path.to_path_buf(), files.clone(), commits, ref_map, head);
            #[cfg(test)]
            AFTER_LISTED.with(|hook| hook.take().map(|hook| hook()));
            repository.remotes = joined(remotes);
            repository.textconv_drivers = joined(textconv_drivers);
            // none in a bare repository, which has no work tree, where it fails saying nothing;
            // nothing shown yet to keep when `git status` fails otherwise
            let local_changes = joined(local_changes).unwrap_or_else(|err| {
                repository.local_changes_error = toplevel.is_some().then_some(err);
                FilesSnapshot::of(Default::default(), 0, Instant::now())
            });
            repository.loaded_local_changes = Mutex::new(LoadedFiles {
                files: local_changes,
                seen: Seen::First,
            });
            repository.refs_snapshot = refs_snapshot;
            (repository.operation, repository.rebase_progress) = joined(operation);
            repository.branches = joined(branches);
            repository.ref_order = joined(ref_order);
            repository.submodules = joined(submodules);
            repository.empty_tree = joined(empty_tree);
            repository.short_hash_len = joined(short_hash_len);
            repository.commit_template = repository.read_commit_template();
            repository.mailmap = mailmap.clone();
            // walked here, off the thread drawing, which needs it for the first frame's keys
            repository.head_history();
            Ok(repository)
        })
    }

    // A repository loaded for its commit graph only: a submodule's, shown beside the parent's.
    // Unlike `load_scoped` it skips the status, remotes, tracking, textconv drivers, submodules
    // and stashes, none of which the panel needs, cutting the git commands run when it is picked.
    // None when the revisions have no commits.
    pub fn load_graph(path: &Path, revisions: &[String], cancel: &Cancel) -> Result<Option<Self>> {
        let (toplevel, files) = locate_repository(path)?;
        let path = toplevel.as_deref().unwrap_or(path);
        let (ref_map, head) = load_refs(path);
        let commits = load_all_commits(
            path,
            SortCommit::Chronological,
            Listed::Revisions(revisions),
            None,
            load_mailmap(path, toplevel.is_some()).as_deref(),
            None,
            cancel,
        )?;
        if commits.is_empty() {
            return Ok(None);
        }
        Ok(Some(Self::new(
            path.to_path_buf(),
            files,
            commits,
            ref_map,
            head,
        )))
    }

    // `commits` in the order `git log` gave them.
    pub fn new(
        path: PathBuf,
        files: GitFiles,
        commits: Vec<Arc<Commit>>,
        ref_map: RefMap,
        head: Head,
    ) -> Self {
        let children_map = build_children_map(&commits);
        let commit_indices = commits
            .iter()
            .enumerate()
            .map(|(index, commit)| (commit.commit_hash.clone(), index))
            .collect();
        Self {
            path,
            files,
            // none for a repository loaded for its graph only, see `load_graph`
            loaded_local_changes: Mutex::new(LoadedFiles {
                files: FilesSnapshot::of(Default::default(), 0, Instant::now()),
                seen: Seen::First,
            }),
            local_changes_error: None,
            refs_snapshot: None,
            operation: None,
            rebase_progress: None,
            branches: Default::default(),
            submodules: Default::default(),
            submodule_repositories: Default::default(),
            commits,
            commit_indices,
            newest_only: false,
            children_map,
            ref_map,
            head,
            remotes: Vec::new(),
            textconv_drivers: Vec::new(),
            head_history: Default::default(),
            short_hash_len: short_hash_len(),
            ref_order: RefOrder::default(),
            mailmap: None,
            commit_template: None,
            empty_tree: None,
        }
    }
}

// How the app loads the repository, the same on each reload.
#[derive(Debug, Clone)]
pub struct LoadOptions {
    pub path: PathBuf,
    pub sort: SortCommit,
    pub max_count: Option<usize>,
    // the branch the graph keeps in the first column, laid out with it, see `graph::GraphLayout::calc`
    pub primary_branch: Option<String>,
}

// A repository loaded, see `LoadOptions::load`.
#[derive(Debug)]
pub enum Loaded {
    // with the history of the revisions asked for
    Repository(Repository),
    // with that of every ref, one of the revisions asked for being gone
    RefsGone(Repository),
}

impl LoadOptions {
    // Loads the history of `revisions`, see `Repository::load_scoped`, else that of every ref when
    // one of them is gone; `before` is the repository it replaces on a reload. An error is a
    // message, to send from the thread loading it.
    pub fn load(
        &self,
        revisions: Option<&[String]>,
        before: Option<&Repository>,
        cancel: &Cancel,
    ) -> std::result::Result<Loaded, String> {
        let load = |revisions| {
            Repository::load_scoped(
                &self.path,
                self.sort,
                self.max_count,
                revisions,
                before,
                cancel,
            )
            .map_err(|e| e.to_string())
        };
        match load(revisions) {
            Err(_) if revisions.is_some() && !cancel.is_cancelled() => {
                load(None).map(Loaded::RefsGone)
            }
            loaded => loaded.map(Loaded::Repository),
        }
    }

    // Loads the `count` newest commits, for the app to start with, see
    // `Repository::is_newest_only`; all of them when there are no more to load.
    pub fn load_newest(
        &self,
        count: usize,
        cancel: &Cancel,
    ) -> std::result::Result<Repository, String> {
        let loads_all = self.max_count.is_some_and(|max| max <= count);
        let options = LoadOptions {
            max_count: Some(self.max_count.map_or(count, |max| max.min(count))),
            ..self.clone()
        };
        let (Loaded::Repository(mut repository) | Loaded::RefsGone(mut repository)) =
            options.load(None, None, cancel)?;
        // with stashes there may be no more: loading again then only finds the same
        repository.newest_only = !loads_all && repository.commits.len() >= count;
        Ok(repository)
    }
}

// The top directory of the working tree (None when bare) of the repository at `path`, which must be
// in a working tree or a bare repository, and where git keeps the files spoon reads, see
// `GitFiles`: asked of git in the one command.
fn locate_repository(path: &Path) -> Result<(Option<PathBuf>, GitFiles)> {
    let mut args = vec!["rev-parse", "--is-inside-work-tree", "--is-bare-repository"];
    for file in GitFile::ALL {
        args.extend(["--git-path", file.name()]);
    }
    args.push("--show-toplevel");
    // out of a working tree, git fails on the last one but still answers the others
    let output = git_command()
        .args(args)
        .current_dir(path)
        .stdin(Stdio::null())
        .output()
        // git itself missing, not the repository
        .map_err(|e| format!("failed to run git: {e}"))?;
    // the paths as bytes, which may not be UTF-8
    use std::os::unix::ffi::OsStrExt;
    let path_of = |line: &[u8]| PathBuf::from(std::ffi::OsStr::from_bytes(line));
    let mut lines = output.stdout.split(|&b| b == b'\n');
    let mut flag = || lines.next() == Some(b"true".as_slice());
    let (inside_work_tree, bare) = (flag(), flag());
    // git says why when it answered nothing: no repository, or one of another user
    let not_a_repository = || {
        let error = String::from_utf8_lossy(&output.stderr);
        let error = match output.stdout.is_empty() {
            true => error.trim().trim_start_matches("fatal: "),
            false => "not in the working tree of a git repository",
        };
        format!("{}: {error}", path.display())
    };
    if !(inside_work_tree || bare) {
        return Err(not_a_repository().into());
    }
    // relative to the directory git ran in
    let files: Vec<PathBuf> = (lines.by_ref().take(GitFile::ALL.len()))
        .filter(|line| !line.is_empty())
        .map(|line| path.join(path_of(line)))
        .collect();
    let files = GitFiles(files.try_into().map_err(|_| not_a_repository())?);
    let toplevel = lines
        .next()
        .filter(|line| inside_work_tree && !line.is_empty())
        .map(path_of);
    Ok((toplevel, files))
}

// A file git keeps that spoon reads, for state no git command reports but in the text of
// `git status` for people, which is translated: the operation stopped and how, the messages git
// prepared for it; and the index, whose size and time only tell that the local changes may have
// changed, see `files_stamp`. Read only, never written: git's files are its internals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitFile {
    RebaseMerge,
    // `rebase-apply` is also `git am`'s, which leaves no "rebasing" in it
    RebaseApplying,
    MergeHead,
    CherryPickHead,
    RevertHead,
    // the commits a cherry-pick or revert of several has left
    Sequencer,
    // a rebase stopped to edit a commit, rather than on conflicts
    RebaseAmend,
    // the step a rebase is at and how many it has, by the backend it runs with
    RebaseMergeStep,
    RebaseMergeSteps,
    RebaseApplyStep,
    RebaseApplySteps,
    MergeMsg,
    SquashMsg,
    Index,
}

impl GitFile {
    // In the order of the variants, see `GitFiles`.
    const ALL: [GitFile; 14] = [
        GitFile::RebaseMerge,
        GitFile::RebaseApplying,
        GitFile::MergeHead,
        GitFile::CherryPickHead,
        GitFile::RevertHead,
        GitFile::Sequencer,
        GitFile::RebaseAmend,
        GitFile::RebaseMergeStep,
        GitFile::RebaseMergeSteps,
        GitFile::RebaseApplyStep,
        GitFile::RebaseApplySteps,
        GitFile::MergeMsg,
        GitFile::SquashMsg,
        GitFile::Index,
    ];

    // Its name as `rev-parse --git-path` takes it.
    fn name(self) -> &'static str {
        match self {
            GitFile::RebaseMerge => "rebase-merge",
            GitFile::RebaseApplying => "rebase-apply/rebasing",
            GitFile::MergeHead => "MERGE_HEAD",
            GitFile::CherryPickHead => "CHERRY_PICK_HEAD",
            GitFile::RevertHead => "REVERT_HEAD",
            GitFile::Sequencer => "sequencer",
            GitFile::RebaseAmend => "rebase-merge/amend",
            GitFile::RebaseMergeStep => "rebase-merge/msgnum",
            GitFile::RebaseMergeSteps => "rebase-merge/end",
            GitFile::RebaseApplyStep => "rebase-apply/next",
            GitFile::RebaseApplySteps => "rebase-apply/last",
            GitFile::MergeMsg => "MERGE_MSG",
            GitFile::SquashMsg => "SQUASH_MSG",
            GitFile::Index => "index",
        }
    }
}

// Where git keeps each `GitFile`, as it says (`rev-parse --git-path`), which a linked worktree or
// a moved index (`GIT_INDEX_FILE`) changes; asked once with the repository, as checking a file
// costs nothing next to running git.
// None in tests of a repository made in memory.
#[derive(Debug, Clone)]
#[cfg_attr(test, derive(Default))]
pub struct GitFiles([PathBuf; GitFile::ALL.len()]);

impl GitFiles {
    // Those of the repository at `path`.
    #[cfg(test)]
    pub fn of(path: &Path) -> Self {
        locate_repository(path).expect("a repository").1
    }

    pub fn path(&self, file: GitFile) -> &Path {
        &self.0[file as usize]
    }

    pub fn exists(&self, file: GitFile) -> bool {
        self.path(file).exists()
    }

    // Its bytes, None when there is none.
    pub fn read(&self, file: GitFile) -> Option<Vec<u8>> {
        std::fs::read(self.path(file)).ok()
    }

    // The step the rebase stopped now is at, see `Repository::rebase_progress`.
    fn rebase_progress(&self) -> Option<Progress> {
        let files = match self.exists(GitFile::RebaseMerge) {
            true => [GitFile::RebaseMergeStep, GitFile::RebaseMergeSteps],
            false if self.exists(GitFile::RebaseApplying) => {
                [GitFile::RebaseApplyStep, GitFile::RebaseApplySteps]
            }
            false => return None,
        };
        let [step, steps] = files.map(|file| {
            let number = String::from_utf8(self.read(file)?).ok()?;
            number.trim().parse().ok()
        });
        Some(Progress {
            step: step?,
            steps: steps?,
        })
    }

    // The operation stopped now, see `Repository::operation_in_progress` for the one loaded.
    pub fn operation(&self) -> Option<Operation> {
        if self.exists(GitFile::RebaseMerge) || self.exists(GitFile::RebaseApplying) {
            Some(Operation::Rebase)
        } else if self.exists(GitFile::MergeHead) {
            Some(Operation::Merge)
        } else if self.exists(GitFile::CherryPickHead) {
            Some(Operation::CherryPick)
        } else if self.exists(GitFile::RevertHead) {
            Some(Operation::Revert)
        } else {
            None
        }
    }
}

// The commits and refs, see `Repository::load_scoped`.
fn load_commits(
    path: &Path,
    sort: SortCommit,
    max_count: Option<usize>,
    mailmap: Option<&[u8]>,
    revisions: Option<&[String]>,
    before: Option<&Repository>,
    cancel: &Cancel,
) -> std::result::Result<(Vec<Arc<Commit>>, RefMap, Head), String> {
    let (mut ref_map, head) = load_refs(path);

    let (stashes, stash_ref_map) = load_stashes(path, mailmap.is_some());
    // a graph of some refs leaves the stashes out, they stay in the sidebar
    let stashes = if revisions.is_some() { vec![] } else { stashes };
    let listed = match revisions {
        Some(revisions) => Listed::Revisions(revisions),
        None => Listed::All {
            head: &head,
            stashes: &stashes,
        },
    };
    let commits = load_all_commits(path, sort, listed, max_count, mailmap, before, cancel)?;
    let commits = merge_stashes_to_commits(commits, stashes);
    merge_ref_maps(&mut ref_map, stash_ref_map);
    Ok((commits, ref_map, head))
}

// Which commits `load_all_commits` lists: those of every ref, with the stashes' and a detached
// HEAD's, or those of some revisions only.
enum Listed<'a> {
    All {
        head: &'a Head,
        stashes: &'a [Commit],
    },
    Revisions(&'a [String]),
}

// The commits listed, in git's order: git walks the history once for their hashes, then reads what
// is in them with several processes, most of the time being spent unpacking them, on one core each.
// Those `before`, the repository loaded before, has are taken from it rather than read again: a
// commit never changes, but for its parents, compared here, which a shallow clone fetching more of
// its history changes, and its names, which .mailmap does.
// shortcut: a message replaced with `git replace --edit` shows after a restart, not a reload
fn load_all_commits(
    path: &Path,
    sort: SortCommit,
    listed: Listed,
    max_count: Option<usize>,
    mailmap: Option<&[u8]>,
    before: Option<&Repository>,
    cancel: &Cancel,
) -> std::result::Result<Vec<Arc<Commit>>, String> {
    let before = before.filter(|before| before.mailmap.as_deref() == mailmap);
    let mailmap = mailmap.is_some();
    let mut cmd = git_command();
    cmd.current_dir(path).arg("rev-list").arg(match sort {
        SortCommit::Chronological => "--date-order",
        SortCommit::Topological => "--topo-order",
    });
    if before.is_some() {
        cmd.arg("--parents");
    }
    if let Some(n) = max_count {
        cmd.arg("--max-count").arg(n.to_string());
    }

    match listed {
        Listed::Revisions(revisions) => {
            cmd.args(revisions);
        }
        Listed::All { head, stashes } => {
            // exclude stashes and other refs
            cmd.arg("--branches").arg("--remotes").arg("--tags");

            // commits that are reachable from the stashes
            for parent in stashes
                .iter()
                .filter_map(|s| s.parent_commit_hashes.first())
            {
                cmd.arg(parent.as_str());
            }

            // only a detached HEAD is left out of --branches; on a branch, HEAD would add nothing
            if matches!(head, Head::Detached { .. }) {
                cmd.arg("HEAD");
            }
        }
    }
    // the revisions are not paths
    cmd.arg("--");

    // each commit of `before`, None for one to read, its hash in `missing`
    let mut commits: Vec<Option<Arc<Commit>>> = Vec::new();
    let mut missing: Vec<CommitHash> = Vec::new();
    // "<hash>", then its parents when asked for
    read_records(cmd, "rev-list", String::new(), b'\n', cancel, |line| {
        let mut hashes = line.split(' ');
        let hash = CommitHash::from(hashes.next().unwrap_or_default());
        let known = before
            .and_then(|before| before.shared_commit(&hash))
            .filter(|c| c.parent_commit_hashes.iter().map(|p| p.as_str()).eq(hashes));
        if known.is_none() {
            missing.push(hash);
        }
        commits.push(known.cloned());
    })?;

    let cores = std::thread::available_parallelism().map_or(1, usize::from);
    let processes = (missing.len() / COMMITS_PER_PROCESS).clamp(1, cores.min(MAX_LOG_PROCESSES));
    let read = std::thread::scope(|scope| {
        let reading: Vec<_> = missing
            .chunks(missing.len().div_ceil(processes).max(1))
            .map(|hashes| scope.spawn(move || read_commits(path, hashes, mailmap, cancel)))
            .collect();
        reading
            .into_iter()
            .map(joined)
            .collect::<std::result::Result<Vec<_>, String>>()
    })?;
    let mut read = read.into_iter().flatten();
    Ok(commits
        .into_iter()
        .map(|known| known.or_else(|| read.next().map(Arc::new)))
        .map(|commit| commit.expect("as many read as missing, see `read_commits`"))
        .collect())
}

// The fewest commits worth another `git log`, which takes about as long to start as to read 100.
const COMMITS_PER_PROCESS: usize = 2000;

// More gain little, reading a repository of 500k commits.
const MAX_LOG_PROCESSES: usize = 8;

// The commits of `hashes`, in their order, from one `git log`.
fn read_commits(
    path: &Path,
    hashes: &[CommitHash],
    mailmap: bool,
    cancel: &Cancel,
) -> std::result::Result<Vec<Commit>, String> {
    let mut cmd = git_command();
    cmd.current_dir(path)
        .args(["log", "--no-walk=unsorted", "--stdin", "-z"])
        .arg(format!("--pretty={}", load_commits_format(mailmap)));
    let mut input = String::new();
    for hash in hashes {
        input.push_str(hash.as_str());
        input.push('\n');
    }

    let mut commits = Vec::with_capacity(hashes.len());
    let mut fields = Vec::with_capacity(COMMIT_FIELDS);
    // each field ends with a NUL, which git keeps out of them, see `load_commits_format`
    read_records(cmd, "log", input, b'\0', cancel, |field| {
        fields.push(field);
        if fields.len() == COMMIT_FIELDS {
            commits.push(parse_commit(&fields));
            fields.clear();
        }
    })?;
    if commits.len() != hashes.len() {
        return Err("git log failed: some commits are missing".into());
    }
    Ok(commits)
}

// Runs `cmd`, the git command `name`, with `input`, handing each piece of its output ending with
// `end` to `take` as it comes. Stopped once the job it runs for is dropped, see `Job::read`; it
// only reads. A broken ref or a missing object fails it, with git's error.
fn read_records(
    mut cmd: Command,
    name: &str,
    input: String,
    end: u8,
    cancel: &Cancel,
    mut take: impl FnMut(String),
) -> std::result::Result<(), String> {
    let mut process = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to run git {name}: {e}"))?;
    let mut stdin = process.stdin.take().expect("failed to open stdin");
    let stdout = process.stdout.take().expect("failed to open stdout");
    // read meanwhile: git waits once the pipe is full, like with a trace of every ref
    // (GIT_TRACE_REFS) of a big repository, while the commits wait to be read
    let stderr = super::task::read_pipe(process.stderr.take());
    // written meanwhile too, for the same reason; git ending early says why itself
    std::thread::spawn(move || stdin.write_all(input.as_bytes()));

    for bytes in BufReader::new(stdout).split(end) {
        if cancel.is_cancelled() {
            let _ = process.kill();
            let _ = process.wait();
            return Err(format!("git {name} stopped"));
        }
        let bytes = bytes.map_err(|e| format!("failed to read git {name}: {e}"))?;
        take(text_from_git(&bytes));
    }

    let status = process
        .wait()
        .map_err(|e| format!("failed to run git {name}: {e}"))?;
    if !status.success() {
        let stderr = stderr.join().unwrap_or_default();
        let stderr = String::from_utf8_lossy(&stderr);
        let error = stderr.lines().rfind(|l| !l.is_empty()).unwrap_or_default();
        return Err(format!("git {name} failed: {error}"));
    }
    Ok(())
}

// The stashes, as commits for the graph and as refs, from one `git stash list`.
fn load_stashes(path: &Path, mailmap: bool) -> (Vec<Commit>, RefMap) {
    // the fields of a commit, then the stash's name like "stash@{0}"
    let format = format!("{}%x00%gd", load_commits_format(mailmap));
    // the dates are strict ISO in the format: a --date option would name the stashes by date
    let args = ["stash", "list", &format!("--pretty={format}"), "-z"];
    let out = git_output(path, &args).unwrap_or_default();
    let mut commits = Vec::new();
    let mut ref_map = RefMap::default();
    for fields in out
        .split('\0')
        .collect::<Vec<_>>()
        .as_chunks::<{ COMMIT_FIELDS + 1 }>()
        .0
    {
        let commit = parse_commit(&fields[..COMMIT_FIELDS]);
        let r = Ref::Stash {
            name: fields[COMMIT_FIELDS].into(),
            message: commit.subject.clone(),
            target: commit.commit_hash.clone(),
        };
        ref_map
            .entry(commit.commit_hash.clone())
            .or_default()
            .push(r);
        commits.push(commit);
    }
    (commits, ref_map)
}

// the fields of `load_commits_format`
const COMMIT_FIELDS: usize = 10;

// A commit from the fields of `load_commits_format`.
fn parse_commit(fields: &[impl AsRef<str>]) -> Commit {
    let field = |i: usize| fields[i].as_ref();
    Commit {
        commit_hash: field(0).into(),
        author_name: field(1).into(),
        author_email: field(2).into(),
        author_date: parse_iso_date(field(3)),
        committer_name: field(4).into(),
        committer_email: field(5).into(),
        committer_date: parse_iso_date(field(6)),
        subject: field(7).into(),
        body: field(8).into(),
        parent_commit_hashes: parse_parent_commit_hashes(field(9)),
    }
}

fn load_commits_format(mailmap: bool) -> String {
    // The uppercase name/email placeholders (`%aN`, `%aE`, `%cN`, `%cE`) resolve
    // identities through the repository's .mailmap, while the lowercase variants
    // use the raw values recorded in each commit.
    let format = if mailmap {
        [
            "%H", "%aN", "%aE", "%aI", "%cN", "%cE", "%cI", "%s", "%b", "%P",
        ]
    } else {
        [
            "%H", "%an", "%ae", "%aI", "%cn", "%ce", "%cI", "%s", "%b", "%P",
        ]
    };
    // like lazygit: git refuses a NUL in a commit message, so none is in a field, which other
    // control bytes could be
    format.join("%x00")
}

// A broken date of a commit, which git prints as it is or with a time zone like +99:99, is the
// start of 1970, as git shows a date too big.
pub(super) fn parse_iso_date(s: &str) -> ZonedDateTime {
    let parse = || {
        let pieces = Pieces::parse(s).ok()?;
        let offset = pieces.to_numeric_offset()?;
        pieces
            .date()
            .to_datetime(pieces.time()?)
            .to_zoned_datetime(TimeZone::fixed(offset))
            .ok()
    };
    parse().unwrap_or_default()
}

fn parse_parent_commit_hashes(s: &str) -> Vec<CommitHash> {
    if s.is_empty() {
        return Vec::new();
    }
    s.split(' ').map(|s| s.into()).collect()
}

fn build_children_map(commits: &[Arc<Commit>]) -> ChildrenMap {
    let mut children_map = ChildrenMap::default();
    for commit in commits {
        let hash = &commit.commit_hash;
        for parent_hash in &commit.parent_commit_hashes {
            children_map
                .entry(parent_hash.clone())
                .or_default()
                .push(hash.clone());
        }
    }

    children_map
}

fn merge_stashes_to_commits(commits: Vec<Arc<Commit>>, stashes: Vec<Commit>) -> Vec<Arc<Commit>> {
    // Stash commit has multiple parent commits, but the first parent commit is the commit that the stash was created from.
    // If the first parent commit is not found, or there is none, the stash commit is ignored.
    let mut ret = Vec::new();
    let mut stash_map: FxHashMap<CommitHash, Vec<Commit>> = FxHashMap::default();
    // each commit once: a stash a branch or tag points at is listed by `git log` already, and one
    // stored again is listed twice by `git stash list`
    let listed: FxHashSet<&CommitHash> = commits.iter().map(|c| &c.commit_hash).collect();
    let mut stashed = FxHashSet::default();
    for stash in stashes {
        if listed.contains(&stash.commit_hash) || !stashed.insert(stash.commit_hash.clone()) {
            continue;
        }
        if let Some(parent) = stash.parent_commit_hashes.first() {
            stash_map.entry(parent.clone()).or_default().push(stash);
        }
    }
    for commit in commits {
        if let Some(stashes) = stash_map.remove(&commit.commit_hash) {
            for stash in stashes {
                ret.push(Arc::new(stash));
            }
        }
        ret.push(commit);
    }
    ret
}

fn load_refs(path: &Path) -> (RefMap, Head) {
    // none in a repository without commits
    let out = git_output(path, &["show-ref", "--head", "--dereference"]).unwrap_or_default();

    let mut ref_map = RefMap::default();
    let mut tag_map: FxHashMap<String, Ref> = FxHashMap::default();
    let mut head: Head = Head::None;

    for line in out.lines() {
        // "<hash> <ref>": git refuses to list a ref named with a space
        let Some((hash, refs)) = line.split_once(' ') else {
            continue;
        };

        if refs == "HEAD" {
            head = if let Some(branch) = current_branch(path) {
                Head::Branch {
                    name: branch,
                    target: hash.into(),
                }
            } else {
                Head::Detached {
                    target: hash.into(),
                }
            };
        } else if let Some(r) = parse_branch_refs(path, hash, refs) {
            ref_map.entry(hash.into()).or_default().push(r);
        } else if let Some(r) = parse_tag_refs(hash, refs) {
            // if annotated tag exists, it will be overwritten by the following line of the same tag
            // this will make the tag point to the commit that the annotated tag points to
            tag_map.insert(r.name().into(), r);
        }
    }

    for tag in tag_map.into_values() {
        ref_map.entry(tag.target().clone()).or_default().push(tag);
    }

    ref_map.values_mut().for_each(|refs| refs.sort());

    if let (Head::None, Some(name)) = (&head, current_branch(path)) {
        head = Head::Unborn { name };
    }
    (ref_map, head)
}

fn merge_ref_maps(m1: &mut RefMap, m2: RefMap) {
    for (k, v) in m2 {
        m1.entry(k).or_default().extend(v);
    }
}

fn parse_branch_refs(path: &Path, hash: &str, refs: &str) -> Option<Ref> {
    if let Some(name) = refs.strip_prefix("refs/heads/") {
        Some(Ref::Branch {
            name: name.into(),
            target: hash.into(),
        })
    } else if let Some(name) = refs.strip_prefix("refs/remotes/") {
        // "origin/HEAD" only points at the default branch of the remote, which is shown already; the
        // remotes are asked for only where it could be a branch like "fix/HEAD" too
        if let Some(remote) = name.strip_suffix("/HEAD") {
            if !remote.contains('/') || load_remotes(path).iter().any(|r| r == remote) {
                return None;
            }
        }
        Some(Ref::RemoteBranch {
            name: name.into(),
            target: hash.into(),
        })
    } else {
        None
    }
}

fn parse_tag_refs(hash: &str, refs: &str) -> Option<Ref> {
    if let Some(name) = refs.strip_prefix("refs/tags/") {
        // the commit of an annotated tag, see `load_refs`
        let name = name.strip_suffix("^{}").unwrap_or(name);
        Some(Ref::Tag {
            name: name.into(),
            target: hash.into(),
        })
    } else {
        None
    }
}

// The diff drivers with a `textconv`, like "docx" for `diff.docx.textconv`.
fn load_textconv_drivers(path: &Path) -> Vec<String> {
    let pattern = r"^diff\..*\.textconv$";
    git_output(path, &["config", "--name-only", "--get-regexp", pattern])
        .unwrap_or_default()
        .lines()
        .filter_map(|key| key.strip_prefix("diff.")?.strip_suffix(".textconv"))
        .map(String::from)
        .collect()
}

// What `.mailmap` maps the names in the commits by, the bytes of each place git reads it from, to see
// it change; None without one, or where `log.mailmap` turns it off, as `git log` does.
fn load_mailmap(path: &Path, work_tree: bool) -> Option<Vec<u8>> {
    let pattern = r"^(log\.mailmap|mailmap\.(file|blob))$";
    let args = [
        "config",
        "-z",
        "--type=bool-or-str",
        "--get-regexp",
        pattern,
    ];
    let config = git_output(path, &args).unwrap_or_default();
    let get = |name: &str| {
        let entry = config.split('\0').rev().find_map(|entry| {
            let (key, value) = entry.split_once('\n').unwrap_or((entry, "true"));
            (key == name).then_some(value)
        });
        entry.filter(|value| !value.is_empty())
    };
    if get("log.mailmap").and_then(parse_git_bool) == Some(false) {
        return None;
    }
    let mut mailmap = vec![];
    let file = path.join(".mailmap");
    // git doesn't follow a link there
    if work_tree && !file.is_symlink() {
        mailmap.extend(std::fs::read(file).unwrap_or_default());
    }
    if let Some(blob) = get("mailmap.blob").or((!work_tree).then_some("HEAD:.mailmap")) {
        mailmap.extend(git_output_bytes(path, &["cat-file", "blob", blob]).unwrap_or_default());
    }
    if get("mailmap.file").is_some() {
        // with its ~ expanded, from the directory git runs in
        let file = git_output(path, &["config", "--type=path", "--get", "mailmap.file"]);
        let file = work_path(path, file.unwrap_or_default().trim_end_matches('\n'));
        mailmap.extend(std::fs::read(file).unwrap_or_default());
    }
    Some(mailmap).filter(|mailmap| !mailmap.is_empty())
}

// The shortest of the last hashes as git shows them, which makes one longer where another object
// starts alike; 7 without commits, as git starts from.
fn load_short_hash_len(path: &Path) -> usize {
    git_output(path, &["log", "--max-count=10", "--format=%h"])
        .unwrap_or_default()
        .lines()
        .map(str::len)
        .min()
        .unwrap_or(7)
}

// The names of the remotes, sorted.
fn load_remotes(path: &Path) -> Vec<String> {
    let mut remotes: Vec<String> = git_output(path, &["remote"])
        .unwrap_or_default()
        .lines()
        .map(String::from)
        .collect();
    remotes.sort();
    remotes
}

// The commit checked out now, see `Repository::head_commit` for the one loaded.
pub fn read_head_commit(path: &Path) -> Option<CommitHash> {
    git_output(path, &["rev-parse", "--verify", "--quiet", "HEAD"])
        .ok()
        .map(|hash| CommitHash::from(hash.trim()))
}

// None on a detached HEAD.
pub(super) fn current_branch(path: &Path) -> Option<String> {
    let out = git_output(path, &["branch", "--show-current"]).ok()?;
    Some(out.trim().to_string()).filter(|branch| !branch.is_empty())
}

// How far each local branch with an upstream is ahead and behind it; one in sync at (0, 0).
pub(super) fn load_branches(path: &Path) -> LocalBranches {
    // the full name: the short one is "heads/v2" when a tag is named v2 too
    // the one checked out here isn't in another worktree
    let format = "--format=%(refname)%00%(upstream:short)%00%(upstream:track,nobracket)%00\
                  %(if)%(HEAD)%(then)%(else)%(if)%(worktreepath)%(then)worktree%(end)%(end)";
    let mut branches = LocalBranches::default();
    let refs = git_output(path, &["for-each-ref", format, "refs/heads"]).unwrap_or_default();
    for line in refs.lines() {
        let mut parts = line.split('\0');
        let name = parts
            .next()
            .and_then(|name| name.strip_prefix("refs/heads/"));
        let (Some(name), Some(upstream), Some(track), Some(worktree)) =
            (name, parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if !worktree.is_empty() {
            branches.elsewhere.insert(name.to_string());
        }
        if upstream.is_empty() {
            continue;
        }
        // like "ahead 2, behind 1", empty when in sync or without an upstream
        let count = |what: &str| {
            track
                .split(", ")
                .find_map(|part| part.strip_prefix(what)?.trim().parse().ok())
                .unwrap_or(0)
        };
        let state = match track {
            "gone" => TrackState::Gone,
            _ => TrackState::Counts {
                ahead: count("ahead "),
                behind: count("behind "),
            },
        };
        let tracking = Tracking {
            upstream: upstream.to_string(),
            state,
        };
        branches.tracking.insert(name.to_string(), tracking);
    }
    branches
}

// See `RefOrder`: listed by the commands the settings are for, which sort by them.
fn load_ref_order(path: &Path) -> RefOrder {
    let order = |key: &str, list: &[&str]| {
        git_output(path, &["config", "--get", key]).ok()?;
        let list = [list, &["--no-column", "--format=%(refname)"]].concat();
        let refs = git_output(path, &list).ok()?;
        let places = refs.lines().enumerate();
        Some(places.map(|(i, name)| (name.to_string(), i)).collect())
    };
    RefOrder {
        branches: order("branch.sort", &["branch", "--all"]),
        tags: order("tag.sort", &["tag", "--list"]),
    }
}

// A fingerprint of the branches, remote branches, tags, HEAD, the stashes and the operation in
// progress, which changes when they are changed from outside the app, like lazygit's
// `RefsSnapshot`: where each ref points (a fetch in the background moves the remote ones), the
// branch checked out or the commit when detached, every stash, as the sidebar drops them by
// position, and a merge, cherry-pick or revert stopped on conflicts, which moves no ref.
pub fn refs_snapshot(path: &Path, files: &GitFiles) -> std::result::Result<String, String> {
    let refs = git_output(
        path,
        &[
            "for-each-ref",
            "--format=%(objectname) %(refname)",
            "refs/heads",
            "refs/remotes",
            "refs/tags",
        ],
    )?;
    let head = git_output(path, &["symbolic-ref", "-q", "HEAD"])
        .or_else(|_| git_output(path, &["rev-parse", "-q", "--verify", "HEAD"]))
        .unwrap_or_default();
    // older stashes are only in the reflog of refs/stash, which for-each-ref doesn't see
    let stashes = git_output(path, &["stash", "list", "--format=%H"]).unwrap_or_default();
    let operation = format!("{:?}", (files.operation(), files.rebase_progress()));
    Ok(refs + &head + &stashes + &operation)
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;
    use crate::git::FileChange;

    // `log.showSignature` makes git print the check of a signature before the fields of a signed
    // commit, which used to be read as its hash.
    #[test]
    fn test_load_signed_commits_with_show_signature() {
        use crate::test_support::git::{git, GitRepository};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let key = path.join("key");
        let keygen = std::process::Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-f"])
            .arg(&key)
            .status()
            .unwrap();
        assert!(keygen.success());
        let repo = GitRepository::new(path);
        repo.init();
        git(path, &["config", "gpg.format", "ssh"]);
        git(path, &["config", "user.signingkey", key.to_str().unwrap()]);
        git(path, &["config", "commit.gpgsign", "true"]);
        git(path, &["config", "log.showSignature", "true"]);
        repo.commit("signed", "2024-01-01");
        repo.stash("2024-01-02");

        let repository = Repository::load(path, SortCommit::Chronological, None).unwrap();
        let head = repo.rev_parse_head();
        assert_eq!(repository.head_commit().unwrap().as_str(), head.trim());
        for commit in repository.all_commits() {
            let hash = commit.commit_hash.as_str();
            assert!(
                hash.len() == 40 && hash.bytes().all(|b| b.is_ascii_hexdigit()),
                "{hash:?}"
            );
        }
    }

    // Messages and names are read as UTF-8 where the config prints them in another encoding: `é`
    // was shown as an unknown character. `i18n.commitEncoding` is the default of the other.
    #[test]
    fn test_load_with_another_output_encoding() {
        use crate::test_support::git::{git, GitRepository};

        for key in ["i18n.logOutputEncoding", "i18n.commitEncoding"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path();
            let repo = GitRepository::new(path);
            repo.init();
            git(path, &["config", "user.name", "Zoé"]);
            git(path, &["commit", "-q", "--allow-empty", "-m", "café"]);
            git(path, &["config", key, "latin1"]);
            let repository = Repository::load(path, SortCommit::Chronological, None).unwrap();
            let head = repository
                .commit(&repository.head_commit().unwrap())
                .unwrap();
            assert_eq!(head.subject, "café", "{key}");
            assert_eq!(head.author_name, "Zoé", "{key}");
            assert_eq!(repository.head_commit_message().unwrap(), "café", "{key}");
        }
    }

    // A graph loaded for a job dropped meanwhile, like a submodule's commits once the cursor
    // moved on, stops reading git log; one kept loads.
    #[test]
    fn test_load_graph_stops_once_cancelled() {
        use crate::test_support::git::GitRepository;

        let dir = tempfile::tempdir().unwrap();
        let repo = GitRepository::new(dir.path());
        repo.init();
        repo.commit("one", "2024-01-01");
        let revisions = ["HEAD".to_string()];
        let loaded = Repository::load_graph(dir.path(), &revisions, &Cancel::default());
        assert_eq!(loaded.unwrap().unwrap().all_commits().len(), 1);
        let stopped = Repository::load_graph(dir.path(), &revisions, &Cancel::cancelled());
        assert!(stopped.is_err());
    }

    // `git status` failing in a working tree, like on a required filter failing, is told; in a
    // bare repository, which has no working tree, it isn't.
    #[test]
    fn test_load_tells_git_status_failing() {
        use crate::test_support::git::{git, GitRepository};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wt");
        std::fs::create_dir(&path).unwrap();
        let repo = GitRepository::new(&path);
        repo.init();
        std::fs::write(path.join("f.txt"), "one\n").unwrap();
        repo.add(&["f.txt"]);
        repo.commit("one", "2024-01-01");
        let load = |path: &Path| Repository::load(path, SortCommit::Chronological, None);
        assert_eq!(load(&path).unwrap().local_changes_error(), None);

        std::fs::write(path.join(".git/info/attributes"), "f.txt filter=broken\n").unwrap();
        git(&path, &["config", "filter.broken.clean", "exit 1"]);
        git(&path, &["config", "filter.broken.required", "true"]);
        std::fs::write(path.join("f.txt"), "changed\n").unwrap();
        let repository = load(&path).unwrap();
        let err = repository.local_changes_error().unwrap();
        assert!(err.contains("clean filter 'broken' failed"), "{err}");

        let bare = dir.path().join("bare.git");
        git(dir.path(), &["clone", "-q", "--bare", "wt", "bare.git"]);
        assert_eq!(load(&bare).unwrap().local_changes_error(), None);
    }

    // `git branch refs/heads/foo` makes `refs/heads/refs/heads/foo`, which used to be read as the
    // branch `foo`, another one.
    #[test]
    fn test_load_branch_named_like_a_ref() {
        use crate::test_support::git::{git, GitRepository};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let repo = GitRepository::new(path);
        repo.init();
        repo.commit("first", "2024-01-01");
        git(path, &["branch", "refs/heads/foo"]);
        let repository = Repository::load(path, SortCommit::Chronological, None).unwrap();
        let mut names: Vec<String> = repository
            .all_refs()
            .into_iter()
            .filter_map(|r| match r {
                Ref::Branch { name, .. } | Ref::Tag { name, .. } => Some(name.clone()),
                _ => None,
            })
            .collect();
        names.sort();
        assert_eq!(names, ["master", "refs/heads/foo"]);
    }

    #[test]
    fn test_load_root_commit_and_stash() {
        use crate::test_support::git::GitRepository;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let repo = GitRepository::new(path);
        repo.init();
        std::fs::write(path.join("a.txt"), "a\n").unwrap();
        repo.add(&["a.txt"]);
        repo.commit("first", "2024-01-01");
        repo.stash("2024-01-02");
        let repository = Repository::load(path, SortCommit::Chronological, None).unwrap();

        // the root commit's files, against the empty tree like its diff
        let root = repository.head_commit().unwrap();
        let (_, changes) = repository.commit_detail(&root);
        assert!(matches!(&changes[..], [FileChange::Add { path }] if path == "a.txt"));

        // the stash from one `git stash list`: a commit of the graph and a ref
        let stash = repository
            .all_refs()
            .into_iter()
            .find(|r| matches!(r, Ref::Stash { .. }))
            .expect("the stash ref")
            .clone();
        let Ref::Stash { name, target, .. } = &stash else {
            unreachable!()
        };
        assert_eq!(name, "stash@{0}");
        assert!(repository.commit(target).is_some());
    }

    // Only the HEAD of a remote is left out, not a branch of it named like "fix/HEAD".
    #[test]
    fn test_remote_branch_named_like_a_head() {
        use crate::test_support::git::{git, GitRepository};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let repo = GitRepository::new(path);
        repo.init();
        repo.commit("first", "2024-01-01");
        for remote in ["origin", "team/fork"] {
            git(path, &["remote", "add", remote, "/nowhere"]);
            for branch in ["main", "fix/HEAD"] {
                let branch = format!("refs/remotes/{remote}/{branch}");
                git(path, &["update-ref", &branch, "HEAD"]);
            }
            let [head, main] = ["HEAD", "main"].map(|r| format!("refs/remotes/{remote}/{r}"));
            git(path, &["symbolic-ref", &head, &main]);
        }
        let repository = Repository::load(path, SortCommit::Chronological, None).unwrap();
        let refs = repository.all_refs();
        let remote = refs
            .iter()
            .filter(|r| matches!(r, Ref::RemoteBranch { .. }));
        let names: Vec<&str> = remote.map(|r| r.name()).collect();
        assert_eq!(
            names,
            [
                "origin/fix/HEAD",
                "origin/main",
                "team/fork/fix/HEAD",
                "team/fork/main"
            ]
        );
    }

    // A repository in a folder whose name isn't UTF-8 couldn't be opened: its paths were read
    // with the bytes replaced.
    #[test]
    fn test_load_a_repository_in_a_folder_not_in_utf8() {
        use crate::test_support::git::GitRepository;
        use std::os::unix::ffi::OsStrExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(std::ffi::OsStr::from_bytes(b"caf\xe9"));
        std::fs::create_dir(&path).unwrap();
        let repo = GitRepository::new(&path);
        repo.init();
        std::fs::write(path.join("a.txt"), "a\n").unwrap();
        repo.add(&["a.txt"]);
        repo.commit("first", "2024-01-01");
        let repository = Repository::load(&path, SortCommit::Chronological, None).unwrap();
        assert!(repository.head_commit().is_some());
    }

    // A branch whose upstream is gone isn't in sync with it: it was taken for one, at 0 and 0.
    #[test]
    fn test_branch_with_its_upstream_gone() {
        use crate::test_support::git::{git, GitRepository};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let repo = GitRepository::new(path);
        repo.init();
        repo.commit("first", "2024-01-01");
        git(path, &["update-ref", "refs/remotes/origin/x", "HEAD"]);
        git(path, &["config", "remote.origin.url", "/nowhere"]);
        let fetch = "+refs/heads/*:refs/remotes/origin/*";
        git(path, &["config", "remote.origin.fetch", fetch]);
        git(path, &["config", "branch.master.remote", "origin"]);
        git(path, &["config", "branch.master.merge", "refs/heads/x"]);
        let repository = Repository::load(path, SortCommit::Chronological, None).unwrap();
        let state = |r: &Repository| r.branch_tracking()["master"].state;
        assert_eq!(
            state(&repository),
            TrackState::Counts {
                ahead: 0,
                behind: 0
            }
        );
        git(path, &["update-ref", "-d", "refs/remotes/origin/x"]);
        let repository = Repository::load(path, SortCommit::Chronological, None).unwrap();
        assert_eq!(state(&repository), TrackState::Gone);
    }

    // A stash with no parent, which another tool can leave in refs/stash, stopped the app loading.
    #[test]
    fn test_load_a_stash_without_parent() {
        use crate::test_support::git::{git, GitRepository};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let repo = GitRepository::new(path);
        repo.init();
        std::fs::write(path.join("a.txt"), "a\n").unwrap();
        repo.add(&["a.txt"]);
        repo.commit("first", "2024-01-01");
        let root = git(path, &["commit-tree", "-m", "x", "HEAD^{tree}"]);
        git(
            path,
            &["update-ref", "--create-reflog", "refs/stash", root.trim()],
        );
        let repository = Repository::load(path, SortCommit::Chronological, None).unwrap();
        assert!(repository.head_commit().is_some());
    }

    #[test]
    fn test_parse_iso_date_of_a_broken_date() {
        // what git prints for a commit whose date or time zone is broken
        for broken in ["%aI", "2023-11-19T02:52:20+99:99"] {
            assert_eq!(parse_iso_date(broken), ZonedDateTime::default());
        }
        let date = parse_iso_date("2023-11-19T02:52:20+08:00");
        assert_eq!(
            date.strftime("%Y-%m-%dT%H:%M:%S%:z").to_string(),
            "2023-11-19T02:52:20+08:00"
        );
    }

    #[test]
    fn test_load_alongside_commits() {
        let before = std::time::Instant::now();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let git = crate::test_support::git::GitRepository::new(path);
        git.init();
        git.commit("init", "2024-01-01");
        std::fs::write(path.join("a"), "a\n").unwrap();
        git_output(
            path,
            &["remote", "add", "origin", "https://example.com/r.git"],
        )
        .unwrap();

        // the status, remotes and refs are loaded in the background while the commits are
        let repository = Repository::load(path, SortCommit::Chronological, None).unwrap();
        assert_eq!(repository.loaded_local_change_count(), 1);
        // taken by the page, the count stays as loaded, without running git status again
        std::fs::write(path.join("b"), "b\n").unwrap();
        let taken = |repository: &Repository| {
            let (files, seen) = repository.take_loaded_local_changes();
            (files.changes.count(), seen)
        };
        assert_eq!(taken(&repository), (1, Seen::First));
        assert_eq!(repository.loaded_local_change_count(), 1);
        // taken again, the page loads them again, see `LocalChangesState::restore`
        assert_eq!(taken(&repository), (1, Seen::Again));
        repository
            .set_local_changes(crate::git::FilesSnapshot::load(path, &GitFiles::of(path)).unwrap());
        assert_eq!(taken(&repository), (2, Seen::First));
        // a `git status` started before is older than them: dropped
        let older = crate::git::FilesSnapshot::of(Default::default(), 0, before);
        repository.set_local_changes(older);
        assert_eq!(repository.loaded_local_change_count(), 2);
        // one with a conflict is kept like any other
        let changes = crate::git::LocalChanges {
            unstaged: vec![crate::git::LocalChangeFile {
                path: "c".into(),
                orig_path: None,
                status: crate::git::LocalChangeStatus::Conflicted,
            }],
            staged: vec![],
        };
        let conflicted = crate::git::FilesSnapshot::of(changes, 0, Instant::now());
        repository.set_local_changes(conflicted);
        assert_eq!(repository.loaded_local_change_count(), 1);
        assert_eq!(repository.remotes(), ["origin"]);
        assert_eq!(
            repository.refs_snapshot(),
            Some(refs_snapshot(path, &GitFiles::of(path)).unwrap().as_str())
        );
        assert!(repository.branch_tracking().is_empty());
    }

    #[test]
    fn test_locate_repository() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap();
        git_output(&path, &["init", "-q", "wt"]).unwrap();
        git_output(&path, &["init", "-q", "--bare", "bare.git"]).unwrap();
        std::fs::create_dir(path.join("wt/sub")).unwrap();

        // from a subdirectory: the top of the working tree, and git's files, where git says,
        // relative to where it ran
        // its folder resolved, as a new repository has no index yet
        let index = |files: &GitFiles| {
            let path = files.path(GitFile::Index);
            path.parent().unwrap().canonicalize().unwrap().join("index")
        };
        let (toplevel, files) = locate_repository(&path.join("wt/sub")).unwrap();
        assert_eq!(toplevel, Some(path.join("wt")));
        assert_eq!(index(&files), path.join("wt/.git/index"));
        assert_eq!(
            files.path(GitFile::MergeHead).parent(),
            files.path(GitFile::Index).parent()
        );
        // a bare repository has no working tree
        let (toplevel, files) = locate_repository(&path.join("bare.git")).unwrap();
        assert_eq!(toplevel, None);
        assert_eq!(index(&files), path.join("bare.git/index"));
        assert!(locate_repository(&path).is_err());
    }

    #[test]
    fn test_load_says_why_it_failed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let repo = crate::test_support::git::GitRepository::new(path);
        repo.init();
        repo.commit("first", "2024-01-01");
        // a branch to an object that doesn't exist, like after a broken copy of the repository
        let missing = "1234567890123456789012345678901234567890\n";
        std::fs::write(path.join(".git/refs/heads/broken"), missing).unwrap();
        let err = Repository::load(path, SortCommit::Chronological, None).unwrap_err();
        assert!(
            err.to_string()
                .starts_with("git rev-list failed: fatal: bad object"),
            "{err}"
        );
    }

    // Commits with one to three parents among those before, some dated before their parents, from
    // `git fast-import`: enough for several `git log`, see `COMMITS_PER_PROCESS`.
    fn import_history(path: &Path, commits: usize) {
        let mut random = 7u64;
        let mut below = |n: usize| {
            random = random.wrapping_mul(6364136223846793005).wrapping_add(1);
            (random >> 33) as usize % n
        };
        let mut stream = String::new();
        for i in 1..=commits {
            let date = 1_700_000_000 + i * 60 - below(5) * 90;
            let branch = below(4);
            stream += &format!("commit refs/heads/b{branch}\nmark :{i}\n");
            stream += &format!("author Ann <ann@old> {date} +0100\n");
            stream += &format!("committer Bo <bo@old> {date} +0100\n");
            let message = format!("commit {i}\n\nbody\n");
            stream += &format!("data {}\n{message}\n", message.len());
            if i > 1 {
                let nearby = |n: usize| (i - 1).saturating_sub(n).max(1);
                let mut parents = vec![nearby(below(6))];
                for _ in 0..below(8).saturating_sub(5) {
                    parents.push(nearby(below(40)));
                }
                parents.dedup();
                stream += &format!("from :{}\n", parents[0]);
                for parent in &parents[1..] {
                    stream += &format!("merge :{parent}\n");
                }
            }
        }
        let mut import = git_command()
            // the branches move to commits not after theirs
            .args(["fast-import", "--quiet", "--force"])
            .current_dir(path)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = import.stdin.take().unwrap();
        stdin.write_all(stream.as_bytes()).unwrap();
        drop(stdin);
        assert!(import.wait().unwrap().success());
    }

    fn shown(commits: &[Arc<Commit>]) -> Vec<String> {
        commits.iter().map(|c| format!("{c:?}")).collect()
    }

    // The commits read by several processes are those of one `git log`, in its order.
    #[rstest]
    #[case(SortCommit::Chronological, "--date-order", None)]
    #[case(SortCommit::Topological, "--topo-order", None)]
    #[case(SortCommit::Chronological, "--date-order", Some(4500))]
    fn test_load_commits_in_the_order_of_git_log(
        #[case] sort: SortCommit,
        #[case] order: &str,
        #[case] max_count: Option<usize>,
    ) {
        use crate::test_support::git::{git, GitRepository};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        GitRepository::new(path).init();
        import_history(path, 9000);
        // a detached HEAD, on a commit of no branch
        git(path, &["checkout", "-q", "--detach", "b0"]);
        git(path, &["commit", "-q", "--allow-empty", "-m", "detached"]);

        let repository = Repository::load(path, sort, max_count).unwrap();
        let count = max_count.unwrap_or(usize::MAX).to_string();
        let mut args = vec!["log", "--branches", "HEAD", order, "--format=%H %P|%an|%s"];
        if max_count.is_some() {
            args.extend(["--max-count", &count]);
        }
        let expected = git(path, &args);
        let expected: Vec<&str> = expected.lines().collect();
        assert!(
            expected.len() > 2 * COMMITS_PER_PROCESS,
            "{}",
            expected.len()
        );
        let loaded: Vec<String> = repository
            .all_commits()
            .iter()
            .map(|c| {
                let parents: Vec<&str> =
                    c.parent_commit_hashes.iter().map(|p| p.as_str()).collect();
                let (hash, parents) = (c.commit_hash.as_str(), parents.join(" "));
                format!("{hash} {parents}|{}|{}", c.author_name, c.subject)
            })
            .collect();
        assert!(loaded.iter().map(String::as_str).eq(expected));
    }

    // Loaded again, a repository is as loaded anew, whatever changed: commits added, amended away,
    // and gone with their branch. The commits it had are shared, not read again.
    #[test]
    fn test_reload_is_like_a_load() {
        use crate::test_support::git::{git, GitRepository};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        GitRepository::new(path).init();
        import_history(path, 300);
        git(path, &["checkout", "-q", "b0"]);
        let sort = SortCommit::Chronological;
        let mut before = Repository::load(path, sort, None).unwrap();
        let changes: [&[&str]; 5] = [
            &["commit", "-q", "--allow-empty", "-m", "new"],
            &["commit", "-q", "--allow-empty", "--amend", "-m", "amended"],
            &["branch", "-q", "-D", "b1"],
            &["reset", "-q", "--hard", "HEAD~3"],
            &[
                "merge", "-q", "--no-ff", "-s", "ours", "-m", "merge", "b2", "b3",
            ],
        ];
        for change in changes {
            git(path, change);
            let cancel = Cancel::default();
            let reloaded =
                Repository::load_scoped(path, sort, None, None, Some(&before), &cancel).unwrap();
            let anew = Repository::load(path, sort, None).unwrap();
            assert_eq!(shown(reloaded.all_commits()), shown(anew.all_commits()));
            for commit in reloaded.all_commits() {
                if let Some(kept) = before.shared_commit(&commit.commit_hash) {
                    assert!(Arc::ptr_eq(kept, commit));
                }
            }
            before = reloaded;
        }
    }

    // What a reload can't take from the repository loaded before: the parents of the last commits
    // of a shallow clone, which has them once it fetched more, and the names .mailmap changes.
    #[test]
    fn test_reload_reads_the_commits_that_changed() {
        use crate::test_support::git::{git, GitRepository};

        let dir = tempfile::tempdir().unwrap();
        let origin = dir.path().join("origin");
        std::fs::create_dir(&origin).unwrap();
        GitRepository::new(&origin).init();
        import_history(&origin, 20);
        let url = format!("file://{}", origin.display());
        let clone = ["clone", "-q", "--depth", "1", "-b", "b0", &url, "clone"];
        git(dir.path(), &clone);
        let path = dir.path().join("clone");
        let sort = SortCommit::Chronological;
        let load = |before: Option<&Repository>| {
            let cancel = Cancel::default();
            Repository::load_scoped(&path, sort, None, None, before, &cancel).unwrap()
        };

        let shallow = load(None);
        assert_eq!(shallow.all_commits().len(), 1);
        git(&path, &["fetch", "-q", "--unshallow"]);
        let reloaded = load(Some(&shallow));
        assert!(reloaded.all_commits().len() > 1);
        assert_eq!(
            shown(reloaded.all_commits()),
            shown(load(None).all_commits())
        );

        let mapped = load(None);
        assert_eq!(mapped.all_commits()[0].author_name, "Ann");
        std::fs::write(path.join(".mailmap"), "Anna <ann@old>\n").unwrap();
        let reloaded = load(Some(&mapped));
        assert_eq!(reloaded.all_commits()[0].author_name, "Anna");
    }

    // A commit missing from a broken repository fails the load, with git's error.
    #[test]
    fn test_load_fails_on_a_missing_commit() {
        use crate::test_support::git::GitRepository;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let repo = GitRepository::new(path);
        repo.init();
        repo.commit("one", "2024-01-01");
        let hash = repo.rev_parse_head();
        let missing = CommitHash::from("1234567890123456789012345678901234567890");
        let hashes = [CommitHash::from(hash.trim()), missing];
        let err = read_commits(path, &hashes, false, &Cancel::default()).unwrap_err();
        assert!(
            err.starts_with("git log failed: fatal: bad object"),
            "{err}"
        );
    }

    #[test]
    fn test_head_only() {
        use crate::test_support::git::GitRepository;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let repo = GitRepository::new(path);
        repo.init();
        repo.commit("base", "2024-01-01");
        repo.checkout_b("other");
        repo.commit("other", "2024-01-02");
        repo.checkout("master");
        repo.commit("main", "2024-01-03");

        let subjects = |repository: &Repository| -> Vec<String> {
            let history = repository.head_history();
            repository
                .all_commits()
                .iter()
                .map(|c| {
                    let mark = if history.contains(&c.commit_hash) {
                        ""
                    } else {
                        "-"
                    };
                    format!("{mark}{}", c.subject)
                })
                .collect()
        };
        // all commits, the other branch's off the history of HEAD
        let all = Repository::load(path, SortCommit::Chronological, None).unwrap();
        assert_eq!(subjects(&all), ["main", "-other", "base"]);
        let head = ["HEAD".to_string()];
        let sort = SortCommit::Chronological;
        let head_only =
            Repository::load_scoped(path, sort, None, Some(&head), None, &Cancel::default())
                .unwrap();
        assert_eq!(subjects(&head_only), ["main", "base"]);
    }

    #[test]
    fn test_refs_snapshot_sees_stashes() {
        use crate::test_support::git::GitRepository;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let repo = GitRepository::new(path);
        repo.init();
        std::fs::write(path.join("f"), "a\n").unwrap();
        repo.add(&["f"]);
        repo.commit("base", "2024-01-01");
        let before = refs_snapshot(path, &GitFiles::of(path)).unwrap();
        std::fs::write(path.join("f"), "b\n").unwrap();
        git_output(path, &["stash", "push", "-q"]).unwrap();
        // a stash made outside the app reloads the sidebar, which drops stashes by position
        let one = refs_snapshot(path, &GitFiles::of(path)).unwrap();
        assert_ne!(one, before);
        std::fs::write(path.join("f"), "c\n").unwrap();
        git_output(path, &["stash", "push", "-q"]).unwrap();
        let two = refs_snapshot(path, &GitFiles::of(path)).unwrap();
        // so does dropping an older one, which leaves refs/stash as it is
        git_output(path, &["stash", "drop", "-q", "stash@{1}"]).unwrap();
        assert_ne!(refs_snapshot(path, &GitFiles::of(path)).unwrap(), two);
    }

    #[test]
    fn test_load_commits_with_separators_in_messages() {
        use crate::test_support::git::{git, GitRepository};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let repo = GitRepository::new(path);
        repo.init();
        repo.commit("first", "2024-01-01");
        // the bytes git log's fields and records were once split on
        repo.commit("sub\x1fject\x01\n\nbo\x1fdy", "2024-01-02");
        std::fs::write(path.join("f"), "x").unwrap();
        repo.add(&["f"]);
        git(path, &["stash", "push", "-q", "-m", "st\x1fash"]);

        let repository = Repository::load(path, SortCommit::Chronological, None).unwrap();
        let head = repository.head_commit().unwrap();
        let commit = repository.commit(&head).unwrap();
        assert_eq!(commit.subject, "sub\x1fject\x01");
        assert_eq!(commit.body, "bo\x1fdy\n");
        assert_eq!(repository.parents_hash(&head).len(), 1);
        let stash = repository
            .all_refs()
            .into_iter()
            .find_map(|r| match r {
                Ref::Stash { message, .. } => Some(message.clone()),
                _ => None,
            })
            .unwrap();
        assert_eq!(stash, "On master: st\x1fash");
    }

    #[rstest]
    #[case("2024-01-01T01:02:03Z", "2024-01-01T01:02:03Z", "+0000")]
    #[case("2024-01-01T01:02:03+00:00", "2024-01-01T01:02:03Z", "+0000")]
    #[case("2024-01-01T01:02:03+09:30", "2023-12-31T15:32:03Z", "+0930")]
    #[case("2024-01-01T01:02:03-03:30", "2024-01-01T04:32:03Z", "-0330")]
    fn test_parse_iso_date_preserves_offset(
        #[case] input: &str,
        #[case] timestamp: &str,
        #[case] offset: &str,
    ) {
        let date = parse_iso_date(input);

        assert_eq!(date.timestamp().to_string(), timestamp);
        assert_eq!(date.strftime("%Y-%m-%d").to_string(), "2024-01-01");
        assert_eq!(
            date.strftime("%Y-%m-%d %H:%M:%S %z").to_string(),
            format!("2024-01-01 01:02:03 {offset}")
        );
    }

    #[rstest]
    #[case("2024-03-10T06:59:59+00:00", "2024-03-10 01:59:59 -0500")]
    #[case("2024-03-10T07:00:00+00:00", "2024-03-10 03:00:00 -0400")]
    fn test_commit_date_conversion_respects_daylight_saving_time(
        #[case] input: &str,
        #[case] expected: &str,
    ) {
        let time_zone = TimeZone::posix("EST5EDT,M3.2.0,M11.1.0").unwrap();
        let date = parse_iso_date(input).with_time_zone(time_zone);

        assert_eq!(date.strftime("%Y-%m-%d %H:%M:%S %z").to_string(), expected);
    }
}

// A commit made while the repository loads, after its commits are listed, is seen by the next
// check of the refs: the snapshot loaded with it is of before, not of after.
#[cfg(test)]
#[test]
fn test_refs_changed_while_loading_are_seen_by_the_next_check() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_path_buf();
    let git = crate::test_support::git::GitRepository::new(&path);
    git.init();
    git.commit("one", "2024-01-01");
    let outside = path.clone();
    let commit =
        move || crate::test_support::git::GitRepository::new(&outside).commit("two", "2024-01-02");
    AFTER_LISTED.with(|hook| hook.set(Some(Box::new(commit))));
    let repository = Repository::load(&path, SortCommit::Chronological, None).unwrap();
    assert_eq!(repository.all_commits().len(), 1);
    assert_ne!(
        repository.refs_snapshot.as_deref(),
        refs_snapshot(&path, &GitFiles::of(&path)).ok().as_deref()
    );
}
