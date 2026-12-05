// Submodules: what a gitlink points to, and the repository of a submodule, loaded once.

use rustc_hash::{FxHashMap, FxHashSet};
use std::{path::Path, sync::Arc};

use crate::background::Cancel;

use super::{
    fits_a_command_line, git_output, git_output_bytes, git_output_bytes_until, index_entries,
    load_local_changes, pathspecs, text_from_git, tree_entries, work_path, Repository, GITLINK,
};

// Whether `folder`, of a work tree, is a repository of its own, a submodule checked out, see
// `rev_parse_own`.
pub(super) fn checked_out(folder: &Path) -> bool {
    rev_parse_own(folder, &[]).is_some()
}

// What `git rev-parse` gives for `args` in `folder` when git finds the folder's own repository
// there, a line each; None when it finds another: the superproject around it, which it finds in a
// submodule not checked out, or the one a symlink in its place leads to. Asked of git, not of a
// `.git` in it, see the project's rule on git's files.
fn rev_parse_own(folder: &Path, args: &[&str]) -> Option<Vec<String>> {
    use std::os::unix::ffi::OsStrExt;
    let mut all = vec!["rev-parse", "--show-toplevel"];
    all.extend(args);
    let out = git_output_bytes(folder, &all).ok()?;
    let mut lines = out.split(|&b| b == b'\n');
    let own = lines.next()? == folder.as_os_str().as_bytes();
    own.then(|| lines.take(args.len()).map(text_from_git).collect())
}

// The paths among `paths` that are gitlinks (submodules) in the tree of `commit` (a commit or a
// tree) in the repository at `repository`, with the commit each records, from their modes: a
// submodule path is otherwise listed as a file. Only those paths are listed, not the whole tree,
// which is big in a big repository.
pub(super) fn gitlinks_at(
    repository: &Path,
    commit: &str,
    paths: &[&str],
    cancel: &Cancel,
) -> FxHashMap<String, String> {
    if paths.is_empty() {
        return FxHashMap::default();
    }
    let mut args = vec!["ls-tree", "-r", "-z", commit];
    // past a command line, the whole tree is listed
    let pathspecs = pathspecs(paths);
    if fits_a_command_line(paths) {
        args.push("--");
        args.extend(pathspecs.iter().map(String::as_str));
    }
    let out = git_output_bytes_until(repository, &args, cancel)
        .map(|out| text_from_git(&out))
        .unwrap_or_default();
    tree_entries(&out)
        .filter(|(_, mode, _)| *mode == GITLINK)
        .map(|(path, _, object)| (path.to_string(), object.to_string()))
        .collect()
}

impl Repository {
    // Whether `path` is a submodule tracked in the index, see `submodule_info`.
    pub fn is_submodule(&self, path: &str) -> bool {
        self.submodules.contains(path)
    }

    // A submodule's own repository, for the pages that list its commits. Loaded once per path and
    // pair of recorded commits (`from..to`), then kept: the parent owns it for the rest of this
    // repository's life, so the reference a page holds stays valid, and it all goes on reload.
    // None when `from..to` has no commits (equal, or `to` behind `from`).
    #[cfg(test)]
    pub fn submodule_repository(
        &self,
        path: &str,
        from: &str,
        to: &str,
    ) -> std::result::Result<Option<&Repository>, String> {
        if let Some(repository) = self
            .submodule_repositories
            .0
            .get(&format!("{path}\0{from}..{to}"))
        {
            return Ok(Some(&**repository));
        }
        let loaded = self.submodule_repository_work(path, from, to)(&Cancel::default())?;
        Ok(loaded.map(|repository| {
            &**self.keep_submodule_repository(path, from, to, Arc::new(repository))
        }))
    }

    // The submodule's repository of `from..to` when loaded already, see `submodule_repository`;
    // shared, to lay its graph out on another thread.
    pub fn loaded_submodule_repository(
        &self,
        path: &str,
        from: &str,
        to: &str,
    ) -> Option<Arc<Repository>> {
        self.submodule_repositories
            .0
            .map_get(&format!("{path}\0{from}..{to}"), |kept| Arc::clone(kept))
    }

    // Loads the submodule's repository of `from..to` on another thread, to keep with
    // `keep_submodule_repository`; None when it has no commits.
    pub fn submodule_repository_work(
        &self,
        path: &str,
        from: &str,
        to: &str,
    ) -> impl FnOnce(&Cancel) -> std::result::Result<Option<Repository>, String> + Send + 'static
    {
        let submodule = work_path(&self.path, path);
        let range = format!("{from}..{to}");
        move |cancel| {
            if !checked_out(&submodule) {
                return Err("submodule not checked out".into());
            }
            Repository::load_graph(&submodule, &[range], cancel).map_err(|err| err.to_string())
        }
    }

    // Keeps the submodule's repository of `from..to` loaded on another thread, see
    // `submodule_repository`.
    pub fn keep_submodule_repository(
        &self,
        path: &str,
        from: &str,
        to: &str,
        repository: Arc<Repository>,
    ) -> &Arc<Repository> {
        let key = format!("{path}\0{from}..{to}");
        // one loaded meanwhile stays, the references to it staying valid
        self.submodule_repositories
            .0
            .insert(key, Box::new(repository))
    }
}

// The submodule repositories loaded beside this one, kept append-only so the references handed
// out by `submodule_repository` stay valid while more are loaded. The map boxes them, so their
// addresses don't change; shared, for their lists to search them on another thread.
#[derive(Default)]
#[expect(
    clippy::redundant_allocation,
    reason = "the box keeps the address of the `Arc` itself, handed out as `&Arc`"
)]
pub(super) struct SubmoduleRepositories(elsa::sync::FrozenMap<String, Box<Arc<Repository>>>);

impl std::fmt::Debug for SubmoduleRepositories {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SubmoduleRepositories({} loaded)", self.0.len())
    }
}

// A submodule seen from the superproject: the commit the index records, the one the submodule is
// at, and how many files are uncommitted inside it. The pages beside the files list the
// submodule's commits from `submodule_repository` instead of the gitlink diff, which the parent
// can't turn into the content changes.
#[derive(Debug, Default, Clone)]
pub struct SubmoduleInfo {
    // the commit the index records for the submodule
    pub index: String,
    // None when the submodule isn't checked out, so its working tree can't be read
    pub head: Option<String>,
    // the files with uncommitted changes inside the submodule, counted once each; None without a
    // working tree
    pub uncommitted: Option<usize>,
}

// What the submodule at `path` of the repository at `root` records and is at: the commit the
// index records, its current HEAD and how many files are uncommitted inside it; None when the
// index has no gitlink there. Run on another thread, as it reads the submodule's status; see
// `Repository::is_submodule` to know it is one first. The parent repo can only stage the gitlink,
// so the pages beside the files show the submodule's own commits in place of the gitlink diff.
pub fn submodule_info(root: &Path, path: &str) -> Option<SubmoduleInfo> {
    let index = index_submodule_commit(root, path)?;
    let submodule = work_path(root, path);
    // asked in the one command whether it is checked out
    let head = rev_parse_own(&submodule, &["HEAD"]).and_then(|lines| lines.into_iter().next());
    let Some(head) = head else {
        return Some(SubmoduleInfo {
            index,
            head: None,
            // nothing can be read in a working tree that isn't checked out
            uncommitted: None,
        });
    };
    Some(SubmoduleInfo {
        // unknown, not none, when `git status` fails in it
        uncommitted: load_local_changes(&submodule).ok().map(|c| c.count()),
        index,
        head: Some(head),
    })
}

// The gitlink (commit) the index records for the submodule at `path`.
fn index_submodule_commit(root: &Path, path: &str) -> Option<String> {
    let spec = pathspecs(&[path]);
    let out = git_output(root, &["ls-files", "--stage", "-z", "--", &spec[0]]).ok()?;
    let (_, _, mode, commit) = index_entries(&out).next()?;
    (mode == GITLINK).then(|| commit.to_string())
}

// The commit `revision` records for the submodule at `path` of the repository at `root`, or None
// when it has no gitlink there (a plain file or directory, or the submodule wasn't in that
// commit). The tree is read rather than the current index, so an old commit that moved a
// submodule still finds both gitlinks after the path stops being a submodule at HEAD.
pub fn submodule_gitlink_at(root: &Path, revision: &str, path: &str) -> Option<String> {
    let spec = pathspecs(&[path]);
    let out = git_output(root, &["ls-tree", "-z", revision, "--", &spec[0]]).ok()?;
    let commit = tree_entries(&out)
        .find(|(file, mode, _)| *mode == GITLINK && *file == path)
        .map(|(_, _, commit)| commit.to_string());
    // bound, as the iterator borrows `out`, which is dropped before a returned temporary
    commit
}

// The paths of the submodules the index tracks (mode 160000), which its gitlink entries name.
pub(super) fn load_submodules(path: &Path) -> FxHashSet<String> {
    let out = git_output(path, &["ls-files", "--stage", "-z"]).unwrap_or_default();
    index_entries(&out)
        .filter(|(_, _, mode, _)| *mode == GITLINK)
        .map(|(file, ..)| file.to_string())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::SortCommit;
    use std::path::PathBuf;

    // A superproject with `sub` added from a repository of its own, returned with the submodule's
    // path.
    fn repository_with_submodule(path: &Path) -> PathBuf {
        use crate::test_support::git::{git, GitRepository};

        let base = path.join("base");
        std::fs::create_dir(&base).unwrap();
        let base_repo = GitRepository::new(&base);
        base_repo.init();
        std::fs::write(base.join("a.txt"), "one\n").unwrap();
        base_repo.add(&["a.txt"]);
        base_repo.commit("init", "2024-01-01");

        let superproject = path.join("super");
        std::fs::create_dir(&superproject).unwrap();
        let repo = GitRepository::new(&superproject);
        repo.init();
        git(
            &superproject,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                base.to_str().unwrap(),
                "sub",
            ],
        );
        repo.commit("add sub", "2024-01-02");
        superproject
    }

    #[test]
    fn test_submodule_info_and_repository_of_its_commits() {
        use crate::test_support::git::GitRepository;

        let dir = tempfile::tempdir().unwrap();
        let superproject = repository_with_submodule(dir.path());
        let sub = superproject.join("sub");
        let sub_repo = GitRepository::new(&sub);
        std::fs::write(sub.join("a.txt"), "two\n").unwrap();
        sub_repo.add(&["a.txt"]);
        sub_repo.commit("second", "2024-01-03");
        std::fs::write(sub.join("a.txt"), "three\n").unwrap();
        std::fs::write(sub.join("new.txt"), "new\n").unwrap();

        let repository =
            Repository::load(&superproject, SortCommit::Chronological, None, false).unwrap();
        assert!(repository.is_submodule("sub"));
        let info = submodule_info(repository.path(), "sub").unwrap();
        let head = info.head.clone().unwrap();
        assert_eq!(head, sub_repo.rev_parse_head());
        assert_eq!(info.uncommitted, Some(2));
        assert_eq!(
            submodule_gitlink_at(repository.path(), "HEAD", "sub"),
            Some(info.index.clone())
        );
        let head_commit = repository.head_commit().unwrap();
        let gitlinks = |paths: &[&str]| {
            gitlinks_at(
                repository.path(),
                head_commit.as_str(),
                paths,
                &Cancel::default(),
            )
        };
        assert_eq!(gitlinks(&["a.txt", "sub"])["sub"], info.index);
        assert!(gitlinks(&["a.txt"]).is_empty());
        // the commits the recorded gitlink doesn't have
        let sub_repository = repository
            .submodule_repository("sub", &info.index, &head)
            .unwrap()
            .unwrap();
        let subjects: Vec<&str> = sub_repository
            .all_commits()
            .iter()
            .map(|c| c.subject.as_str())
            .collect();
        assert_eq!(subjects, ["second"]);
        // loaded once, the same repository comes back
        assert!(std::ptr::eq(
            sub_repository,
            repository
                .submodule_repository("sub", &info.index, &head)
                .unwrap()
                .unwrap()
        ));
        // the other way round has no commits, the recorded one being the older:
        assert!(repository
            .submodule_repository("sub", &head, &info.index)
            .unwrap()
            .is_none());
        // a plain path is not a submodule
        assert!(!repository.is_submodule("base"));
        assert!(submodule_info(repository.path(), "base").is_none());
    }

    // A submodule whose `git status` fails, like on a broken index, has its uncommitted files
    // unknown: they were said to be none.
    #[test]
    fn test_submodule_info_of_a_broken_submodule() {
        let dir = tempfile::tempdir().unwrap();
        let superproject = repository_with_submodule(dir.path());
        let sub = superproject.join("sub");
        let index = git_output(
            &sub,
            &["rev-parse", "--path-format=absolute", "--git-path", "index"],
        )
        .unwrap();
        std::fs::write(index.trim_end(), "broken").unwrap();

        let repository =
            Repository::load(&superproject, SortCommit::Chronological, None, false).unwrap();
        let info = submodule_info(repository.path(), "sub").unwrap();
        assert!(info.head.is_some());
        assert_eq!(info.uncommitted, None);
    }

    #[test]
    fn test_submodule_info_of_an_unchecked_out_submodule() {
        let dir = tempfile::tempdir().unwrap();
        let superproject = repository_with_submodule(dir.path());
        // without its `.git` file the submodule isn't checked out; git would otherwise fall back
        // to the superproject above and read its HEAD
        std::fs::remove_file(superproject.join("sub/.git")).unwrap();

        let repository =
            Repository::load(&superproject, SortCommit::Chronological, None, false).unwrap();
        let info = submodule_info(repository.path(), "sub").unwrap();
        assert_eq!(info.head, None);
        assert_eq!(info.uncommitted, None);
    }

    // A symlink in place of the submodule, to another repository, is no submodule checked out: git
    // there finds that repository, whose commits and HEAD were shown as the submodule's, as it has
    // a `.git` of its own.
    #[test]
    fn test_symlink_in_place_of_a_submodule_is_not_checked_out() {
        let dir = tempfile::tempdir().unwrap();
        let superproject = repository_with_submodule(dir.path());
        let sub = superproject.join("sub");
        std::fs::remove_dir_all(&sub).unwrap();
        std::os::unix::fs::symlink(dir.path().join("base"), &sub).unwrap();

        let repository =
            Repository::load(&superproject, SortCommit::Chronological, None, false).unwrap();
        let info = submodule_info(repository.path(), "sub").unwrap();
        assert_eq!((info.head, info.uncommitted), (None, None));
        let loaded = repository.submodule_repository("sub", &info.index, "HEAD");
        assert_eq!(loaded.err().as_deref(), Some("submodule not checked out"));
    }
}
