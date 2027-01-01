# spoon

A ratatui git TUI forked from serie. Behaviour follows lazygit (source in `~/projects/lazygit`), the look follows Catppuccin and the owner's neovim setup (`~/.config/nvim`). The general rules are in `~/.claude/CLAUDE.md`; these are spoon's own.

## Shared implementations

Dialogs (`GitDialog`), search (`tree_query`, `SearchOptions`: smart case, fuzzy toggle), file trees (`file_tree`), the diff panel (`diff`, `DiffPane`), picking several items (`Picks`) and the selection bar (`mark_selected_bar`, `mark_commit_list_bar`) each have one implementation. Extend them; don't write a second: copies drift, and the review found every copy had drifted. Crates already chosen: `similar` for diffs, `crokey` for keys, `percent-encoding`, `open`, `fuzzy-matcher`.

## Pitfalls the review found

- **Text from git is untrusted.** Commit messages, file names, stash messages and command output can hold any byte. Parse git output on NUL (`-z`, `%x00`), never on a character a message can contain. Draw tabs as 4 spaces, since ratatui drops control characters. Copy and pass the original text to git.
- **Name refs to git in full** (`refs/heads/x`, `refs/tags/x`) wherever a branch and a tag could share a name. Refuse typed names and URLs starting with `-`. Add to git's environment config; don't replace it (`GIT_CONFIG_COUNT`).
- **A conflict isn't always text.** It can be a symlink, a submodule (gitlink) or a deletion on one side. Never write through a symlink in the work tree.
- **Background results arrive late.** Use a `Job`, which drops a late result because a new job replaces the old one. Otherwise check what the result was made from before using it: the repository `Arc`, the reload generation, the folds. When background work fails, go back to what the screen shows, not to a copy taken when the work started. A panic is a bug and stops the app on any thread (the hook in `main`), as the Microsoft guidelines say: don't catch one to go on.
- **Sizes reach zero and the maximum.** Use `saturating_*` on terminal sizes and on config widths. Validate config values that can crash later, like formats and ranges, with garde when the config loads.
- **Scale.** Diffs and lists reach 100k+ rows. Keep no per-row allocations, do no per-row linear search (use a set), and load on a thread. Measure in a release build.
- **Exclusive state is an enum.** Two `Option`s that can't both be set are one enum (`Beside`, `Shows`).
- **Generated files** (`config.schema.json`) have a test comparing them with the code.

## Git: commands, not its files

Git's commands are its interface, the files in `.git` its internals: use the interface, and touch the internals only to read what the interface doesn't give.

- **Ask git what it can answer**, with output meant for programs: plumbing, `--porcelain`, `-z`, a `--format`. Never its text for people, which is translated and changes between versions.
- **Never re-implement git's rules from its files**: how a name resolves, config, ignore rules, pathspecs, how refs are stored. They depend on settings, worktrees and formats (packed refs, reftable, SHA-256). A branch named `FETCH_HEAD` resolved to the file of that name, which spoon's own check missed.
- **Read a file only for state no command prints**, like the files of an operation in progress or the messages git prepared. Find it where git says (`rev-parse --git-path`), take a missing file as the usual case, and say in a comment why no command does it. Never write inside `.git`; every change goes through git.
- **No git library for this.** git2 (libgit2 1.9) refuses SHA-256 and reftable repositories, which spoon supports.
- **Cost.** A git command costs about 1.3 ms, nearly all of it starting git; checking a file about 0.005 ms (measured on Linux). So:
  - run git on events (a key, a popup, a selection), never while drawing, per row, or once per item of a loop;
  - batch: one process for many questions (`rev-parse` takes many arguments, `cat-file --batch` many objects);
  - ask once what doesn't change while the repository is loaded, like where git keeps its files, and again on reload;
  - checks every few seconds look at files, a file's size and time as a sign of change, never as the answer: git runs once one says something changed.

## UI and keybinds

- One key per action; a key does nothing, and is not shown, where it does not apply.
- Keys never act on a view other than the focused one, except page-level commands like committing.
- The selection bar, highlights, borders, titles, folder chevrons and colours look the same on every panel.
- Everything hjkl navigates, arrow keys navigate too.

## Tests and checks

- App-level flows go in `src/tests/app.rs`. CI has no git identity or `init.defaultBranch`, and its git creates `origin/HEAD` on fetch.
- Interactive checks run in tmux with `-L spoontest`. Set `GIT_EDITOR`, because the owner's `core.editor` and `VISUAL` win over `EDITOR`. Run a background race by delaying one side with a temporary probe, and remove the probe afterwards.
- A test for a bug must fail without the fix. Check that once, by reverting the fix or with a probe.
- To check drawing at every size, a temporary test can draw each view from 1×1 to 40×16 and catch the panics.
- Checks: `cargo fmt --all`, `cargo clippy --all-targets --all-features -- -D warnings`, `cargo sort-derives --check`, `cargo modfmt check .`, `cargo test`.
- Update README.md and `docs/src` when keys, options or behaviour change. Regenerate the images with `just demo` only when asked.
