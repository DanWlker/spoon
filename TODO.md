TODO:

1. Submodules should open a new instance, and they should be able to switch back, need to think about the ux there
   - Maybe at the bottom (aligned bottom) of the side tab is a projects section, where we can switch the active instance
     between the project, and its submodules
1. Move commits (do we really need this?)...
1. Interactive rebase on shift r: a list of the commits after the selected one, moved up and down, each marked keep,
   combine, drop, edit or reword, then all of it run at once. Needs a design of its own first. It would cover "Move
   commits" above
1. Fix an older commit with what is staged. Draft:
   - Today: `A` on the older commit stops a rebase at it, the staged fix put in the stash meanwhile, so the fix has to be
     made there. Or commit the fix, then move and squash it by hand
   - Suggestion: stage the fix, select the older commit in the commit list, press a key (`F`? lazygit's is `A`). A popup
     says "Add the staged changes to a1b2c3 add login?" and warns when the commit is already pushed
   - It runs `git commit --fixup=<commit>`, then `git rebase --autosquash` from its parent: the commit keeps its message,
     those after it are rebuilt. The unstaged changes are stashed and reapplied like the other rebases
   - Same limits as squash: the commit is on the current branch, with no merge commits after it. On a conflict the
     rebase stops on the local changes page as usual
   - Can be done before the interactive rebase, it doesn't need it
   - To decide: the key, and whether other `fixup!` commits already there are squashed too (suggested: no)
1. Update a branch without checking it out, like `main` while on `feature`. Draft:
   - Suggestion: a key on a local branch of the sidebar (`u`? lazygit's is `f`, which fetches here), shown only when it has
     an upstream. It runs `git fetch origin main:main`: fetches, then moves `main` forward. No file changes
   - Only forward: git refuses when `main` has commits of its own, and the notice says so
   - On the branch checked out it is a fast-forward pull (`git pull --ff-only`); one checked out in another worktree is
     refused by git
   - With branches picked, all of them, one fetch for each remote
   - To decide: the key
