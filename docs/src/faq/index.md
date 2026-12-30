# FAQ

## Why doesn't the graph display?

Spoon displays the commit graph using specific terminal graphics protocols (such as Kitty and iTerm2 inline images).

**If your terminal emulator doesn't support one of these protocols, Spoon will not work — there is no fallback or workaround.**

This is a fundamental requirement, not a limitation that can be worked around.
For a list of supported terminal emulators and compatible environments, see [Compatibility](../getting-started/compatibility.md).

## Why is spoon slow to load a big repository?

The newest 1000 commits show first, and the others load while you use them. Loading reads every commit of the branches, remote branches and tags. Some git settings make big repositories faster; spoon doesn't turn them on itself, as they write to the repository.

- **A commit-graph file**, an index of the history. In a repository of 543,000 commits, spoon shows the newest in 0.9 s with one and 3.2 s without, and has them all in 2.9 s and 5.3 s; it takes 4 s and 32 MB to write:

  ```sh
  $ git commit-graph write --reachable
  $ git config fetch.writeCommitGraph true # keep it up to date on each fetch
  ```

  Git's own maintenance (`git maintenance start`) writes it too.

- **The untracked cache and git's file watcher**, when `git status` is slow because of many files, as spoon runs it every 10 seconds and after staging. With 283,000 files it went from 0.56 s to 0.08 s with these three settings. Git only uses the cache for spoon with the last one, which makes your own `git status` list every untracked file rather than their folder:

  ```sh
  $ git config core.untrackedCache true
  $ git config core.fsmonitor true # where git has a file watcher for the system
  $ git config status.showUntrackedFiles all
  ```

- **An index without a checksum**, when staging or rebasing is slow, as git writes the whole index each time. In the same repository, a rebase of 11 commits went from 4.4 s to 3 s. Git before 2.40 then reports a corrupted index in `git fsck`, and before 2.13 can't read it:

  ```sh
  $ git config index.skipHash true
  ```

To load less, `--max-count` limits how many commits are loaded.
