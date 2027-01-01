// The commands of the commit graph: diff, rebase, merge, checkout, cherry-pick, squash, revert,
// reset, and rewriting commits (amend, drop). Each works on the selected commit or
// the picked ones, and is checked against the repository before the popup confirming it opens.

use rustc_hash::FxHashMap;

use crate::{
    git::{
        parse_git_bool, CommitHash, ConflictWork, GitCommand, NamedRef, Ref, RemoteBranch,
        Repository, Rev, TrackState,
    },
    keybind::UserEvent,
    widget::git_dialog::{
        Between, CheckoutTarget, DialogCommit, GitDialog, Need, StartPoint, Tracks,
    },
};

pub enum GraphCommand {
    // a popup confirming a git command
    Dialog(Box<GitDialog>),
    // the last commit amended on the local changes page
    AmendHead,
    // the changes from one commit to another, shown in the details
    Compare(Compare),
}

// Two revisions compared in the details: commits, or refs diffed from the sidebar, which are
// resolved again once reloaded.
#[derive(Debug, Clone)]
pub struct Compare {
    pub base: Rev,
    pub target: Rev,
}

impl Compare {
    pub fn title(&self) -> String {
        format!("Diff {} → {}", self.base.shown(), self.target.shown())
    }
}

// Whether the command of `event` moves or rewrites HEAD, refused while an operation waits to be
// finished; the commands themselves decide, see `GitTask::moves_head`.
pub fn moves_head(event: UserEvent) -> bool {
    // the git command each runs: squashing, dropping and amending an older commit rebase
    let command = match event {
        UserEvent::Rebase | UserEvent::Squash | UserEvent::DropCommit | UserEvent::AmendCommit => {
            GitCommand::Rebase
        }
        UserEvent::Merge => GitCommand::Merge,
        UserEvent::Checkout => GitCommand::Checkout,
        UserEvent::CherryPick => GitCommand::CherryPick,
        UserEvent::Revert => GitCommand::Revert,
        UserEvent::Reset => GitCommand::Reset,
        UserEvent::Pull => GitCommand::Pull,
        _ => return false,
    };
    command.moves_head()
}

// The name of the command of `event` when it works on the selected commit alone, which picked
// commits refuse, and the hints leave out then, see `register_graph_commands`.
pub fn single_commit_command(event: UserEvent) -> Option<&'static str> {
    use UserEvent::*;
    Some(match event {
        Rebase => "Rebase",
        Merge => "Merge",
        Checkout => "Checkout",
        AmendCommit => "Amend",
        Reset => "Reset",
        CreateTag => "Tag",
        CreateBranch => "Branch",
        _ => return None,
    })
}

// The command of `event` on the `selected` commit, or the `picked` ones; None for other events.
pub fn graph_command(
    repository: &Repository,
    event: UserEvent,
    selected: CommitHash,
    picked: Vec<CommitHash>,
) -> Option<Result<GraphCommand, String>> {
    let branch = repository.current_branch();
    let branch_label = branch.clone().unwrap_or_else(|| "HEAD".into());
    if let Some(name) = single_commit_command(event).filter(|_| !picked.is_empty()) {
        return Some(Err(format!(
            "{name} works on the selected commit, clear the picked ones first"
        )));
    }
    // the picked commits, else the selected one
    let targets = if picked.is_empty() {
        vec![selected.clone()]
    } else {
        picked.clone()
    };
    // git needs to be told which parent the changes of a merge are from
    let applied = match event {
        UserEvent::CherryPick => Some("cherry-picked"),
        UserEvent::Revert => Some("reverted"),
        _ => None,
    };
    if let Some(what) = applied {
        if let Err(err) = targets
            .iter()
            .try_for_each(|hash| single_parent(repository, hash, what).map(drop))
        {
            return Some(Err(err));
        }
    }
    let dialog = match event {
        UserEvent::Diff => return Some(compare(repository, selected, picked)),
        UserEvent::Rebase => branch
            .ok_or_else(|| "Check out a branch to rebase it".to_string())
            .and_then(|branch| {
                not_head(repository, &selected, "rebase onto")?;
                let Onto { arg, label } = onto_target(repository, Rev::Commit(selected.clone()));
                Ok(rebase(repository, &branch, arg, &label))
            }),
        UserEvent::Merge => not_head(repository, &selected, "merge").map(|_| {
            let Onto { arg, label } = onto_target(repository, Rev::Commit(selected.clone()));
            merge(repository, &branch_label, arg, &label)
        }),
        UserEvent::Checkout => Ok(GitDialog::checkout(checkout_targets(repository, &selected))),
        UserEvent::CherryPick => {
            let mut commits = sort_newest_first(repository, targets);
            commits.reverse();
            let steps: Vec<_> = commits
                .iter()
                .map(|h| (Some(format!("{}^", h.as_str())), h.as_str().to_string()))
                .collect();
            let conflict = repository.first_conflict_work("HEAD", steps);
            let commits = commits
                .iter()
                .map(|h| dialog_commit(repository, h))
                .collect();
            Ok(GitDialog::cherry_pick(&branch_label, commits).conflicting(conflict))
        }
        UserEvent::Squash => squash(repository, &branch_label, targets),
        UserEvent::Revert => {
            let commits = sort_newest_first(repository, targets);
            // undoing a commit is applying the changes from it back to its parent
            let steps: Vec<_> = commits
                .iter()
                .map(|h| (Some(h.as_str().to_string()), format!("{}^", h.as_str())))
                .collect();
            let conflict = repository.first_conflict_work("HEAD", steps);
            let commits = commits
                .iter()
                .map(|h| dialog_commit(repository, h))
                .collect();
            Ok(GitDialog::revert(&branch_label, commits).conflicting(conflict))
        }
        UserEvent::AmendCommit => return Some(amend(repository, &branch_label, &selected)),
        UserEvent::Reset => Ok(GitDialog::reset(
            &branch_label,
            dialog_commit(repository, &selected),
            repository.head_commit(),
        )),
        UserEvent::DropCommit => drop_commits(repository, &branch_label, targets),
        UserEvent::CreateTag => Ok(create_tag(repository, StartPoint::Commit(selected))),
        UserEvent::CreateBranch => Ok(GitDialog::create_branch_at(selected)),
        _ => return None,
    };
    Some(dialog.map(|dialog| GraphCommand::Dialog(Box::new(dialog))))
}

// Whether `event`, a command of the graph, works on `targets` (the picked commits, else the
// selected one) rather than being refused, from what is loaded, so it is listed only then: moving
// to the commit checked out does nothing, rewriting needs commits on the history of HEAD and no
// merge commits, cherry-picking commits off it. On a stash, diffing only. Some refusals still
// need git, like merge commits after the ones rewritten; the command says so then.
pub fn commit_command_works(
    repository: &Repository,
    event: UserEvent,
    targets: &[CommitHash],
) -> bool {
    use UserEvent::*;
    let head = repository.head_commit();
    let history = repository.head_history();
    let stash = |hash: &CommitHash| {
        let refs = repository.refs(hash);
        refs.iter().any(|r| matches!(r, Ref::Stash { .. }))
    };
    let merge = |hash: &CommitHash| repository.parents_hash(hash).len() > 1;
    let rewritable = |hash: &CommitHash| history.contains(hash) && !merge(hash);
    let is_head = |hash: &CommitHash| head.as_ref() == Some(hash);
    if targets.iter().any(stash) {
        return event == Diff;
    }
    match event {
        // another branch or tag at the commit checked out is still one to check out
        Checkout => !targets.iter().all(|hash| {
            is_head(hash)
                && repository.refs(hash).iter().all(|r| match r {
                    Ref::Branch { name, .. } => repository.current_branch().as_ref() == Some(name),
                    Ref::Tag { .. } | Ref::RemoteBranch { .. } => false,
                    _ => true,
                })
        }),
        Merge | Rebase => !targets.iter().any(is_head),
        Squash => targets
            .iter()
            .all(|hash| rewritable(hash) && !repository.parents_hash(hash).is_empty()),
        DropCommit | Revert => targets.iter().all(rewritable),
        AmendCommit => targets.iter().all(|hash| is_head(hash) || rewritable(hash)),
        CherryPick => targets
            .iter()
            .all(|hash| !history.contains(hash) && !merge(hash)),
        _ => true,
    }
}

// The branches at the commit `hash`, those `UserEvent::ThisBranchOnly` shows: the local ones,
// else the remote ones.
pub fn branches_at(repository: &Repository, hash: &CommitHash) -> Vec<NamedRef> {
    let refs = repository.refs(hash);
    let named = |remote: bool| -> Vec<NamedRef> {
        refs.iter()
            .filter_map(|r| r.named())
            .filter(|named| match named {
                NamedRef::Branch(_) => !remote,
                NamedRef::RemoteBranch(_) => remote,
                NamedRef::Tag(_) => false,
            })
            .collect()
    };
    let local = named(false);
    if local.is_empty() {
        named(true)
    } else {
        local
    }
}

// The command of `event` on a branch, remote branch or tag selected in the refs sidebar: rebase
// and merge name the ref (in full when another has its name, which git could take instead),
// checkout offers it first; the others work on the commit it points at.
pub fn ref_graph_command(
    repository: &Repository,
    event: UserEvent,
    selected: &NamedRef,
    target: CommitHash,
) -> Option<Result<GraphCommand, String>> {
    let name = selected.name();
    let Onto { arg: onto, .. } = onto_target(repository, Rev::Ref(selected.clone()));
    let branch = repository.current_branch();
    // the branch itself, not a tag or remote branch of its name
    let checked_out = || -> Result<(), String> {
        if matches!(selected, NamedRef::Branch(b) if branch.as_ref() == Some(b)) {
            Err(format!("{name} is checked out, choose another branch"))
        } else {
            Ok(())
        }
    };
    let dialog = match event {
        UserEvent::Rebase => checked_out().and_then(|_| {
            let branch = branch.clone().ok_or("Check out a branch to rebase it")?;
            Ok(rebase(repository, &branch, onto, name))
        }),
        UserEvent::Merge => checked_out().map(|_| {
            let branch_label = branch.clone().unwrap_or_else(|| "HEAD".into());
            merge(repository, &branch_label, onto, name)
        }),
        UserEvent::Checkout => checked_out().map(|_| {
            let mut targets = checkout_targets(repository, &target);
            match targets.iter().position(|t| t.is_of(name)) {
                Some(i) => {
                    let ours = targets.remove(i);
                    targets.insert(0, ours);
                }
                // a tag, or a remote branch whose local branch is at another commit, checked out
                // detached in place of its commit; by its full name, as git takes a branch of the
                // same name for the name alone, even with --detach
                None => {
                    targets.retain(|t| !matches!(t, CheckoutTarget::Detach { .. }));
                    let detach = CheckoutTarget::Detach {
                        revision: selected.full_name(),
                        label: name.to_string(),
                    };
                    targets.insert(0, detach);
                    // that local branch first, to pull it after, unless it is checked out
                    let local = match selected {
                        NamedRef::RemoteBranch(_) => {
                            RemoteBranch::parse(repository.remotes(), name)
                                .map(|remote| remote.branch)
                                .filter(|local| {
                                    branch.as_ref() != Some(local) && is_branch(repository, local)
                                })
                        }
                        _ => None,
                    };
                    targets.splice(0..0, local.map(CheckoutTarget::Branch));
                }
            }
            GitDialog::checkout(targets)
        }),
        // from the name, so a branch made from a remote branch tracks it
        UserEvent::CreateBranch => Ok(create_branch(repository, selected.clone())),
        UserEvent::CreateTag => Ok(create_tag(repository, StartPoint::Ref(selected.clone()))),
        _ => return graph_command(repository, event, target, vec![]),
    };
    Some(dialog.map(|dialog| GraphCommand::Dialog(Box::new(dialog))))
}

// Whether `name` is a local branch.
fn is_branch(repository: &Repository, name: &str) -> bool {
    repository
        .all_refs()
        .iter()
        .any(|r| matches!(r, Ref::Branch { .. }) && r.name() == name)
}

// A new branch from `from`, or another local branch chosen instead.
fn create_branch(repository: &Repository, from: NamedRef) -> GitDialog {
    let mut branches: Vec<String> = repository
        .all_refs()
        .into_iter()
        .filter(|r| matches!(r, Ref::Branch { .. }))
        .map(|r| r.name().to_string())
        .collect();
    branches.sort();
    let tracks = match repository.config("branch.autoSetupMerge") {
        Some(_) => Tracks::ByConfig,
        None => Tracks::SameName,
    };
    GitDialog::create_branch_from(from, branches, repository.remotes(), tracks)
}

fn create_tag(repository: &Repository, at: StartPoint) -> GitDialog {
    let message = match repository.config_bool("tag.gpgSign") {
        Some(true) => Need::Required,
        _ => Need::Optional,
    };
    GitDialog::create_tag(at, message)
}

// The commit as a line in a popup: its short hash and subject.
pub fn dialog_commit(repository: &Repository, hash: &CommitHash) -> DialogCommit {
    let subject = repository
        .commit(hash)
        .map(|c| c.subject.clone())
        .unwrap_or_default();
    DialogCommit {
        hash: hash.clone(),
        line: format!("{} {subject}", hash.as_short_hash()),
    }
}

// What merge and rebase are given, and how it is shown.
struct Onto {
    arg: String,
    label: String,
}

// A ref by its name, in full when git would take another for the name: one more ref has it, or
// git resolves it to another commit, like a branch named FETCH_HEAD after a fetch; a commit by
// the name of the one local branch at it, for "Merge branch 'x'" as the message (its full name
// would show there), else by its hash.
fn onto_target(repository: &Repository, rev: Rev) -> Onto {
    // whether `name` names something else than the ref `full`, named so in full
    let shared = |name: &str, full: &str| {
        let refs = repository.all_refs();
        refs.iter().filter(|r| r.name() == name).count() > 1
            || repository.resolve(name) != repository.resolve(full)
    };
    match rev {
        Rev::Ref(named) => {
            let label = named.name().to_string();
            let arg = if shared(&label, &named.full_name()) {
                named.full_name()
            } else {
                label.clone()
            };
            Onto { arg, label }
        }
        Rev::Commit(hash) => {
            let mut branches = repository
                .refs(&hash)
                .iter()
                .filter(|r| matches!(r, Ref::Branch { .. }));
            match (branches.next(), branches.next()) {
                (Some(branch), None) if !shared(branch.name(), &branch.git_name()) => Onto {
                    arg: branch.name().to_string(),
                    label: branch.name().to_string(),
                },
                _ => Onto {
                    arg: hash.as_str().to_string(),
                    label: hash.as_short_hash().to_string(),
                },
            }
        }
        Rev::Head => Onto {
            arg: "HEAD".into(),
            label: "HEAD".into(),
        },
    }
}

// An error when `hash` is the checked-out commit, which there is nothing to `what`.
fn not_head(repository: &Repository, hash: &CommitHash, what: &str) -> Result<(), String> {
    if repository.head_commit().as_ref() == Some(hash) {
        return Err(format!(
            "The selected commit is checked out, choose another one to {what}"
        ));
    }
    Ok(())
}

// Commits ordered as in the graph, newest first.
fn sort_newest_first(repository: &Repository, mut hashes: Vec<CommitHash>) -> Vec<CommitHash> {
    repository.sort_newest_first(&mut hashes);
    hashes
}

// Whether rebasing stashes the local changes around it, unless the config says not to.
fn rebase_auto_stash(repository: &Repository) -> bool {
    repository.config_bool("rebase.autostash") != Some(false)
}

// Rebasing the current `branch` onto `onto`, shown as `label`.
fn rebase(repository: &Repository, branch: &str, onto: String, label: &str) -> GitDialog {
    let conflict = rebase_conflict(repository, &onto);
    let between = Between {
        branches: repository.branches_between(&onto),
        by_config: repository
            .config("rebase.updateRefs")
            .is_some_and(|value| parse_git_bool(&value) == Some(true)),
    };
    let auto_stash = rebase_auto_stash(repository);
    GitDialog::rebase(branch, onto, label, auto_stash, between).conflicting(conflict)
}

// The conflicts rebasing the current branch onto `onto` stops at: the commits on it and not on
// `onto`, without those already there, like git rebase.
fn rebase_conflict(repository: &Repository, onto: &str) -> ConflictWork {
    // with HEAD, which git takes when the end is left out
    let range = format!("{onto}...");
    repository.replay_conflict_work(onto, &["--right-only", "--cherry-pick", &range], &[])
}

// Merging `source`, shown as `label`, into the checked-out branch, shown as `branch`.
fn merge(repository: &Repository, branch: &str, source: String, label: &str) -> GitDialog {
    let conflict = repository.first_conflict_work("HEAD", vec![(None, source.clone())]);
    let can_fast_forward = repository.can_fast_forward(&source);
    let config = repository.merge_config();
    GitDialog::merge(branch, source, label, config, can_fast_forward).conflicting(conflict)
}

// What checks out the commit: its branches, the commit itself, then its tags (detached). A remote
// branch is checked out as a new local branch tracking it, or as the local branch it is the
// upstream of, fast-forwarded to it, when that one is only behind.
fn checkout_targets(repository: &Repository, hash: &CommitHash) -> Vec<CheckoutTarget> {
    let current = repository.current_branch();
    let tracking = repository.branch_tracking();
    let mut targets = vec![];
    let mut tags = vec![];
    for r in repository.refs(hash) {
        match r {
            Ref::Branch { name, .. } if Some(name) != current.as_ref() => {
                targets.push(CheckoutTarget::Branch(name.clone()));
            }
            Ref::RemoteBranch { name, .. } => {
                // a new local branch tracking it, unless there is one by that name
                let Some(RemoteBranch { branch: local, .. }) =
                    RemoteBranch::parse(repository.remotes(), name)
                else {
                    continue;
                };
                let behind = tracking.get(&local).is_some_and(|t| {
                    t.upstream == *name
                        && matches!(t.state, TrackState::Counts { ahead: 0, behind } if behind > 0)
                });
                if behind {
                    targets.push(CheckoutTarget::FastForward {
                        local,
                        remote_branch: name.clone(),
                    });
                } else if local != "HEAD" && !is_branch(repository, &local) {
                    targets.push(CheckoutTarget::Track {
                        local,
                        remote_branch: name.clone(),
                    });
                }
            }
            // in full, a branch can have the tag's name
            Ref::Tag { name, .. } => tags.push(CheckoutTarget::Detach {
                revision: format!("refs/tags/{name}"),
                label: name.clone(),
            }),
            _ => {}
        }
    }
    targets.push(CheckoutTarget::Detach {
        revision: hash.as_str().into(),
        label: hash.as_short_hash().into(),
    });
    targets.extend(tags);
    targets
}

// The parents of a commit, asked of git when it is not loaded (with `--max-count`).
fn parents(repository: &Repository, hash: &CommitHash) -> Result<Vec<CommitHash>, String> {
    match repository.commit(hash) {
        Some(_) => Ok(repository.parents_hash(hash).to_vec()),
        None => repository.parents_of(hash.as_str()),
    }
}

// The parent of a commit to rewrite, None for the first commit; `what` it can't be when it is
// a merge commit, like "squashed".
fn single_parent(
    repository: &Repository,
    hash: &CommitHash,
    what: &str,
) -> Result<Option<CommitHash>, String> {
    match &parents(repository, hash)?[..] {
        [] => Ok(None),
        [parent] => Ok(Some(parent.clone())),
        _ => Err(format!(
            "{} is a merge commit, it can't be {what}",
            hash.as_short_hash()
        )),
    }
}

// The commits a rebase from after `base` (from the root when None) goes through, with their
// parents, once checked that `commits` are on the current branch and none of them are merges,
// which the rebase would flatten.
fn rebased(
    repository: &Repository,
    branch: &str,
    base: Option<&CommitHash>,
    commits: &[CommitHash],
) -> Result<FxHashMap<CommitHash, Vec<CommitHash>>, String> {
    let rebased = repository.commits_after(base)?;
    if let Some(missing) = commits.iter().find(|h| !rebased.contains_key(*h)) {
        let short = missing.as_short_hash();
        return Err(format!("{short} is not on {branch}, check it out first"));
    }
    if rebased.values().any(|parents| parents.len() > 1) {
        return Err("There are merge commits after it, which the rebase would flatten".into());
    }
    Ok(rebased)
}

// Squashing rebases from the parent of the oldest commit's parent, so the history from there
// must be a line on the current branch.
fn squash(
    repository: &Repository,
    branch: &str,
    commits: Vec<CommitHash>,
) -> Result<GitDialog, String> {
    let commits = sort_newest_first(repository, commits);
    let oldest = commits.last().ok_or("No commit to squash")?;
    let short = oldest.as_short_hash();
    let parent = single_parent(repository, oldest, "squashed")?
        .ok_or_else(|| format!("{short} is the first commit, it has no parent"))?;
    // None when the parent is the first commit, to rebase from the root
    let base = parents(repository, &parent)?.into_iter().next();
    rebased(repository, branch, base.as_ref(), &commits)?;
    let commits = commits
        .iter()
        .map(|h| dialog_commit(repository, h))
        .collect();
    let base = base.map(|h| h.as_str().to_string());
    // the parent is squashed into too, so it is rewritten as well
    let pushed = repository.upstream_containing(parent.as_str());
    Ok(GitDialog::squash(branch, commits, base, rebase_auto_stash(repository)).pushed(pushed))
}

// Drops the commits, rebasing from the parent of the oldest one.
fn drop_commits(
    repository: &Repository,
    branch: &str,
    commits: Vec<CommitHash>,
) -> Result<GitDialog, String> {
    let commits = sort_newest_first(repository, commits);
    // never empty: the picked commits, else the selected one
    let (newest, oldest) = (&commits[0], &commits[commits.len() - 1]);
    let base = single_parent(repository, oldest, "dropped")?;
    // every one in the commits rebased, none of which is a merge
    rebased(repository, branch, base.as_ref(), &commits)?;
    // the commit after the newest one takes its place, under a new hash
    let after = repository.count_after(newest)?;
    let behind_head = after.saturating_sub(1);
    let dropped = commits.clone();
    let commits = commits
        .iter()
        .map(|h| dialog_commit(repository, h))
        .collect();
    let base = base.map(|h| h.as_str().to_string());
    // the commits after them are replayed without them; not checked from the root
    let conflict = base.as_ref().map(|base| {
        let range = format!("{base}..");
        repository.replay_conflict_work(base, &[&range], &dropped)
    });
    let pushed = repository.upstream_containing(oldest.as_str());
    let auto_stash = rebase_auto_stash(repository);
    let dialog = GitDialog::drop(branch, commits, base, auto_stash, behind_head).pushed(pushed);
    Ok(match conflict {
        Some(conflict) => dialog.conflicting(conflict),
        None => dialog,
    })
}

// Amends a commit on the local changes page, with its changes and message there: the last one
// right away, an older one once a rebase stopped at it, so the commits after it must be a line
// on the current branch.
fn amend(
    repository: &Repository,
    branch: &str,
    commit: &CommitHash,
) -> Result<GraphCommand, String> {
    let head = repository.head_commit().ok_or("Nothing is checked out")?;
    if *commit == head {
        return Ok(GraphCommand::AmendHead);
    }
    let base = single_parent(repository, commit, "amended")?;
    rebased(
        repository,
        branch,
        base.as_ref(),
        std::slice::from_ref(commit),
    )?;
    let base = base.map(|h| h.as_str().to_string());
    let dialog = GitDialog::edit(
        branch,
        dialog_commit(repository, commit),
        base,
        rebase_auto_stash(repository),
    );
    let pushed = repository.upstream_containing(commit.as_str());
    Ok(GraphCommand::Dialog(Box::new(dialog.pushed(pushed))))
}

// The changes between two commits: the checked out commit and the selected (or picked) one,
// or the two picked ones; the older one is the base.
fn compare(
    repository: &Repository,
    selected: CommitHash,
    picked: Vec<CommitHash>,
) -> Result<GraphCommand, String> {
    let head = || repository.head_commit().ok_or("Nothing is checked out");
    let (a, b) = match picked.as_slice() {
        [] => (head()?, selected),
        [one] => (head()?, one.clone()),
        [one, two] => (one.clone(), two.clone()),
        more => {
            return Err(format!(
                "Diff compares two commits, {} are picked",
                more.len()
            ))
        }
    };
    if a == b {
        return Err("That commit is checked out, there is nothing to compare".into());
    }
    let [target, base]: [CommitHash; 2] = sort_newest_first(repository, vec![a, b])
        .try_into()
        .expect("two commits");
    Ok(GraphCommand::Compare(Compare {
        base: Rev::Commit(base),
        target: Rev::Commit(target),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        background::Cancel,
        git::{AfterTask, Conflict, GitCommand, GitTask, SortCommit},
        test_support::git::GitRepository,
    };

    fn command(
        repository: &Repository,
        event: UserEvent,
        selected: &CommitHash,
        picked: &[CommitHash],
    ) -> Result<GraphCommand, String> {
        graph_command(repository, event, selected.clone(), picked.to_vec()).unwrap()
    }

    fn args(command: Result<GraphCommand, String>) -> String {
        match command {
            Ok(GraphCommand::Dialog(dialog)) => {
                dialog.command().unwrap().unwrap().commands[0].to_string()
            }
            Ok(GraphCommand::Compare(compare)) => compare.title(),
            Ok(GraphCommand::AmendHead) => "amend head".into(),
            Err(err) => err,
        }
    }

    #[test]
    fn test_conflicts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let git = GitRepository::new(path);
        git.init();
        let commit = |file: &str, content: &str, message: &str| {
            std::fs::write(path.join(file), content).unwrap();
            git.add(&[file]);
            git.commit(message, "2024-01-01");
        };
        commit("f", "base\n", "base");
        git.checkout_b("feature");
        commit("f", "feature\n", "f1");
        commit("g", "g\n", "f2");
        git.checkout("master");
        commit("f", "master\n", "m1");
        commit("h", "h\n", "m2");
        let repository = Repository::load(path, SortCommit::Chronological, None).unwrap();
        let rev = |r: &str| {
            crate::test_support::git::git(path, &["rev-parse", r])
                .trim()
                .to_string()
        };

        // on master: merging feature, or rebasing onto it, conflicts in f, at f1 when rebasing
        assert_eq!(
            repository.first_conflict_work("HEAD", vec![(None, "feature".into())])(
                &Cancel::default()
            ),
            Some(Conflict::At("feature".into(), vec!["f".into()]))
        );
        assert_eq!(
            rebase_conflict(&repository, "feature")(&Cancel::default()),
            Some(Conflict::At(rev("master~1"), vec!["f".into()]))
        );
        // reverting m1 or m2 is clean, no later commit changed their files
        let first_conflict = |steps: Vec<(Option<String>, String)>| {
            repository.first_conflict_work("HEAD", steps)(&Cancel::default())
        };
        let revert = |c: &str| first_conflict(vec![(Some(rev(c)), rev(&format!("{c}^")))]);
        assert!(revert("master~1").is_none());
        assert!(revert("master").is_none());
        // dropping m1 replays m2 on base, which is clean; cherry-picking f1 is not
        let m1 = CommitHash::from(rev("master~1").as_str());
        assert!(
            repository.replay_conflict_work(&rev("master~2"), &["master~2..HEAD"], &[m1])(
                &Cancel::default()
            )
            .is_none()
        );
        let f1 = rev("feature~1");
        let pick = first_conflict(vec![(Some(format!("{f1}^")), f1.clone())]);
        assert_eq!(pick, Some(Conflict::At(f1, vec!["f".into()])));
        // past the steps checked, it says how many were not
        let clean = (Some(rev("master~1")), rev("master"));
        let steps = vec![clean; crate::git::MAX_CONFLICT_STEPS + 1];
        assert_eq!(first_conflict(steps), Some(Conflict::Unchecked(1)));
    }

    #[test]
    fn test_merge_commits_are_not_applied() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let git = GitRepository::new(path);
        git.init();
        git.commit("base", "2024-01-01");
        git.checkout_b("side");
        git.commit("side", "2024-01-02");
        git.checkout("master");
        git.merge(&["side"], "2024-01-03");
        let repository = Repository::load(path, SortCommit::Chronological, None).unwrap();
        let merge = repository.head_commit().unwrap();
        for (event, what) in [
            (UserEvent::CherryPick, "cherry-picked"),
            (UserEvent::Revert, "reverted"),
        ] {
            let err = args(command(&repository, event, &merge, &[]));
            let expected = format!(
                "{} is a merge commit, it can't be {what}",
                merge.as_short_hash()
            );
            assert_eq!(err, expected);
        }
    }

    #[test]
    fn test_graph_commands() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let git = GitRepository::new(path);
        git.init();
        for (i, date) in ["2024-01-01", "2024-01-02", "2024-01-03"]
            .iter()
            .enumerate()
        {
            std::fs::write(path.join("f"), format!("{i}\n")).unwrap();
            git.add(&["f"]);
            git.commit(&format!("c{}", i + 1), date);
        }
        let repository = Repository::load(path, SortCommit::Chronological, None).unwrap();
        let hashes: Vec<CommitHash> = repository
            .all_commits()
            .iter()
            .map(|c| c.commit_hash.clone())
            .collect();
        let [c3, c2, c1] = [&hashes[0], &hashes[1], &hashes[2]];

        // squashing c3 into c2 rebases after c1; c2 into c1 rebases from the root
        let squash = args(command(&repository, UserEvent::Squash, c3, &[]));
        assert_eq!(
            squash,
            format!("rebase -i --no-autosquash --autostash {}", c1.as_str())
        );
        let squash = args(command(&repository, UserEvent::Squash, c2, &[]));
        assert_eq!(squash, "rebase -i --no-autosquash --autostash --root");
        let squash = args(command(&repository, UserEvent::Squash, c1, &[]));
        assert!(squash.contains("first commit"), "{squash}");

        // the older commit is the base, picks first
        let diff = args(command(&repository, UserEvent::Diff, c1, &[]));
        assert_eq!(
            diff,
            format!("Diff {} → {}", c1.as_short_hash(), c3.as_short_hash())
        );
        let diff = args(command(
            &repository,
            UserEvent::Diff,
            c3,
            &[c2.clone(), c1.clone()],
        ));
        assert_eq!(
            diff,
            format!("Diff {} → {}", c1.as_short_hash(), c2.as_short_hash())
        );
        let diff = args(command(&repository, UserEvent::Diff, c3, &hashes));
        assert_eq!(diff, "Diff compares two commits, 3 are picked");

        // rebase and merge name the commit by its hash, without one branch at it
        git.checkout_b("other");
        let rebase = args(command(&repository, UserEvent::Rebase, c1, &[]));
        assert_eq!(rebase, format!("rebase --autostash {}", c1.as_str()));
        let merge = args(command(&repository, UserEvent::Merge, c1, &[]));
        assert!(merge.ends_with(c1.as_str()), "{merge}");
        let merge = args(command(&repository, UserEvent::Merge, c3, &[]));
        assert!(merge.contains("is checked out"), "{merge}");
        // with one, by its name, for "Merge branch 'topic'" as the message
        let git_in = |git_args: &[&str]| {
            let status = crate::git::git_command()
                .args(git_args)
                .current_dir(path)
                .status()
                .unwrap();
            assert!(status.success());
            Repository::load(path, SortCommit::Chronological, None).unwrap()
        };
        let reloaded = git_in(&["branch", "topic", c1.as_str()]);
        let merge = args(command(&reloaded, UserEvent::Merge, c1, &[]));
        assert!(merge.ends_with(" topic"), "{merge}");
        let rebase = args(command(&reloaded, UserEvent::Rebase, c1, &[]));
        assert_eq!(rebase, "rebase --autostash topic");
        // a tag of the same name would be merged instead, so the hash is
        let reloaded = git_in(&["tag", "topic", c2.as_str()]);
        let merge = args(command(&reloaded, UserEvent::Merge, c1, &[]));
        assert!(merge.ends_with(c1.as_str()), "{merge}");
        let rebase = args(command(&reloaded, UserEvent::Rebase, c1, &[]));
        assert_eq!(rebase, format!("rebase --autostash {}", c1.as_str()));

        // commands on the selected commit refuse picked ones
        let reset = args(command(
            &repository,
            UserEvent::Reset,
            c3,
            std::slice::from_ref(c2),
        ));
        assert!(reset.contains("clear the picked ones"), "{reset}");
        assert!(graph_command(&repository, UserEvent::Refresh, c3.clone(), vec![]).is_none());
    }

    #[test]
    fn test_amend_commit() {
        use crate::widget::local_changes::LocalChangesState;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let git = GitRepository::new(path);
        git.init();
        for (i, date) in ["2024-01-01", "2024-01-02", "2024-01-03"]
            .iter()
            .enumerate()
        {
            std::fs::write(path.join(format!("f{i}")), "x\n").unwrap();
            git.add(&[&format!("f{i}")]);
            git.commit(&format!("c{}", i + 1), date);
        }
        let output = |args: &[&str]| {
            let out = crate::git::git_command()
                .args(args)
                .current_dir(path)
                .output()
                .unwrap();
            String::from_utf8(out.stdout).unwrap()
        };
        let load = || Repository::load(path, SortCommit::Chronological, None).unwrap();
        let repository = load();
        let hashes: Vec<CommitHash> = repository
            .all_commits()
            .iter()
            .map(|c| c.commit_hash.clone())
            .collect();

        // the last commit is amended on the local changes page right away
        let head = command(&repository, UserEvent::AmendCommit, &hashes[0], &[]);
        assert!(matches!(head, Ok(GraphCommand::AmendHead)));

        // an older one, with nothing staged and a change kept aside: the rebase stops at it
        std::fs::write(path.join("f0"), "changed\n").unwrap();
        let Ok(GraphCommand::Dialog(dialog)) =
            command(&repository, UserEvent::AmendCommit, &hashes[1], &[])
        else {
            panic!("no dialog");
        };
        crate::git::run_task(path, &dialog.command().unwrap().unwrap()).unwrap();
        assert_eq!(output(&["log", "-1", "--format=%s"]), "c2\n");

        // the page amends it: its message and changes, with a new file and message
        let repository = load();
        let mut state = LocalChangesState::load(&repository);
        assert_eq!(state.snapshot().commit_draft_message(), "c2");
        std::fs::write(path.join("new"), "n\n").unwrap();
        git.add(&["new"]);
        state.commit().unwrap();
        let dialog = state.take_dialog().unwrap();
        crate::git::run_task(path, &dialog.command().unwrap().unwrap()).unwrap();
        let repository = load();
        let _ = LocalChangesState::load(&repository);
        assert_eq!(output(&["log", "--format=%s"]), "c3\nc2\nc1\n");
        assert_eq!(
            output(&["show", "--format=", "--name-only", "HEAD~1"]),
            "f1\nnew\n"
        );
        assert_eq!(output(&["status", "--porcelain"]), " M f0\n");
    }

    // Three commits c1..c3 on main, each adding a file f0..f2, and a way to run git.
    fn rewrite_repo() -> (tempfile::TempDir, impl Fn(&[&str]) -> String) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_path_buf();
        let git = GitRepository::new(&path);
        git.init();
        for (i, date) in ["2024-01-01", "2024-01-02", "2024-01-03"]
            .iter()
            .enumerate()
        {
            std::fs::write(path.join(format!("f{i}")), "x\n").unwrap();
            git.add(&[&format!("f{i}")]);
            git.commit(&format!("c{}", i + 1), date);
        }
        let output = move |args: &[&str]| {
            let out = crate::git::git_command()
                .args(args)
                .current_dir(&path)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
            String::from_utf8(out.stdout).unwrap()
        };
        (dir, output)
    }

    fn load(path: &std::path::Path) -> (Repository, Vec<CommitHash>) {
        let repository = Repository::load(path, SortCommit::Chronological, None).unwrap();
        let hashes = repository
            .all_commits()
            .iter()
            .map(|c| c.commit_hash.clone())
            .collect();
        (repository, hashes)
    }

    // Runs the command of the popup or the one run right away, with the text field typed.
    fn run(path: &std::path::Path, command: Result<GraphCommand, String>, typed: &str) -> GitTask {
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let task = match command {
            Ok(GraphCommand::Dialog(mut dialog)) => {
                for c in typed.chars() {
                    let key = KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
                    dialog.handle_key(None, key);
                }
                dialog.command().unwrap().unwrap()
            }
            _ => panic!("no command"),
        };
        crate::git::run_task(path, &task).unwrap();
        task
    }

    #[test]
    fn test_drop() {
        let (dir, git) = rewrite_repo();
        let path = dir.path();
        let (repository, hashes) = load(path);
        std::fs::write(path.join("f0"), "changed\n").unwrap();

        // c2 and its file go, the commits after it are rebased onto c1, the one after is selected
        let task = run(
            path,
            command(&repository, UserEvent::DropCommit, &hashes[1], &[]),
            "",
        );
        assert_eq!(task.after, AfterTask::SelectBehindHead(0));
        assert_eq!(git(&["log", "--format=%s"]), "c3\nc1\n");
        assert_eq!(git(&["ls-files"]), "f0\nf2\n");
        assert_eq!(git(&["status", "--porcelain"]), " M f0\n");
    }

    #[test]
    fn test_rewriting_pushed_commits_warns() {
        let (dir, git) = rewrite_repo();
        let path = dir.path();
        // c1 and c2 pushed, c3 not
        git(&["update-ref", "refs/remotes/origin/master", "HEAD~1"]);
        // on another remote branch only, it isn't where the branch is pushed to
        git(&["update-ref", "refs/remotes/origin/other", "HEAD"]);
        let (repository, hashes) = load(path);
        let warning = |event, hash: &CommitHash| match command(&repository, event, hash, &[]) {
            Ok(GraphCommand::Dialog(dialog)) => {
                let dialog = format!("{dialog:?}");
                assert!(!dialog.contains("origin/other"), "{dialog}");
                dialog.contains(
                    "Some(\"Already on origin/master, pushing the rewrite needs a force push.\")",
                )
            }
            _ => panic!("no popup"),
        };
        // no upstream, nothing is warned of
        assert!(!warning(UserEvent::DropCommit, &hashes[1]));
        git(&["remote", "add", "origin", "https://example.com/repo.git"]);
        git(&["branch", "--set-upstream-to=origin/master"]);
        assert!(!warning(UserEvent::DropCommit, &hashes[0]));
        assert!(warning(UserEvent::DropCommit, &hashes[1]));
        assert!(warning(UserEvent::AmendCommit, &hashes[1]));
        // c3 squashed into c2, which is pushed
        assert!(warning(UserEvent::Squash, &hashes[0]));
    }

    // Diffing the checked-out commit with itself, picked, has nothing to show.
    #[test]
    fn test_diff_of_the_checked_out_commit_with_itself_is_refused() {
        let (dir, _git) = rewrite_repo();
        let (repository, hashes) = load(dir.path());
        let head = repository.head_commit().unwrap();
        let refused = args(command(&repository, UserEvent::Diff, &hashes[1], &[head]));
        assert_eq!(
            refused,
            "That commit is checked out, there is nothing to compare"
        );
    }

    // Rebasing needs a branch checked out: a detached HEAD has none to rebase.
    #[test]
    fn test_rebase_refused_on_a_detached_head() {
        let (dir, git) = rewrite_repo();
        git(&["checkout", "-q", "--detach"]);
        let (repository, hashes) = load(dir.path());
        let refused = args(command(&repository, UserEvent::Rebase, &hashes[2], &[]));
        assert_eq!(refused, "Check out a branch to rebase it");
    }

    // Rewriting a commit with a merge commit after it is refused: the rebase replaying the commits
    // after it would flatten the merge, its other side's commits replayed in a line.
    #[test]
    fn test_rewriting_before_a_merge_commit_is_refused() {
        let (dir, git) = rewrite_repo();
        let path = dir.path();
        git(&["checkout", "-q", "-b", "side", "HEAD~1"]);
        std::fs::write(path.join("s"), "s\n").unwrap();
        git(&["add", "s"]);
        git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-q",
            "-m",
            "side",
        ]);
        git(&["checkout", "-q", "master"]);
        let merge = ["merge", "-q", "--no-ff", "-m", "merge side", "side"];
        git(&[&["-c", "user.name=t", "-c", "user.email=t@t"][..], &merge].concat());
        let (repository, _) = load(path);
        let c2 = repository
            .all_commits()
            .iter()
            .find(|c| c.subject == "c2")
            .unwrap();
        let c2 = c2.commit_hash.clone();
        for event in [
            UserEvent::DropCommit,
            UserEvent::Squash,
            UserEvent::AmendCommit,
        ] {
            let refused = args(command(&repository, event, &c2, &[]));
            assert!(
                refused.contains("merge commits after it"),
                "{event:?}: {refused}"
            );
        }
    }

    #[test]
    fn test_checkout_tag_named_like_a_branch() {
        let (dir, git) = rewrite_repo();
        let path = dir.path();
        git(&["tag", "release", "HEAD~2"]);
        git(&["branch", "release", "HEAD~1"]);
        let (repository, hashes) = load(path);
        let tag = NamedRef::Tag("release".into());
        let checkout = ref_graph_command(&repository, UserEvent::Checkout, &tag, hashes[2].clone());
        // the tag's commit, though git takes the branch for the name alone
        run(path, checkout.unwrap(), "");
        assert_eq!(git(&["rev-parse", "HEAD"]).trim(), hashes[2].as_str());
    }

    // A branch named like a file git keeps in its directory, like FETCH_HEAD, is merged and
    // rebased onto by its full name: git reads the file first, and merged what was fetched last.
    #[test]
    fn test_branch_named_like_a_file_of_git() {
        let (dir, git) = rewrite_repo();
        let path = dir.path();
        git(&["branch", "FETCH_HEAD", "HEAD~2"]);
        git(&["branch", "fetched", "HEAD~1"]);
        git(&["fetch", "-q", ".", "fetched"]);
        assert!(path.join(".git/FETCH_HEAD").exists());
        let (repository, hashes) = load(path);
        let branch = NamedRef::Branch("FETCH_HEAD".into());
        for event in [UserEvent::Merge, UserEvent::Rebase] {
            let command = ref_graph_command(&repository, event, &branch, hashes[2].clone());
            let args = args(command.unwrap());
            assert!(args.contains("refs/heads/FETCH_HEAD"), "{event:?}: {args}");
        }
        // the commit it is at, by its hash rather than the name of its one branch
        let args = args(command(&repository, UserEvent::Merge, &hashes[2], &[]));
        assert!(args.ends_with(hashes[2].as_str()), "{args}");
    }

    // A tag named like the branch checked out was refused as if it were the branch.
    #[test]
    fn test_tag_named_like_the_branch_checked_out() {
        let (dir, git) = rewrite_repo();
        let path = dir.path();
        let current = git(&["branch", "--show-current"]).trim().to_string();
        git(&["tag", &current, "HEAD~2"]);
        let (repository, hashes) = load(path);
        let tag = NamedRef::Tag(current.clone());
        for event in [UserEvent::Checkout, UserEvent::Merge, UserEvent::Rebase] {
            let command = ref_graph_command(&repository, event, &tag, hashes[2].clone());
            assert!(matches!(command, Some(Ok(_))), "{event:?}");
        }
        // the branch itself still is
        let branch = NamedRef::Branch(current);
        let command = ref_graph_command(&repository, UserEvent::Merge, &branch, hashes[0].clone());
        assert!(matches!(command, Some(Err(_))));
    }

    // Checking out a commit offers its branches, then the commit, then its tags.
    #[test]
    fn test_checkout_commit_offers_branch_commit_then_tag() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent};
        let (dir, git) = rewrite_repo();
        git(&["branch", "feat", "HEAD~2"]);
        git(&["tag", "v1", "HEAD~2"]);
        let (repository, hashes) = load(dir.path());
        let Ok(GraphCommand::Dialog(mut dialog)) =
            command(&repository, UserEvent::Checkout, &hashes[2], &[])
        else {
            panic!("no popup");
        };
        let shown = |dialog: &GitDialog| dialog.command().unwrap().unwrap().commands[0].to_string();
        let mut seen = vec![shown(&dialog)];
        for _ in 0..3 {
            dialog.handle_key(
                Some(UserEvent::NavigateRight),
                KeyEvent::from(KeyCode::Null),
            );
            seen.push(shown(&dialog));
        }
        assert_eq!(
            seen,
            [
                "checkout feat".to_string(),
                format!("checkout --detach {}", hashes[2].as_str()),
                "checkout --detach refs/tags/v1".to_string(),
                "checkout feat".to_string(),
            ]
        );
    }

    // A remote branch whose local branch only lacks its commits checks that one out, fast-forwarded,
    // from the remote branch in the sidebar or from its commit.
    #[test]
    fn test_checkout_remote_branch_fast_forwards_its_local_one() {
        let (dir, git) = rewrite_repo();
        let path = dir.path();
        git(&["branch", "feat", "HEAD~2"]);
        git(&["remote", "add", "origin", "https://example.com/repo.git"]);
        git(&["update-ref", "refs/remotes/origin/feat", "HEAD~1"]);
        git(&["branch", "-q", "--set-upstream-to=origin/feat", "feat"]);
        let (repository, hashes) = load(path);
        let remote = NamedRef::RemoteBranch("origin/feat".into());
        let from_ref =
            ref_graph_command(&repository, UserEvent::Checkout, &remote, hashes[1].clone());
        let from_commit = command(&repository, UserEvent::Checkout, &hashes[1], &[]);
        for checkout in [from_ref.unwrap(), from_commit] {
            let Ok(GraphCommand::Dialog(dialog)) = &checkout else {
                panic!("no popup");
            };
            let task = dialog.command().unwrap().unwrap();
            let shown: Vec<String> = task.commands.iter().map(ToString::to_string).collect();
            assert_eq!(
                shown,
                ["checkout feat", "merge --ff-only refs/remotes/origin/feat"]
            );
        }
        let checkout =
            ref_graph_command(&repository, UserEvent::Checkout, &remote, hashes[1].clone());
        run(path, checkout.unwrap(), "");
        assert_eq!(git(&["branch", "--show-current"]).trim(), "feat");
        assert_eq!(git(&["rev-parse", "feat"]).trim(), hashes[1].as_str());
    }

    // The remote branch of the branch checked out, ahead of it, fast-forwards it too.
    #[test]
    fn test_checkout_remote_branch_fast_forwards_the_current_one() {
        let (dir, git) = rewrite_repo();
        let path = dir.path();
        git(&["checkout", "-q", "-b", "feat", "HEAD~2"]);
        git(&["remote", "add", "origin", "https://example.com/repo.git"]);
        git(&["update-ref", "refs/remotes/origin/feat", "master~1"]);
        git(&["branch", "-q", "--set-upstream-to=origin/feat", "feat"]);
        let (repository, _) = load(path);
        let ahead = CommitHash::from(git(&["rev-parse", "master~1"]).trim());
        let remote = NamedRef::RemoteBranch("origin/feat".into());
        let from_ref = ref_graph_command(&repository, UserEvent::Checkout, &remote, ahead.clone());
        let from_commit = command(&repository, UserEvent::Checkout, &ahead, &[]);
        for checkout in [from_ref.unwrap(), from_commit] {
            let Ok(GraphCommand::Dialog(dialog)) = &checkout else {
                panic!("no popup");
            };
            let task = dialog.command().unwrap().unwrap();
            let shown: Vec<String> = task.commands.iter().map(ToString::to_string).collect();
            assert_eq!(
                shown,
                ["checkout feat", "merge --ff-only refs/remotes/origin/feat"]
            );
        }
        let checkout = ref_graph_command(&repository, UserEvent::Checkout, &remote, ahead.clone());
        run(path, checkout.unwrap(), "");
        assert_eq!(git(&["branch", "--show-current"]).trim(), "feat");
        assert_eq!(git(&["rev-parse", "feat"]).trim(), ahead.as_str());
    }

    #[test]
    fn test_checkout_remote_branch_of_a_local_one_elsewhere() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent};
        let (dir, git) = rewrite_repo();
        git(&["branch", "feat", "HEAD~2"]);
        git(&["remote", "add", "origin", "https://example.com/repo.git"]);
        git(&["update-ref", "refs/remotes/origin/feat", "HEAD~1"]);
        let (repository, hashes) = load(dir.path());
        let remote = NamedRef::RemoteBranch("origin/feat".into());
        let checkout =
            ref_graph_command(&repository, UserEvent::Checkout, &remote, hashes[1].clone());
        // the local branch first, to pull it after, then the remote branch's commit detached
        let Some(Ok(GraphCommand::Dialog(mut dialog))) = checkout else {
            panic!("no popup");
        };
        let shown = |dialog: &GitDialog| dialog.command().unwrap().unwrap().commands[0].to_string();
        assert_eq!(shown(&dialog), "checkout feat");
        dialog.handle_key(
            Some(UserEvent::NavigateRight),
            KeyEvent::from(KeyCode::Null),
        );
        assert_eq!(shown(&dialog), "checkout --detach refs/remotes/origin/feat");
        // and no other: the choices come round to the first
        dialog.handle_key(
            Some(UserEvent::NavigateRight),
            KeyEvent::from(KeyCode::Null),
        );
        assert_eq!(shown(&dialog), "checkout feat");
    }

    // A remote branch with no local one is checked out tracked, named in full: beside a tag of its
    // name git refused the short one as ambiguous.
    #[test]
    fn test_checkout_remote_branch_beside_a_tag_of_its_name() {
        let (dir, git) = rewrite_repo();
        git(&["remote", "add", "origin", "https://example.com/repo.git"]);
        git(&["update-ref", "refs/remotes/origin/feat", "HEAD~1"]);
        git(&["tag", "origin/feat", "HEAD~2"]);
        let (repository, hashes) = load(dir.path());
        let remote = NamedRef::RemoteBranch("origin/feat".into());
        let checkout =
            ref_graph_command(&repository, UserEvent::Checkout, &remote, hashes[1].clone());
        run(dir.path(), checkout.unwrap(), "");
        assert_eq!(git(&["rev-parse", "--abbrev-ref", "HEAD"]).trim(), "feat");
        assert_eq!(git(&["rev-parse", "HEAD"]).trim(), hashes[1].as_str());
        assert_eq!(
            git(&["config", "branch.feat.merge"]).trim(),
            "refs/heads/feat"
        );
    }

    #[test]
    fn test_ref_graph_command() {
        let (dir, git) = rewrite_repo();
        let path = dir.path();
        git(&["branch", "topic", "HEAD~1"]);
        git(&["tag", "v1", "HEAD~2"]);
        let (repository, hashes) = load(path);
        let branch = |name: &str, target: &CommitHash| Ref::Branch {
            name: name.into(),
            target: target.clone(),
        };
        let on = |event, selected: &Ref| {
            let named = selected.named().unwrap();
            let target = selected.target().clone();
            args(ref_graph_command(&repository, event, &named, target).unwrap())
        };

        // rebase and merge name the branch, in full when a tag has its name
        let topic = branch("topic", &hashes[1]);
        assert_eq!(on(UserEvent::Rebase, &topic), "rebase --autostash topic");
        assert!(on(UserEvent::Merge, &topic).ends_with(" topic"));
        git(&["tag", "topic", "HEAD~2"]);
        let (repository, _) = load(path);
        let on = |event, selected: &Ref| {
            let named = selected.named().unwrap();
            let target = selected.target().clone();
            args(ref_graph_command(&repository, event, &named, target).unwrap())
        };
        assert!(on(UserEvent::Merge, &topic).ends_with(" refs/heads/topic"));
        git(&["tag", "-d", "topic"]);
        let (repository, _) = load(path);
        let on = |event, selected: &Ref| {
            let named = selected.named().unwrap();
            let target = selected.target().clone();
            args(ref_graph_command(&repository, event, &named, target).unwrap())
        };
        let master = branch("master", &hashes[0]);
        assert!(on(UserEvent::Merge, &master).contains("is checked out"));
        // checkout offers the branch first, a tag detached
        assert_eq!(on(UserEvent::Checkout, &topic), "checkout topic");
        let v1 = Ref::Tag {
            name: "v1".into(),
            target: hashes[2].clone(),
        };
        assert_eq!(
            on(UserEvent::Checkout, &v1),
            "checkout --detach refs/tags/v1"
        );
        // a tag at a commit of the graph, and at a ref of the sidebar
        let tag = command(&repository, UserEvent::CreateTag, &hashes[1], &[]);
        run(path, tag, "t1");
        assert_eq!(git(&["tag", "--points-at", "topic"]), "t1\n");
        let named = topic.named().unwrap();
        let tag = ref_graph_command(&repository, UserEvent::CreateTag, &named, hashes[1].clone());
        assert_eq!(
            run(path, tag.unwrap(), "t2").commands,
            [GitCommand::Tag.args(["t2", "refs/heads/topic"])]
        );

        // one git signs needs a message
        use ratatui::crossterm::event::{KeyCode, KeyEvent};
        git(&["config", "tag.gpgSign", "true"]);
        let tag = command(&repository, UserEvent::CreateTag, &hashes[1], &[]);
        let Ok(GraphCommand::Dialog(mut tag)) = tag else {
            panic!("no popup")
        };
        let type_t = |tag: &mut GitDialog| {
            tag.handle_key(None, KeyEvent::from(KeyCode::Char('t')));
        };
        let enter = |tag: &mut GitDialog| {
            let key = KeyEvent::from(KeyCode::Enter);
            tag.handle_key(Some(UserEvent::Confirm), key)
        };
        type_t(&mut tag);
        enter(&mut tag);
        let err = tag.command().unwrap().unwrap_err();
        assert!(err.contains("tag.gpgSign"), "{err}");
        type_t(&mut tag);
        let args = &tag.command().unwrap().unwrap().commands[0].args;
        assert_eq!(args[..3], ["-a", "-m", "t"]);
        git(&["config", "tag.gpgSign", "false"]);

        // a branch from a remote one of another name tracks it only by the config
        git(&["remote", "add", "origin", "https://example.com/repo.git"]);
        git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        let repository = Repository::load(path, Default::default(), None).unwrap();
        let from = || NamedRef::RemoteBranch("origin/main".into());
        for (setting, tracks) in [(None, false), (Some("true"), true), (Some("simple"), false)] {
            if let Some(setting) = setting {
                git(&["config", "branch.autoSetupMerge", setting]);
            }
            let name = format!("from-{}", setting.unwrap_or("unset"));
            let dialog = create_branch(&repository, from());
            let dialog = Ok(GraphCommand::Dialog(Box::new(dialog)));
            run(path, dialog, &name);
            let key = format!("branch.{name}.merge");
            assert_eq!(repository.config(&key).is_some(), tracks, "{name}");
        }
        git(&["checkout", "-q", "master"]);

        // a branch at a commit of the graph, checked out
        let branch = command(&repository, UserEvent::CreateBranch, &hashes[2], &[]);
        run(path, branch, "b1");
        assert_eq!(git(&["branch", "--show-current"]), "b1\n");
        assert_eq!(git(&["rev-parse", "HEAD"]).trim(), hashes[2].as_str());
    }

    #[test]
    fn test_drop_picked() {
        let (dir, git) = rewrite_repo();
        let path = dir.path();
        let (repository, hashes) = load(path);

        // the picked c3 and c1 go, c2 is rebased onto the root and selected
        let picked = [hashes[0].clone(), hashes[2].clone()];
        let task = run(
            path,
            command(&repository, UserEvent::DropCommit, &hashes[1], &picked),
            "",
        );
        assert_eq!(task.after, AfterTask::SelectBehindHead(0));
        assert_eq!(git(&["log", "--format=%s"]), "c2\n");
        assert_eq!(git(&["ls-files"]), "f1\n");
    }

    #[test]
    fn test_fixup() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let (dir, git) = rewrite_repo();
        let path = dir.path();
        let (repository, hashes) = load(path);
        let Ok(GraphCommand::Dialog(mut dialog)) =
            command(&repository, UserEvent::Squash, &hashes[0], &[])
        else {
            panic!("no dialog");
        };
        // the messages: combined, or the parent's
        dialog.handle_key(
            Some(UserEvent::Select),
            KeyEvent::new(KeyCode::Null, KeyModifiers::NONE),
        );
        crate::git::run_task(path, &dialog.command().unwrap().unwrap()).unwrap();
        assert_eq!(git(&["log", "--format=%B"]), "c2\n\nc1\n\n");
        assert_eq!(git(&["ls-files"]), "f0\nf1\nf2\n");
    }
}
