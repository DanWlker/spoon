# Whole-repo review and simplification: plan

**Status:** review done, see `2027-01-01-whole-repo-review-findings.md`; all fixed but 23 and 24, which the owner rejected: both stay.
Nothing in the code has changed.

**Goal:** find the bugs, risks and needless complexity in all of spoon, let the owner choose by number, then fix
what was chosen without changing behaviour by accident.

**Rules used:** `~/.claude/CLAUDE.md` (the 11 refactoring rules and the review rules), `CLAUDE.md` (spoon's
pitfalls), `~/.claude/microsoft-rust-guidelines.txt`, and the ponytail audit (each finding needs a concrete case).
Where they disagree, `CLAUDE.md` wins.

## Starting point

Measured at 21e2608 (v0.64.0):

- About 45,000 lines of production code and 36,000 of tests.
- `cargo fmt`, `clippy -D warnings`, `sort-derives` pass; 1119 tests pass in 31 s. No `unsafe`, no `#[allow]`.
- `cargo modfmt check .` fails for two files; test coverage is 96% of lines. Both run during the review.

So the linters have nothing left to say. What is left is design, duplication, and bugs at the edges.

| Where the weight is | Production lines | Commits touching it, 3 months |
| --- | --- | --- |
| `src/app.rs` | 4,239 | 202 |
| `src/widget/git_dialog.rs` | 4,071 | 105 |
| `src/widget/local_changes.rs` | 2,565 | 180 |
| `src/widget/diff.rs` | 2,369 | 69 |
| `src/view/detail.rs` | 1,961 | 132 |
| `src/widget/commit_tabs.rs` | 1,400 | 102 |
| `src/widget/commit_list.rs` | 1,341 | 117 |

## Phase 1: design and duplication, across files

Done first, because its answers decide which code is worth reading line by line. These are **leads, not findings**:
they come from measurements and a skim, and each must be confirmed or dropped.

- **L1. A popup's rules are spread out.** `DialogKind` has 31 kinds, and `git_dialog.rs` matches on the kind in about
  12 places (`command`, `warning`, `impossible`, `loses_work`, `run`...). Adding a popup means visiting many of them.
  Question: can a kind own its rules, with fewer lines in total? If it only moves code around, drop it.
- **L2. `App` does many jobs.** About 140 methods: reloading, sidebar, mouse, dialogs, graph filter. Question: which
  have state of their own that can move with them (the reload, the sidebar)? Split by job, never by line count.
- **L3. The same event is handled in many places.** Of 99 `UserEvent`s, `Cancel` is named in 11 production files,
  `Select` in 11, `NavigateLeft` in 9. Question: is this real difference, or copies of one rule? Includes
  `is_visual`, written 17 times, and the forwarding in `views.rs`.
- **L4. Keys are declared and handled apart.** `detail.rs` has a 254-line `register_keys` and a 248-line
  `handle_event`. Question: can a key be shown and do nothing, or work and not be shown?
- **L5. Details and local changes look alike.** Both hold a tree, a query, a `DiffPane`, a stale load and a job
  (`DetailView`, `CommitChangesState`, `CommitFilesState`, `LocalChangesState`). Question: what is truly identical?
  Cursor, selection and focus stay with the callers (rule 11).
- **L6. State that may contradict itself.** `DetailView` has `stale`, `loading` and `focus_once_loaded`;
  `LocalChangesState` has `diff_stale`, `diff_due` and `files_loading`; `AppShell` has `reload`, `regraph`, `reveal`,
  `opening`. Question: which combinations are impossible, and can an enum say so?
- **L7. Bare `true`/`false` arguments.** About 30 functions, like `poll_commit_search(.., now)` and
  `scroll_to_edge(down)`. `focused: bool` on drawing functions is probably fine.
- **L8. Two text input crates,** `tui-input` and `ratatui-textarea`. Question: can one cover both uses?
- **L9. "Is this folder a repository of its own?"** is asked by looking for `.git` in both `git/local_changes.rs:83`
  and `git/diff.rs:534`. Question: one helper, or a question for git?
- **L10. Repository housekeeping.** `CLAUDE_personal_guidelines.md` is an older copy of `~/.claude/CLAUDE.md` that has
  drifted. `deny.toml` exists but no workflow runs it. CI runs `cargo modfmt`, which `CLAUDE.md` doesn't list. The
  crate is on edition 2021 (M-LATEST-EDITION).

## Phase 2: line by line, where a mistake costs most

One pass per row, in this order. "Look for" is on top of the pitfalls in `CLAUDE.md`.

| Pass | Files | Look for |
| --- | --- | --- |
| **A. Git commands** | `git.rs`, `git/*` | lost work (discard, stash, reset, rebase, a command failing halfway), parsing, names starting with `-`, a branch and tag sharing a name, SHA-256, worktrees, the 37 ignored errors (`let _ =`, `.ok()`) in the whole crate |
| **B. Popups and commands** | `git_dialog.rs`, `ref_commands.rs`, `graph_commands.rs` | the command shown differs from the one run, the repository changed since the popup opened, a missing warning |
| **C. Threads and reloads** | `app.rs`, `background.rs`, `event.rs`, `refresher.rs`, `main.rs`, `external.rs` | late results landing on newer state, lost wake-ups, children left running, the terminal not restored |
| **D. Local changes** | `widget/local_changes*`, `view/local_changes.rs`, `widget/conflict.rs` | staging the wrong line, files changed on disk meanwhile, symlinks, a lost commit message |
| **E. Diff, blame, timeline** | `diff.rs`, `diff_pane.rs`, `file_text.rs`, `blame.rs`, `timeline.rs` | no newline at the end, CRLF, very long lines, 100k+ rows, wide characters |
| **F. Lists, trees, details** | `detail.rs`, `commit_tabs.rs`, `commit_list.rs`, `ref_list.rs`, `file_tree.rs`, `tree_query.rs`, `view/common.rs` | cursor out of range after a reload or filter, per-row work, panels that look or behave differently |
| **G. Graph and images** | `graph/*`, `protocol.rs` | size zero and maximum, memory growth, images left behind, `calc.rs` on 500k commits |
| **H. The rest** | `config.rs`, `keybind.rs`, `keys.rs`, `layout.rs`, `pointer.rs`, `style.rs`, `status_bar.rs`, `help.rs`, `browse.rs`, and smaller | config values that crash later, unused options, docs and `README.md` that disagree with the code |

Each pass:

1. Read the production code of the files in full, and check README and docs before calling a behaviour wrong.
2. Reproduce each suspected bug in a throwaway repository in the scratchpad, or with a temporary test, then remove it.
3. For each duplicate, say what differs between the copies, and mark it *verified* or *reasoned*.
4. Write the findings into the report before starting the next pass, so nothing depends on memory.

Tests are read for what they fail to cover. They are not refactored or deduplicated (rule 10).

## Phase 3: the report

One file, `docs/superpowers/plans/2027-01-01-whole-repo-review-findings.md`, numbered once across all passes so
"fix 1-5, explain 6" works. Each finding has:

- a concrete scenario: this input or state leads to this wrong result;
- how it was checked: **[app]** reproduced in spoon, **[git]** the git commands reproduced, **[code]** only read;
- the smallest fix, its size (S, M, L), and roughly how many lines it adds or removes;
- **Decide** when the intended behaviour is unclear.

Grouped as: bugs and data loss; missing tests on risky code; simplifications that keep behaviour; simplifications
that **lose** behaviour, each with exactly what is lost; small things. Leads that came to nothing, parts not checked
and corrections are listed at the end.

**Stop here.** No code changes until numbers are chosen.

## Phase 4: fixes, in batches

1. **Bugs,** one at a time: a test that fails without the fix, then the fix.
2. **Deletions:** unused options, wrappers, features nobody needs. (The compiler already rejects dead functions.)
3. **Small simplifications** within one file.
4. **Large refactors** (likely L1, L2, L5), one per batch, each with its own short plan and go-ahead first.

Bugs go first so a refactor doesn't move code that is about to change. A large refactor must end with less code or
fewer states that can contradict each other; if it does neither, it is reverted.

After every batch:

- `cargo fmt --all`, `cargo clippy --all-targets --all-features -- -D warnings`, `cargo sort-derives --check`,
  `cargo test` (all of it), and `cargo modfmt check .` if installed;
- a check in tmux (`-L spoontest`) when the interface is touched; a release build timing when loading or drawing is;
- README, `docs/src` and `config.schema.json` updated when behaviour, keys or options change;
- a short summary, left uncommitted: the owner commits before the next batch starts.

## Left out

- New features, including those in `TODO.md`.
- Speeding up what was already measured as fast enough in `2026-12-29-lessons-from-rebased.md`, and reopening what
  was decided there.
- Microsoft guidelines for libraries, FFI, macros and async: spoon is one application with none of these.

## To decide

1. **Where to stop.** (a) All phases, stopping after the report: recommended. (b) Phase 1 and passes A-D only, which
   cover lost work and the largest files, then decide on the rest.
2. **Behaviour.** (a) Simplifications that lose behaviour are listed for a choice: recommended, as in the rules.
   (b) Only report those that keep it.
3. **Extra tools.** May I install `cargo-modfmt` (CI runs it) and `llvm-tools-preview` (coverage, to find risky code
   without tests)? The review works without them, with those two checks missing.
