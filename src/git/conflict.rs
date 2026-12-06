// Conflicts: the sides of a conflicted file, resolving and staging them, and where a rebase
// would stop on one.

use rustc_hash::{FxHashMap, FxHashSet};
use std::path::Path;

use crate::background::Cancel;

use super::{
    check_attr, command_line_parts, git_arg, git_command, git_output, git_output_bytes_until,
    git_output_with_status, index_entries, is_binary, pathspec_parts, pathspecs, run_logged,
    submodule::checked_out, text_from_git, work_path, CommitHash, Repository, WorkTree, GITLINK,
};

impl Repository {
    // The first of `steps` that conflicts, applied one after another on `start` in memory with
    // `git merge-tree`, like a rebase or a cherry-pick does: each is (base, commit), the changes
    // from base to commit, or a merge of commit when base is None. None when all apply, or git
    // can't tell (git before 2.38). As work to run on another thread, the popup warning of it
    // opening meanwhile.
    pub fn first_conflict_work(
        &self,
        start: &str,
        steps: Vec<(Option<String>, String)>,
    ) -> ConflictWork {
        let (path, start) = (self.path.clone(), start.to_string());
        Box::new(move |cancel| first_conflict_at(&path, &start, &steps, cancel))
    }

    // The first conflict replaying the commits of `range` (rev-list arguments) on `onto`, like a
    // rebase, without the merges and the commits in `skip`, see `first_conflict_work`.
    pub fn replay_conflict_work(
        &self,
        onto: &str,
        range: &[&str],
        skip: &[CommitHash],
    ) -> ConflictWork {
        let (path, onto) = (self.path.clone(), onto.to_string());
        let range: Vec<String> = range.iter().map(|r| r.to_string()).collect();
        let skip = skip.to_vec();
        Box::new(move |cancel| {
            let mut args = vec!["rev-list", "--reverse", "--no-merges"];
            args.extend(range.iter().map(String::as_str));
            let out = text_from_git(&git_output_bytes_until(&path, &args, cancel).ok()?);
            let steps: Vec<_> = out
                .lines()
                .filter(|c| !skip.iter().any(|s| s.as_str() == *c))
                .map(|c| (Some(format!("{c}^")), c.to_string()))
                .collect();
            first_conflict_at(&path, &onto, &steps, cancel)
        })
    }
}

impl WorkTree {
    // Resolves a conflicted file by taking one side whole, removing the file when that side
    // deleted it; choosing conflict by conflict is left to the merge tool.
    pub fn resolve_conflict(
        &self,
        path: &str,
        side: ConflictSide,
    ) -> std::result::Result<(), String> {
        // literal, so resolving `x*.txt` leaves `xa.txt` alone
        let spec = pathspecs(&[path]);
        let spec = spec[0].as_str();
        let stages = unmerged(&self.path, path)?;
        // a file with no stage of a conflict would be removed below, by `git rm`
        if stages.is_empty() {
            return Err(format!("{path} has no conflict to resolve"));
        }
        let taken = stages
            .iter()
            .find(|(stage, ..)| *stage == side.stage())
            .map(|(_, mode, object)| (mode.as_str(), object.as_str()));
        match taken {
            // the side taken deleted it
            None => return self.run(&["rm", "--quiet", "--", spec], None),
            // `checkout --ours` leaves a submodule as it is, so it is checked out at the commit
            // taken, then staged, like lazygit
            Some((GITLINK, commit)) => {
                let args = ["checkout", commit];
                let submodule = work_path(&self.path, path);
                // git would check out in the superproject around it, or the repository a symlink
                // in its place leads to
                if !checked_out(&submodule) {
                    return Err(format!("submodule {path} is not checked out"));
                }
                run_logged(
                    git_command()
                        .args(args.iter().map(|a| git_arg(a)))
                        .current_dir(submodule),
                    &args,
                    None,
                    None,
                )?;
            }
            Some(_) => self.run(&["checkout", side.option(), "--", spec], None)?,
        }
        self.run(&["add", "--", spec], None)
    }

    // Refuses staging `paths`, files or directories, while a file git has conflicted under them now
    // isn't resolved by hand, see `hand_resolved`: like lazygit, a file is never staged with its
    // conflict markers. Asked of git when staging, not of the files the page loaded before: a
    // merge started in a terminal since would have its markers staged.
    pub fn check_resolved(&self, paths: &[&str]) -> std::result::Result<(), String> {
        match hand_resolved(&self.path, paths)?
            .iter()
            .all(|(_, resolved)| *resolved)
        {
            true => Ok(()),
            false => Err("Cannot stage files with merge conflicts, resolve them first".into()),
        }
    }
}

// The files git has conflicted now under `paths`, files or directories, each with whether it is
// resolved by hand, to stage: both sides changed the text of the file, and the file in the working
// tree has no conflict marker left (see `markers_gone`) yet isn't our side as it was, which git
// leaves without markers for a file it doesn't merge, like one with the `-merge` attribute. A
// binary file, a side deleted, a symlink or a submodule is resolved by picking a side instead.
// Only asked when staging or showing a conflict, never on a reload: staging takes the index's
// lock, see `git_command`.
pub fn hand_resolved(
    repository: &Path,
    paths: &[&str],
) -> std::result::Result<Vec<(String, bool)>, String> {
    let unmerged = unmerged_under(repository, paths)?;
    let texts: Vec<&str> = unmerged
        .iter()
        .filter(|(_, ours)| ours.is_some())
        .map(|(path, _)| path.as_str())
        .collect();
    // the size of the markers git wrote in each, in one call for all, like lazygit
    let sizes: FxHashMap<String, usize> = check_attr(repository, "conflict-marker-size", &texts)
        .into_iter()
        .map(|(path, value)| (path, marker_size(&value)))
        .collect();
    let edited: Vec<(&str, &str)> = unmerged
        .iter()
        .filter_map(|(path, ours)| {
            let ours = ours.as_deref()?;
            let size = sizes.get(path).copied().unwrap_or(DEFAULT_MARKER_SIZE);
            let file = work_path(repository, path);
            // before reading it: a FIFO, or a link to /dev/zero, would be read for good
            let regular = std::fs::symlink_metadata(&file).is_ok_and(|meta| meta.is_file());
            let content = regular.then(|| std::fs::read(&file).ok()).flatten()?;
            markers_gone(&content, size).then_some((path.as_str(), ours))
        })
        .collect();
    let unchanged = same_as_ours(repository, &edited)?;
    let resolved: FxHashSet<&str> = edited
        .iter()
        .zip(unchanged)
        .filter(|(_, unchanged)| !unchanged)
        .map(|((path, _), _)| *path)
        .collect();
    Ok(unmerged
        .iter()
        .map(|(path, _)| (path.clone(), resolved.contains(path.as_str())))
        .collect())
}

// Whether the conflicted file at `path`, `content` in the working tree with markers of `size`, is
// resolved by hand, see `hand_resolved`: for its conflict panel, which read the file already.
pub fn resolved_by_hand(
    repository: &Path,
    path: &str,
    content: &[u8],
    size: usize,
) -> std::result::Result<bool, String> {
    if !markers_gone(content, size) {
        return Ok(false);
    }
    let unmerged = unmerged_under(repository, &[path])?;
    let Some(ours) = unmerged
        .iter()
        .find(|(p, _)| p == path)
        .and_then(|(_, o)| o.as_deref())
    else {
        return Ok(false);
    };
    Ok(same_as_ours(repository, &[(path, ours)])? == [false])
}

// The files git has conflicted under `paths`, files or directories, with the object of our side
// when both sides are a regular file, the only conflict resolved by editing the file; in one call
// for many, one a file took seconds for thousands.
fn unmerged_under(
    repository: &Path,
    paths: &[&str],
) -> std::result::Result<Vec<(String, Option<String>)>, String> {
    // the sides of each, a bit for stage 2 and one for stage 3, and our side's object
    let mut files: std::collections::BTreeMap<String, (u8, Option<String>)> = Default::default();
    for part in pathspec_parts(paths) {
        let mut args = vec!["ls-files", "-u", "-z", "--"];
        args.extend(part.iter().map(String::as_str));
        let out = git_output(repository, &args)?;
        for (path, stage, mode, object) in index_entries(&out) {
            let (sides, ours) = files.entry(path.to_string()).or_default();
            if matches!(stage, 2 | 3) && matches!(mode, "100644" | "100755") {
                *sides |= 1 << stage;
                if stage == 2 {
                    *ours = Some(object.to_string());
                }
            }
        }
    }
    Ok(files
        .into_iter()
        .map(|(path, (sides, ours))| (path, ours.filter(|_| sides == 1 << 2 | 1 << 3)))
        .collect())
}

// Whether `content` has no start or end conflict marker of `size` left, the others being more
// ambiguous, like lazygit, and is text: a binary file has none to remove.
fn markers_gone(content: &[u8], size: usize) -> bool {
    !is_binary(content)
        && !String::from_utf8_lossy(content).lines().any(|line| {
            is_conflict_marker(line, b'<', size) || is_conflict_marker(line, b'>', size)
        })
}

// Whether each of `files`, (path, object of our side), is our side as it was in the working tree:
// hashed as `git add` would store it, its filters applied, in one call for all.
fn same_as_ours(
    repository: &Path,
    files: &[(&str, &str)],
) -> std::result::Result<Vec<bool>, String> {
    let mut hashes = Vec::new();
    let paths = files.iter().map(|(path, _)| path.to_string()).collect();
    for part in command_line_parts(paths) {
        let mut args = vec!["hash-object", "--"];
        args.extend(part.iter().map(String::as_str));
        let out = git_output(repository, &args)?;
        hashes.extend(out.lines().map(String::from));
    }
    Ok(files
        .iter()
        .zip(&hashes)
        .map(|((_, ours), hash)| ours == hash)
        .collect())
}

// What a side of a conflicted file is in the index of `repository`: a file, a symlink, a submodule
// or nothing; git's error when it can't tell.
pub fn conflict_side(
    repository: &Path,
    path: &str,
    side: ConflictSide,
    cancel: &Cancel,
) -> std::result::Result<SideContent, String> {
    let stage = unmerged(repository, path)?
        .into_iter()
        .find_map(|(stage, mode, object)| (stage == side.stage()).then_some((mode, object)));
    let Some((mode, object)) = stage else {
        return Ok(SideContent::Deleted);
    };
    let blob = || {
        git_output_bytes_until(repository, &["cat-file", "blob", &object], cancel)
            .map(|blob| text_from_git(&blob))
    };
    Ok(match mode.as_str() {
        // its short hash and subject, from the submodule when it is checked out
        GITLINK => {
            let submodule = work_path(repository, path);
            let summary = checked_out(&submodule)
                .then(|| git_output(&submodule, &["log", "-1", "--format=%h %s", &object]).ok())
                .flatten()
                .map(|summary| summary.trim().to_string());
            SideContent::Submodule(
                summary.unwrap_or_else(|| CommitHash::from(object.as_str()).as_short_hash().into()),
            )
        }
        "120000" => SideContent::Symlink(blob()?),
        _ => SideContent::File(blob()?),
    })
}

// The stage (1 the base, 2 ours, 3 theirs), mode and object of each side git has of the
// conflicted `path`; none when it isn't conflicted.
fn unmerged(
    repository: &Path,
    path: &str,
) -> std::result::Result<Vec<(u8, String, String)>, String> {
    // literal, so `x*.txt` isn't `xa.txt`
    let spec = pathspecs(&[path]);
    let out = git_output(repository, &["ls-files", "-u", "-z", "--", &spec[0]])?;
    Ok(index_entries(&out)
        .map(|(_, stage, mode, object)| (stage, mode.to_string(), object.to_string()))
        .collect())
}

// A side of a conflicted file, see `conflict_side`: a file's content, where a symlink
// points, a submodule's commit (its short hash and subject), or nothing, the side deleting it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SideContent {
    File(String),
    Symlink(String),
    Submodule(String),
    Deleted,
}

// The two versions of a conflicted file: what was there (ours) and what is coming in (theirs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictSide {
    Ours,
    Theirs,
}

impl ConflictSide {
    // The index stage of the side in a conflict.
    fn stage(self) -> u8 {
        match self {
            ConflictSide::Ours => 2,
            ConflictSide::Theirs => 3,
        }
    }

    // The option of git checkout that takes the side.
    fn option(self) -> &'static str {
        match self {
            ConflictSide::Ours => "--ours",
            ConflictSide::Theirs => "--theirs",
        }
    }
}

// The size of the conflict markers git writes without a `conflict-marker-size` attribute.
const DEFAULT_MARKER_SIZE: usize = 7;

// The size of the conflict markers of a file whose `conflict-marker-size` attribute is `value`,
// like "10", or "unspecified" for git's default.
fn marker_size(value: &str) -> usize {
    value
        .parse()
        .ok()
        .filter(|size| *size > 0)
        .unwrap_or(DEFAULT_MARKER_SIZE)
}

// The size of the conflict markers git writes in the file at `path`, see `marker_size`.
pub fn conflict_marker_size(repository: &Path, path: &str) -> usize {
    let value = check_attr(repository, "conflict-marker-size", &[path]);
    value
        .first()
        .map_or(DEFAULT_MARKER_SIZE, |(_, value)| marker_size(value))
}

// Whether `line` is the conflict marker of `size` times `c`, like "<<<<<<<", alone or followed by a
// label; the "=======" between the sides has no label.
pub fn is_conflict_marker(line: &str, c: u8, size: usize) -> bool {
    let bytes = line.as_bytes();
    bytes.len() >= size
        && bytes[..size].iter().all(|b| *b == c)
        && match bytes.get(size) {
            None => true,
            Some(b' ') => c != b'=',
            _ => false,
        }
}

pub const MAX_CONFLICT_STEPS: usize = 100;

// The work finding the first conflict of a command, see `Repository::first_conflict_work`.
pub type ConflictWork = Box<dyn FnOnce(&Cancel) -> Option<Conflict> + Send>;

fn first_conflict_at(
    path: &Path,
    start: &str,
    steps: &[(Option<String>, String)],
    cancel: &Cancel,
) -> Option<Conflict> {
    let mut tree = start.to_string();
    // the first steps only, which bounds the work of a long rebase; stopped once the popup closes
    for (base, commit) in steps.iter().take(MAX_CONFLICT_STEPS) {
        if cancel.is_cancelled() {
            return None;
        }
        let base = base.as_ref().map(|b| format!("--merge-base={b}"));
        let mut args = vec![
            "merge-tree",
            "--write-tree",
            "--name-only",
            "--no-messages",
            "-z",
        ];
        args.extend(base.as_deref());
        args.extend([tree.as_str(), commit.as_str()]);
        let (status, out) = git_output_with_status(path, &args)?;
        // the tree, then the conflicted files, each ended by a NUL
        let mut lines = out.split('\0');
        let result = lines.next()?.to_string();
        match status {
            Some(0) => tree = result,
            Some(1) => {
                let files = lines.take_while(|l| !l.is_empty()).map(String::from);
                return Some(Conflict::At(commit.clone(), files.collect()));
            }
            _ => return None,
        }
    }
    let unchecked = steps.len().saturating_sub(MAX_CONFLICT_STEPS);
    (unchecked > 0).then_some(Conflict::Unchecked(unchecked))
}

// What `Repository::first_conflict_work` found.
#[derive(Debug, PartialEq, Eq)]
pub enum Conflict {
    // the commit stopped at, and the files conflicting
    At(String, Vec<String>),
    // none in the steps checked, with this many after them not checked
    Unchecked(usize),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::SortCommit;

    // A conflicted file named with characters git quotes used to be shown quoted.
    #[test]
    fn test_first_conflict_names_the_files_as_they_are() {
        use crate::test_support::git::GitRepository;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let git = GitRepository::new(path);
        git.init();
        let name = "x y\"q";
        git.commit("base", "2024-01-01");
        git.checkout_b("feature");
        std::fs::write(path.join(name), "feature\n").unwrap();
        git.add(&[name]);
        git.commit("feature", "2024-01-02");
        git.checkout("master");
        std::fs::write(path.join(name), "master\n").unwrap();
        git.add(&[name]);
        git.commit("master", "2024-01-03");
        let repository = Repository::load(path, SortCommit::Chronological, None, false).unwrap();

        let conflict = repository.first_conflict_work("HEAD", vec![(None, "feature".into())])(
            &Cancel::default(),
        );
        assert_eq!(
            conflict,
            Some(Conflict::At("feature".into(), vec![name.into()]))
        );
        // stopped once the popup closes, before merging anything
        let stopped = repository.first_conflict_work("HEAD", vec![(None, "feature".into())])(
            &Cancel::cancelled(),
        );
        assert_eq!(stopped, None);
    }

    #[test]
    fn test_resolve_conflict_takes_side_whole() {
        use crate::test_support::git::GitRepository;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let repo = GitRepository::new(path);
        repo.init();
        let lines = |first: &str, last: &str| format!("{first}\n2\n3\n4\n5\n6\n7\n8\n{last}\n");
        std::fs::write(path.join("f"), lines("1", "9")).unwrap();
        repo.add(&["f"]);
        repo.commit("base", "2024-01-01");
        repo.checkout_b("incoming");
        std::fs::write(path.join("f"), lines("ONE", "NINE-theirs")).unwrap();
        repo.add(&["f"]);
        repo.commit("incoming", "2024-01-02");
        repo.checkout("master");
        std::fs::write(path.join("f"), lines("1", "NINE-ours")).unwrap();
        repo.add(&["f"]);
        repo.commit("existing", "2024-01-03");
        assert!(git_output(path, &["merge", "incoming"]).is_err());

        let repository = Repository::load(path, SortCommit::Chronological, None, false).unwrap();
        repository
            .work_tree()
            .resolve_conflict("f", ConflictSide::Ours)
            .unwrap();
        // the file is ours, the change of the incoming side that merged cleanly left out too
        let content = std::fs::read_to_string(path.join("f")).unwrap();
        assert_eq!(content, lines("1", "NINE-ours"));
        assert!(repository.local_changes().unstaged.is_empty());
        // once resolved and committed, taking a side again is refused instead of removing the file
        git_output(path, &["commit", "-q", "--no-edit"]).unwrap();
        assert!(repository
            .work_tree()
            .resolve_conflict("f", ConflictSide::Theirs)
            .is_err());
        assert_eq!(std::fs::read_to_string(path.join("f")).unwrap(), content);
    }

    // Resolved means no start or end marker left of the size git writes, like lazygit: a larger
    // `conflict-marker-size`, or only the start marker removed, staged a file with markers in it.
    #[test]
    fn test_resolved_conflicts_follow_the_marker_size() {
        use crate::test_support::git::GitRepository;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let repo = GitRepository::new(path);
        repo.init();
        let write = |name: &str, content: &str| std::fs::write(path.join(name), content).unwrap();
        write(".gitattributes", "wide conflict-marker-size=10\n");
        write("wide", "base\n");
        write("half", "base\n");
        repo.add(&[".gitattributes", "wide", "half"]);
        repo.commit("base", "2024-01-01");
        repo.checkout_b("incoming");
        write("wide", "theirs\n");
        write("half", "theirs\n");
        repo.add(&["wide", "half"]);
        repo.commit("incoming", "2024-01-02");
        repo.checkout("master");
        write("wide", "ours\n");
        write("half", "ours\n");
        repo.add(&["wide", "half"]);
        repo.commit("existing", "2024-01-03");
        assert!(git_output(path, &["merge", "incoming"]).is_err());
        let wide = std::fs::read_to_string(path.join("wide")).unwrap();
        assert!(wide.starts_with("<<<<<<<<<< "), "{wide}");
        // the start marker removed by hand, the rest left
        write("half", "ours\n=======\ntheirs\n>>>>>>> incoming\n");

        let resolved = |paths: &[&str]| -> Vec<String> {
            let files = hand_resolved(path, paths).unwrap();
            files
                .into_iter()
                .filter(|(_, r)| *r)
                .map(|(p, _)| p)
                .collect()
        };
        assert!(resolved(&["wide", "half"]).is_empty());
        // a line of 7 `<` isn't a marker of size 10, so that file is resolved
        write("wide", "<<<<<<< not a marker\n");
        write("half", "both\n");
        assert_eq!(resolved(&["wide", "half"]), ["half", "wide"]);
    }

    // A text file git doesn't merge, like one with `-merge`, conflicts with no markers, our side
    // left in it: it isn't resolved until edited, else staging it kept ours and lost theirs.
    #[test]
    fn test_file_git_left_without_markers_is_not_resolved() {
        use crate::test_support::git::GitRepository;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let repo = GitRepository::new(path);
        repo.init();
        let write = |content: &str| std::fs::write(path.join("lock"), content).unwrap();
        write("base\n");
        repo.add(&["lock"]);
        repo.commit("base", "2024-01-01");
        repo.checkout_b("incoming");
        write("theirs\n");
        repo.add(&["lock"]);
        repo.commit("incoming", "2024-01-02");
        repo.checkout("master");
        write("ours\n");
        repo.add(&["lock"]);
        repo.commit("existing", "2024-01-03");
        std::fs::write(path.join(".git/info/attributes"), "lock -merge\n").unwrap();
        assert!(git_output(path, &["merge", "incoming"]).is_err());
        assert_eq!(
            std::fs::read_to_string(path.join("lock")).unwrap(),
            "ours\n"
        );

        let resolved = |content: &[u8]| resolved_by_hand(path, "lock", content, 7).unwrap();
        assert_eq!(
            hand_resolved(path, &["lock"]).unwrap(),
            [("lock".to_string(), false)]
        );
        assert!(!resolved(b"ours\n"));
        write("both\n");
        assert_eq!(
            hand_resolved(path, &["lock"]).unwrap(),
            [("lock".to_string(), true)]
        );
        assert!(resolved(b"both\n"));
        let worktree = Repository::load(path, SortCommit::Chronological, None, false)
            .unwrap()
            .work_tree();
        assert!(worktree.check_resolved(&["lock"]).is_ok());
    }

    // When git can't tell which files are conflicted, like with a broken index, its error is
    // shown, not a conflict that may not be there.
    #[test]
    fn test_check_resolved_shows_the_error_of_git() {
        use crate::test_support::git::GitRepository;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let repo = GitRepository::new(path);
        repo.init();
        repo.commit("base", "2024-01-01");
        let worktree = Repository::load(path, SortCommit::Chronological, None, false)
            .unwrap()
            .work_tree();
        std::fs::write(path.join(".git/index"), "broken").unwrap();
        let err = worktree.check_resolved(&["a"]).unwrap_err();
        assert!(err.contains("index"), "{err}");
        assert!(!err.contains("merge conflicts"), "{err}");
    }

    #[test]
    fn test_resolved_conflicts() {
        use crate::test_support::git::GitRepository;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let repo = GitRepository::new(path);
        repo.init();
        let write = |name: &str, content: &[u8]| std::fs::write(path.join(name), content).unwrap();
        for (name, content) in [
            ("text", &b"base\n"[..]),
            ("binary", b"\0base"),
            ("gone", b"base\n"),
        ] {
            write(name, content);
        }
        repo.add(&["text", "binary", "gone"]);
        repo.commit("base", "2024-01-01");
        repo.checkout_b("incoming");
        write("text", b"theirs\n");
        write("binary", b"\0theirs");
        write("gone", b"theirs\n");
        repo.add(&["text", "binary", "gone"]);
        repo.commit("incoming", "2024-01-02");
        repo.checkout("master");
        write("text", b"ours\n");
        write("binary", b"\0ours");
        repo.add(&["text", "binary"]);
        git_output(path, &["rm", "-q", "gone"]).unwrap();
        repo.commit("existing", "2024-01-03");
        assert!(git_output(path, &["merge", "incoming"]).is_err());

        let conflicted = ["text", "binary", "gone"];
        // the markers still there
        let resolved = |paths: &[&str]| -> Vec<String> {
            let files = hand_resolved(path, paths).unwrap();
            files
                .into_iter()
                .filter(|(_, r)| *r)
                .map(|(p, _)| p)
                .collect()
        };
        assert!(resolved(&conflicted).is_empty());
        // the text edited: resolved. A binary file has no markers to remove, and a side deleted
        // nothing to edit: both are resolved by picking a side
        write("text", b"both\n");
        assert_eq!(resolved(&conflicted), ["text"]);
        // the directory they are in: each, as git has them
        assert_eq!(
            hand_resolved(path, &[":/"]).unwrap(),
            [
                ("binary".to_string(), false),
                ("gone".to_string(), false),
                ("text".to_string(), true)
            ]
        );
        // replaced by a FIFO, which isn't read: reading it waited for a writer for good
        std::fs::remove_file(path.join("text")).unwrap();
        let made = std::process::Command::new("mkfifo")
            .arg(path.join("text"))
            .status();
        assert!(made.unwrap().success());
        let (tx, rx) = std::sync::mpsc::channel();
        let repository = path.to_path_buf();
        std::thread::spawn(move || {
            let _ = tx.send(hand_resolved(&repository, &["text"]));
        });
        let resolved = rx.recv_timeout(std::time::Duration::from_secs(3));
        assert_eq!(
            resolved.expect("it hung reading the FIFO"),
            Ok(vec![("text".to_string(), false)])
        );
    }

    #[test]
    fn test_resolve_conflict_only_touches_its_file() {
        use crate::test_support::git::GitRepository;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let repo = GitRepository::new(path);
        repo.init();
        std::fs::write(path.join("x*.txt"), "base\n").unwrap();
        std::fs::write(path.join("xa.txt"), "keep\n").unwrap();
        repo.add(&["."]);
        repo.commit("base", "2024-01-01");
        repo.checkout_b("incoming");
        std::fs::write(path.join("x*.txt"), "theirs\n").unwrap();
        repo.add(&["."]);
        repo.commit("incoming", "2024-01-02");
        repo.checkout("master");
        std::fs::write(path.join("x*.txt"), "ours\n").unwrap();
        repo.add(&["."]);
        repo.commit("existing", "2024-01-03");
        assert!(git_output(path, &["merge", "incoming"]).is_err());
        std::fs::write(path.join("xa.txt"), "unsaved\n").unwrap();

        let repository = Repository::load(path, SortCommit::Chronological, None, false).unwrap();
        repository
            .work_tree()
            .resolve_conflict("x*.txt", ConflictSide::Ours)
            .unwrap();
        // a file the name matches as a pattern keeps its changes
        let content = std::fs::read_to_string(path.join("xa.txt")).unwrap();
        assert_eq!(content, "unsaved\n");
    }

    #[test]
    fn test_resolve_conflict_of_symlink() {
        use crate::test_support::git::{git, GitRepository};

        let dir = tempfile::tempdir().unwrap();
        let path = &dir.path().join("repo");
        std::fs::create_dir(path).unwrap();
        let outside = dir.path().join("outside.txt");
        std::fs::write(&outside, "outside\n").unwrap();
        let repo = GitRepository::new(path);
        repo.init();
        let link = |target: &str| {
            let _ = std::fs::remove_file(path.join("link"));
            std::os::unix::fs::symlink(target, path.join("link")).unwrap();
            repo.add(&["link"]);
        };
        link("../base.txt");
        repo.commit("base", "2024-01-01");
        repo.checkout_b("incoming");
        link("../theirs.txt");
        repo.commit("incoming", "2024-01-02");
        repo.checkout("master");
        link("../outside.txt");
        repo.commit("existing", "2024-01-03");
        assert!(git_output(path, &["merge", "incoming"]).is_err());

        let repository = Repository::load(path, SortCommit::Chronological, None, false).unwrap();
        repository
            .work_tree()
            .resolve_conflict("link", ConflictSide::Theirs)
            .unwrap();
        // the link is taken whole, the file it pointed at left alone
        let target = std::fs::read_link(path.join("link")).unwrap();
        assert_eq!(target, Path::new("../theirs.txt"));
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "outside\n");
        assert_eq!(
            git(path, &["rev-parse", ":link"]),
            git(path, &["rev-parse", "incoming:link"])
        );
    }

    #[test]
    fn test_resolve_conflict_of_submodule() {
        use crate::test_support::git::{git, GitRepository};

        let dir = tempfile::tempdir().unwrap();
        let inner = &dir.path().join("inner");
        let path = &dir.path().join("repo");
        std::fs::create_dir_all(inner).unwrap();
        std::fs::create_dir_all(path).unwrap();
        let inner_repo = GitRepository::new(inner);
        inner_repo.init();
        // commits on two branches, which git can't fast-forward one to the other
        inner_repo.commit("c1", "2024-01-01");
        inner_repo.checkout_b("side");
        inner_repo.commit("c2", "2024-01-02");
        inner_repo.checkout("master");
        inner_repo.commit("c3", "2024-01-03");
        let hash = |rev: &str| git(inner, &["rev-parse", rev]).trim().to_string();
        let gitlink = |rev: &str| {
            let info = format!("160000,{},sub", hash(rev));
            git(path, &["update-index", "--add", "--cacheinfo", &info]);
        };
        let repo = GitRepository::new(path);
        repo.init();
        git(path, &["clone", "-q", "../inner", "sub"]);
        gitlink("master~1");
        repo.commit("base", "2024-01-01");
        repo.checkout_b("incoming");
        gitlink("side");
        repo.commit("incoming", "2024-01-02");
        repo.checkout("master");
        gitlink("master");
        repo.commit("existing", "2024-01-03");
        assert!(git_output(path, &["merge", "incoming"]).is_err());

        let repository = Repository::load(path, SortCommit::Chronological, None, false).unwrap();
        repository
            .work_tree()
            .resolve_conflict("sub", ConflictSide::Theirs)
            .unwrap();
        // the submodule is checked out at the commit taken, which is staged
        assert_eq!(
            git(&path.join("sub"), &["rev-parse", "HEAD"]).trim(),
            hash("side")
        );
        let staged = git(path, &["ls-files", "--stage", "sub"]);
        assert_eq!(staged, format!("160000 {} 0\tsub\n", hash("side")));
    }

    // A submodule replaced by a symlink to another repository: taking a side checked out in the
    // repository it links to, never to be written through.
    #[test]
    fn test_resolve_conflict_of_submodule_leaves_a_symlink_alone() {
        use crate::test_support::git::{git, GitRepository};

        let dir = tempfile::tempdir().unwrap();
        let inner = &dir.path().join("inner");
        let path = &dir.path().join("repo");
        std::fs::create_dir_all(inner).unwrap();
        std::fs::create_dir_all(path).unwrap();
        let inner_repo = GitRepository::new(inner);
        inner_repo.init();
        inner_repo.commit("c1", "2024-01-01");
        inner_repo.checkout_b("side");
        inner_repo.commit("c2", "2024-01-02");
        inner_repo.checkout("master");
        inner_repo.commit("c3", "2024-01-03");
        let hash = |rev: &str| git(inner, &["rev-parse", rev]).trim().to_string();
        let gitlink = |rev: &str| {
            let info = format!("160000,{},sub", hash(rev));
            git(path, &["update-index", "--add", "--cacheinfo", &info]);
        };
        let repo = GitRepository::new(path);
        repo.init();
        git(path, &["clone", "-q", "../inner", "sub"]);
        gitlink("master~1");
        repo.commit("base", "2024-01-01");
        repo.checkout_b("incoming");
        gitlink("side");
        repo.commit("incoming", "2024-01-02");
        repo.checkout("master");
        gitlink("master");
        repo.commit("existing", "2024-01-03");
        assert!(git_output(path, &["merge", "incoming"]).is_err());
        // the submodule moved out, a symlink to it in its place
        let other = dir.path().join("other");
        std::fs::rename(path.join("sub"), &other).unwrap();
        std::os::unix::fs::symlink("../other", path.join("sub")).unwrap();

        let repository = Repository::load(path, SortCommit::Chronological, None, false).unwrap();
        let err = repository
            .work_tree()
            .resolve_conflict("sub", ConflictSide::Theirs)
            .unwrap_err();
        assert!(err.contains("not checked out"), "{err}");
        assert_eq!(
            git(&other, &["symbolic-ref", "HEAD"]).trim(),
            "refs/heads/master"
        );
    }

    // A submodule not checked out has no `.git`: taking a side used to run its checkout in the
    // superproject above.
    #[test]
    fn test_resolve_conflict_of_submodule_not_checked_out() {
        use crate::test_support::git::{git, GitRepository};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let repo = GitRepository::new(path);
        repo.init();
        let gitlink = |n: char| {
            let info = format!("160000,{},sub", n.to_string().repeat(40));
            git(path, &["update-index", "--add", "--cacheinfo", &info]);
        };
        gitlink('1');
        repo.commit("base", "2024-01-01");
        repo.checkout_b("incoming");
        gitlink('2');
        repo.commit("incoming", "2024-01-02");
        repo.checkout("master");
        gitlink('3');
        repo.commit("existing", "2024-01-03");
        assert!(git_output(path, &["merge", "incoming"]).is_err());
        std::fs::create_dir_all(path.join("sub")).unwrap();

        let repository = Repository::load(path, SortCommit::Chronological, None, false).unwrap();
        let err = repository
            .work_tree()
            .resolve_conflict("sub", ConflictSide::Theirs)
            .unwrap_err();
        assert!(err.contains("not checked out"), "{err}");
    }
}
