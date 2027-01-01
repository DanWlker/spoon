# Whole-repo review: findings

Reviewed at 21e2608 (v0.64.0). What was done since is under Status.

**How each was checked:** **[run]** I saw it happen, in a test on a scratch copy of spoon or in a throwaway git
repository. **[code]** read only, not run. Sizes: S under an hour of review, M a file or two, L many files and
tests. Line counts are estimates. **Decide** means I need your answer, not only a yes.

**In short:** the code is healthy. The bugs are at the edges: outside tools, unusual git settings, and two things
happening at once. I would do 1-6 and 9 first.

## Status, 2027-01-02

Done, not committed: 1-22 and 25-29. Rejected by the owner: 23 and 24, the smooth lines and all three styles stay.

- **7:** not caused by duplicated code. A reload built a new sidebar state and copied some fields back by hand, so the
  code keeping a selection through a change of rows never ran.
- **11, corrected:** the one real use said to stay could go too, and 81 test waits were needed, not about 140.
- **21, done differently:** the page's state is reached directly and the methods only passing calls on are gone. The key
  handling stays in the view: moving it would put the commit list in the widget.
- **Found doing 11:** a diff clicked away from while it loaded took the focus back. Fixed, with a test.

## A. Bugs

1. **Copying can freeze the app, with the clipboard commands the docs recommend** (`src/external.rs:28`) **[run]**
   - `wl-copy` and `xclip` stay in the background to serve the clipboard. Spoon waits until their error output
     closes, and the background copy may keep it open. Spoon then hangs until you copy something elsewhere.
   - Checked with a stand-in command that leaves a 4 s background process: copying returned after 4.0 s. The real
     `wl-copy` and `xclip` were **not run**, as that would replace your clipboard.
   - Only with `[core.external] clipboard` set to a custom command; the default is not affected.
   - Also there: a command that fails before reading its input reports "Broken pipe", not its own error.
   - Fix: wait for the command itself, and read its error only if it failed (error output to a temporary file). S.

2. **A pull that worked can be reported as a conflict** (`src/git/task.rs:583-618`) **[run]**
   - You pull from a slow remote and stash something while it runs. The pull succeeds, yet spoon says "the local
     changes conflict with it (they are kept in the stash too)", because it only checks that the newest stash changed.
   - Fix: also check that the new stash is the one git makes, named "autostash" (the name still to be confirmed by a
     test). S.
   - Same cause **[code]**: checking out with "stash and reapply" pops the newest stash, so one you made in between
     would be popped instead. The window is short. Fix: pop the stash spoon made, found by its commit.

3. **You can't scroll a submodule's commits in the commit details** (`src/view/detail.rs:630`) **[run]**
   - A commit moves a submodule by 60 commits. The Changes tab shows the first 17 and a scrollbar. The wheel, Enter,
     j and ctrl-d do nothing, so the other 43 can't be reached there.
   - In the local changes the same list does scroll. The docs say the details show "the same list", without saying it
     is fixed.
   - Fix: let the details enter and scroll it as the local changes do. M, about +40 lines. **Decide:** this, or write
     in the docs that it doesn't scroll.

4. **Opening the web page of a branch that follows a local branch fails** (`src/browse.rs:207`) **[run]**
   - After `git branch --track feat main`, opening `feat` in the browser says "The remote . has no URL", though origin
     is on GitHub. A branch with no upstream works. Pushing already handles this case.
   - Fix: use the upstream only when its remote is one of the remotes. S, about +1 line.

5. **Long hashes are not shortened in popups of SHA-256 repositories** (`src/widget/git_dialog.rs:3735`) **[run]**
   - Commands shown in popups have the full 64 characters; the code only knows 40. Fix: accept both lengths. S.

6. **Colour codes in the "Conflict markers are left in" warning** (`src/git/staged.rs:70`) **[run]**
   - With `color.ui=always`, `git grep` colours the file names, so the warning contains text like `[35m`.
   - Fix: pass `--no-color`. One line.

7. **A reload ends a `v` selection in the refs sidebar, but not in the commit list** (`src/widget/ref_list.rs:560`)
   **[run]**
   - You press `v` on the branches and move down. Something else makes a tag, spoon reloads, and moving no longer
     extends the selection. What was picked stays. The commit list goes on selecting after the same reload.
   - Fix: keep the selection there too. S/M. **Decide:** it is not documented, and may have been on purpose.

8. **A conflict whose end marker was removed by hand shows an empty block** **[code]**
   - The file still has `<<<<<<<` but no `>>>>>>>`. Fix: show such a file as plain text. S. Needs a test first to
     confirm it.

## B. Checks and missing tests

9. **CI's `modfmt` job should be failing** (`.github/workflows/build.yml:86`) **[run]**
   - `cargo modfmt check .` exits with 3 here, for `src/event.rs` and `src/view/timeline.rs`. I did not see CI itself.
   - Fix: `cargo modfmt write .`, and add the check to the list in `CLAUDE.md`, which lacks it. S.

10. **Risky code no test runs.** Coverage is 96% of lines; these are the gaps that matter:
    - Giving the terminal to an editor or git and taking it back (`suspend`/`resume`, `src/event.rs:292-330`). If it
      breaks, the terminal is left unusable.
    - Going from a comparison to a commit and back (`park_compare`, `unpark_compare`, `src/view/detail.rs:754-795`).

    The second is a plain app test, S. The first needs a fake terminal, M; I would do only the second.

## C. Simplifications that keep the behaviour

All reasoned from the code, not yet tried.

11. **The optional sender that is only missing in tests** (`src/widget/local_changes.rs:269`). **Decide**
    - The code that loads diffs, conflicts and submodules has a second, blocking path, used when there is no sender.
      In the local changes that is only so in tests, which goes against your rule 10.
    - Gain: one path instead of two in about seven functions. Cost: about 140 test calls change. One use in
      `commit_tabs.rs` is real (a key pressed before the load is done) and stays. L.
12. **`DetailView`: `stale` and `loading` can't both be set** (`src/view/detail.rs:154`). One enum `Loaded`, `ToLoad`,
    `Loading`, with the focus to put back held by the last two. S/M.
13. **`CommitFilesState`: `gitlinks` and `gitlinks_for` are one fact** (`src/widget/commit_tabs.rs:569`). One
    `Option` for the commit shown, none meaning "not known". S.
14. **`Graph` repeats seven fields of `GraphLayout`** (`src/graph/calc.rs:13,180`). Let it hold the layout. S, -20 lines.
15. **`DetailView` keeps copies of the commit and its refs**, which the repository it holds can lend. S.
16. **The start time of the local changes is stored twice**: `local_changes_started` (`src/git.rs:313`) and inside
    the files snapshot. S, -8 lines.
17. **Four commands read all remotes, branches and upstreams to learn one setting**, `rebase.autoStash`
    (`src/graph_commands.rs:424,567,599,631`). Ask git for that setting alone. Faster too. S.
18. **Two places look for a `.git` folder by hand** (`src/git/local_changes.rs:83`, `src/git/diff.rs:534`), which your
    rules forbid. `src/git/submodule.rs` already asks git. The second would move to its background thread, as it runs
    while you move the selection. S/M.
19. **Small merges**, S together, about -40 lines:
    - finding a stash by name, written in `ref_commands.rs:288` and again in `app.rs:2355`;
    - `walk_head_history` repeats `head_commit` (`src/git.rs:442,476`);
    - `diff.rs:1542` `shown` only calls `tabs_shown`; `diff.rs:803` rewrites `background::joined`;
    - `ref_list.rs:567` works out a ref's section by hand; make it a method;
    - `ListView` has two getters for its own field, used all over `src/view/list.rs`.
20. **`CommitTab`, `CommitList` and `LocalChangesPanel` are structs made only to be drawn once.** Plain functions would
    do, and the two drawing functions of `CommitTab` would share their file tree part. S/M.
21. **`LocalChangesView` is about 20 methods that only pass calls on.** Merge it into `LocalChangesState`. Only worth
    it together with 11. M.
22. **Split `app.rs` (4,239 lines)**: the mouse (about 500 lines) and the sidebar (about 450) into their own files.
    Code moves, nothing else. M. **Decide:** it makes the file easier to read, but `git blame` gets harder to follow.

## D. Simplifications that lose behaviour: you choose

23. **Drop the smooth graph lines** (`--graph-antialias`, `--no-graph-antialias`, `graph_antialias`).
    - **Lost:** smooth lines and circles for anyone who turned them on. They are off by default.
    - **Gained:** one way of drawing the graph instead of two, about -400 lines.
24. **Drop the `angular` and `curved` graph styles**, keeping the default `rounded`.
    - **Lost:** those two looks, and the `--graph-style` option with them.
    - **Gained:** about -250 to -300 lines.

I found no spoon config in `~/.config`, so you seem to use neither. **I recommend 23, and 24 if you don't care about
the looks.**

## E. Small things

25. **Comments that are wrong, misplaced or badly wrapped:** `git/task.rs:835`; `git_dialog.rs:2125,2153,3575,3613`;
    `history.rs:65`; `app.rs:1732,3729`; `local_changes.rs:1596` (widget); `blame.rs:212`; `timeline.rs:214`;
    `commit.rs:358`; `conflict.rs:69`; `tree_query.rs:19` (says `?` filters, it is `/`); `keybind.rs:199,511`;
    `style.rs:350,401`; `layout.rs:378`; `file_tree.rs:861`; `text_area.rs` (`render`); `views.rs` (`#[default]`
    above the comment).
26. **A long notice can lose its "…"** (`src/widget/notices.rs:96`) **[code]**. It is added after a line that may
    already fill the box. Only looks.
27. **A remote branch ending in `/HEAD`** is hidden by `load.rs:845`, but `git.rs:763` hides only one named exactly
    `HEAD`. Use one rule. **[code]**
28. **`CLAUDE_personal_guidelines.md`** is an old, shorter copy of `~/.claude/CLAUDE.md`. Delete it?
29. **`deny.toml`** is run by no workflow. Run it in CI, or delete it?

## Looked at, nothing to do

- **Popup rules spread over 12 matches** (`GitDialog`): gathering them per popup moves code without removing any.
- **Keys declared and handled apart:** a key reaches a panel only when it is declared, so they can't disagree unseen.
- **Two text input libraries:** one is for single lines, one for the commit message. Both do their job.
- **Selection code in the diff and the file view looks alike**, but differs: the diff keeps the selection in one hunk,
  and a search ends it in only one of them. Likewise cursor and picks in three lists, which your rule 11 leaves apart.
- **Deleting tags without a warning** is documented: the docs promise the check only for branches and stashes.
- **Fine as they are:** parsing of git's output, passwords in URLs, timeouts, push leases, partial staging, reload
  races, restoring the terminal after a crash, config validation, graph image handling.

## Not checked

- The real `wl-copy` and `xclip` (1), and CI's own result (9).
- The app by hand in a real terminal, on macOS or on Windows. All runs were tests on Linux.
- Speed on very large repositories: nothing was measured.
- The tests themselves were not reviewed, only run: 1119 pass. Formatting, clippy and sort-derives pass.

## Corrections to the plan

- It listed `matches on DialogKind` and `keys handled apart` as likely duplication. Neither is worth changing.
- Its "not run" checks have been run: `cargo modfmt` fails (9), coverage is 96% (10).
