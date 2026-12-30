# Lessons from Rebased: findings and plans

Compared spoon (da081a0) with `~/projects/rebased`, JetBrains' git client cut out of IntelliJ
(`git4idea`, `vcs-log`, `vcs-impl`, `diff-impl`), in December 2026.

**Status:** 1-10, 12, 13, 15, 16, 19, 23-27 and of 28 the kept message, the prune checkbox, the stacked
branches and the worktree marks are done. Decided: 14, 17, 18, `--signoff` and the tags containing a commit
won't be done; 20-22 are in TODO.md; 11 won't be built: git's config decides it (`commit.cleanup`, `core.commentChar`), which spoon respects.

- 6 is (a), and a double press shows the popup when the names differ.
- 9 is the warning only, not the branch checked out in another worktree.
- 10 is a warning, the page stays as it is.
- 15 checks the branch, for every command changing the one checked out: rebase, merge, squash, drop, edit,
  cherry-pick, revert, reset, pull and commit. The warning about pushed commits still looks at the upstream only.
- 16 without the change of mode applied with a hunk.
- 13 is `--force-if-includes` by default; refused by it, a second popup lists the commits, and pushes over
  exactly those once its box is checked.
- 25 leaves out staging, discarding and applying a hunk or line while on. 26 doesn't follow a folder's renames.

- 2 was done more simply than planned: git still lists the whole history in order, and only the
  commits not loaded yet are read. No joining, so the order is always git's, and it works after an
  amend or a rebase too. A reload takes 1.7 s (4.2 s without a commit-graph file) instead of 5.8 s.
- 3 without 12: which commit the blame is as of hasn't changed. The timeline shows its first commit
  at once and the rest together when walked, rather than as they come.
- 4 is a section of the FAQ, (a).
- 5: `--local-changes` still waits for the graph, now 2.5 s.

How each finding was checked:

- **[app]** reproduced in spoon itself, a release build of this commit
- **[git]** the git commands spoon runs, reproduced with git 2.98 in a throwaway repository; what
  the app then does is read from the code
- **[code]** read from the code only

Numbers are stable, to answer "do 1-5, skip 7". Sizes: S one place and its test, M a few files,
L a new part. Decisions needed are marked **Decide**.

## A. Performance on big repositories

Measured on the rebased repository: 543,000 commits, 283,000 files, 10 cores, warm cache.

| Step | Now | |
| --- | --- | --- |
| `git log` and parsing, one process | 4.7 s | 82% of the start |
| maps of commits and children | 0.2 s | |
| history of HEAD | 0.15 s | |
| graph layout (positions 0.2, edges 0.3, rest 0.1) | 0.65 s | |
| **Start to the first graph** | **5.7 s** | nothing usable before |
| **Any change of a ref** (commit, fetch, checkout) | **5.8 s** | everything again, in the background |
| Memory | 0.74 GB | 1.4-1.5 GB while reloading |
| `git status` | 0.6-0.9 s | every 10 s, in the background |
| Moving, paging, searching while loaded | under 35 ms a frame | fine, leave it |
| Blame of a file with a long history | about 6-16 s | see 3 |

So drawing isn't the problem; loading is.

### 1. Read the commits with several git processes (M, do first)

`git log` spends its time unpacking commits on one core. Instead: `git rev-list --date-order` for the
order, then split the hashes between 8 `git log --no-walk=unsorted --stdin`, each parsed on its thread.

Prototyped in a copy of spoon **[app]**; the commits are identical (same hash of all their fields):

| | Now | Prototype |
| --- | --- | --- |
| commits, with a commit-graph file | 4.75 s | 1.35 s |
| commits, without | about 4.7 s | 3.9 s |
| first graph, with | 5.7 s | 2.4 s |
| spoon's own repository (717 commits) | 15 ms | 11 ms |

- Where: `load_all_commits` in `src/git/load.rs`.
- The prototype leaves out what the real one needs: `--max-count` and `mailmap` passed on, `cancel`
  killing every process, the errors of git reported, the number of processes from
  `available_parallelism` (at most 8), one process for a few thousand commits.
- Tests: the same commits in the same order as one `git log`, with merges, stashes, a detached HEAD,
  mailmap; cancelling; a missing object reports git's error.

### 2. Load only the new commits on a reload (L, after 1)

JetBrains reads the recent commits and joins them to those it has, and reads everything again when
they don't join (`VcsLogRefresherImpl.kt:251-290`). For spoon, simpler and exact:

- every old tip still reachable from a new one (a commit, a fetch, a pull, a checkout): `git log
  <new tips> --not <old tips>` (0.07-0.14 s for a few dozen commits), joined to the commits kept
- anything else (amend, rebase, a deleted branch): a full load, as today

Expected: a reload after a commit from 5.8 s to about 1 s, the maps and the layout being made again
(reasoned, not measured). Sharing the kept commits (`Arc<Commit>`) also removes most of the second
copy in memory.

- Risk: joining must give exactly the order of a full load, or the graph jumps on the next one. With
  `--date-order` a new commit can have an older date than those kept. A test comparing both on random
  histories is required; when in doubt, load everything.
- **Decide** after 1: 2.4 s in the background may be good enough to skip this.

### 3. Show the blame before the history (M)

`file_blame_work` (`src/git/history.rs:79`) walks the whole history of the file, then blames, one
after the other: 9.5 s + 6.5 s on `ToolWindowManagerImpl.kt`, 5.8 s + 2.9 s on `GitHandler.java`.
JetBrains blames first and loads the revisions behind it (`GitAnnotationProvider.java:325`).

- Find the last commit (0.01-0.09 s), blame, show; the history is a second `Job` which `[` and `]` wait for.
- The timeline: read `git log --follow` as it comes. Its first commit is there after 0.08 s, the last
  after 5.8 s.
- Do it with 12, which changes the same lines.

### 4. Commit-graph file (S)

Git can keep an index of the history (32 MB here, 4 s to write). With it `rev-list` takes 0.5 s
instead of 3.1 s, which 1 needs for its full gain, and "which branches contain this commit" is instant.
A fresh clone has none; git's own maintenance writes one later (one appeared in the clone during this work).

- **Decide**: (a) a line in the docs, `git commit-graph write --reachable`, recommended; or (b) spoon
  runs it when it finds many commits and no file. It goes through git, but writes to the repository unasked.

### 5. Smaller

- `spoon --local-changes` waits for the whole graph as well, 5.7 s, for a page needing `git status`
  only **[code]**. Most of it goes away with 1. M otherwise.
- A slow `git status`: suggest `core.untrackedCache` and `core.fsmonitor` in the docs. Not measured.

### Not worth it

- JetBrains' first page of commits before the rest: with `--date-order` git walks everything before
  the first commit anyway (3.1 s for 1,000 commits without a commit-graph file, 0.2 s with), and the
  graph would be laid out twice. Look again if 2.4 s is still too slow.
- Their index on disk (SQLite, trigrams): disk space, time and invalidation, where search is already quick.

## B. Bugs that lose or publish work

### 6. `P P` pushes a new branch straight to `main` (S) [app]

`b` on `origin/main`, name it `feature`, commit, `P P`: "Pushed feature to origin/main". The new branch
tracks `origin/main` (`git checkout -b feature refs/remotes/origin/main`, `git_dialog.rs:1686`), the
push goes to the tracked branch (`:2339`), and a double press shows no popup. Plain `git push` refuses this.

- **Decide**: (a) don't track when the names differ (`--no-track`), as lazygit offers; or (b) keep
  tracking, and push to the same name. Recommended: (a). Either way a double press shows the popup
  when the target's name isn't the branch's.

### 7. `p p` merges an unrelated branch (S) [app]

On `topic`, never pushed, `p p` merged `origin/dev`: with no upstream and no branch of the same name,
the popup starts at the first one of the remote (`git_dialog.rs:2299`). JetBrains stops with "no
tracked branch".

- Fix: no default; the double press shows the popup, to choose one.

### 8. Checkout with "Discard" overwrites untracked files it says it keeps (S) [git]

"untracked files are kept" (`git_dialog.rs:2859`, and the docs) isn't so for a file the other branch
has: `checkout --force` replaced it. Git without `--force` refuses.

- Fix: name those files in the popup and refuse, from `ls-files --others -z` and the target's `ls-tree`.

### 9. Deleting a branch and its upstream doesn't warn that commits are lost (S) [git]

The check counts the commits on the upstream as safe (`git.rs:474`), though the checkbox deletes it.
Also, with the branch checked out in another worktree, the remote one is deleted, then the local one fails.

- Fix: leave the upstreams being deleted out of the check (`--exclude` before `--remotes`); check
  `%(worktreepath)` before starting.

### 10. "Pulled", though reapplying the local changes conflicted (M) [git]

`pull` and `rebase` with `--autostash` exit 0 when the stash doesn't reapply, leaving `UU` files and a
stash. `run_task` trusts the exit code, so squash, drop, pull and rebase all report success.

- Fix: compare `refs/stash` before and after, as `run_task` does for its own stash; if one was left,
  warn and open the local changes.

### 11. Message lines starting with `#` disappear (S-M) [git]

`#123 fix login`, or a Markdown heading, is dropped without a word:

- (a) `c` with `commit.cleanup=strip` in the config: pass `--cleanup=whitespace` (`commit.rs:323`)
- (b) continuing a rebase after a conflict, and squashing: `GIT_EDITOR=true` lets git clean the message.
  JetBrains sets `core.commentChar` to a control character (`GitImpl.java:90`); `comment_starts` must
  know it too
- (c) the message prepared after a conflict: `without_comments` drops every `#` line, not only git's
  `# Conflicts:` block (`task.rs:1054`)

### 12. Blame shows an old version of a file after a merge (S) [git]

When both sides of a merge changed the file, `git log -1 --follow` skips the merge, so the blame is of
one side: lines are missing and numbers are off. In spoon's own repository `src/graph/calc.rs` is affected.

- Fix: no `--follow` in `last_args` (`history.rs:266`), and that merge added to the history when the
  walk lacks it. With 3.

### 13. A plain force-with-lease protects little here (S) [git]

Spoon fetches on launch, which updates what the lease compares to: a teammate's commit you never saw is
overwritten. JetBrains passes the expected hash.

- Fix: add `--force-if-includes` (git 2.30), which rejected it in the test. See 19 for the better popup.

### 14. Amending loses the message typed before (S) [code]

Type a message, `A`, commit the amend: `clear_draft` drops the message kept in `message_before`
(`commit.rs:354`), though turning amend off restores it. Fix: restore it after the amend.

### 15. Squash, drop and edit don't check that HEAD is the one shown (S) [git]

Reset and amend do (`GitTask::verify`). With another branch checked out in a terminal meanwhile, they
rewrite that one. The warning about pushed commits also looks at the upstream only: a new branch
without one gets none for rewriting `origin/main`'s commits.

### 16. Git settings that break a command (S each) [git]

| Setting | What breaks | Fix |
| --- | --- | --- |
| `apply.whitespace=error` / `fix` | staging a hunk fails / changes it | `--whitespace=nowarn` |
| `branch.x.rebase=true` | the pull popup starts at merge | read it before `pull.rebase` |
| `merge.ff=false` | squash merge always fails | pass `--ff --squash` |
| `tag.gpgSign=true` | a tag without a message fails | `--no-sign` |
| `log.showRoot=false` | a file's first commit is missing, its blame fails | set it in `git_command` |
| `diff.submodule=log` | staging lines of a folder fails | `--submodule=short` |
| a language other than English | errors show their last word only | `LANGUAGE=en` in `git_command` |
| another owner of the repository | "not a git repository" | show git's error |

Also: staging or discarding one hunk applies the file's change of mode too (`diff.rs:207`).

**Test for all**: the core flows once with a config setting all of these. The tests blank the config
(`task.rs:741`), which is why none was seen. CI also runs one git version only; add the oldest supported.

## C. Ways back: what JetBrains does best

### 17. Undo a discard (M)

`d` deletes for good, even a file git never saw. JetBrains keeps what a rollback removes for days.

- Before discarding, save the files as a commit made with a temporary index (`git add`, `write-tree`,
  `commit-tree`), kept by the reflog of `refs/spoon/discarded`. 3 ms for 3 files **[git]**. Undo
  restores from it. In `run_task`, so a hard reset and a forced checkout get it too.
- **Decide**: a size limit for untracked files, and whether a ref of spoon's own is welcome
  (`git log --all` shows it).

### 18. Undo the last rewrite, and see a conflict again (S-M)

- After a squash, drop, rebase or amend: `git reset --keep <old HEAD>`, refused when HEAD moved since.
  It keeps unrelated local changes and refuses when they overlap **[git]**. One step.
- A conflict resolved the wrong way: `git checkout --merge -- <file>` brings it back **[git]**. Today only
  aborting everything does. Keeping a side also drops the other side's clean changes; say so in the panel.

## D. Features, by value

19. **Push popup with its commits** (M): "3 commits to push"; for a force, "drops a1b2c3 by Ann". On a
    rejected push, offer the pull popup.
20. **Interactive rebase** (L, in TODO): `R` opens a list of the commits, moved with `J`/`K`, each pick,
    fixup, drop, edit or reword. One writer of the whole todo list replaces the `sed` of squash and
    drop. Tried with git: reordering, rewording and dropping in one rebase, messages given by `fixup -C`,
    no editor. Covers "move commits". Needs a design of its own.
21. **Fix up an older commit with what is staged** (S once 20 exists).
22. **Update a branch without checking it out** (S): `git fetch origin main:main`.
23. **Go to the parent or child** (S): from a merge to its second parent; the functions exist.
24. **Search the body of messages** (S): loaded already, never searched.
25. **Ignore whitespace** in diffs and blame (S): `-w`; no staging of hunks while it is on.
26. **History of a folder** (M): `T` on a directory.
27. **Warnings in the commit popup** (M): conflict markers staged, huge files, detached HEAD.
28. **Smaller** (S each): a message kept over a restart, `--signoff`, prune on fetch, stacked branches
    (`--update-refs`), branches used by another worktree marked, tags containing a commit.

## E. What not to copy

- Changelists and the shelf: a second model beside the index and the stash.
- Rebasing in memory as the engine: conflicts need the real rebase anyway, so there would be two.
- Reading refs and config from files, and deciding from git's English output: against the project's rules.
- Pushing again without the lease when it is stale.
- Its own diff engine, credential store, and dialogs one after the other.

Spoon already does better: conflicts foretold before a merge or rebase, staging by line, checks that
nothing moved before destructive commands, the git command shown before it runs.

## Order

1. **Batch 1, small and serious**: 6, 7, 8, 9, 11a, 13, 14, 15, 16
2. **Batch 2, speed**: 1, 4, then 3 with 12
3. **Batch 3, safety**: 10, 11b, 11c, 17, 18
4. **Batch 4**: 22-25, then 19
5. Measure again, then decide on 2; design 20 on its own

## Not checked

- Cold-cache times, macOS, and repositories with many thousand refs.
- Real SSH or HTTPS remotes.
- The oldest git version each new option needs.
- Findings marked [git] or [code] weren't clicked through in the app; each fix starts with a failing test.
