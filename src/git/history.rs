// The history of a file: its blame, the commits changing it, and its tree and contents at a commit.

use std::path::Path;

use jiff::{
    tz::{Offset, TimeZone},
    Timestamp, ZonedDateTime,
};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::background::{joined, Cancel};

use super::{
    git_output_bytes_until, parse_iso_date, pathspecs, text_from_git, tree_entries, CommitHash,
    Repository, Whitespace, GITLINK,
};

impl Repository {
    // The contents of a file at a commit, as work to run on another thread, stopping early once
    // the job it runs for is dropped, see `Job::read`.
    pub fn commit_file_content_work(
        &self,
        commit_hash: &CommitHash,
        path: &str,
    ) -> impl FnOnce(&Cancel) -> std::result::Result<Vec<u8>, String> + Send + 'static {
        let object = format!("{}:{path}", commit_hash.as_str());
        let repository = self.path.clone();
        move |cancel| git_output_bytes_until(&repository, &["cat-file", "blob", &object], cancel)
    }

    #[cfg(test)]
    pub fn commit_tree(&self, commit_hash: &CommitHash) -> CommitTree {
        self.commit_tree_work(commit_hash)(&Cancel::default())
    }

    // All file paths in the tree of a commit, and those of them that are gitlinks (submodules),
    // from their modes, in one listing; as work to run on another thread, stopping early once the
    // job it runs for is dropped, see `Job::read`.
    pub fn commit_tree_work(
        &self,
        commit_hash: &CommitHash,
    ) -> impl FnOnce(&Cancel) -> CommitTree + Send + 'static {
        let (repository, commit) = (self.path.clone(), commit_hash.as_str().to_string());
        move |cancel| commit_tree_at(&repository, &commit, cancel)
    }

    // Who last changed each line of the file at `path` as of the commit, see `Blame`, as work to
    // run on another thread, stopping early once the job it runs for is dropped, see
    // `Job::read`.
    pub fn blame_work(
        &self,
        commit_hash: &CommitHash,
        path: &str,
        whitespace: Whitespace,
    ) -> impl FnOnce(&Cancel) -> std::result::Result<Blame, String> + Send + 'static {
        let (repository, commit, path) = (self.path.clone(), commit_hash.clone(), path.to_string());
        move |cancel| blame_at(&repository, &commit, &path, whitespace, cancel)
    }

    #[cfg(test)]
    pub fn file_history(&self, start: &CommitHash, path: &str) -> FileHistoryResult {
        self.file_history_work(start, path)(&Cancel::default())
    }

    // The commits changing the file at `path`, or a file in the folder, its path ending with a
    // slash, in the history of HEAD and of `start`, renames of a file followed, the newest first; with the index of the last one changing it as of `start`. As
    // work to run on another thread, stopping early once the job it runs for is dropped, see
    // `Job::read`.
    pub fn file_history_work(
        &self,
        start: &CommitHash,
        path: &str,
    ) -> impl FnOnce(&Cancel) -> FileHistoryResult + Send + 'static {
        let (repository, start, path) = (self.path.clone(), start.clone(), path.to_string());
        move |cancel| file_history_at(&repository, &start, &path, cancel)
    }

    // The last commit changing the file or folder at `path` up to `start`, found long before its whole
    // history is walked, see `file_history_work`; as work to run on another thread like it.
    pub fn last_revision_work(
        &self,
        start: &CommitHash,
        path: &str,
    ) -> impl FnOnce(&Cancel) -> std::result::Result<FileRevision, String> + Send + 'static {
        let (repository, start, path) = (self.path.clone(), start.clone(), path.to_string());
        move |cancel| last_revision_at(&repository, &start, &path, cancel)
    }

    // That commit with the file's blame as of it.
    pub fn file_blame_work(
        &self,
        start: &CommitHash,
        path: &str,
        whitespace: Whitespace,
    ) -> impl FnOnce(&Cancel) -> FileBlameResult + Send + 'static {
        let (repository, start, path) = (self.path.clone(), start.clone(), path.to_string());
        move |cancel| {
            let revision = last_revision_at(&repository, &start, &path, cancel)?;
            let blame = blame_at(
                &repository,
                &revision.commit,
                &revision.path,
                whitespace,
                cancel,
            )?;
            Ok((revision, blame))
        }
    }
}

// The lines of a file at a commit, each with the commit that last changed it.
#[derive(Debug, Default, Clone)]
pub struct Blame {
    pub lines: Vec<(CommitHash, String)>,
    pub commits: FxHashMap<CommitHash, BlameCommit>,
}

#[derive(Debug, Clone)]
pub struct BlameCommit {
    pub author: String,
    pub date: ZonedDateTime,
}

// A commit changing a file, and the file's path in it; or a folder, its path ending with a slash.
#[derive(Debug, Clone)]
pub struct FileRevision {
    pub commit: CommitHash,
    pub date: ZonedDateTime,
    pub subject: String,
    pub path: String,
}

// `git blame --porcelain`: each line is a header "<hash> <line> <line> [<count>]", the details of
// its commit the first time it comes ("author A", "author-time 1700000000", "author-tz +0100"),
// then the text after a tab.
fn parse_blame(out: &str) -> Blame {
    let mut blame = Blame::default();
    let mut commit = CommitHash::default();
    let (mut author, mut time, mut tz) = (String::new(), 0, 0);
    for line in out.lines() {
        if let Some(text) = line.strip_prefix('\t') {
            blame.lines.push((commit.clone(), text.into()));
            continue;
        }
        let (key, value) = line.split_once(' ').unwrap_or((line, ""));
        match key {
            "author" => author = value.into(),
            "author-time" => time = value.parse().unwrap_or(0),
            // +hhmm
            "author-tz" => {
                let n: i32 = value.parse().unwrap_or(0);
                tz = n / 100 * 3600 + n % 100 * 60;
            }
            // the details end with the file's name; a commit blamed under two paths comes again
            // with the name alone, its details kept from the first time
            "filename" => {
                let offset = Offset::from_seconds(tz).unwrap_or(Offset::UTC);
                let date = Timestamp::from_second(time).unwrap_or_default();
                blame
                    .commits
                    .entry(commit.clone())
                    .or_insert_with(|| BlameCommit {
                        author: std::mem::take(&mut author),
                        date: date.to_zoned_datetime(TimeZone::fixed(offset)),
                    });
            }
            _ if key.len() >= 40 && key.bytes().all(|b| b.is_ascii_hexdigit()) => {
                commit = CommitHash::from(key);
            }
            _ => {}
        }
    }
    blame
}

// All file paths in the tree of a commit, and those of them that are gitlinks.
pub type CommitTree = (Vec<String>, FxHashSet<String>);

// See `Repository::commit_tree_work`.
fn commit_tree_at(repository: &Path, commit: &str, cancel: &Cancel) -> CommitTree {
    let out = git_output_bytes_until(repository, &["ls-tree", "-r", "-z", commit], cancel)
        .map(|out| text_from_git(&out))
        .unwrap_or_default();
    let mut paths = Vec::new();
    let mut gitlinks = FxHashSet::default();
    for (path, mode, _) in tree_entries(&out) {
        if mode == GITLINK {
            gitlinks.insert(path.to_string());
        }
        paths.push(path.to_string());
    }
    (paths, gitlinks)
}

// The commits changing a file and the one last changing it, see `Repository::file_history_work`.
pub type FileHistoryResult = std::result::Result<(Vec<FileRevision>, usize), String>;

// The last commit changing a file with its blame, see `Repository::file_blame_work`.
pub type FileBlameResult = std::result::Result<(FileRevision, Blame), String>;

fn blame_at(
    repository: &Path,
    commit_hash: &CommitHash,
    path: &str,
    whitespace: Whitespace,
    cancel: &Cancel,
) -> std::result::Result<Blame, String> {
    let mut args = vec!["blame", "--porcelain"];
    args.extend(whitespace.arg());
    args.extend([commit_hash.as_str(), "--", path]);
    git_output_bytes_until(repository, &args, cancel).map(|out| parse_blame(&text_from_git(&out)))
}

// The commits changing the file `name` in the history of `starts`, the newest first, renames
// followed, by `git log` with `options` too.
fn walk_file(
    repository: &Path,
    options: &[&str],
    starts: &[&str],
    name: &str,
    cancel: &Cancel,
) -> std::result::Result<Vec<FileRevision>, String> {
    let format = "--format=%H%x00%aI%x00%s";
    let name = &pathspecs(&[name])[0];
    let args = [
        &["log", "--follow", "--name-only", "-z", format],
        options,
        starts,
        &["--", name],
    ]
    .concat();
    // each field ends with a NUL, which git keeps out of them, then the file's name, on a line of
    // its own, which no field starts with
    let out = text_from_git(&git_output_bytes_until(repository, &args, cancel)?);
    let mut fields = out.split('\0').peekable();
    let mut history = vec![];
    while let (Some(commit), Some(date), Some(subject)) =
        (fields.next(), fields.next(), fields.next())
    {
        let Some(path) = fields.next_if(|f| f.starts_with('\n')) else {
            continue;
        };
        history.push(FileRevision {
            commit: CommitHash::from(commit),
            date: parse_iso_date(date),
            subject: subject.into(),
            path: path[1..].into(),
        });
    }
    Ok(history)
}

// See `Repository::last_revision_work`.
fn last_revision_at(
    repository: &Path,
    start: &CommitHash,
    path: &str,
    cancel: &Cancel,
) -> std::result::Result<FileRevision, String> {
    walk_path(repository, &["-1"], &[start.as_str()], path, cancel)?
        .pop()
        .ok_or_else(|| format!("{path} has no history"))
}

// The commits changing the file or folder at `path` in the history of `starts`, the newest first,
// by `git log` with `options` too. Without `--follow`, which leaves out the merges: one where both
// sides changed the file is its last change, with the lines of both.
fn walk_path(
    repository: &Path,
    options: &[&str],
    starts: &[&str],
    path: &str,
    cancel: &Cancel,
) -> std::result::Result<Vec<FileRevision>, String> {
    let format = "--format=%H%x00%aI%x00%s";
    let name = &pathspecs(&[path])[0];
    // log.follow would follow it
    let args = [
        &["log", "--no-follow", "-z", format],
        options,
        starts,
        &["--", name],
    ]
    .concat();
    let out = text_from_git(&git_output_bytes_until(repository, &args, cancel)?);
    let fields: Vec<&str> = out.split('\0').collect();
    let revisions = fields.as_chunks::<3>().0.iter();
    Ok(revisions
        .map(|[commit, date, subject]| FileRevision {
            commit: CommitHash::from(*commit),
            date: parse_iso_date(date),
            subject: (*subject).into(),
            path: path.into(),
        })
        .collect())
}

// See `Repository::file_history_work`: its two walks of the history run side by side.
// `--follow` only follows a name back in time, so a file renamed after `start` is walked under its
// name at HEAD, to list the commits from the rename on too; when git doesn't see the rename, or
// the last commit as of `start` isn't on that walk, it is walked under `path` alone.
fn file_history_at(
    repository: &Path,
    start: &CommitHash,
    path: &str,
    cancel: &Cancel,
) -> FileHistoryResult {
    // a folder isn't followed through renames, as git follows one file
    if path.ends_with('/') {
        let last = last_revision_at(repository, start, path, cancel)?;
        let history = walk_path(repository, &[], &["HEAD", start.as_str()], path, cancel)?;
        let index = history.iter().position(|r| r.commit == last.commit);
        let index = index.ok_or_else(|| format!("{path} has no history"))?;
        return Ok((history, index));
    }
    let output = |args: &[&str]| {
        git_output_bytes_until(repository, args, cancel).map(|out| text_from_git(&out))
    };
    let walk = |name: &str| walk_file(repository, &[], &["HEAD", start.as_str()], name, cancel);
    // the file's name at HEAD, when it isn't there under `path`
    let renamed = || {
        let head_file = format!("HEAD:{path}");
        output(&["cat-file", "-e", &head_file]).err()?;
        let args = [
            "diff",
            "-M",
            "--diff-filter=R",
            "--name-status",
            "-z",
            start.as_str(),
            "HEAD",
        ];
        let out = output(&args).ok()?;
        // "R<score>", the old path and the new one, of each rename
        let fields: Vec<&str> = out.split('\0').collect();
        fields
            .as_chunks::<3>()
            .0
            .iter()
            .find(|[_, old, _]| *old == path)
            .map(|[_, _, new]| new.to_string())
    };
    let (renamed, history, last) = std::thread::scope(|scope| {
        let last = scope.spawn(|| last_revision_at(repository, start, path, cancel));
        let renamed = renamed();
        let history = walk(renamed.as_deref().unwrap_or(path));
        (renamed, history, joined(last))
    });
    let last = last?;
    // a merge isn't on the walk, see `last_revision_at`: it goes before the change it follows there
    let index_in = |history: &mut Vec<FileRevision>| {
        let position = |commit: &CommitHash| {
            history
                .iter()
                .position(|revision| revision.commit == *commit)
        };
        if let Some(index) = position(&last.commit) {
            return Some(index);
        }
        let followed = walk_file(repository, &["-1"], &[start.as_str()], path, cancel).ok()?;
        let index = position(&followed.first()?.commit)?;
        history.insert(index, last.clone());
        Some(index)
    };
    let mut history = history?;
    let mut index = index_in(&mut history);
    if index.is_none() && renamed.is_some() {
        history = walk(path)?;
        index = index_in(&mut history);
    }
    let index = index.ok_or_else(|| format!("{path} has no history"))?;
    Ok((history, index))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::{git_command, SortCommit};

    #[test]
    fn test_file_history_from_a_resolving_merge() {
        use crate::test_support::git::{git, GitRepository};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let repo = GitRepository::new(path);
        repo.init();
        std::fs::write(path.join("f"), "base\n").unwrap();
        repo.add(&["f"]);
        repo.commit("base", "2024-01-01");
        repo.checkout_b("side");
        std::fs::write(path.join("f"), "side\n").unwrap();
        repo.add(&["f"]);
        repo.commit("side", "2024-01-02");
        repo.checkout("master");
        std::fs::write(path.join("f"), "master\n").unwrap();
        repo.add(&["f"]);
        repo.commit("master", "2024-01-03");
        // the merge conflicts, its resolution the last change of f
        let _ = git_command()
            .args(["merge", "side"])
            .current_dir(path)
            .output();
        std::fs::write(path.join("f"), "resolved\n").unwrap();
        git(path, &["commit", "-qam", "merge"]);

        let repository = Repository::load(path, SortCommit::Chronological, None, false).unwrap();
        let head = repository.head_commit().unwrap();
        let (history, index) = repository.file_history(&head, "f").unwrap();
        // the merge, though the walk leaves merges out, before the change it follows
        assert_eq!((index, history[0].subject.as_str()), (0, "merge"));
        assert_eq!(history.len(), 4);
        let (revision, blame) =
            repository.file_blame_work(&head, "f", Whitespace::Shown)(&Cancel::default()).unwrap();
        assert_eq!(revision.commit, head);
        assert_eq!(blame.lines, [(head.clone(), "resolved".to_string())]);
        // stopped once the window opening is, see `Job::read`
        assert!(repository.file_history_work(&head, "f")(&Cancel::cancelled()).is_err());
    }

    // log.showRoot=false left the commit adding a file at the start out of its history, and
    // log.follow=true the merge changing it.
    #[test]
    fn test_file_history_whatever_the_config_of_log() {
        use crate::test_support::git::{git, GitRepository};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let repo = GitRepository::new(path);
        repo.init();
        git(path, &["config", "log.showRoot", "false"]);
        git(path, &["config", "log.follow", "true"]);
        std::fs::write(path.join("f"), "base\n").unwrap();
        repo.add(&["f"]);
        repo.commit("base", "2024-01-01");
        let repository = Repository::load(path, SortCommit::Chronological, None, false).unwrap();
        let head = repository.head_commit().unwrap();
        let (history, index) = repository.file_history(&head, "f").unwrap();
        assert_eq!((index, history.len()), (0, 1));
    }

    // A name with pattern characters used to be a pattern: the history of `[ab].txt` had the
    // commits of `a.txt`.
    #[test]
    fn test_file_history_of_a_name_with_pattern_characters() {
        use crate::test_support::git::GitRepository;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let repo = GitRepository::new(path);
        repo.init();
        std::fs::write(path.join("[ab].txt"), "x\n").unwrap();
        repo.add(&["[ab].txt"]);
        repo.commit("literal", "2024-01-01");
        std::fs::write(path.join("a.txt"), "x\n").unwrap();
        repo.add(&["a.txt"]);
        repo.commit("pattern match", "2024-01-02");

        let repository = Repository::load(path, SortCommit::Chronological, None, false).unwrap();
        let head = repository.head_commit().unwrap();
        let (history, _) = repository.file_history(&head, "[ab].txt").unwrap();
        let subjects: Vec<&str> = history.iter().map(|r| r.subject.as_str()).collect();
        assert_eq!(subjects, ["literal"]);
    }

    // The history and blame of a file named with bytes that aren't UTF-8 find it: its name went to
    // git with U+FFFD in place of them, matching nothing.
    #[test]
    fn test_history_and_blame_of_a_name_not_in_utf8() {
        use crate::test_support::git::GitRepository;
        use std::os::unix::ffi::OsStrExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let repo = GitRepository::new(path);
        repo.init();
        let file = path.join(std::ffi::OsStr::from_bytes(b"\xe9.txt"));
        for (text, date) in [("one\n", "2024-01-01"), ("one\ntwo\n", "2024-01-02")] {
            std::fs::write(&file, text).unwrap();
            crate::git::git_output(path, &["add", "-A"]).unwrap();
            repo.commit(text.trim(), date);
        }
        let name = crate::git::text_from_git(b"\xe9.txt");

        let repository = Repository::load(path, SortCommit::Chronological, None, false).unwrap();
        let head = repository.head_commit().unwrap();
        let (history, _) = repository.file_history(&head, &name).unwrap();
        assert_eq!(history.len(), 2);
        assert!(history.iter().all(|r| r.path == name));
        let blame =
            repository.blame_work(&head, &name, Whitespace::Shown)(&Cancel::default()).unwrap();
        assert_eq!(blame.lines.len(), 2);
    }

    #[test]
    fn test_file_history_from_before_a_rename() {
        use crate::test_support::git::{git, GitRepository};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let repo = GitRepository::new(path);
        repo.init();
        // a is renamed to b, x to y rewritten, which git can't tell from a new file
        std::fs::write(path.join("a"), "one\ntwo\nthree\nfour\n").unwrap();
        std::fs::write(path.join("x"), "x\n").unwrap();
        repo.add(&["a", "x"]);
        repo.commit("c1", "2024-01-01");
        std::fs::write(path.join("a"), "one\ntwo\nthree\nFOUR\n").unwrap();
        std::fs::write(path.join("x"), "X\n").unwrap();
        repo.add(&["a", "x"]);
        repo.commit("c2", "2024-01-02");
        let c2 = CommitHash::from(repo.rev_parse_head().as_str());
        git(path, &["mv", "a", "b"]);
        git(path, &["mv", "x", "y"]);
        std::fs::write(path.join("y"), "nothing\nalike\n").unwrap();
        repo.add(&["y"]);
        repo.commit("c3", "2024-01-03");
        std::fs::write(path.join("b"), "ONE\ntwo\nthree\nFOUR\n").unwrap();
        repo.add(&["b"]);
        repo.commit("c4", "2024-01-04");

        let repository = Repository::load(path, SortCommit::Chronological, None, false).unwrap();
        let shown = |history: &[FileRevision]| -> Vec<String> {
            history
                .iter()
                .map(|r| format!("{} {}", r.subject, r.path))
                .collect()
        };
        // the commits after the rename too, each under the name it had then
        let (history, index) = repository.file_history(&c2, "a").unwrap();
        assert_eq!(shown(&history), ["c4 b", "c3 b", "c2 a", "c1 a"]);
        assert_eq!(index, 2);
        // the rename not seen: under the name as of c2 alone
        let (history, index) = repository.file_history(&c2, "x").unwrap();
        assert_eq!(shown(&history), ["c3 x", "c2 x", "c1 x"]);
        assert_eq!(index, 1);
    }

    #[test]
    fn test_parse_blame() {
        let a = "a".repeat(40);
        let b = "b".repeat(40);
        let out = format!(
            "{a} 1 1 1\nauthor Ann\nauthor-time 0\nauthor-tz -0130\nfilename f\n\tone\n\
             {b} 2 2 1\nauthor Bo\nauthor-time 60\nauthor-tz +0100\nfilename f\n\t\ttwo\n\
             {a} 3 3\n\tthree\n\
             {a} 1 4 1\nfilename g\n\tfour\n"
        );
        let blame = parse_blame(&out);
        let lines: Vec<(&str, &str)> = blame
            .lines
            .iter()
            .map(|(commit, text)| (commit.as_str(), text.as_str()))
            .collect();
        assert_eq!(
            lines,
            [(&*a, "one"), (&*b, "\ttwo"), (&*a, "three"), (&*a, "four")]
        );
        let ann = &blame.commits[&CommitHash::from(a.as_str())];
        assert_eq!(ann.author, "Ann");
        assert_eq!(
            ann.date.strftime("%Y-%m-%dT%H:%M:%S%:z").to_string(),
            "1969-12-31T22:30:00-01:30"
        );
        let bo = &blame.commits[&CommitHash::from(b.as_str())];
        assert_eq!(
            bo.date.strftime("%Y-%m-%dT%H:%M:%S%:z").to_string(),
            "1970-01-01T01:01:00+01:00"
        );
    }

    #[test]
    fn test_file_history_with_separators_in_subjects() {
        use crate::test_support::git::GitRepository;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let repo = GitRepository::new(path);
        repo.init();
        for (i, subject) in ["one\x01", "two\x1f"].iter().enumerate() {
            std::fs::write(path.join("f"), i.to_string()).unwrap();
            repo.add(&["f"]);
            repo.commit(subject, "2024-01-01");
        }

        let repository = Repository::load(path, SortCommit::Chronological, None, false).unwrap();
        let head = repository.head_commit().unwrap();
        let (history, index) = repository.file_history(&head, "f").unwrap();
        let subjects: Vec<&str> = history.iter().map(|r| r.subject.as_str()).collect();
        assert_eq!(subjects, ["two\x1f", "one\x01"]);
        assert!(history.iter().all(|r| r.path == "f"));
        assert_eq!(index, 0);
    }
}
