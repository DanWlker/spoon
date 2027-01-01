// The diffs of commits and of the local changes, the files they change, and applying a patch.

use rustc_hash::{FxHashMap, FxHashSet};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::background::Cancel;

use super::{
    check_attr, fits_a_command_line, git_output, git_output_bytes_until, git_run_until,
    parse_name_status, pathspecs, submodule::gitlinks_at, text_from_git, work_path, CommitHash,
    LocalChangeStatus, Repository, WorkTree,
};

// Tells the paths whose diff shows text converted from them (a diff driver with a `textconv`, set in
// .gitattributes), which can't be applied back as a patch; on the thread loading the diff.
#[derive(Debug, Default, Clone)]
pub struct ConvertedPaths {
    repository: PathBuf,
    textconv_drivers: Vec<String>,
}

impl ConvertedPaths {
    // Those of `paths`.
    pub fn of(&self, paths: &[&str]) -> FxHashSet<String> {
        if self.textconv_drivers.is_empty() || paths.is_empty() {
            return FxHashSet::default();
        }
        check_attr(&self.repository, "diff", paths)
            .into_iter()
            .filter(|(_, driver)| self.textconv_drivers.contains(driver))
            .map(|(path, _)| path)
            .collect()
    }
}

impl Repository {
    pub fn converted_paths(&self) -> ConvertedPaths {
        ConvertedPaths {
            repository: self.path.clone(),
            textconv_drivers: self.textconv_drivers.clone(),
        }
    }

    #[cfg(test)]
    pub fn commit_detail(&self, commit_hash: &CommitHash) -> (super::Commit, Arc<[FileChange]>) {
        let commit = self.commit(commit_hash).unwrap().clone();
        let changes = self.changes_work(None, commit_hash)(&Cancel::default());
        (commit, changes.changes)
    }

    // What changed from `base` to the commit, from what it is compared to when None (see
    // `commit_base`): its files, and the submodules among them. As work to run on another thread,
    // stopping early once the job it runs for is dropped, see `Job::read`.
    pub fn changes_work(
        &self,
        base: Option<&CommitHash>,
        commit_hash: &CommitHash,
    ) -> impl FnOnce(&Cancel) -> CommitChanges + Send + 'static {
        let base = match base {
            Some(base) => Some(base.as_str().to_string()),
            None => self.commit_base(commit_hash),
        };
        let (path, target) = (self.path.clone(), commit_hash.as_str().to_string());
        move |cancel| {
            let Some(base) = base else {
                return CommitChanges::default();
            };
            let changes = diff_summary(&path, &base, &target, cancel);
            // under its name before a rename too
            let paths: Vec<&str> = changes
                .iter()
                .flat_map(|change| match change {
                    FileChange::Move { from, to } => vec![from.as_str(), to.as_str()],
                    change => vec![change.path()],
                })
                .collect();
            let gitlinks = ChangedGitlinks {
                commit: gitlinks_at(&path, &target, &paths, cancel),
                base: gitlinks_at(&path, &base, &paths, cancel),
            };
            CommitChanges {
                changes: changes.into(),
                gitlinks,
            }
        }
    }

    // What a commit changed is compared to: its first parent, or the empty tree for a root commit.
    fn commit_base(&self, commit_hash: &CommitHash) -> Option<String> {
        match self.parents_hash(commit_hash).first() {
            Some(parent) => Some(parent.as_str().to_string()),
            None => self.empty_tree.clone(),
        }
    }

    #[cfg(test)]
    pub fn local_change_diff(&self, paths: &[&str], of: DiffOf, context: usize) -> String {
        let options = DiffOptions {
            context,
            ..Default::default()
        };
        self.local_change_diff_work(paths, of, options)
            .run(&Cancel::default())
    }

    // `local_change_diff` as work to run on another thread.
    pub fn local_change_diff_work(
        &self,
        paths: &[&str],
        of: DiffOf,
        options: DiffOptions,
    ) -> DiffWork {
        if paths.is_empty() {
            return DiffWork::empty();
        }
        if !fits_a_command_line(paths) {
            return DiffWork::new(options.whitespace, |_| TOO_MANY_FILES.into());
        }
        DiffWork::new(
            options.whitespace,
            local_change_diff_work(&self.path, paths, of, options),
        )
    }

    // The tree to compare the index to while amending: `HEAD^`, or the empty tree for a root
    // commit. The name, not the resolved tree: the commands naming it read like the ones a user
    // would type, see `GitArgs`.
    pub fn amend_base(&self) -> std::result::Result<String, String> {
        git_output(&self.path, &["rev-parse", "--verify", "--quiet", "HEAD^"])
            .map(|_| "HEAD^".to_string())
            .or_else(|_| {
                self.empty_tree
                    .clone()
                    .ok_or_else(|| "no empty tree".to_string())
            })
    }

    // The diff of `paths` (all files when empty) made by a commit, against its first parent,
    // shown by `options`, as work to run on another thread.
    pub fn commit_diff_work(
        &self,
        commit_hash: &CommitHash,
        paths: &[&str],
        options: DiffOptions,
    ) -> DiffWork {
        match self.commit_base(commit_hash) {
            Some(base) => self.diff_between_work(&base, commit_hash.as_str(), paths, options),
            None => DiffWork::empty(),
        }
    }

    // The diff of `paths` (all files when empty) from one commit to another, showing `context`
    // lines around each change.
    #[cfg(test)]
    pub fn diff_between(&self, base: &str, target: &str, paths: &[&str], context: usize) -> String {
        let options = DiffOptions {
            context,
            ..Default::default()
        };
        self.diff_between_work(base, target, paths, options)
            .run(&Cancel::default())
    }

    // `diff_between` as work to run on another thread.
    pub fn diff_between_work(
        &self,
        base: &str,
        target: &str,
        paths: &[&str],
        options: DiffOptions,
    ) -> DiffWork {
        if !fits_a_command_line(paths) {
            return DiffWork::new(options.whitespace, |_| TOO_MANY_FILES.into());
        }
        let mut args: Vec<String> = PATCH_DIFF_ARGS.iter().map(|a| a.to_string()).collect();
        args.extend(["-M", base, target].map(String::from));
        args.extend(options.args());
        args.push("--".into());
        args.extend(pathspecs(paths));
        let path = self.path.clone();
        DiffWork::new(options.whitespace, move |cancel| {
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            git_output_bytes_until(&path, &args, cancel)
                .map(|out| text_from_git(&out))
                .unwrap_or_default()
        })
    }
}

// The lines a change adds to a file and removes from it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineCount {
    pub added: usize,
    pub removed: usize,
}

impl Repository {
    // The lines changed in each file of a section of the local changes, as work to run on another
    // thread: git compares the content of every file, which takes a while with many. What git
    // doesn't track has none.
    pub fn local_line_counts_work(
        &self,
        of: DiffOf,
        whitespace: Whitespace,
    ) -> impl FnOnce(&Cancel) -> FxHashMap<String, LineCount> + Send + 'static {
        let mut args = vec![];
        if let DiffOf::Staged { base } = of {
            args.extend(["--cached", "-M"]);
            args.extend(base);
        }
        line_counts_work(&self.path, &args, whitespace)
    }

    // The lines changed in each file from `base` to the commit, see `changes_work`.
    pub fn commit_line_counts_work(
        &self,
        base: Option<&CommitHash>,
        commit_hash: &CommitHash,
        whitespace: Whitespace,
    ) -> impl FnOnce(&Cancel) -> FxHashMap<String, LineCount> + Send + 'static {
        let base = match base {
            Some(base) => Some(base.as_str().to_string()),
            None => self.commit_base(commit_hash),
        };
        let work = base.map(|base| {
            line_counts_work(&self.path, &["-M", &base, commit_hash.as_str()], whitespace)
        });
        move |cancel| work.map(|work| work(cancel)).unwrap_or_default()
    }
}

fn line_counts_work(
    path: &Path,
    of: &[&str],
    whitespace: Whitespace,
) -> impl FnOnce(&Cancel) -> FxHashMap<String, LineCount> + Send + 'static {
    // like `PATCH_DIFF_ARGS`; a submodule has no lines of its own
    let mut args = vec!["-c", "diff.autoRefreshIndex=false", "diff"];
    args.extend(["--numstat", "-z", "--no-ext-diff", "--ignore-submodules"]);
    args.extend(whitespace.arg());
    args.extend(of);
    args.push("--");
    let args: Vec<String> = args.into_iter().map(String::from).collect();
    let path = path.to_path_buf();
    move |cancel| {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        git_output_bytes_until(&path, &args, cancel)
            .map(|out| parse_numstat(&out))
            .unwrap_or_default()
    }
}

// `git diff --numstat -z` output: "<added>\t<removed>\t<path>", the path empty for a rename, its two
// paths following. Binary files, "-" for both, and those with no line changed, like a mode, are
// left out, and the conflicted ones, listed twice: compared to our side, with the markers.
fn parse_numstat(bytes: &[u8]) -> FxHashMap<String, LineCount> {
    let mut counts: FxHashMap<String, Option<LineCount>> = FxHashMap::default();
    let mut tokens = bytes.split(|b| *b == 0);
    while let Some(entry) = tokens.next().filter(|entry| !entry.is_empty()) {
        let mut parts = entry.splitn(3, |b| *b == b'\t');
        let mut number = || std::str::from_utf8(parts.next()?).ok()?.parse().ok();
        let (added, removed) = (number(), number());
        let mut path = parts.next().unwrap_or_default();
        if path.is_empty() {
            path = tokens.nth(1).unwrap_or_default();
        }
        let count = added
            .zip(removed)
            .map(|(added, removed)| LineCount { added, removed })
            .filter(|count| count.added + count.removed > 0);
        counts
            .entry(text_from_git(path))
            .and_modify(|twice| *twice = None)
            .or_insert(count);
    }
    let counts = counts.into_iter();
    counts
        .filter_map(|(path, count)| Some((path, count?)))
        .collect()
}

impl WorkTree {
    // Applies `patch`, a diff produced by `local_change_diff`, to the index: forward stages it,
    // in reverse unstages it.
    pub fn apply_patch(
        &self,
        patch: &str,
        direction: PatchDirection,
    ) -> std::result::Result<(), String> {
        // as it is, whatever apply.whitespace says
        let args: &[&str] = match direction {
            PatchDirection::Forward => &["apply", "--whitespace=nowarn", "--cached", "-"],
            PatchDirection::Reverse => {
                &["apply", "--whitespace=nowarn", "--cached", "--reverse", "-"]
            }
        };
        self.run(args, Some(patch))
    }
}

// Which way git applies a patch: forward, making its changes (staging them), or in reverse, taking
// them back (unstaging or discarding them). A partial patch is made for its direction, see
// `DiffHunk::partial_patch`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PatchDirection {
    Forward,
    Reverse,
}

// The submodules (gitlinks) among the paths a commit changed, with the commit each records: in
// it, and in what it is compared to, a submodule deleted being a gitlink in the base only.
#[derive(Debug, Default, Clone)]
pub struct ChangedGitlinks {
    pub commit: FxHashMap<String, String>,
    pub base: FxHashMap<String, String>,
}

impl ChangedGitlinks {
    pub fn contains(&self, path: &str) -> bool {
        self.commit.contains_key(path) || self.base.contains_key(path)
    }
}

// What changed from one commit to another, see `Repository::changes_work`. Shared by the tabs of
// the details rather than copied: a commit can change 100k files.
#[derive(Debug, Default)]
pub struct CommitChanges {
    pub changes: Arc<[FileChange]>,
    pub gitlinks: ChangedGitlinks,
}

#[derive(Debug, Clone)]
pub enum FileChange {
    Add { path: String },
    Modify { path: String },
    Delete { path: String },
    Move { from: String, to: String },
}

impl FileChange {
    // The path it leaves the file at, the one the diff names: `to` for a rename.
    pub fn path(&self) -> &str {
        match self {
            FileChange::Add { path }
            | FileChange::Modify { path }
            | FileChange::Delete { path } => path,
            FileChange::Move { to, .. } => to,
        }
    }

    // Its letter, like git's: "A" added, "M" modified, "D" deleted, "R" renamed.
    pub fn symbol(&self) -> &'static str {
        match self {
            FileChange::Add { .. } => "A",
            FileChange::Modify { .. } => "M",
            FileChange::Delete { .. } => "D",
            FileChange::Move { .. } => "R",
        }
    }
}

fn diff_summary(path: &Path, base: &str, target: &str, cancel: &Cancel) -> Vec<FileChange> {
    // -z leaves paths as they are, git would quote those with special characters
    let args = ["diff", "--name-status", "-z", "-M", base, target];
    git_output_bytes_until(path, &args, cancel)
        .map(|out| parse_name_status(&out))
        .unwrap_or_default()
        .into_iter()
        .filter_map(|file| match file.status {
            LocalChangeStatus::Added => Some(FileChange::Add { path: file.path }),
            LocalChangeStatus::Modified | LocalChangeStatus::TypeChanged => {
                Some(FileChange::Modify { path: file.path })
            }
            LocalChangeStatus::Deleted => Some(FileChange::Delete { path: file.path }),
            LocalChangeStatus::Renamed | LocalChangeStatus::Copied => Some(FileChange::Move {
                from: file.orig_path.unwrap_or_default(),
                to: file.path,
            }),
            LocalChangeStatus::Untracked | LocalChangeStatus::Conflicted => None,
        })
        .collect()
}

// A diff in the format it is parsed in, and applied back as a patch: ignoring user config that
// changes it, like colors, external diff tools or other prefixes. Files converted to text to diff
// them are shown so, without hunks to apply, see `ParsedDiff::drop_converted`. Paths are not
// quoted, so `+++ b/é.txt` names the file as it is (tabs and quotes in names still are). A diff
// of the work tree doesn't save in the index the stat it refreshed, which takes its lock whatever
// `GIT_OPTIONAL_LOCKS` says, see `git_command`; the output is the same. Not `git diff-files`,
// which leaves out the user's `diff.algorithm`, unlike the staged diff.
const PATCH_DIFF_ARGS: [&str; 9] = [
    "-c",
    "core.quotePath=false",
    "-c",
    "diff.autoRefreshIndex=false",
    "diff",
    "--no-color",
    "--no-ext-diff",
    "--src-prefix=a/",
    "--dst-prefix=b/",
];

// Shown, as a diff without hunks, in place of a diff of more paths than a command line takes,
// which git can't read from its input: it wouldn't start, leaving the diff empty.
pub const TOO_MANY_FILES: &str = "Too many files to show in one diff, select fewer";

// The lines git shows around a change by default.
pub const DEFAULT_DIFF_CONTEXT: usize = 3;

// Which changes of the working tree a diff shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffOf<'a> {
    Unstaged,
    // a file git doesn't track, diffed against nothing, one path at a time
    Untracked,
    // compared to `base`, HEAD when None, see `amend_base`
    Staged { base: Option<&'a str> },
}

// Whether the diffs and the blame show the changes of whitespace only.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Whitespace {
    #[default]
    Shown,
    Ignored,
}

impl Whitespace {
    pub fn toggled(self) -> Self {
        match self {
            Whitespace::Shown => Whitespace::Ignored,
            Whitespace::Ignored => Whitespace::Shown,
        }
    }

    // Git's option for it, of `diff` and `blame` alike.
    pub(super) fn arg(self) -> Option<&'static str> {
        (self == Whitespace::Ignored).then_some("-w")
    }

    // In the title of what is shown so.
    pub fn note(self) -> Option<String> {
        (self == Whitespace::Ignored).then(|| "whitespace ignored".into())
    }
}

// How the diffs are shown, the same on every page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiffOptions {
    // the lines shown around each change, see `AppContext::adjust_diff_context`
    pub context: usize,
    pub whitespace: Whitespace,
}

impl Default for DiffOptions {
    fn default() -> Self {
        Self {
            context: DEFAULT_DIFF_CONTEXT,
            whitespace: Whitespace::Shown,
        }
    }
}

impl DiffOptions {
    fn args(self) -> impl Iterator<Item = String> {
        let whitespace = self.whitespace.arg().map(String::from);
        [format!("--unified={}", self.context)]
            .into_iter()
            .chain(whitespace)
    }
}

// The work making a diff, stopping early once the job it runs for is dropped, see
// `Job::read`.
pub struct DiffWork {
    // what the diff made leaves out, see `ParsedDiff::whitespace`
    pub whitespace: Whitespace,
    make: Box<dyn FnOnce(&Cancel) -> String + Send>,
}

impl DiffWork {
    pub fn new(
        whitespace: Whitespace,
        make: impl FnOnce(&Cancel) -> String + Send + 'static,
    ) -> Self {
        let make = Box::new(make);
        Self { whitespace, make }
    }

    // A diff of nothing.
    pub fn empty() -> Self {
        Self::new(Whitespace::Shown, |_| String::new())
    }

    pub fn run(self, cancel: &Cancel) -> String {
        (self.make)(cancel)
    }
}

// The diff of the local changes of `targets`, see `Repository::local_change_diff_work`.
fn local_change_diff_work(
    path: &Path,
    targets: &[&str],
    of: DiffOf,
    options: DiffOptions,
) -> impl FnOnce(&Cancel) -> String + Send + 'static {
    let mut args: Vec<String> = PATCH_DIFF_ARGS.iter().map(|a| a.to_string()).collect();
    args.extend(options.args());
    match of {
        DiffOf::Staged { base } => {
            args.push("--cached".into());
            args.extend(base.map(String::from));
            args.push("--".into());
            args.extend(pathspecs(targets));
        }
        DiffOf::Untracked => {
            args.extend(["--no-index", "--", "/dev/null"].map(String::from));
            args.extend(targets.iter().map(|t| t.to_string()));
        }
        DiffOf::Unstaged => {
            args.push("--".into());
            args.extend(pathspecs(targets));
        }
    }
    let path = path.to_path_buf();
    // git lists a folder of untracked files as one where `status.showUntrackedFiles` is "normal":
    // it can't diff it against nothing; one with a repository of its own stays without a diff
    let folder = match (of, targets) {
        (DiffOf::Untracked, [folder]) => Some(folder.to_string()).filter(|folder| {
            let folder = work_path(&path, folder);
            folder.is_dir() && !folder.is_symlink()
        }),
        _ => None,
    };
    // `--no-index` exits with 1 when the files differ
    move |cancel| {
        if let Some(folder) = folder {
            let args = ["ls-files", "--others", "--exclude-standard", "-z", "--"];
            let specs = pathspecs(&[&folder]);
            let args = [&args[..], &[specs[0].as_str()]].concat();
            let files = git_output_bytes_until(&path, &args, cancel).unwrap_or_default();
            let files = text_from_git(&files).replace('\0', "\n");
            // a repository of its own is listed as itself
            if files.trim_end() == folder {
                return String::new();
            }
            return format!("An untracked folder, with these files:\n\n{files}");
        }
        git_run_until(&path, &args, cancel)
            .map_or_else(String::new, |out| text_from_git(&out.stdout))
    }
}

// The empty tree, as the base of a root commit.
pub(super) fn empty_tree(path: &Path) -> std::result::Result<String, String> {
    git_output(path, &["hash-object", "-t", "tree", "/dev/null"]).map(|s| s.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::read_head_commit;
    use crate::git::run_task;
    use crate::git::GitCommand;
    use crate::git::GitTask;
    use crate::git::SortCommit;

    // A diff of more paths than a command line takes, like a folder of many files filtered, said
    // so: git didn't start, and the diff was empty.
    #[test]
    fn test_diff_of_more_paths_than_a_command_line_takes() {
        use crate::test_support::git::GitRepository;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let repo = GitRepository::new(path);
        repo.init();
        std::fs::write(path.join("a"), "a\n").unwrap();
        repo.add(&["a"]);
        repo.commit("c1", "2024-01-01");
        let repository = Repository::load(path, SortCommit::Chronological, None).unwrap();
        let names: Vec<String> = (0..60_000)
            .map(|i| format!("a/directory/with/a/longer/name/f{i:05}"))
            .collect();
        let paths: Vec<&str> = names.iter().map(String::as_str).collect();
        let head = repository.head_commit().unwrap();
        let diff = repository.diff_between("HEAD", head.as_str(), &paths, 3);
        assert_eq!(diff, TOO_MANY_FILES);
        let diff = repository.local_change_diff(&paths, DiffOf::Unstaged, 3);
        assert_eq!(diff, TOO_MANY_FILES);
    }

    // The diff of a folder holding a file touched but unchanged leaves the index as it is: `git
    // diff` saved the stat it refreshed, taking the index's lock, whatever `GIT_OPTIONAL_LOCKS`
    // says, which made a rebase running meanwhile stop halfway.
    #[test]
    fn test_unstaged_diff_leaves_the_index_as_it_is() {
        use crate::test_support::git::GitRepository;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let repo = GitRepository::new(path);
        repo.init();
        std::fs::create_dir(path.join("d")).unwrap();
        std::fs::write(path.join("d/a"), "a\n").unwrap();
        std::fs::write(path.join("d/b"), "b\n").unwrap();
        repo.add(&["d"]);
        repo.commit("c1", "2024-01-01");
        let touched = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(path.join("d/a"))
            .unwrap()
            .set_modified(touched)
            .unwrap();
        std::fs::write(path.join("d/b"), "changed\n").unwrap();
        let repository = Repository::load(path, SortCommit::Chronological, None).unwrap();
        let index = path.join(".git/index");
        let written = || std::fs::metadata(&index).unwrap().modified().unwrap();
        let before = written();
        let diff = repository.local_change_diff(&["d"], DiffOf::Unstaged, 3);
        assert!(diff.contains("+changed"), "{diff}");
        assert!(!diff.contains("d/a"), "{diff}");
        assert_eq!(written(), before);
    }

    // The changes and the files of a commit stop loading once nobody waits for them, like once
    // the details showing them close.
    #[test]
    fn test_commit_changes_and_files_stopped_once_cancelled() {
        use crate::test_support::git::GitRepository;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let repo = GitRepository::new(path);
        repo.init();
        std::fs::write(path.join("a"), "a\n").unwrap();
        repo.add(&["a"]);
        repo.commit("c1", "2024-01-01");
        let repository = Repository::load(path, SortCommit::Chronological, None).unwrap();
        let head = repository.head_commit().unwrap();
        let changes = |cancel| repository.changes_work(None, &head)(&cancel).changes;
        assert_eq!(changes(Cancel::default()).len(), 1);
        assert!(changes(Cancel::cancelled()).is_empty());
        let files = |cancel| repository.commit_tree_work(&head)(&cancel).0;
        assert_eq!(files(Cancel::default()), ["a"]);
        assert!(files(Cancel::cancelled()).is_empty());
    }

    #[test]
    fn test_diff_summary_special_paths() {
        use crate::test_support::git::GitRepository;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let repo = GitRepository::new(path);
        repo.init();
        std::fs::write(path.join("café.txt"), "a\n").unwrap();
        repo.add(&["café.txt"]);
        repo.commit("first", "2024-01-01");
        std::fs::write(path.join("café.txt"), "b\n").unwrap();
        std::fs::write(path.join("a\tb.txt"), "b\n").unwrap();
        repo.add(&["café.txt", "a\tb.txt"]);
        repo.commit("second", "2024-01-02");

        let repository = Repository::load(path, SortCommit::Chronological, None).unwrap();
        let hashes: Vec<CommitHash> = repository
            .all_commits()
            .iter()
            .map(|c| c.commit_hash.clone())
            .collect();
        let paths = |changes: Arc<[FileChange]>| -> Vec<String> {
            changes
                .iter()
                .cloned()
                .map(|c| match c {
                    FileChange::Add { path } | FileChange::Modify { path } => path,
                    other => panic!("{other:?}"),
                })
                .collect()
        };
        // as they are, not quoted
        let mut changed = paths(repository.commit_detail(&hashes[0]).1);
        changed.sort();
        assert_eq!(changed, ["a\tb.txt", "café.txt"]);
        assert_eq!(paths(repository.commit_detail(&hashes[1]).1), ["café.txt"]);
    }

    #[test]
    fn test_unstage_lines_of_added_unicode_file() {
        use crate::test_support::git::GitRepository;
        use crate::widget::diff::parse_diff;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let repo = GitRepository::new(path);
        repo.init();
        repo.commit("base", "2024-01-01");
        std::fs::write(path.join("é.txt"), "a\nb\n").unwrap();
        repo.add(&["é.txt"]);

        let repository = Repository::load(path, SortCommit::Chronological, None).unwrap();
        let diff = parse_diff(&repository.local_change_diff(
            &["é.txt"],
            DiffOf::Staged { base: None },
            DEFAULT_DIFF_CONTEXT,
        ));
        // unstaging the second line keeps the file staged with the first
        let patch = diff.hunks[0].partial_patch(&[1], PatchDirection::Reverse);
        repository
            .work_tree()
            .apply_patch(&patch, PatchDirection::Reverse)
            .unwrap();
        let staged = git_output(path, &["show", ":é.txt"]).unwrap();
        assert_eq!(staged, "a\n");
    }

    #[test]
    fn test_hunks_of_renamed_file() {
        use crate::test_support::git::GitRepository;
        use crate::widget::diff::parse_diff;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let repo = GitRepository::new(path);
        repo.init();
        let numbers: String = (1..=20).map(|n| format!("{n}\n")).collect();
        std::fs::write(path.join("old.txt"), &numbers).unwrap();
        repo.add(&["old.txt"]);
        repo.commit("base", "2024-01-01");
        git_output(path, &["mv", "old.txt", "new.txt"]).unwrap();
        let edited = numbers
            .replace("\n5\n", "\nfive\n")
            .replace("\n15\n", "\nfifteen\n");
        std::fs::write(path.join("new.txt"), &edited).unwrap();
        repo.add(&["new.txt"]);
        let repository = Repository::load(path, SortCommit::Chronological, None).unwrap();

        // unstaging a hunk of a staged rename keeps the rename and the other hunk staged
        let staged = parse_diff(&repository.local_change_diff(
            &[":/"],
            DiffOf::Staged { base: None },
            DEFAULT_DIFF_CONTEXT,
        ));
        assert_eq!(staged.hunks.len(), 2);
        repository
            .work_tree()
            .apply_patch(&staged.hunks[0].patch(), PatchDirection::Reverse)
            .unwrap();
        let index = git_output(path, &["show", ":new.txt"]).unwrap();
        assert_eq!(index, numbers.replace("\n15\n", "\nfifteen\n"));
        assert!(git_output(path, &["show", ":old.txt"]).is_err());

        // a hunk of a commit renaming the file applies to the file under its new name
        git_output(path, &["add", "new.txt"]).unwrap();
        git_output(path, &["commit", "-q", "-m", "rename"]).unwrap();
        std::fs::write(path.join("new.txt"), &numbers).unwrap();
        let head = read_head_commit(path).unwrap();
        let base = format!("{}~1", head.as_str());
        let diff =
            parse_diff(&repository.diff_between(&base, head.as_str(), &[], DEFAULT_DIFF_CONTEXT));
        // to the working tree, as `git apply` does from the changes of a commit
        let task = GitTask {
            commands: vec![GitCommand::Apply.args(["-"])],
            input: Some(diff.hunks[0].partial_patch(&[3, 4], PatchDirection::Forward)),
            ..Default::default()
        };
        run_task(path, &task).unwrap();
        let content = std::fs::read_to_string(path.join("new.txt")).unwrap();
        assert_eq!(content, numbers.replace("\n5\n", "\nfive\n"));
    }
}

#[cfg(test)]
mod command_line_tests {
    use super::*;

    // More paths than a command line takes are told in parts: they all were told none, git failing
    // to start, and the hunks of their converted text offered to stage.
    #[test]
    fn test_converted_paths_of_more_than_a_command_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        crate::test_support::git::GitRepository::new(path).init();
        std::fs::write(path.join(".gitattributes"), "*.docx diff=word\n").unwrap();
        let converted = ConvertedPaths {
            repository: path.to_path_buf(),
            textconv_drivers: vec!["word".into()],
        };
        let names: Vec<String> = (0..60_000)
            .map(|i| format!("a-long-folder-name/another-one/file-{i:06}.docx"))
            .collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        assert_eq!(converted.of(&names).len(), names.len());
    }

    // The lines changed by file: a rename under its new name, none for a binary file, a mode or a
    // conflict, which git lists twice.
    #[test]
    fn test_line_counts_of_every_kind_of_change() {
        use crate::test_support::git::{git, GitRepository};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        GitRepository::new(path).init();
        let lines = |n: usize| (0..n).map(|i| format!("line {i}\n")).collect::<String>();
        let write = |name: &str, text: &str| std::fs::write(path.join(name), text).unwrap();
        write("tab\there é", &lines(3));
        write("moved", &lines(9));
        write("binary", "a\0b");
        write("spaces", "a\n");
        write("both", "a\n");
        git(path, &["add", "."]);
        git(path, &["commit", "-q", "-m", "first"]);
        git(path, &["checkout", "-q", "-b", "side"]);
        write("both", "side\n");
        git(path, &["commit", "-q", "-a", "-m", "side"]);
        git(path, &["checkout", "-q", "-"]);
        write("both", "ours\n");
        git(path, &["commit", "-q", "-a", "-m", "ours"]);
        std::process::Command::new("git")
            .args(["merge", "-q", "side"])
            .current_dir(path)
            .output()
            .unwrap();
        write("tab\there é", &lines(5));
        write("binary", "a\0c");
        write("spaces", " a\n");
        git(path, &["mv", "moved", "new"]);
        write("new", &lines(8));
        git(path, &["add", "new"]);
        write("untracked", "a\n");

        let load = || Repository::load(path, crate::git::SortCommit::Chronological, None).unwrap();
        let repository = load();
        let cancel = Cancel::default();
        let sorted = |counts: FxHashMap<String, LineCount>| {
            let counts = counts.into_iter();
            let mut counts: Vec<_> = counts.map(|(p, c)| (p, c.added, c.removed)).collect();
            counts.sort();
            counts
        };
        let local =
            |of, whitespace| sorted(repository.local_line_counts_work(of, whitespace)(&cancel));
        let tab = ("tab\there é".to_string(), 2, 0);
        let spaces = ("spaces".to_string(), 1, 1);
        assert_eq!(
            local(DiffOf::Unstaged, Whitespace::Shown),
            [spaces, tab.clone()]
        );
        assert_eq!(local(DiffOf::Unstaged, Whitespace::Ignored), [tab]);
        let staged = local(DiffOf::Staged { base: None }, Whitespace::Shown);
        assert_eq!(staged, [("new".to_string(), 0, 1)]);

        // a commit's, a root one's too
        let commit = |rev: &str| {
            let hash = CommitHash::from(git_output(path, &["rev-parse", rev]).unwrap().trim());
            let work = repository.commit_line_counts_work(None, &hash, Whitespace::Shown);
            sorted(work(&cancel))
        };
        assert_eq!(commit("HEAD"), [("both".to_string(), 1, 1)]);
        assert_eq!(commit("HEAD^").len(), 4);
    }
}
