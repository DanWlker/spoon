// Running git: the commands the app runs, as tasks in the background, and the log of every
// command run.

use std::{
    collections::VecDeque,
    ffi::OsStr,
    io::Read,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::Mutex,
    time::{Duration, Instant},
};

use jiff::ZonedDateTime;

use super::{
    encoding::{decode_message, encode_message},
    load::current_branch,
    local_changes::hides_untracked,
    CommitHash, GitFile, GitFiles, Head, Operation, PushTo, Repository,
};
use crate::background::Cancel;

impl Repository {
    // The message of the commit at HEAD, of which git leaves out the name: `log -1 --format=%B`.
    pub fn head_commit_message(&self) -> std::result::Result<String, String> {
        git_output(&self.path, &["log", "-1", "--format=%B"]).map(|s| s.trim_end().to_string())
    }

    // What running git in the work tree needs, to run it on another thread.
    pub fn work_tree(&self) -> WorkTree {
        WorkTree {
            path: self.path.clone(),
            files: self.files.clone(),
        }
    }
}

// The message new commits start from, see `Repository::commit_template`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitTemplate {
    pub message: String,
    // its comment lines, which git leaves out of the commit when they are typed over in an editor;
    // only these, not every line starting like one, which a message typed may have
    pub hints: Vec<String>,
}

// The work tree of a repository and the git directory: what running git commands changing the
// work tree or the index needs, without the commits, to run them on another thread, see
// `Repository::work_tree`. Like lazygit, they run while the app's git commands run in the
// background, git refusing what the index locked meanwhile.
#[derive(Debug, Clone)]
pub struct WorkTree {
    pub(super) path: PathBuf,
    pub(super) files: GitFiles,
}

impl WorkTree {
    // Runs a git command changing the repository.
    pub(super) fn run(
        &self,
        args: &[&str],
        stdin: Option<&str>,
    ) -> std::result::Result<(), String> {
        run_logged(
            git_command()
                .args(args.iter().map(|a| git_arg(a)))
                .current_dir(&self.path),
            args,
            // a patch from git with its bytes as they were, see `text_from_git`
            stdin.map(git_bytes).as_deref(),
            None,
        )
    }
}

impl Repository {
    // Whether a rebase stopped to edit a commit (rather than on conflicts), which is amended then.
    pub fn rebase_stopped_to_edit(&self) -> bool {
        self.files.exists(GitFile::RebaseAmend)
    }

    // The commit message git prepared for the operation in progress, without its comment lines.
    // With the files git lists as conflicted, which it comments out, under "Conflicts:".
    pub fn prepared_message(&self) -> Option<String> {
        let content = decode_message(&self.path, &self.files.read(GitFile::MergeMsg)?);
        let starts = self.comment_starts(&content);
        let message = without_comments(&content, &starts)?;
        fn comment<'l>(line: &'l str, starts: &[String]) -> Option<&'l str> {
            starts.iter().find_map(|s| line.strip_prefix(s.as_str()))
        }
        let conflicts: Vec<String> = content
            .lines()
            .skip_while(|l| comment(l, &starts).is_none_or(|c| c.trim() != "Conflicts:"))
            .skip(1)
            .map_while(|l| comment(l, &starts).map(str::trim))
            .filter(|path| !path.is_empty())
            .map(|path| format!("  {path}"))
            .collect();
        if conflicts.is_empty() {
            return Some(message);
        }
        Some(format!("{message}\n\nConflicts:\n{}", conflicts.join("\n")))
    }

    // What git starts the comment lines of `content`, a message it prepared, with:
    // core.commentString or core.commentChar, two names of one setting, the last one read winning,
    // else "#". With "auto" it takes the first of its
    // candidates no line of the message starts with, the others starting lines of the message:
    // the one starting its "Conflicts:" line, the only comment it writes in these, else none.
    fn comment_starts(&self, content: &str) -> Vec<String> {
        let pattern = r"^core\.comment(char|string)$";
        let set = git_output(&self.path, &["config", "-z", "--get-regexp", pattern]);
        let set = set.unwrap_or_default();
        let last = set.split_terminator('\0').next_back();
        let start = last.and_then(|entry| Some(entry.split_once('\n')?.1.to_string()));
        match start.filter(|start| !start.is_empty()) {
            None => vec!["#".into()],
            Some(auto) if auto == "auto" => "#;@!$%^&|:"
                .chars()
                .find(|c| content.lines().any(|l| l == format!("{c} Conflicts:")))
                .map(String::from)
                .into_iter()
                .collect(),
            Some(start) => vec![start],
        }
    }

    // The message `git merge --squash` prepared, until the squash is committed.
    pub fn squash_message(&self) -> Option<String> {
        let content = decode_message(&self.path, &self.files.read(GitFile::SquashMsg)?);
        without_comments(&content, &self.comment_starts(&content))
    }

    // `commit.template`, as last loaded.
    pub fn commit_template(&self) -> Option<&CommitTemplate> {
        self.commit_template.as_ref()
    }

    // The message new commits start from by the config, None without one or when its file can't be
    // read.
    pub(super) fn read_commit_template(&self) -> Option<CommitTemplate> {
        let get = |args: &[&str]| git_output(&self.path, &[&["config"], args].concat()).ok();
        let file = get(&["--type=path", "--get", "commit.template"])?;
        // a path in it is from the top of the work tree
        let content = std::fs::read(work_path(&self.path, file.trim_end_matches('\n'))).ok()?;
        let message = decode_message(&self.path, &content);
        let cleanup = get(&["--get", "commit.cleanup"]).unwrap_or_default();
        let hints = match cleanup.trim() {
            // git keeps the comments with these
            "whitespace" | "verbatim" | "scissors" => vec![],
            _ => {
                let starts = self.comment_starts(&message);
                let lines = message.lines().map(str::trim_end);
                lines
                    .filter(|l| starts.iter().any(|s| l.starts_with(s.as_str())))
                    .map(String::from)
                    .collect()
            }
        };
        Some(CommitTemplate { message, hints })
    }

    // The command continuing a rebase, or the remaining commits of a cherry-pick or revert of
    // several commits, after the commit concluding the stop; None when that commit concludes it.
    pub fn continue_args(&self, operation: Operation) -> Option<GitArgs> {
        // a merge, or a single cherry-pick or revert, is done once committed
        let goes_on = operation == Operation::Rebase
            || (operation != Operation::Merge && self.files.exists(GitFile::Sequencer));
        goes_on.then(|| GitCommand::Resume(operation).args(["--continue"]))
    }
}

// The git commands the app runs in the background. What each does to HEAD, to signing and to the
// remotes is told by its variant, so a new command can't be left out of those checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitCommand {
    Apply,
    Branch,
    Checkout,
    CherryPick,
    Clean,
    Commit,
    Fetch,
    Merge,
    Pull,
    Push,
    Rebase,
    Remote,
    Reset,
    Restore,
    Revert,
    Rm,
    Stash,
    Tag,
    // going on with the operation stopped, or aborting it: `rebase --continue`, `merge --abort`
    Resume(Operation),
}

impl GitCommand {
    pub fn name(self) -> &'static str {
        match self {
            GitCommand::Apply => "apply",
            GitCommand::Branch => "branch",
            GitCommand::Checkout => "checkout",
            GitCommand::CherryPick => "cherry-pick",
            GitCommand::Clean => "clean",
            GitCommand::Commit => "commit",
            GitCommand::Fetch => "fetch",
            GitCommand::Merge => "merge",
            GitCommand::Pull => "pull",
            GitCommand::Push => "push",
            GitCommand::Rebase => "rebase",
            GitCommand::Remote => "remote",
            GitCommand::Reset => "reset",
            GitCommand::Restore => "restore",
            GitCommand::Revert => "revert",
            GitCommand::Rm => "rm",
            GitCommand::Stash => "stash",
            GitCommand::Tag => "tag",
            GitCommand::Resume(operation) => operation.name(),
        }
    }

    // Whether it moves or rewrites HEAD, which git refuses or tangles up while a rebase, merge,
    // cherry-pick or revert waits to be continued or aborted; going on with it or aborting it doesn't.
    pub fn moves_head(self) -> bool {
        use GitCommand::*;
        match self {
            Checkout | Rebase | Merge | CherryPick | Revert | Reset | Pull => true,
            Apply | Branch | Clean | Commit | Fetch | Push | Remote | Restore | Rm | Stash
            | Tag | Resume(_) => false,
        }
    }

    // Whether it changes the branch checked out, whichever that is, not one it names.
    fn acts_on_head(self) -> bool {
        self == GitCommand::Commit || (self.moves_head() && self != GitCommand::Checkout)
    }

    // Whether it may make a commit or a tag, which git signs when configured to.
    pub fn may_sign(self) -> bool {
        use GitCommand::*;
        match self {
            Commit | Rebase | CherryPick | Merge | Revert | Tag | Pull | Resume(_) => true,
            Apply | Branch | Checkout | Clean | Fetch | Push | Remote | Reset | Restore | Rm
            | Stash => false,
        }
    }

    // Whether it talks to a remote, one at a time, see `run_task`.
    pub fn is_remote(self) -> bool {
        use GitCommand::*;
        match self {
            Fetch | Pull | Push => true,
            Apply | Branch | Checkout | CherryPick | Clean | Commit | Merge | Rebase | Remote
            | Reset | Restore | Revert | Rm | Stash | Tag | Resume(_) => false,
        }
    }

    // The command with its arguments.
    pub fn args<S: Into<String>>(self, args: impl IntoIterator<Item = S>) -> GitArgs {
        GitArgs {
            command: self,
            args: args.into_iter().map(Into::into).collect(),
        }
    }

    // The command with `args`, then `--` and the pathspecs of `paths`, in as many commands as
    // their command lines take, see `pathspec_parts`.
    pub fn on_paths(self, args: &[&str], paths: &[&str]) -> Vec<GitArgs> {
        let parts = pathspec_parts(paths).into_iter();
        parts
            .map(|part| {
                let mut command = self.args(args.iter().copied().chain(["--"]));
                command.args.extend(part);
                command
            })
            .collect()
    }
}

// A git command and its arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitArgs {
    pub command: GitCommand,
    pub args: Vec<String>,
}

impl GitArgs {
    // What git is run with, the command first.
    pub fn argv(&self) -> Vec<String> {
        std::iter::once(self.command.name().to_string())
            .chain(self.args.iter().cloned())
            .collect()
    }
}

// As in the popups and the command log: "commit --quiet --file=-".
impl std::fmt::Display for GitArgs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.argv().join(" "))
    }
}

pub(super) use crate::background::lock;

// The app's git commands running in the background, each until it finishes, see
// `App::finish_task`: like lazygit, one doesn't wait for another, nor the changes made meanwhile.
#[derive(Debug, Default)]
pub struct RunningTasks {
    tasks: Vec<RunningTask>,
    // given to the next one started, to tell which finished
    next_id: u64,
    // quit was asked meanwhile, the app quits once they all finish
    pub quit_after: bool,
}

impl RunningTasks {
    // Adds `task` running; returns what tells it finished, see `finish`.
    pub fn start(&mut self, task: GitTask, head_before_commit: Option<Option<CommitHash>>) -> u64 {
        self.next_id += 1;
        self.tasks.push(RunningTask {
            id: self.next_id,
            task,
            head_before_commit,
        });
        self.next_id
    }

    // The one `start` returned `id` for, no longer running.
    pub fn finish(&mut self, id: u64) -> Option<RunningTask> {
        let index = self.tasks.iter().position(|running| running.id == id)?;
        Some(self.tasks.remove(index))
    }

    pub fn iter(&self) -> impl Iterator<Item = &RunningTask> {
        self.tasks.iter()
    }

    pub fn is_empty(&self) -> bool {
        self.tasks.is_empty()
    }
}

// A git command running in the background.
#[derive(Debug)]
pub struct RunningTask {
    // see `RunningTasks::start`
    id: u64,
    pub task: GitTask,
    // HEAD before committing the message of the local changes page, which is cleared once the
    // commit is made, see `App::finish_task`: None for a task not committing, Some(None) before
    // the first commit
    pub head_before_commit: Option<Option<CommitHash>>,
}

// Git commands run in the background, like fetch, merge or checkout, and what to say about them.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct GitTask {
    // the git commands, each run when the one before succeeded
    pub commands: Vec<GitArgs>,
    // stash the local changes before the command, and reapply them after
    pub stash: bool,
    pub env: Vec<(String, String)>,
    // "Pushing main to origin/main"
    pub running: String,
    // "Pushed main to origin/main"
    pub done: String,
    // made of the picked commits, which are cleared once it is done
    pub uses_picks: bool,
    pub after: AfterTask,
    // the local branch it pushes or pulls, shown beside it in the sidebar while it runs, like lazygit
    pub branch_status: Option<BranchStatus>,
    // the branch it pushes, to say why the remote refuses it, see `PushTo::refusal`
    pub push: Option<PushTo>,
    // what the first command reads, like the message of a commit
    pub input: Option<String>,
    // said when it fails instead of git's error, which may tell little
    pub failed: Option<String>,
    // stopped once it runs longer, like a fetch from a remote that never answers
    pub timeout: Option<Duration>,
    // revisions that must still name these commits, else nothing runs: like `stash@{1}`, which a
    // stash pushed meanwhile, from outside the app, makes another
    pub verify: Vec<(String, CommitHash)>,
    // the HEAD its popup was about, for a command changing the branch checked out: another one
    // checked out meanwhile, from outside the app, would be changed instead, so nothing runs
    pub head: Option<Head>,
    // revisions it checks out by force, which would overwrite the untracked files where they have
    // one: nothing runs then
    pub forced_onto: Vec<String>,
}

// What the app shows once a git command is done.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub enum AfterTask {
    // the repository reloaded, the page as it was
    #[default]
    Reload,
    // and the commit this many before HEAD selected, as rewriting the history changes its hash
    SelectBehindHead(usize),
    // the local changes page, it left changes to commit
    LocalChanges,
    // only the working tree changed, the page stays as it is instead of being reloaded
    KeepView,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchStatus {
    pub branch: String,
    // "Pushing", and "↑" where that doesn't fit
    pub label: String,
    pub short: &'static str,
}

impl GitTask {
    // Whether it may make a commit or a tag, see `GitCommand::may_sign`.
    pub fn may_sign(&self) -> bool {
        self.commands.iter().any(|c| c.command.may_sign())
    }

    // Refused once `head` isn't checked out any more, see `GitTask::head`. The first command tells:
    // one after a checkout acts on what that checked out.
    pub fn on_head(mut self, head: Option<Head>) -> Self {
        let first = self.commands.first();
        self.head = head.filter(|_| first.is_some_and(|c| c.command.acts_on_head()));
        self
    }

    // Whether it moves or rewrites HEAD, see `GitCommand::moves_head`.
    pub fn moves_head(&self) -> bool {
        self.commands.iter().any(|c| c.command.moves_head())
    }

    // Whether it may start a rebase, merge, cherry-pick or revert that stops, or go on with one:
    // it moves HEAD, see `GitCommand::moves_head`, or continues the operation stopped.
    pub fn leads_operation(&self) -> bool {
        self.moves_head()
            || self
                .commands
                .iter()
                .any(|c| matches!(c.command, GitCommand::Resume(_)))
    }

    // Whether it talks to a remote, see `GitCommand::is_remote`.
    pub fn is_remote(&self) -> bool {
        self.commands.iter().any(|c| c.command.is_remote())
    }

    // Whether it makes a commit with a typed message, which the message box is then cleared of.
    pub fn commits(&self) -> bool {
        self.commands
            .first()
            .is_some_and(|c| c.command == GitCommand::Commit)
            && self.input.is_some()
    }

    pub fn new(command: GitCommand, args: &[&str], running: String, done: String) -> Self {
        GitTask {
            commands: vec![command.args(args.iter().copied())],
            running,
            done,
            ..Default::default()
        }
    }

    // An interactive rebase of the commits after `base` (all of them when None), its todo list
    // changed by the sed `expressions`, see `todo_action`.
    pub fn rebase_todo(base: Option<&str>, auto_stash: bool, expressions: &[String]) -> Self {
        let stash = if auto_stash {
            "--autostash"
        } else {
            "--no-autostash"
        };
        // each expression changes its line, else the rebase stops before starting, as git's
        // config could have changed the todo list
        let sed = std::iter::once("sed -i.bak -E".to_string())
            .chain(expressions.iter().map(|e| format!("-e '{e}'")))
            .collect::<Vec<_>>()
            .join(" ");
        let editor = format!(
            "todo() {{ {sed} \"$1\" && test \"$(diff \"$1.bak\" \"$1\" | grep -c '^>')\" = {} \
             || {{ echo 'spoon: a commit is missing from the todo list of the rebase' >&2; exit 1; }}; }}; todo",
            expressions.len()
        );
        // the todo list names the commits with full hashes, of SHA-1 and SHA-256 alike
        let parameters = config_parameters(
            std::env::var("GIT_CONFIG_PARAMETERS").ok(),
            "core.abbrev=no",
        );
        let env = [
            ("GIT_SEQUENCE_EDITOR", editor.as_str()),
            ("GIT_CONFIG_PARAMETERS", parameters.as_str()),
        ];
        GitTask {
            // autosquash would move and squash `fixup!` commits nobody picked
            commands: vec![GitCommand::Rebase.args([
                "-i",
                "--no-autosquash",
                stash,
                base.unwrap_or("--root"),
            ])],
            env: env
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            ..Default::default()
        }
    }
}

// `GIT_CONFIG_PARAMETERS` with `parameter` added to the `inherited` one, as `git -c` adds it:
// the user's own, of a `git -c` alias running the app, are kept.
fn config_parameters(inherited: Option<String>, parameter: &str) -> String {
    let added = format!("'{parameter}'");
    match inherited.filter(|p| !p.is_empty()) {
        Some(inherited) => format!("{inherited} {added}"),
        None => added,
    }
}

// A sed expression turning the pick of the commit (a full hash) in a rebase todo list into
// `action`, like "squash" or "drop".
pub fn todo_action(hash: &str, action: &str) -> String {
    format!("s/^(pick|p) {hash} /{action} {hash} /")
}

// Runs the command of a task, between stashing and reapplying the local changes if it says so.
pub fn run_task(path: &Path, task: &GitTask) -> std::result::Result<(), String> {
    // one remote command at a time, like lazygit's sync mutex: a pull waits for the fetch on
    // launch instead of both locking the same remote refs
    static REMOTE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _remote = task.is_remote().then(|| lock(&REMOTE));
    // all looked up by one git, as many branches can be deleted at once
    let revs: Vec<&str> = task.verify.iter().map(|(rev, _)| rev.as_str()).collect();
    let now = objects_named(path, &revs, "%(objectname)");
    for (i, (rev, commit)) in task.verify.iter().enumerate() {
        if now.get(i).map(String::as_str) != Some(commit.as_str()) {
            return Err(format!(
                "{rev} changed meanwhile, nothing was done; try again once it is reloaded"
            ));
        }
    }
    if let Some(head) = task
        .head
        .as_ref()
        .filter(|head| !is_checked_out(path, head))
    {
        let name = match head {
            Head::Branch { name, .. } | Head::Unborn { name } => name,
            Head::Detached { target } => target.as_short_hash(),
            Head::None => "HEAD",
        };
        return Err(format!(
            "{name} isn't checked out any more, nothing was done; try again once it is reloaded"
        ));
    }
    for revision in &task.forced_onto {
        if let [file, more @ ..] = &untracked_overwritten(path, revision)?[..] {
            let (files, are) = match more.len() {
                0 => (file.clone(), "is"),
                n => (format!("{file} and {n} more"), "are"),
            };
            return Err(format!(
                "{files} {are} untracked and would be overwritten, nothing was done; move or \
                 delete them first"
            ));
        }
    }
    // stashed when the stash changed: git stashes nothing for some changes it lists, like those
    // in a submodule, and popping then would take an older stash
    let stash_top = || git_output(path, &["rev-parse", "--verify", "--quiet", "refs/stash"]).ok();
    let mut stashed = None;
    if task.stash {
        let before = stash_top();
        let message = format!("spoon: {}", task.running);
        let untracked = (!hides_untracked(path)).then_some("--include-untracked");
        let args = ["push"].into_iter().chain(untracked);
        let args = GitCommand::Stash.args(args.chain(["-m", &message]));
        run_task_step(path, &args, None, task)?;
        stashed = stash_top().filter(|top| before.as_ref() != Some(top));
    }
    // by its commit, as something may be stashed on top of it meanwhile; nothing to do once it is
    // gone, popped meanwhile
    let pop = |stashed: &str| {
        let stashes = git_output(path, &["stash", "list", "--format=%H"])?;
        match stashes.lines().position(|stash| stash == stashed.trim()) {
            Some(n) => {
                let stash = format!("stash@{{{n}}}");
                run_task_step(path, &GitCommand::Stash.args(["pop", &stash]), None, task)
            }
            None => Ok(()),
        }
    };
    let before = task.leads_operation().then(stash_top);

    let run = || {
        task.commands.iter().enumerate().try_for_each(|(i, args)| {
            let input = task.input.as_deref().filter(|_| i == 0);
            // git can save a stash and fail after it, on a path matching nothing with
            // --include-untracked, which leaves the changes both there and in the work tree
            let pushes = args.command == GitCommand::Stash
                && args.args.first().is_some_and(|arg| arg == "push");
            let before = pushes.then(stash_top);
            run_task_step(path, args, input, task).map_err(|err| match before {
                Some(before) if stash_top() != before => format!(
                    "{err}; git saved stash@{{0}} all the same, its changes are in the work tree too"
                ),
                _ => err,
            })
        })
    };
    if let Err(err) = run() {
        // nothing changed, the local changes go back
        return Err(match stashed.as_deref().map(pop) {
            None | Some(Ok(())) => err,
            Some(Err(_)) => format!("{err} (the local changes are kept in the stash)"),
        });
    }
    // git succeeds all the same when what `--autostash` put aside conflicts coming back: it is in
    // the stash then, by the name git gives it, unlike something stashed meanwhile
    let is_autostash = || {
        git_output(
            path,
            &["log", "-g", "-1", "--format=%gs", "refs/stash", "--"],
        )
        .is_ok_and(|name| name.trim() == "autostash")
    };
    if before.is_some_and(|before| stash_top() != before) && is_autostash() {
        return Err(format!(
            "{}, but the local changes conflict with it (they are kept in the stash too)",
            task.done
        ));
    }
    if let Some(stashed) = stashed {
        pop(&stashed).map_err(|err| {
            format!(
                "{}, but reapplying the local changes failed (they are kept in the stash): {err}",
                task.done
            )
        })?;
    }
    Ok(())
}

// Whether `head` is still checked out: its branch, wherever that is now, or its commit when
// detached.
fn is_checked_out(path: &Path, head: &Head) -> bool {
    let branch = current_branch(path);
    match head {
        Head::Branch { name, .. } | Head::Unborn { name } => branch.as_ref() == Some(name),
        Head::Detached { target } => {
            branch.is_none()
                && git_output(path, &["rev-parse", "HEAD"])
                    .is_ok_and(|h| h.trim() == target.as_str())
        }
        Head::None => true,
    }
}

// The untracked files checking out `revision` by force overwrites, but the ignored ones, which git
// overwrites without force too: those where it has a file the index hasn't, or a folder holding
// one.
fn untracked_overwritten(path: &Path, revision: &str) -> std::result::Result<Vec<String>, String> {
    let args = [
        "diff-index",
        "--cached",
        "--no-renames",
        "--diff-filter=D",
        "--name-only",
        "-z",
        revision,
        "--",
    ];
    let added = git_output(path, &args)?;
    let found = |name: &str| std::fs::symlink_metadata(work_path(path, name)).ok();
    let mut there = std::collections::BTreeSet::new();
    let mut folders = std::collections::BTreeSet::new();
    for file in added.split('\0').filter(|file| !file.is_empty()) {
        folders.extend(file.match_indices('/').map(|(end, _)| &file[..end]));
        if found(file).is_some() {
            there.insert(file);
        }
    }
    there.extend(
        folders
            .iter()
            .filter(|name| found(name).is_some_and(|f| !f.is_dir())),
    );
    untracked_at(path, &Vec::from_iter(there))
}

// The untracked files at `paths` and in those that are folders, but the ignored ones. A folder that
// is a repository of its own is listed as one, "nested/", not by what is in it.
pub(super) fn untracked_at(
    path: &Path,
    paths: &[&str],
) -> std::result::Result<Vec<String>, String> {
    let mut untracked = vec![];
    for part in pathspec_parts(paths) {
        let mut args = vec!["ls-files", "--others", "--exclude-standard", "-z", "--"];
        args.extend(part.iter().map(String::as_str));
        let out = git_output(path, &args)?;
        untracked.extend(out.split('\0').filter(|f| !f.is_empty()).map(String::from));
    }
    Ok(untracked)
}

// The objects `revs` name now, a line each in their order as `format` says, from one
// `git cat-file --batch-check`:
// "<rev> missing" for one naming nothing, and none from one git stops at, like a stash entry
// that isn't there; none at all without `revs`.
pub(super) fn objects_named(path: &Path, revs: &[&str], format: &str) -> Vec<String> {
    use std::io::Write;
    if revs.is_empty() {
        return vec![];
    }
    let input: Vec<u8> = revs
        .iter()
        .flat_map(|rev| git_bytes(rev).into_owned().into_iter().chain(*b"\n"))
        .collect();
    let child = git_command()
        .args(["cat-file", &format!("--batch-check={format}")])
        .current_dir(path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();
    let Ok(mut child) = child else {
        return vec![];
    };
    let mut stdin = child.stdin.take().expect("stdin is piped");
    // written on another thread: git answers as it reads, and waits once the pipe of its answers
    // is full, which only reading it empties
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&input);
    });
    let out = child
        .wait_with_output()
        .map(|o| o.stdout)
        .unwrap_or_default();
    let _ = writer.join();
    text_from_git(&out).lines().map(String::from).collect()
}

// It runs while the app owns the terminal, so git must not prompt: no editor (the messages git
// prepares are used as they are), and credentials come from a helper or an agent.
fn run_task_step(
    path: &Path,
    args: &GitArgs,
    input: Option<&str>,
    task: &GitTask,
) -> std::result::Result<(), String> {
    let input = match (args.command, input) {
        (GitCommand::Commit, Some(message)) => Some(encode_message(path, message)?),
        (_, input) => input.map(|input| git_bytes(input).into_owned()),
    };
    let mut cmd = git_command();
    if args.command == GitCommand::Stash {
        // `git stash list` shows the message as it was given, so it can't be in another encoding
        cmd.args(["-c", "i18n.commitEncoding=UTF-8"]);
    }
    let args = args.argv();
    cmd.args(args.iter().map(|a| git_arg(a)))
        .current_dir(path)
        .env("GIT_EDITOR", "true")
        .env("GIT_TERMINAL_PROMPT", "0")
        .envs(task.env.iter().map(|(k, v)| (k, v)));
    if task.is_remote() {
        connect_without_prompts(&mut cmd, path);
    }
    run_logged(&mut cmd, &args, input.as_deref(), task.timeout)
}

// Has `cmd`, talking to a remote, fail where git or ssh would ask for a password.
pub(super) fn connect_without_prompts(cmd: &mut Command, path: &Path) {
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    let has_ssh_command = std::env::var_os("GIT_SSH_COMMAND").is_some()
        || std::env::var_os("GIT_SSH").is_some()
        || git_output(path, &["config", "--get", "core.sshCommand"]).is_ok();
    if !has_ssh_command {
        cmd.env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes");
    }
}

// Runs `cmd`, git with `args`, writing `input` to it, and logs it in the command log; the error
// says what went wrong in git's words when it fails.
pub(super) fn run_logged(
    cmd: &mut Command,
    args: &[impl AsRef<str>],
    input: Option<&[u8]>,
    timeout: Option<Duration>,
) -> std::result::Result<(), String> {
    let name = args.first().map_or("", |a| a.as_ref());
    let command_error = |e: std::io::Error| {
        let args: Vec<&str> = args.iter().map(AsRef::as_ref).collect();
        format!("failed to run git {}: {e}", args.join(" "))
    };
    let started = Instant::now();
    let mut child = cmd
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(command_error)?;
    if let Some(input) = input {
        use std::io::Write;
        // closed once written, so git can finish
        let mut stdin = child.stdin.take().expect("stdin is piped");
        match stdin.write_all(input) {
            // git stopped before reading it, like on a failing hook: its output says why
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => {}
            result => result.map_err(command_error)?,
        }
    }
    let output = match timeout {
        None => child.wait_with_output().map_err(command_error)?,
        Some(timeout) => {
            let deadline = Instant::now() + timeout;
            match wait_or_stop(child, move || Instant::now() >= deadline).map_err(command_error)? {
                Some(output) => output,
                None => {
                    let error = format!("git {name} timed out after {timeout:?}");
                    log_command(args, Err(&error), started);
                    return Err(error);
                }
            }
        }
    };
    // git reports progress and results of many commands on stderr
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let logged = if output.status.success() {
        Ok(text.as_str())
    } else {
        Err(text.as_str())
    };
    log_command(args, logged, started);
    if output.status.success() {
        return Ok(());
    }
    // a rejected ref or a conflict says what went wrong best, then the error lines, and the
    // hints after them how to fix it
    let lines = || text.lines().map(str::trim);
    let error = lines()
        .find(|line| line.starts_with("! ") || line.starts_with("CONFLICT"))
        .or_else(|| lines().find(|line| line.starts_with("error:") || line.starts_with("fatal:")))
        .or_else(|| lines().rfind(|line| !line.is_empty()))
        .unwrap_or_default();
    Err(format!("git {name} failed: {error}"))
}

// Reads `pipe` to its end on another thread: a command filling a pipe waits for it to be read,
// which reading only its other pipe would never do.
pub(super) fn read_pipe(
    pipe: Option<impl Read + Send + 'static>,
) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut buf = vec![];
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    })
}

// The output of `child`, None when `stop` says so before it is done: it is stopped then. Polled
// as it runs, more often at first, so a quick command is back at once; `stop` is asked meanwhile.
// It is signalled before it is waited for, never once its process ID is free for another.
fn wait_or_stop(mut child: Child, stop: impl Fn() -> bool) -> std::io::Result<Option<Output>> {
    // read meanwhile, see `read_pipe`
    let stdout = read_pipe(child.stdout.take());
    let stderr = read_pipe(child.stderr.take());
    let mut pause = Duration::from_millis(1);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if stop() {
            // SIGTERM, not `Child::kill`'s SIGKILL: git then removes its lock files and the pack
            // it was receiving, which would otherwise make the next fetch fail
            let _ = Command::new("kill").arg(child.id().to_string()).status();
            child.wait()?;
            // the readers left to end on their own: what git started may hold the pipes open a
            // while
            return Ok(None);
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(50));
    };
    let stdout = stdout.join().unwrap_or_default();
    let stderr = stderr.join().unwrap_or_default();
    Ok(Some(Output {
        status,
        stdout,
        stderr,
    }))
}

// The command stashing the changes of `paths` (all changes when empty), including untracked files.
// Its paths can't be split in parts, which would be as many stashes, nor read from the input: git
// runs `add` with them all, failing past the limit after it saved the stash; past the limit, the
// command itself doesn't start, which changes nothing, see `fits_a_command_line`.
// The files git doesn't track stay where the config hides them, see `hides_untracked`.
pub fn stash_args(paths: &[String], message: &str, hides_untracked: bool) -> GitArgs {
    let mut args = vec!["push".to_string()];
    if !hides_untracked {
        args.push("--include-untracked".into());
    }
    args.push("--quiet".into());
    if !message.is_empty() {
        args.extend(["--message".into(), message.into()]);
    }
    if !paths.is_empty() {
        let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
        args.push("--".into());
        args.extend(pathspecs(&paths));
    }
    GitCommand::Stash.args(args)
}

// A git command of the app, taking no lock it can do without, like `git status` saving the index
// it refreshed: one running in the background would make a git command running meanwhile, the
// app's or the user's, fail on the lock, a rebase stopping halfway. `git diff` takes it whatever
// this says, see `PATCH_DIFF_ARGS`; nothing that stages runs on a reload, see `resolved_conflicts`.
// In tests, the git config, ignore and attributes files of the user's home and system are left
// out, so the tests behave alike everywhere. A signature's check would come before the fields read
// from `log`, `show` and `stash list`.
pub fn git_command() -> Command {
    let mut cmd = Command::new("git");
    cmd.args(["-c", "log.showSignature=false"])
        // a file's first commit left out of its history, and submodule diffs that aren't patches
        .args(["-c", "log.showRoot=true", "-c", "diff.submodule=short"])
        // the messages and names are read as UTF-8, whatever git would print them in
        .args(["-c", "i18n.logOutputEncoding=UTF-8"])
        .env("GIT_OPTIONAL_LOCKS", "0")
        // the errors shown are found by how they start, see `run_logged`
        .env("LANGUAGE", "en");
    // the repository a git hook running the tests was given would be written in place of theirs
    #[cfg(test)]
    // the ignore and attributes files are looked for in the home whatever the config says; git's
    // merge helpers need it to exist
    cmd.env("HOME", env!("CARGO_MANIFEST_DIR"))
        .env_remove("XDG_CONFIG_HOME")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_EDITOR")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES");
    cmd
}

// The bytes of a file name that aren't UTF-8 are kept in its text as private-use characters, one
// for each, from U+F780 for the byte 0x80 to U+F7FF for 0xFF: so the name goes back to git and to
// the file system as it was, see `git_arg`; shown as U+FFFD, see `tabs_shown`.
const BYTE_CHARS: u32 = 0xF700;

// A file name, or any text, git gave as bytes; see `BYTE_CHARS`.
// A character among those standing for bytes, though UTF-8, is kept as its bytes too, so it goes
// back as it came; drawn as U+FFFD like them.
pub fn text_from_git(bytes: &[u8]) -> String {
    let byte = |b: &u8| char::from_u32(BYTE_CHARS + u32::from(*b));
    let mut text = String::with_capacity(bytes.len());
    for chunk in bytes.utf8_chunks() {
        // such a character starts with 0xEF; most text has none
        if !chunk.valid().as_bytes().contains(&0xEF) {
            text.push_str(chunk.valid());
            text.extend(chunk.invalid().iter().filter_map(byte));
            continue;
        }
        for c in chunk.valid().chars() {
            match is_kept_byte(c) {
                true => text.extend(
                    c.encode_utf8(&mut [0; 4])
                        .as_bytes()
                        .iter()
                        .filter_map(byte),
                ),
                false => text.push(c),
            }
        }
        text.extend(chunk.invalid().iter().filter_map(byte));
    }
    text
}

// Whether a file of `bytes` is binary, as git tells it: by a NUL in its first 8000 bytes.
pub fn is_binary(bytes: &[u8]) -> bool {
    bytes.iter().take(8000).any(|&b| b == 0)
}

// Whether `c` is a byte `text_from_git` kept as a character.
pub fn is_kept_byte(c: char) -> bool {
    (BYTE_CHARS + 0x80..=BYTE_CHARS + 0xFF).contains(&u32::from(c))
}

// The bytes of `text`, with those `text_from_git` kept as characters back.
pub fn git_bytes(text: &str) -> std::borrow::Cow<'_, [u8]> {
    let kept = is_kept_byte;
    if !text.chars().any(kept) {
        return text.as_bytes().into();
    }
    let mut bytes = Vec::with_capacity(text.len());
    for c in text.chars() {
        match kept(c) {
            true => bytes.push((u32::from(c) - BYTE_CHARS) as u8),
            false => bytes.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
        }
    }
    bytes.into()
}

// An argument of git, a file name as it is on disk, see `git_bytes`.
pub fn git_arg(text: &str) -> std::ffi::OsString {
    use std::os::unix::ffi::OsStringExt;
    std::ffi::OsString::from_vec(git_bytes(text).into_owned())
}

// The file at `path` of the working tree at `root`, see `git_bytes`.
pub fn work_path(root: &Path, path: &str) -> std::path::PathBuf {
    root.join(git_arg(path))
}

// The entries of the index as `git ls-files --stage -z` (or `-u`) lists them, "<mode> <object>
// <stage>\t<path>", as (path, stage, mode, object).
pub(super) fn index_entries(out: &str) -> impl Iterator<Item = (&str, u8, &str, &str)> {
    out.split('\0').filter_map(|entry| {
        let (meta, path) = entry.split_once('\t')?;
        let mut fields = meta.split(' ');
        let (mode, object) = (fields.next()?, fields.next()?);
        let stage = fields.next()?.parse().ok()?;
        Some((path, stage, mode, object))
    })
}

// The entries of a tree as `git ls-tree -z` lists them, "<mode> <type> <object>\t<path>", as
// (path, mode, object).
pub(super) fn tree_entries(out: &str) -> impl Iterator<Item = (&str, &str, &str)> {
    out.split('\0').filter_map(|entry| {
        let (meta, path) = entry.split_once('\t')?;
        let mut fields = meta.split(' ');
        let (mode, _kind, object) = (fields.next()?, fields.next()?, fields.next()?);
        Some((path, mode, object))
    })
}

// The value git gives `attribute` for each of `paths`, as (path, value), like "unspecified" for
// one without it; in parts, many paths being more than a command line takes.
pub(super) fn check_attr(
    repository: &Path,
    attribute: &str,
    paths: &[&str],
) -> Vec<(String, String)> {
    let paths = paths.iter().map(|p| p.to_string()).collect();
    let mut values = Vec::new();
    for part in command_line_parts(paths) {
        let mut args = vec!["check-attr", "-z", attribute, "--"];
        args.extend(part.iter().map(String::as_str));
        let out = git_output(repository, &args).unwrap_or_default();
        // path, attribute, value, each ended by a NUL
        let fields: Vec<&str> = out.split('\0').collect();
        let entries = fields.as_chunks::<3>().0.iter();
        values.extend(entries.map(|[path, _, value]| (path.to_string(), value.to_string())));
    }
    values
}

// The mode of a gitlink, a submodule's commit, in the index and in trees.
pub(super) const GITLINK: &str = "160000";

// The bytes of the paths one command line takes here, well under the limit, see `pathspec_parts`.
const PART_BYTES: usize = 256 * 1024;

// Whether the pathspecs of `paths` fit one command line, see `pathspec_parts`.
pub fn fits_a_command_line(paths: &[&str]) -> bool {
    pathspec_parts(paths).len() <= 1
}

// The pathspecs of `paths` in parts, each short enough for one command line: the OS refuses a
// command whose arguments go past its limit (2 MiB on Linux, 1 MiB on macOS, the environment
// counted in), and git can't read the paths of every command from its input, like `clean`'s.
pub fn pathspec_parts(paths: &[&str]) -> Vec<Vec<String>> {
    command_line_parts(pathspecs(paths))
}

// `args` in parts, each short enough for one command line, see `pathspec_parts`: plain paths, for
// the commands not taking pathspecs, like `check-attr`.
pub fn command_line_parts(args: Vec<String>) -> Vec<Vec<String>> {
    let mut parts: Vec<Vec<String>> = vec![];
    let mut bytes = PART_BYTES;
    for spec in args {
        // with the NUL ending it
        let len = spec.len() + 1;
        if bytes + len > PART_BYTES {
            parts.push(vec![]);
            bytes = 0;
        }
        bytes += len;
        parts.last_mut().expect("a part was pushed").push(spec);
    }
    parts
}

// Paths of files or directories for git, taken as they are, not as patterns: a file named
// `*.log` is only that file. The root of the repository stays ":/".
pub fn pathspecs(paths: &[&str]) -> Vec<String> {
    paths
        .iter()
        .map(|path| match *path {
            ":/" => path.to_string(),
            path => format!(":(literal){path}"),
        })
        .collect()
}

// The output of git whatever its exit status, with the status: some commands tell with it, like
// `merge-tree` a conflict or `diff --no-index` files that differ. None when git didn't run.
pub(super) fn git_output_with_status(
    path: &Path,
    args: &[impl AsRef<OsStr>],
) -> Option<(Option<i32>, String)> {
    let output = git_command()
        .args(args.iter().map(|a| git_arg(&a.as_ref().to_string_lossy())))
        .current_dir(path)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    Some((output.status.code(), text_from_git(&output.stdout)))
}

// What git reading the repository at `path` gave, stopped and None once `cancel` says the job it
// runs for was dropped (or when it can't start): a diff of many files takes a while. See
// `Job::read`.
pub(super) fn git_run_until(
    path: &Path,
    args: &[impl AsRef<OsStr>],
    cancel: &Cancel,
) -> Option<Output> {
    // not started for a job dropped already, which a quick command would finish before asked
    if cancel.is_cancelled() {
        return None;
    }
    let child = git_command()
        .args(args.iter().map(|a| git_arg(&a.as_ref().to_string_lossy())))
        .current_dir(path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let cancel = cancel.clone();
    wait_or_stop(child, move || cancel.is_cancelled()).ok()?
}

// `git_output_bytes` stopping once `cancel` says so, see `git_run_until`.
pub(super) fn git_output_bytes_until(
    path: &Path,
    args: &[&str],
    cancel: &Cancel,
) -> std::result::Result<Vec<u8>, String> {
    let output = git_run_until(path, args, cancel)
        .ok_or_else(|| format!("git {} stopped or failed to run", args[0]))?;
    output_result(args, output)
}

pub(super) fn git_output(path: &Path, args: &[&str]) -> std::result::Result<String, String> {
    // a file name or a diff's line can be any bytes, see `text_from_git`
    git_output_bytes(path, args).map(|out| text_from_git(&out))
}

pub(super) fn git_output_bytes(path: &Path, args: &[&str]) -> std::result::Result<Vec<u8>, String> {
    let output = git_command()
        .args(args.iter().map(|a| git_arg(a)))
        .current_dir(path)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("failed to run git {}: {e}", args.join(" ")))?;
    output_result(args, output)
}

// The output of git run with `args`, its error when it failed.
pub(super) fn output_result(args: &[&str], output: Output) -> std::result::Result<Vec<u8>, String> {
    if output.status.success() {
        Ok(output.stdout)
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(format!("git {} failed: {}", args[0], stderr.trim()))
    }
}

// A git command the app ran that changes the repository, for the command log. Reads, like
// those of the refresh every few seconds, are left out.
#[derive(Debug, Clone)]
pub struct LoggedCommand {
    pub at: ZonedDateTime,
    // "git push origin main", with passwords in URLs hidden
    pub command: String,
    pub ok: bool,
    // stdout then stderr, its last lines
    pub output: String,
    pub duration: Duration,
}

// shortcut: kept in memory, the last ones only; written to a file if they're needed after quitting
const COMMAND_LOG_SIZE: usize = 500;

const COMMAND_LOG_OUTPUT_LINES: usize = 200;

static COMMAND_LOG: Mutex<VecDeque<LoggedCommand>> = Mutex::new(VecDeque::new());

// `output` is what git printed, Err when the command failed.
fn log_command(args: &[impl AsRef<str>], output: Result<&str, &str>, started: Instant) {
    let ok = output.is_ok();
    let output = output.unwrap_or_else(|failed| failed);
    let args: Vec<String> = args.iter().map(|a| hide_password(a.as_ref())).collect();
    let lines: Vec<&str> = output.lines().collect();
    let output = lines[lines.len().saturating_sub(COMMAND_LOG_OUTPUT_LINES)..].join("\n");
    let entry = LoggedCommand {
        at: ZonedDateTime::now(),
        command: format!("git {}", args.join(" ")),
        ok,
        output,
        duration: started.elapsed(),
    };
    // a command run while another thread panicked holding it still gets logged
    let mut log = lock(&COMMAND_LOG);
    log.push_front(entry);
    log.truncate(COMMAND_LOG_SIZE);
}

// The commands logged, the newest first.
pub fn command_log() -> Vec<LoggedCommand> {
    let log = lock(&COMMAND_LOG);
    log.iter().cloned().collect()
}

// "https://user:token@host/r.git" -> "https://***@host/r.git"
fn hide_password(arg: &str) -> String {
    let Some(scheme_end) = arg.find("://").map(|i| i + 3) else {
        return arg.to_string();
    };
    let host_end = arg[scheme_end..]
        .find('/')
        .map_or(arg.len(), |i| scheme_end + i);
    match arg[scheme_end..host_end].rfind('@') {
        Some(at) => format!("{}***{}", &arg[..scheme_end], &arg[scheme_end + at..]),
        None => arg.to_string(),
    }
}

// A message git prepared, without its comment lines, those starting with one of `starts`; None
// when nothing is left. See `Repository::comment_starts`.
fn without_comments(content: &str, starts: &[String]) -> Option<String> {
    let message: Vec<&str> = content
        .lines()
        .filter(|l| !starts.iter().any(|s| l.starts_with(s.as_str())))
        .collect();
    Some(message.join("\n").trim().to_string()).filter(|m| !m.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    // The revisions a task checks are looked up all at once, each answer matched to its revision
    // by its order: one missing, in the middle, or a stash entry ending git early, fails the task.
    #[test]
    fn test_verified_revisions_all_at_once() {
        use crate::test_support::git::{git, GitRepository};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let repo = GitRepository::new(path);
        repo.init();
        repo.commit("one", "2024-01-01");
        git(path, &["branch", "x"]);
        let head = CommitHash::from(git(path, &["rev-parse", "HEAD"]).trim());
        let task = |revs: &[&str]| GitTask {
            commands: vec![GitCommand::Branch.args(["--list"])],
            verify: revs
                .iter()
                .map(|rev| (rev.to_string(), head.clone()))
                .collect(),
            ..Default::default()
        };
        assert!(run_task(path, &task(&["HEAD", "refs/heads/x"])).is_ok());
        let err = run_task(path, &task(&["HEAD", "refs/heads/gone", "refs/heads/x"])).unwrap_err();
        assert!(err.starts_with("refs/heads/gone changed"), "{err}");
        let err = run_task(path, &task(&["HEAD", "stash@{3}", "refs/heads/x"])).unwrap_err();
        assert!(err.starts_with("stash@{3} changed"), "{err}");
    }
    use crate::git::refs_snapshot;
    use crate::git::SortCommit;

    // With core.commentChar=auto, git comments with the first of its candidates no line of the
    // message starts with: the lines starting with the others are the message's, kept. Every
    // candidate was taken for a comment, `$ cargo test` dropped.
    #[test]
    fn test_prepared_message_with_the_comment_char_auto() {
        use crate::test_support::git::{git, GitRepository};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let repo = GitRepository::new(path);
        repo.init();
        repo.commit("first", "2024-01-01");
        git(path, &["config", "core.commentChar", "auto"]);
        let message = "Subject\n\n# heading\n$ cargo test\n\n; Conflicts:\n;\ta.txt\n";
        std::fs::write(path.join(".git/MERGE_MSG"), message).unwrap();
        let repository = Repository::load(path, SortCommit::Chronological, None).unwrap();
        assert_eq!(
            repository.prepared_message().as_deref(),
            Some("Subject\n\n# heading\n$ cargo test\n\nConflicts:\n  a.txt")
        );
    }

    // A name that isn't UTF-8 goes back to git as it came, drawn with U+FFFD for its bytes.
    #[test]
    fn test_text_from_git_round_trip() {
        for bytes in [
            &b"caf\xe9.txt"[..],
            b"plain",
            b"\xff\xfe",
            "é漢字".as_bytes(),
            // a character among those standing for bytes, like a Nerd Font icon, which came back
            // as one byte
            "icon \u{F7A9}.txt".as_bytes(),
        ] {
            let text = text_from_git(bytes);
            assert_eq!(&git_bytes(&text)[..], bytes);
        }
        let shown = crate::widget::style::tabs_shown(&text_from_git(b"caf\xe9\t.txt")).into_owned();
        assert_eq!(shown, "caf\u{FFFD}    .txt");
    }

    // A git hook gives git the repository it runs for: the tests, run from one, used to write
    // there instead of in their own repositories.
    #[test]
    fn test_git_commands_of_the_tests_leave_out_the_repository_of_the_environment() {
        let cmd = git_command();
        let removed: Vec<_> = cmd.get_envs().filter(|(_, v)| v.is_none()).collect();
        for name in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"] {
            assert!(removed.iter().any(|(k, _)| *k == name), "{name}");
        }
    }

    #[test]
    fn test_rebase_todo() {
        use crate::test_support::git::git;
        // SHA-256 hashes are longer than the 40 characters of SHA-1
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        git(
            path,
            &["init", "-q", "-b", "master", "--object-format=sha256"],
        );
        for (key, value) in [
            ("user.name", "T"),
            ("user.email", "t@e"),
            ("commit.gpgsign", "false"),
            ("rebase.autoSquash", "true"),
        ] {
            git(path, &["config", key, value]);
        }
        for subject in ["c1", "c2", "fixup! c1", "c3"] {
            git(path, &["commit", "-q", "--allow-empty", "-m", subject]);
        }
        let log = || git(path, &["log", "--format=%s"]);
        let hash = |rev: &str| git(path, &["rev-parse", rev]).trim().to_string();
        let base = hash("HEAD~3");

        // dropping the fixup drops it, nothing is squashed though autoSquash is set
        let todo = [todo_action(&hash("HEAD~1"), "drop")];
        run_task(path, &GitTask::rebase_todo(Some(&base), false, &todo)).unwrap();
        assert_eq!(log(), "c3\nc2\nc1\n");

        // a commit not in the todo list stops the rebase before it changes anything
        let todo = [todo_action(&"0".repeat(64), "drop")];
        let err = run_task(path, &GitTask::rebase_todo(Some(&base), false, &todo)).unwrap_err();
        assert!(err.contains("missing from the todo list"), "{err}");
        assert_eq!(log(), "c3\nc2\nc1\n");
        assert!(!path.join(".git/rebase-merge").exists());
    }

    // f.txt changed on main and on other, checked out on main.
    #[cfg(test)]
    fn two_branches(path: &Path) -> impl Fn(&[&str]) -> String + '_ {
        let git = move |args: &[&str]| crate::test_support::git::git(path, args);
        git(&["init", "-q", "-b", "main"]);
        for (key, value) in [
            ("user.name", "T"),
            ("user.email", "t@e"),
            ("commit.gpgsign", "false"),
        ] {
            git(&["config", key, value]);
        }
        let commit = |content: &str| {
            std::fs::write(path.join("f.txt"), content).unwrap();
            git(&["add", "f.txt"]);
            git(&["commit", "-q", "-m", content]);
        };
        commit("base");
        git(&["checkout", "-q", "-b", "other"]);
        commit("other");
        git(&["checkout", "-q", "main"]);
        commit("main");
        git
    }

    // A popup about main, confirmed once other is checked out from outside the app, changed other.
    #[test]
    fn test_nothing_runs_on_another_branch_checked_out_meanwhile() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let git = two_branches(path);
        let head = |rev: &str| CommitHash::from(git(&["rev-parse", rev]).trim());
        let main = Head::Branch {
            name: "main".into(),
            target: head("main"),
        };
        let on = |command: GitCommand, args: &[&str], head: &Head| {
            GitTask::new(command, args, String::new(), String::new()).on_head(Some(head.clone()))
        };
        use GitCommand::*;
        let other = head("other");
        git(&["checkout", "-q", "other"]);
        let base = head("main~1");
        let refused = "main isn't checked out any more, nothing was done; try again once it is \
                       reloaded";
        for (command, args) in [
            (Rebase, &["main"][..]),
            (Merge, &["main"]),
            (CherryPick, &["main"]),
            (Revert, &["HEAD"]),
            (Reset, &["--hard", base.as_str()]),
            (Pull, &[".", "main"]),
            (Commit, &["--allow-empty", "-m", "x"]),
        ] {
            let err = run_task(path, &on(command, args, &main)).unwrap_err();
            assert_eq!(err, refused, "{command:?}");
            assert_eq!(head("HEAD"), other, "{command:?}");
        }
        // a detached HEAD is the commit
        let detached = Head::Detached {
            target: other.clone(),
        };
        let commit = |head: &Head| run_task(path, &on(Commit, &["--allow-empty", "-m", "x"], head));
        assert!(commit(&detached).is_err());
        git(&["checkout", "-q", "--detach", "other"]);
        assert!(commit(&main).is_err());
        assert_eq!(commit(&detached), Ok(()));
        assert!(commit(&detached).is_err());
        // a commit made on the branch meanwhile doesn't make it another one
        git(&["checkout", "-q", "main"]);
        assert_eq!((commit(&main), commit(&main)), (Ok(()), Ok(())));
        // naming its branch, a checkout goes there from any
        git(&["checkout", "-q", "other"]);
        assert_eq!(run_task(path, &on(Checkout, &["main"], &main)), Ok(()));
    }

    // Git overwrites the untracked files with `checkout --force`, which the popup says are kept.
    #[test]
    fn test_forced_checkout_keeps_the_untracked_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let git = two_branches(path);
        git(&["checkout", "-q", "other"]);
        std::fs::create_dir(path.join("dir")).unwrap();
        for file in ["notes.txt", "dir/a", "b", "log"] {
            std::fs::write(path.join(file), "theirs").unwrap();
        }
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "files"]);
        git(&["checkout", "-q", "main"]);
        std::fs::write(path.join("f.txt"), "changed").unwrap();
        std::fs::write(path.join(".git/info/exclude"), "log\n").unwrap();
        let task = GitTask {
            forced_onto: vec!["refs/heads/other".into()],
            ..GitTask::new(
                GitCommand::Checkout,
                &["--force", "other"],
                String::new(),
                String::new(),
            )
        };
        let refused = |files: &str| {
            assert_eq!(
                run_task(path, &task),
                Err(format!(
                    "{files} untracked and would be overwritten, nothing was done; move or \
                     delete them first"
                ))
            );
            assert_eq!(git(&["branch", "--show-current"]), "main\n");
            assert_eq!(
                std::fs::read_to_string(path.join("f.txt")).unwrap(),
                "changed"
            );
        };
        std::fs::write(path.join("notes.txt"), "mine").unwrap();
        refused("notes.txt is");
        // a file where it has a folder, and a folder where it has a file
        std::fs::write(path.join("dir"), "mine").unwrap();
        std::fs::create_dir(path.join("b")).unwrap();
        std::fs::write(path.join("b/mine"), "mine").unwrap();
        refused("b/mine and 2 more are");
        std::fs::remove_file(path.join("notes.txt")).unwrap();
        std::fs::remove_file(path.join("dir")).unwrap();
        std::fs::remove_dir_all(path.join("b")).unwrap();
        // the untracked files it hasn't are kept, the ignored ones are git's to overwrite
        std::fs::write(path.join("mine.txt"), "mine").unwrap();
        std::fs::write(path.join("log"), "mine").unwrap();
        run_task(path, &task).unwrap();
        assert_eq!(git(&["branch", "--show-current"]), "other\n");
        assert_eq!(
            std::fs::read_to_string(path.join("mine.txt")).unwrap(),
            "mine"
        );
    }

    // The local changes conflicting as `--autostash` brings them back: git succeeds, so the app
    // said it was done and nothing more.
    #[test]
    fn test_autostash_conflicting_is_said() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let git = two_branches(path);
        git(&["reset", "-q", "--hard", "HEAD~1"]);
        let task = GitTask::new(
            GitCommand::Rebase,
            &["--autostash", "other"],
            String::new(),
            "Rebased main onto other".into(),
        );
        std::fs::write(path.join("f.txt"), "mine").unwrap();
        assert_eq!(
            run_task(path, &task).unwrap_err(),
            "Rebased main onto other, but the local changes conflict with it (they are kept in \
             the stash too)"
        );
        assert_eq!(git(&["status", "--porcelain"]), "UU f.txt\n");
        // coming back without a conflict, a stash of before says nothing
        git(&["reset", "-q", "--hard", "main~1"]);
        std::fs::write(path.join("new.txt"), "mine").unwrap();
        git(&["add", "new.txt"]);
        assert_eq!(run_task(path, &task), Ok(()));
        assert_eq!(git(&["stash", "list"]).lines().count(), 1);
    }

    // Something stashed while the command ran, here by a hook as from another terminal: it was
    // taken for what `--autostash` put aside, and for what spoon stashed itself.
    #[test]
    fn test_stash_pushed_meanwhile_is_left_alone() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let git = two_branches(path);
        git(&["reset", "-q", "--hard", "HEAD~1"]);
        for hook in ["pre-rebase", "post-checkout"] {
            let file = path.join(".git/hooks").join(hook);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            let script = format!("#!/bin/sh\necho x > {hook}; git stash push -q -u -m {hook}\n");
            std::fs::write(&file, script).unwrap();
            std::fs::set_permissions(&file, PermissionsExt::from_mode(0o755)).unwrap();
        }
        git(&["config", "core.hooksPath", ".git/hooks"]);
        let stashes = || git(&["stash", "list", "--format=%s"]);

        std::fs::write(path.join("mine"), "mine").unwrap();
        let checkout = GitTask {
            stash: true,
            ..GitTask::new(
                GitCommand::Checkout,
                &["-q", "-b", "topic"],
                "Checking out".into(),
                "Checked out".into(),
            )
        };
        assert_eq!(run_task(path, &checkout), Ok(()));
        assert_eq!(stashes(), "On topic: post-checkout\n");
        assert_eq!(std::fs::read_to_string(path.join("mine")).unwrap(), "mine");
        std::fs::remove_file(path.join("mine")).unwrap();

        std::fs::remove_file(path.join(".git/hooks/post-checkout")).unwrap();
        let args = ["--autostash", "other"];
        let rebase = GitTask::new(GitCommand::Rebase, &args, String::new(), "Rebased".into());
        assert_eq!(run_task(path, &rebase), Ok(()));
        assert_eq!(stashes(), "On topic: pre-rebase\nOn topic: post-checkout\n");
    }

    // The commands state what they need, which a setting of the user's can't change.
    #[test]
    fn test_commands_whatever_the_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let git = two_branches(path);
        for (key, value) in [
            ("apply.whitespace", "error"),
            ("diff.submodule", "log"),
            ("pull.rebase", "false"),
            ("branch.main.rebase", "true"),
        ] {
            git(&["config", key, value]);
        }
        let load = || Repository::load(path, Default::default(), None).unwrap();
        assert!(load().remote_info().pull_type.rebases());
        // a hunk adding trailing spaces is staged with them
        std::fs::write(path.join("f.txt"), "main  \n").unwrap();
        let patch = git_output(path, &["diff"]).unwrap();
        let tree = load().work_tree();
        let forward = crate::git::PatchDirection::Forward;
        assert_eq!(tree.apply_patch(&patch, forward), Ok(()));
        assert_eq!(git(&["show", ":f.txt"]), "main  \n");
        // a submodule's change is a patch, not a log
        git(&["reset", "-q", "--hard"]);
        let gitlink = format!("160000,{},sub", git(&["rev-parse", "HEAD"]).trim());
        git(&["update-index", "--add", "--cacheinfo", &gitlink]);
        let diff = git_output(path, &["diff", "--cached"]).unwrap();
        assert!(diff.contains("+Subproject commit"), "{diff}");
    }

    #[test]
    fn test_task_input() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let git = crate::test_support::git::GitRepository::new(path);
        git.init();
        git.commit("init", "2024-01-01");
        // the first command reads it, like the message of a commit
        let task = GitTask {
            input: Some("from stdin".into()),
            ..GitTask::new(
                GitCommand::Commit,
                &["--allow-empty", "--no-verify", "-F", "-"],
                String::new(),
                String::new(),
            )
        };
        run_task(path, &task).unwrap();
        let message = git_output(path, &["log", "-1", "--format=%s"]).unwrap();
        assert_eq!(message.trim(), "from stdin");
    }

    #[test]
    fn test_task_moves_head() {
        use GitCommand::*;
        let task =
            |command, args: &[&str]| GitTask::new(command, args, String::new(), String::new());
        assert!(task(Checkout, &["-b", "topic", "HEAD"]).moves_head());
        assert!(task(Pull, &["origin", "main"]).moves_head());
        assert!(!task(Branch, &["topic", "HEAD"]).moves_head());
        // going on with the operation, or aborting it
        assert!(!task(Resume(Operation::Rebase), &["--continue"]).moves_head());
        assert!(!task(Resume(Operation::Merge), &["--abort"]).moves_head());
        // discarding files restores them
        assert!(!task(Restore, &["--", "f"]).moves_head());
        let mut tag_then_reset = task(Tag, &["v1"]);
        tag_then_reset.commands.push(Reset.args(["--hard"]));
        assert!(tag_then_reset.moves_head());
    }

    #[test]
    fn test_task_may_sign() {
        use GitCommand::*;
        let task =
            |command, args: &[&str]| GitTask::new(command, args, String::new(), String::new());
        assert!(task(Rebase, &["-i", "main"]).may_sign());
        assert!(!task(Fetch, &["origin"]).may_sign());
        let mut delete_tag = task(Branch, &["-D", "x"]);
        delete_tag.commands.push(Tag.args(["v1"]));
        assert!(delete_tag.may_sign());
    }

    #[test]
    fn test_stash_kept_when_not_reapplied() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let git = |args: &[&str]| git_output(path, args).unwrap();
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.name", "t"]);
        git(&["config", "user.email", "t@t"]);
        git(&["config", "commit.gpgsign", "false"]);
        std::fs::write(path.join("f"), "1\n").unwrap();
        git(&["add", "f"]);
        git(&["commit", "-q", "-m", "c1"]);
        git(&["checkout", "-q", "-b", "other"]);
        std::fs::write(path.join("f"), "other\n").unwrap();
        git(&["commit", "-q", "-am", "c2"]);
        git(&["checkout", "-q", "main"]);
        let stashed = |args: &[&str]| GitTask {
            stash: true,
            ..GitTask::new(
                GitCommand::Checkout,
                args,
                "Checking out".into(),
                "Checked out".into(),
            )
        };

        // the command failing, the changes come back as they were
        std::fs::write(path.join("f"), "local\n").unwrap();
        let err = run_task(path, &stashed(&["-q", "nowhere"])).unwrap_err();
        assert!(err.starts_with("git checkout failed:"), "{err}");
        assert_eq!(std::fs::read_to_string(path.join("f")).unwrap(), "local\n");
        assert_eq!(git(&["stash", "list"]), "");

        // reapplying them conflicting, they are kept in the stash, and the user told so
        let err = run_task(path, &stashed(&["-q", "other"])).unwrap_err();
        assert!(err.starts_with("Checked out, but reapplying the local changes failed (they are kept in the stash):"), "{err}");
        assert_eq!(
            git(&["stash", "list", "--format=%s"]),
            "On main: spoon: Checking out\n"
        );
    }

    // A command failing after another moved HEAD, the local changes stashed before it conflict
    // where they are put back: they stay in the stash, and the error says so, as nothing else
    // would tell where they went.
    #[test]
    fn test_stash_kept_when_a_failed_command_leaves_it_conflicting() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let git = |args: &[&str]| git_output(path, args).unwrap();
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.name", "t"]);
        git(&["config", "user.email", "t@t"]);
        git(&["config", "commit.gpgsign", "false"]);
        std::fs::write(path.join("f"), "1\n").unwrap();
        git(&["add", "f"]);
        git(&["commit", "-q", "-m", "c1"]);
        git(&["checkout", "-q", "-b", "other"]);
        std::fs::write(path.join("f"), "other\n").unwrap();
        git(&["commit", "-q", "-am", "c2"]);
        git(&["checkout", "-q", "main"]);
        std::fs::write(path.join("f"), "local\n").unwrap();
        let task = GitTask {
            commands: vec![
                GitCommand::Checkout.args(["-q", "other"]),
                GitCommand::Merge.args(["--no-edit", "nowhere"]),
            ],
            stash: true,
            running: "Merging".into(),
            done: "Merged".into(),
            ..Default::default()
        };
        let err = run_task(path, &task).unwrap_err();
        assert!(err.starts_with("git merge failed:"), "{err}");
        assert!(
            err.ends_with("(the local changes are kept in the stash)"),
            "{err}"
        );
        assert_eq!(
            git(&["stash", "list", "--format=%s"]),
            "On main: spoon: Merging\n"
        );
    }

    // Set both, git takes the last one it reads.
    #[test]
    fn test_comment_start_is_the_last_one_set() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        crate::test_support::git::GitRepository::new(path).init();
        let repository = Repository::load(path, Default::default(), None).unwrap();
        let set = |key: &str, value: &str| {
            git_output(path, &["config", key, value]).unwrap();
        };
        assert_eq!(repository.comment_starts(""), ["#"]);
        set("core.commentString", "//");
        assert_eq!(repository.comment_starts(""), ["//"]);
        set("core.commentChar", ";");
        assert_eq!(repository.comment_starts(""), [";"]);
        git_output(path, &["config", "--unset", "core.commentString"]).unwrap();
        set("core.commentString", "//");
        assert_eq!(repository.comment_starts(""), ["//"]);
    }

    // The comments git writes in MERGE_MSG start with core.commentChar: with another than "#"
    // they used to stay in the message, and be committed.
    #[test]
    fn test_prepared_message_with_another_comment_char() {
        use crate::test_support::git::GitRepository;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let repo = GitRepository::new(path);
        repo.init();
        git_output(path, &["config", "core.commentChar", ";"]).unwrap();
        std::fs::write(path.join("f"), "base\n").unwrap();
        repo.add(&["f"]);
        repo.commit("base", "2024-01-01");
        repo.checkout_b("side");
        std::fs::write(path.join("f"), "side\n").unwrap();
        repo.add(&["f"]);
        repo.commit("side", "2024-01-02");
        repo.checkout("master");
        std::fs::write(path.join("f"), "master\n").unwrap();
        repo.add(&["f"]);
        repo.commit("master", "2024-01-03");
        let _ = git_output(path, &["merge", "side"]);

        let repository = Repository::load(path, SortCommit::Chronological, None).unwrap();
        let message = repository.prepared_message().unwrap();
        assert_eq!(message, "Merge branch 'side'\n\nConflicts:\n  f");
    }

    #[test]
    fn test_hook_failing_before_reading_the_message() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let git = |args: &[&str]| git_output(path, args).unwrap();
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.name", "t"]);
        git(&["config", "user.email", "t@t"]);
        git(&["config", "commit.gpgsign", "false"]);
        std::fs::write(path.join("f"), "1\n").unwrap();
        git(&["add", "f"]);
        let hook = path.join(".git/hooks/pre-commit");
        std::fs::write(&hook, "#!/bin/sh\necho 'hook says no' >&2\nexit 1\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();

        // longer than a pipe holds, so writing it fails once git is gone
        let task = GitTask {
            input: Some("m".repeat(1 << 20)),
            ..GitTask::new(
                GitCommand::Commit,
                &["--quiet", "--file=-"],
                String::new(),
                String::new(),
            )
        };
        let err = run_task(path, &task).unwrap_err();
        assert_eq!(err, "git commit failed: hook says no");
    }

    #[test]
    fn test_stash_only_what_git_stashes() {
        let dir = tempfile::tempdir().unwrap();
        let (sub, path) = (dir.path().join("sub"), dir.path().join("work"));
        let git = |dir: &Path, args: &[&str]| git_output(dir, args).unwrap();
        for dir in [&sub, &path] {
            std::fs::create_dir(dir).unwrap();
            git(dir, &["init", "-q", "-b", "main"]);
            git(dir, &["config", "user.name", "t"]);
            git(dir, &["config", "user.email", "t@t"]);
            git(dir, &["config", "commit.gpgsign", "false"]);
            std::fs::write(dir.join("f"), "1\n").unwrap();
            git(dir, &["add", "f"]);
            git(dir, &["commit", "-q", "-m", "c1"]);
        }
        let sub_url = sub.to_str().unwrap();
        let add = [
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            sub_url,
            "sub",
        ];
        git(&path, &add);
        git(&path, &["commit", "-q", "-m", "sub"]);
        // an older stash, and changes only in the submodule, which git doesn't stash
        std::fs::write(path.join("f"), "2\n").unwrap();
        git(&path, &["stash", "-q", "-m", "older"]);
        std::fs::write(path.join("sub/f"), "2\n").unwrap();
        assert!(!git(&path, &["status", "--porcelain"]).is_empty());

        let task = GitTask {
            stash: true,
            ..GitTask::new(GitCommand::Branch, &["other"], String::new(), String::new())
        };
        run_task(&path, &task).unwrap();
        // the older stash is left alone
        let stashes = git(&path, &["stash", "list", "--format=%s"]);
        assert_eq!(stashes, "On main: older\n");
    }

    // More paths than a command line takes: in parts, each under the limit, all of them in order.
    #[test]
    fn test_more_paths_than_a_command_line_takes() {
        let names: Vec<String> = (0..60_000)
            .map(|i| format!("a/directory/with/a/longer/name/f{i:05}"))
            .collect();
        let paths: Vec<&str> = names.iter().map(String::as_str).collect();
        let parts = pathspec_parts(&paths);
        assert!(parts.len() > 1 && !fits_a_command_line(&paths));
        let bytes = |part: &Vec<String>| part.iter().map(|p| p.len() + 1).sum::<usize>();
        assert!(parts.iter().all(|part| bytes(part) <= PART_BYTES));
        assert_eq!(parts.concat(), pathspecs(&paths));
        assert!(fits_a_command_line(&paths[..10]));
    }

    // A stash git saves before failing is said, its changes being in two places.
    #[test]
    fn test_stash_saved_before_failing_is_said() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let git = |args: &[&str]| git_output(path, args).unwrap();
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.name", "t"]);
        git(&["config", "user.email", "t@t"]);
        std::fs::write(path.join("a"), "1\n").unwrap();
        git(&["add", "a"]);
        git(&["commit", "-q", "-m", "c"]);
        std::fs::write(path.join("a"), "2\n").unwrap();
        // gone since it was listed
        let task = GitTask {
            commands: vec![stash_args(&["a".into(), "gone".into()], "", false)],
            ..Default::default()
        };
        let err = run_task(path, &task).unwrap_err();
        assert!(err.contains("git saved stash@{0} all the same"), "{err}");
        assert_eq!(git(&["stash", "list"]).lines().count(), 1);
        // failing before saving one says nothing of it
        let task = GitTask {
            commands: vec![GitCommand::Stash.args(["push", "--", ":(bad)a"])],
            ..Default::default()
        };
        let err = run_task(path, &task).unwrap_err();
        assert!(!err.contains("stash@{0}"), "{err}");
    }

    #[test]
    fn test_command_log() {
        use crate::test_support::git::GitRepository;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let repo = GitRepository::new(path);
        repo.init();
        repo.commit("a", "2024-01-01");
        let repository = Repository::load(path, SortCommit::Chronological, None).unwrap();
        // the log is shared by the tests running at the same time, so this one is found by name
        assert!(repository
            .work_tree()
            .stage_paths(&["no-such-file-for-the-log"])
            .is_err());
        let log = command_log();
        let entry = log
            .iter()
            .find(|e| e.command.contains("no-such-file-for-the-log"))
            .unwrap();
        assert!(!entry.ok);
        assert!(entry.command.starts_with("git add -- "));
        assert!(
            entry.output.contains("did not match any files"),
            "{}",
            entry.output
        );

        assert_eq!(
            hide_password("https://me:token@github.com/a/b.git"),
            "https://***@github.com/a/b.git"
        );
        assert_eq!(
            hide_password("git@github.com:a/b.git"),
            "git@github.com:a/b.git"
        );
        assert_eq!(hide_password("https://host/a@b"), "https://host/a@b");
    }

    #[test]
    fn test_launch_fetch_moves_snapshot_and_times_out() {
        use crate::test_support::git::GitRepository;

        let dir = tempfile::tempdir().unwrap();
        let remote = dir.path().join("remote.git");
        let work = dir.path().join("work");
        std::fs::create_dir(&work).unwrap();
        git_output(dir.path(), &["init", "-q", "--bare", "remote.git"]).unwrap();
        let repo = GitRepository::new(&work);
        repo.init();
        repo.commit("first", "2024-01-01");
        let url = remote.to_str().unwrap();
        git_output(&work, &["remote", "add", "origin", url]).unwrap();
        git_output(&work, &["push", "-q", "origin", "HEAD:refs/heads/main"]).unwrap();
        let fetch = |timeout| GitTask {
            timeout,
            ..GitTask::new(GitCommand::Fetch, &["--all"], String::new(), String::new())
        };

        // a branch made on the remote shows in the fingerprint once fetched, which reloads the app
        let head = git_output(&work, &["rev-parse", "HEAD"]).unwrap();
        let other = [
            "--git-dir",
            url,
            "update-ref",
            "refs/heads/other",
            head.trim(),
        ];
        git_output(dir.path(), &other).unwrap();
        let before = refs_snapshot(&work, &GitFiles::of(&work)).unwrap();
        run_task(&work, &fetch(None)).unwrap();
        assert_ne!(refs_snapshot(&work, &GitFiles::of(&work)).unwrap(), before);

        // a remote that doesn't answer is given up on, and leaves nothing in the way of the next fetch
        let slow = [
            "config",
            "remote.origin.uploadpack",
            "sleep 5; git-upload-pack",
        ];
        git_output(&work, &slow).unwrap();
        let started = Instant::now();
        let err = run_task(&work, &fetch(Some(Duration::from_millis(300)))).unwrap_err();
        assert_eq!(err, "git fetch timed out after 300ms");
        assert!(started.elapsed() < Duration::from_secs(3));
        git_output(&work, &["config", "--unset", "remote.origin.uploadpack"]).unwrap();
        run_task(&work, &fetch(None)).unwrap();
    }

    // A quick command is back once done, not after a pause for the stop asked meanwhile: it was
    // back 50ms later.
    #[test]
    fn test_quick_command_back_once_done() {
        // one try is enough: a busy machine slows some, while a pause of 50ms slows them all
        let quick = (0..50).any(|_| {
            let child = Command::new("sleep")
                .arg("0.01")
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let started = Instant::now();
            assert!(wait_or_stop(child, || false).unwrap().is_some());
            started.elapsed() < Duration::from_millis(50)
        });
        assert!(quick);
    }

    // git reading the repository is stopped once nobody waits for what it gives, even when what it
    // started holds its output open.
    #[test]
    fn test_git_stopped_once_cancelled() {
        let dir = tempfile::tempdir().unwrap();
        crate::test_support::git::GitRepository::new(dir.path()).init();
        let args = ["-c", "alias.slow=!sleep 5", "slow"];
        let started = Instant::now();
        assert!(git_run_until(dir.path(), &args, &Cancel::cancelled()).is_none());
        assert!(started.elapsed() < Duration::from_secs(3));
        let done = git_run_until(dir.path(), &["rev-parse", "--git-dir"], &Cancel::default());
        assert!(done.is_some_and(|out| out.status.success()));
    }

    #[test]
    fn test_rebase_todo_keeps_config_of_environment() {
        let task = GitTask::rebase_todo(None, false, &[]);
        let output = git_command()
            .args(["config", "--get-regexp", r"^(core\.abbrev|spoon\.kept)$"])
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "spoon.kept")
            .env("GIT_CONFIG_VALUE_0", "yes")
            .envs(task.env.iter().map(|(k, v)| (k, v)))
            .output()
            .unwrap();
        let config = String::from_utf8_lossy(&output.stdout);
        assert!(config.contains("spoon.kept yes"), "{config}");
        assert!(config.contains("core.abbrev no"), "{config}");
    }

    // The `git -c` settings the app was started with used to be replaced during a rebase.
    #[test]
    fn test_config_parameters_keep_the_inherited_ones() {
        let parameters = config_parameters(Some("'spoon.kept=yes'".into()), "core.abbrev=no");
        let output = git_command()
            .args(["config", "--get-regexp", r"^(core\.abbrev|spoon\.kept)$"])
            .env("GIT_CONFIG_PARAMETERS", parameters)
            .output()
            .unwrap();
        let config = String::from_utf8_lossy(&output.stdout);
        assert!(config.contains("spoon.kept yes"), "{config}");
        assert!(config.contains("core.abbrev no"), "{config}");
        assert_eq!(
            config_parameters(None, "core.abbrev=no"),
            "'core.abbrev=no'"
        );
    }
}
