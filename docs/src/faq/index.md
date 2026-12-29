# FAQ

## Why doesn't the graph display?

Spoon displays the commit graph using specific terminal graphics protocols (such as Kitty and iTerm2 inline images).

**If your terminal emulator doesn't support one of these protocols, Spoon will not work — there is no fallback or workaround.**

This is a fundamental requirement, not a limitation that can be worked around.
For a list of supported terminal emulators and compatible environments, see [Compatibility](../getting-started/compatibility.md).

## Why is spoon slow to load a big repository?

Loading reads every commit of the branches, remote branches and tags. Two things git can keep make it faster; spoon doesn't turn them on itself, as they write to the repository.

- **A commit-graph file**, an index of the history. In a repository of 543,000 commits, spoon starts in 2.5 s with one and 5 s without, and it takes 4 s and 32 MB to write:

  ```sh
  $ git commit-graph write --reachable
  $ git config fetch.writeCommitGraph true # keep it up to date on each fetch
  ```

  Git's own maintenance (`git maintenance start`) writes it too.

- **The untracked cache**, when `git status` is slow because of many files, as spoon runs it every 10 seconds. With 283,000 files it went from 0.5 s to 0.2 s, and less with git's file watcher, where git has one for the system:

  ```sh
  $ git config core.untrackedCache true
  $ git config core.fsmonitor true
  ```

To load less, `--max-count` limits how many commits are loaded.
